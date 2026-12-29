//! Supervised activation publication, finite worker pulls and database recovery.
use aidash_application::{
	OutsideTx, Result, TaskGroup,
	activation::{self, Publication},
	ports::activation::*,
};
use std::{
	path::PathBuf,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use tokio::{
	sync::{Notify, watch},
	time::Instant,
};
#[derive(Clone, Debug)]
pub struct Settings {
	pub recovery: Duration,
	pub fallback: Duration,
	/// Interval between stream reads; the first read follows each connection.
	pub status: Duration,
	pub test_pause_file: Option<PathBuf>,
	pub test_after_ack_pause_file: Option<PathBuf>,
	/// Recovery runs once per `recovery` or `fallback`, whatever falls due or commits
	/// in between, so that a test sees what the broker alone delivers.
	pub test_fixed_recovery: bool,
}
#[derive(Default)]
struct RecoveryPace {
	in_flight: bool,
	next_due: Option<Instant>,
	wake_epoch: u64,
}
impl RecoveryPace {
	fn try_start(&mut self, now: Instant) -> Option<u64> {
		if self.in_flight {
			return None;
		}
		if self.next_due.is_some_and(|at| now < at) {
			return None;
		}
		self.in_flight = true;
		Some(self.wake_epoch)
	}
	fn window(&self, cadence: Duration, now: Instant) -> (Duration, bool) {
		if self.in_flight {
			return (cadence, true);
		}
		let remaining = self
			.next_due
			.map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
		(remaining, false)
	}
	fn finish_claimed(&mut self) {
		self.in_flight = false;
		self.next_due = None;
	}
	fn finish_idle(&mut self, now: Instant, delay: Duration, start_epoch: u64) {
		self.in_flight = false;
		// If a notification arrived while this scan was running, do not overwrite
		// the pending re-scan with a long sleep.
		self.next_due = (self.wake_epoch == start_epoch).then_some(now + delay);
	}
	fn request_wake(&mut self) {
		self.wake_epoch = self.wake_epoch.wrapping_add(1);
		self.next_due = None;
	}
}
struct RecoveryGuard<'a> {
	pace: &'a std::sync::Mutex<RecoveryPace>,
	notify: &'a Notify,
	start_epoch: u64,
	finished: bool,
}
impl RecoveryGuard<'_> {
	fn finish_claimed(mut self) {
		self.finished = true;
		self.pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.finish_claimed();
		self.notify.notify_waiters();
	}
	fn finish_idle(mut self, delay: Duration) {
		self.finished = true;
		self.pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.finish_idle(Instant::now(), delay, self.start_epoch);
	}
}
impl Drop for RecoveryGuard<'_> {
	fn drop(&mut self) {
		if !self.finished {
			self.pace
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.in_flight = false;
		}
	}
}

struct AuditPace {
	in_flight: bool,
	next_due: Instant,
}
impl AuditPace {
	fn new(now: Instant, interval: Duration) -> Self {
		Self {
			in_flight: false,
			next_due: now + interval,
		}
	}
	fn try_start(&mut self, now: Instant) -> bool {
		if self.in_flight || now < self.next_due {
			return false;
		}
		self.in_flight = true;
		true
	}
	fn window(&self, now: Instant) -> (Duration, bool) {
		if self.in_flight {
			return (activation::SAFETY_NET_AUDIT_INTERVAL, true);
		}
		(self.next_due.saturating_duration_since(now), false)
	}
	fn finish(&mut self, now: Instant, interval: Duration) {
		self.in_flight = false;
		self.next_due = now + interval;
	}
}
struct AuditGuard<'a> {
	pace: &'a std::sync::Mutex<AuditPace>,
	finished: bool,
}
impl AuditGuard<'_> {
	fn finish(mut self, interval: Duration) {
		self.finished = true;
		self.pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.finish(Instant::now(), interval);
	}
}
impl Drop for AuditGuard<'_> {
	fn drop(&mut self) {
		if !self.finished {
			self.pace
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.in_flight = false;
		}
	}
}

pub struct Runtime {
	repository: Arc<dyn ActivationRepository>,
	connector: Arc<dyn ActivationConnector>,
	settings: Settings,
	worker: bool,
	broker: watch::Sender<Option<Arc<dyn ActivationTransport>>>,
	failed: AtomicBool,
	progress: AtomicBool,
	recovery_pace: std::sync::Mutex<RecoveryPace>,
	recovery_notify: Notify,
	audit_pace: std::sync::Mutex<AuditPace>,
}
impl Runtime {
	/// Wakes idle recovery sleepers without waiting for the bounded sleep cap.
	/// Records a monotonic epoch before notifying so notifications arriving
	/// mid-scan or between state check and sleep are never lost (ADR 0257 §3).
	pub fn notify_recovery(&self) {
		if self.settings.test_fixed_recovery {
			return;
		}
		self.recovery_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.request_wake();
		self.recovery_notify.notify_waiters();
	}
	/// Wakes recovery after every signal on `commits`, which local writers raise
	/// once they have committed. Without it a commit whose broker message is lost
	/// or late would wait for the next scan. A burst wakes recovery once per retry
	/// floor, and a signal during that pause is kept for the next round.
	pub async fn follow(&self, commits: &Notify) -> std::convert::Infallible {
		// A `Notified` future receives `notify_waiters` from its creation on.
		let mut signal = Box::pin(commits.notified());
		loop {
			signal.as_mut().await;
			signal.set(commits.notified());
			self.notify_recovery();
			tokio::time::sleep(activation::MIN_RETRY_FLOOR).await;
		}
	}
	fn try_start_recovery(&self) -> Option<RecoveryGuard<'_>> {
		let start_epoch = self
			.recovery_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.try_start(Instant::now())?;
		Some(RecoveryGuard {
			pace: &self.recovery_pace,
			notify: &self.recovery_notify,
			start_epoch,
			finished: false,
		})
	}
	fn recovery_window(&self, cadence: Duration) -> (Duration, bool) {
		self.recovery_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.window(cadence, Instant::now())
	}
	fn try_start_audit(&self) -> Option<AuditGuard<'_>> {
		let started = self
			.audit_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.try_start(Instant::now());
		started.then(|| AuditGuard {
			pace: &self.audit_pace,
			finished: false,
		})
	}
	fn audit_window(&self) -> (Duration, bool) {
		self.audit_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.window(Instant::now())
	}
	// A slot can finish a pull on a retired connection after its replacement
	// becomes ready. Serialize failure attribution with the replacement itself.
	fn install(&self, broker: Arc<dyn ActivationTransport>) {
		self.broker.send_modify(|current| {
			*current = Some(broker);
			self.failed.store(false, Ordering::Release);
		});
		self.notify_recovery();
	}

	fn first_failure(&self, broker: &Arc<dyn ActivationTransport>) -> bool {
		let current = self.broker.borrow();
		let first = current.as_ref().is_some_and(|b| Arc::ptr_eq(b, broker))
			&& !self.failed.swap(true, Ordering::AcqRel);
		drop(current);
		if first {
			self.notify_recovery();
		}
		first
	}

	pub fn new(
		repository: Arc<dyn ActivationRepository>,
		connector: Arc<dyn ActivationConnector>,
		settings: Settings,
		worker: bool,
	) -> Arc<Self> {
		let (broker, _) = watch::channel(None);
		Arc::new(Self {
			repository,
			connector,
			settings,
			worker,
			broker,
			failed: AtomicBool::new(false),
			progress: AtomicBool::new(false),
			recovery_pace: std::sync::Mutex::new(RecoveryPace::default()),
			recovery_notify: Notify::new(),
			audit_pace: std::sync::Mutex::new(AuditPace::new(
				Instant::now(),
				activation::SAFETY_NET_AUDIT_INTERVAL,
			)),
		})
	}
	/// A separate supervised task: connection/setup deadlines cannot hold worker slots.
	pub async fn run(
		self: Arc<Self>,
		outside: &mut OutsideTx,
		mut stopping: watch::Receiver<bool>,
	) -> Result<()> {
		let mut backoff = Duration::from_millis(500);
		let mut state = "recovering";
		self.mode(state);
		while !*stopping.borrow() {
			let repository = self.repository.clone();
			let connector = self.connector.clone();
			let Some(result) = race_with_stop(outside, &mut stopping, move |child| {
				Box::pin(async move {
					let mut after = None;
					loop {
						after = repository.reconcile(child, after).await?.next;
						if after.is_none() {
							break;
						}
					}
					connector.connect().await
				})
			})
			.await
			else {
				break;
			};
			match result {
				Ok(mut broker) => {
					backoff = Duration::from_millis(500);

					self.progress.store(false, Ordering::Release);
					self.install(broker.clone());
					state = "recovering";
					self.mode(state);
					tracing::info!(
						worker_pid = std::process::id(),
						consumes = self.worker,
						"activation transport ready"
					);
					let mut observation = Instant::now();
					let mut publish_after = Instant::now();
					let mut retry_rotation = Instant::now();
					let mut position = None;
					let mut position_read = Instant::now();
					let mut status_after = Instant::now();
					let mut publish_backoff = Duration::from_millis(500);
					let mut next_tick = Instant::now() + Duration::from_millis(250);
					loop {
						let wait = next_tick.saturating_duration_since(Instant::now());
						if wait_stopped(&mut stopping, wait).await {
							break;
						}
						next_tick = Instant::now() + Duration::from_millis(250);
						if self.failed.load(Ordering::Acquire)
							|| broker.disconnected()
							|| !broker.connected()
						{
							break;
						}
						if broker.rotation_due() && Instant::now() >= retry_rotation {
							let connector = self.connector.clone();
							let Some(result) =
								race_with_stop(outside, &mut stopping, move |_child| {
									Box::pin(async move { connector.connect().await })
								})
								.await
							else {
								break;
							};
							match result {
								Ok(replacement) => {
									self.install(replacement.clone());
									broker = replacement;
									// The replacement can see a recreated stream. Never stamp
									// its receipts with the previous connection's position.
									position = None;
									status_after = Instant::now();
								}
								Err(error @ aidash_application::Error::Invalid(_)) => {
									return Err(error);
								}
								Err(error) => {
									tracing::warn!(%error, "activation certificate rotation pending");
									retry_rotation = Instant::now() + Duration::from_secs(30);
								}
							}
						}
						if Instant::now() >= status_after {
							// Without a fresh position no message is treated as lost;
							// database recovery still delivers in the meantime.
							match broker.status().await {
								Ok(status) => {
									position = Some(status.position);
									position_read = Instant::now();
									stream_gauges(&status);
								}
								Err(error) => {
									tracing::debug!(%error, "activation stream status skipped");
									// A position kept across failing reads may describe a
									// stream that has since been recreated; judging messages
									// lost against it would replace live ones every tick.
									if position_read.elapsed() > self.settings.status * 2 {
										position = None;
									}
								}
							}
							status_after = Instant::now() + self.settings.status;
						}
						if Instant::now() < publish_after {
							continue;
						}
						match activation::publish(
							outside,
							Arc::clone(&self.repository),
							Arc::clone(&broker),
							position,
						)
						.await
						{
							Ok(Publication::Backpressured) => {
								// Consumers must keep draining retained messages to free capacity.
								publish_after = Instant::now() + publish_backoff;
								publish_backoff = (publish_backoff * 2).min(Duration::from_secs(5));
							}
							Ok(Publication::Published(published)) => {
								publish_backoff = Duration::from_millis(500);
								if !self.worker && published > 0 {
									self.progress.store(true, Ordering::Release);
								}
								if observation.elapsed() >= Duration::from_secs(1) {
									if let Err(error) = self.repository.observe(outside).await {
										outside.continue_after(error)?;
									}
									observation = Instant::now();
								}
								// Subscription readiness is distinct from observed delivery.
								if self.progress.load(Ordering::Acquire) && state != "event_driven"
								{
									state = "event_driven";
									self.mode(state);
								}
							}
							Err(aidash_application::Error::TransactionPending) => {}
							Err(error) => {
								tracing::warn!(%error, "activation publication failed; durable obligations retained");
								outside.continue_after(error)?;
								break;
							}
						}
					}
				}
				Err(error @ aidash_application::Error::Invalid(_)) => return Err(error),
				Err(error) => {
					// The error text comes from bounded local categories; never log URL/credentials.
					tracing::warn!(%error,"activation setup failed; database recovery remains available");
				}
			}
			self.broker.send_replace(None);
			self.notify_recovery();
			if *stopping.borrow() {
				break;
			}
			self.mode("fallback");
			// Jitter is included in the five-second cap.
			let jitter = u64::from(uuid::Uuid::new_v4().as_bytes()[0]) % 101;
			let delay = (backoff + Duration::from_millis(jitter)).min(Duration::from_secs(5));
			if wait_stopped(&mut stopping, delay).await {
				break;
			}
			backoff = (backoff * 2).min(Duration::from_millis(4900));
		}
		self.broker.send_replace(None);
		self.notify_recovery();
		self.mode("stopping");
		Ok(())
	}
	fn mode(&self, mode: &'static str) {
		for value in ["event_driven", "recovering", "fallback", "stopping"] {
			metrics::gauge!("aidash_activation_mode", "mode" => value).set(if value == mode {
				1.0
			} else {
				0.0
			});
		}
		tracing::info!(
			mode,
			worker_pid = std::process::id(),
			"activation transport state"
		);
	}
	/// Each invocation is exactly one slot. There is no speculative prefetch:
	/// the finite one-message batch expires before this slot can do recovery.
	/// While idle, this slot holds no DB connection, transaction, or step
	/// admission permit (ADR 0257 §3).
	pub async fn worker(
		self: Arc<Self>,
		outside: &mut OutsideTx,
		repository: Arc<dyn ActivationRepository>,
		mut stopping: watch::Receiver<bool>,
	) -> Result<()> {
		let mut broker_rx = self.broker.subscribe();
		let mut startup = true;
		let mut audited_last = false;
		let mut contention = Contention::default();
		while !*stopping.borrow() {
			let broker = broker_rx.borrow_and_update().clone();
			let cadence = if broker.as_ref().is_some_and(|b| !b.disconnected())
				&& !self.failed.load(Ordering::Acquire)
			{
				self.settings
					.recovery
					.min(activation::EVENT_DRIVEN_RECOVERY_CAP)
			} else {
				self.settings.fallback
			};
			let (recovery_remaining, recovery_in_flight) = self.recovery_window(cadence);
			let (audit_remaining, audit_in_flight) = self.audit_window();
			let recovery_due = recovery_remaining.is_zero() && !recovery_in_flight;
			let audit_due = audit_remaining.is_zero() && !audit_in_flight;
			// Neither scan may starve the other: when both are due they take turns.
			let audit_first = audit_due && (!recovery_due || !audited_last);
			if recovery_due || audit_due {
				// Step Admission (ADR 0153): wait, holding nothing, until a step
				// this slot may claim or recover can get every connection it needs.
				// The permit is dropped before any idle sleep (ADR 0257 §3).
				let admission = repository.clone();
				let Some(admitted) = race_with_stop(outside, &mut stopping, move |_child| {
					Box::pin(async move { admission.admit_step().await })
				})
				.await
				else {
					break;
				};
				let admitted = match admitted {
					Ok(permit) => permit,
					Err(error) => {
						tracing::warn!(%error, "step admission failed");
						if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
							break;
						}
						continue;
					}
				};
				if audit_first && let Some(audit_guard) = self.try_start_audit() {
					audited_last = true;
					let mut claimed = None;
					// An unfinished walk goes on at once, and a failed page is tried again
					// soon: only a complete walk earns the full interval.
					let mut next_page = activation::MIN_RETRY_FLOOR;
					let result = async {
						let visibility = repository.visibility(outside).await?;
						let started = Instant::now();
						let page = repository.audit_waiting(outside).await?;
						let elapsed = started.elapsed();
						next_page = if page.complete {
							activation::SAFETY_NET_AUDIT_INTERVAL
						} else {
							activation::AUDIT_PAGE_PAUSE
						};
						if let Some((run, token)) = page.claimed {
							claimed = Some((visibility, run, token, elapsed));
						}
						Result::Ok(())
					}
					.await;
					audit_guard.finish(next_page);
					if let Some((visibility, run, token, elapsed)) = claimed {
						if let Err(error) = crate::execution::timings::with_lease(
							elapsed,
							visibility.advance(outside, run, token),
						)
						.await
						{
							tracing::warn!(%error, "activation safety-net audit claim deferred");
						}
						drop(admitted);
						if *stopping.borrow() {
							break;
						}
						continue;
					}
					if let Err(error) = result {
						tracing::warn!(%error, "activation safety-net audit deferred");
						outside.continue_after(error)?;
					}
					drop(admitted);
					if *stopping.borrow() {
						break;
					}
				} else if recovery_due && let Some(guard) = self.try_start_recovery() {
					audited_last = false;
					let mut claimed = None;
					let mut idle_delay = None;
					let result = async {
						let visibility = repository.visibility(outside).await?;
						metrics::counter!("aidash_activation_recovery_scans_total").increment(1);
						let started = Instant::now();
						let outcome = repository.recover_outcome(outside).await?;
						let elapsed = started.elapsed();
						metrics::gauge!("aidash_activation_last_recovery_timestamp_seconds")
							.set(chrono::Utc::now().timestamp() as f64);
						match outcome {
							RecoveryOutcome::Claimed(run, token) => {
								claimed = Some((visibility, *run, token, elapsed));
							}
							RecoveryOutcome::Idle {
								now,
								deadlines,
								unclaimable_due,
							} => {
								// The deadlines are measured from the snapshot, which is as old
								// as the scan took.
								let now =
									now + chrono::Duration::from_std(elapsed).unwrap_or_default();
								idle_delay = Some(activation::bounded_recovery_sleep(
									now,
									deadlines,
									unclaimable_due,
									cadence,
								));
							}
						}
						Result::Ok(())
					}
					.await;
					// Clear the idle cooldown before advancing so sibling slots can
					// immediately claim concurrent due Runs; on empty/error scans,
					// sleep until the earliest wake deadline (with anti-spin floor).
					if let Some((visibility, run, token, elapsed)) = claimed {
						guard.finish_claimed();
						if let Err(error) = crate::execution::timings::with_lease(
							elapsed,
							visibility.advance(outside, run, token),
						)
						.await
						{
							tracing::warn!(%error, "activation recovery deferred");
						} else if startup {
							startup = false;
							tracing::info!(
								worker_pid = std::process::id(),
								"activation startup recovery complete"
							);
						}
						drop(admitted);
						if *stopping.borrow() {
							break;
						}
						continue;
					} else {
						let due = idle_delay.unwrap_or_else(|| {
							activation::bounded_recovery_sleep(
								chrono::Utc::now(),
								WakeDeadlines::default(),
								true,
								cadence,
							)
						});
						guard.finish_idle(if self.settings.test_fixed_recovery {
							cadence
						} else {
							due
						});
						if let Err(error) = result {
							tracing::warn!(%error,"activation recovery deferred");
							outside.continue_after(error)?;
						} else if startup {
							startup = false;
							tracing::info!(
								worker_pid = std::process::id(),
								"activation startup recovery complete"
							);
						}
					}
					drop(admitted);
					if *stopping.borrow() {
						break;
					}
				} else {
					drop(admitted);
				}
			}
			let Some(broker) = broker else {
				// Register the waiter BEFORE re-checking state so no notification
				// arriving between scan and sleep can be lost (ADR 0257 §3).
				let notified = self.recovery_notify.notified();
				tokio::pin!(notified);
				notified.as_mut().enable();
				let (recovery_remaining, recovery_in_flight) = self.recovery_window(cadence);
				let (audit_remaining, audit_in_flight) = self.audit_window();
				if broker_rx.has_changed().unwrap_or(false)
					|| (recovery_remaining.is_zero() && !recovery_in_flight)
					|| (audit_remaining.is_zero() && !audit_in_flight)
				{
					continue;
				}
				let sleep = recovery_remaining.min(audit_remaining);
				if wait_for_wake(notified, &mut broker_rx, &mut stopping, sleep).await {
					break;
				}
				continue;
			};
			if self
				.settings
				.test_pause_file
				.as_ref()
				.is_some_and(|path| path.exists())
			{
				if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
					break;
				}
				continue;
			}
			// Fetch uses no_wait without holding a DB connection or step admission
			// permit, keeping NATS targeted claim delivery independent of the 60s
			// recovery sleep (ADR 0257 §3).
			let (recovery_remaining, scan_in_flight) = self.recovery_window(cadence);
			let (audit_remaining, audit_in_flight) = self.audit_window();
			let next_scan = recovery_remaining.min(audit_remaining);
			let pull_budget = if scan_in_flight || audit_in_flight {
				Duration::from_millis(400)
			} else {
				next_scan.min(Duration::from_millis(400))
			};
			let mut stage = "fetch";
			let delivery = tokio::time::timeout(pull_budget, broker.fetch())
				.await
				.unwrap_or_else(|_| {
					// The slot's time budget bounds a pull, not the broker's health.
					if broker.connected() && !broker.disconnected() {
						Ok(None)
					} else {
						stage = "pull_timeout";
						Err(activation::unavailable())
					}
				});
			let mut attempted = false;
			let result = match delivery {
				Ok(Some(message)) if !*stopping.borrow() && !broker.disconnected() => {
					// A test barrier can arrive while a pull is already in flight.
					// Retain its delivery without claiming or acknowledging until resumed.
					while self
						.settings
						.test_pause_file
						.as_ref()
						.is_some_and(|p| p.exists())
					{
						if wait_stopped(&mut stopping, Duration::from_millis(25)).await {
							return Ok(());
						}
					}
					if *stopping.borrow() || broker.disconnected() {
						continue;
					}
					let admission = repository.clone();
					let Some(admitted) = race_with_stop(outside, &mut stopping, move |_child| {
						Box::pin(async move { admission.admit_step().await })
					})
					.await
					else {
						break;
					};
					let admitted = match admitted {
						Ok(permit) => permit,
						Err(error) => {
							tracing::warn!(%error, "step admission failed");
							let _ =
								tokio::time::timeout(Duration::from_secs(1), message.defer()).await;
							if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
								break;
							}
							continue;
						}
					};
					stage = "receive";
					attempted = true;
					let received = self
						.receive(outside, repository.as_ref(), message.as_ref())
						.await;
					drop(admitted);
					received
				}
				Ok(_) => {
					let notified = self.recovery_notify.notified();
					tokio::pin!(notified);
					notified.as_mut().enable();
					let (recovery_remaining, scan_in_flight) = self.recovery_window(cadence);
					let (audit_remaining, audit_in_flight) = self.audit_window();
					if !broker_rx.has_changed().unwrap_or(false)
						&& (scan_in_flight || !recovery_remaining.is_zero())
						&& (audit_in_flight || !audit_remaining.is_zero())
					{
						let wait = recovery_remaining
							.min(audit_remaining)
							.min(Duration::from_millis(25));
						if wait_for_wake(notified, &mut broker_rx, &mut stopping, wait).await {
							break;
						}
					}
					Ok(())
				}
				Err(error) => Err(error),
			};
			if !outside.is_usable() {
				return result;
			}
			match result {
				Err(aidash_application::Error::ActivationObligationBusy) => {
					// receive() already deferred the message. The repository
					// groups these refusals by obligation, independently of Runs.
					contention = Contention::default();
					if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
						break;
					}
				}
				Err(aidash_application::Error::RunLockContended) => {
					metrics::counter!("aidash_activation_run_lock_contention_total").increment(1);
					if contention.contended(Instant::now()) {
						tracing::warn!(
							consecutive_skips = contention.skips,
							elapsed_seconds = contention.elapsed().as_secs(),
							"activation delivery continues to encounter busy Runs"
						);
					}
					if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
						break;
					}
				}
				Err(error) => {
					contention = Contention::default();
					metrics::counter!("aidash_activation_delivery_deferred_total", "stage" => stage).increment(1);
					if !error.is_external() || self.first_failure(&broker) {
						tracing::warn!(%error, stage,"activation delivery deferred");
					} else {
						tracing::debug!(%error, stage, "activation delivery deferred on failed or retired connection");
					}
					if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
						break;
					}
				}
				Ok(()) if attempted => contention.clear(),
				Ok(()) => {}
			}
		}
		Ok(())
	}
	async fn receive(
		&self,
		outside: &mut OutsideTx,
		repository: &dyn ActivationRepository,
		message: &dyn ActivationDelivery,
	) -> Result<()> {
		let started = Instant::now();
		let mut elapsed = Duration::ZERO;
		let disposition = activation::receive(outside, repository, message, || {
			elapsed = started.elapsed();
			self.progress.store(true, Ordering::Release)
		})
		.await?;
		if disposition.ack_failed {
			metrics::counter!("aidash_activation_ack_errors_total").increment(1);
		}
		if let Some((run, token, visibility)) = disposition.claimed {
			// The test-only crash checkpoint still precedes effects and heartbeat.
			while self
				.settings
				.test_after_ack_pause_file
				.as_ref()
				.is_some_and(|p| p.exists())
			{
				tokio::time::sleep(Duration::from_millis(25)).await;
			}
			crate::execution::timings::with_lease(
				elapsed,
				visibility.advance(outside, *run, token),
			)
			.await?;
		}
		Ok(())
	}
}
/// How long Run row lock contention may go quiet and still count as one
/// continuing contention. A contended delivery is deferred for 250 ms and the
/// worker sleeps 100 ms, with idle pulls in between, so passes without
/// contention are normal while it lasts; only a silence this long ends it.
const CONTENTION_GAP: Duration = Duration::from_secs(5);
/// How long contention lasts before the worker warns once.
const CONTENTION_WARNING: Duration = Duration::from_secs(60);

/// Run row lock contention that a worker keeps meeting (#715). Without the gap,
/// two contentions far apart would look like sustained contention.
#[derive(Default)]
struct Contention {
	since: Option<Instant>,
	last: Option<Instant>,
	warned: bool,
	skips: u64,
}
impl Contention {
	/// Records a contended pass and says whether to warn: true once per
	/// contention, when it has lasted [`CONTENTION_WARNING`].
	fn contended(&mut self, now: Instant) -> bool {
		if self
			.last
			.is_none_or(|last| now.duration_since(last) > CONTENTION_GAP)
		{
			self.since = Some(now);
			self.warned = false;
			self.skips = 0;
		}
		self.last = Some(now);
		self.skips += 1;
		let lasted = now.duration_since(*self.since.get_or_insert(now));
		let warn = !self.warned && lasted >= CONTENTION_WARNING;
		self.warned |= warn;
		warn
	}
	fn elapsed(&self) -> Duration {
		self.last
			.zip(self.since)
			.map_or(Duration::ZERO, |(last, first)| last.duration_since(first))
	}
	/// This is a worker-level signal. A different delivery may have succeeded.
	fn clear(&mut self) {
		if self.warned {
			tracing::info!(
				consecutive_skips = self.skips,
				elapsed_seconds = self.elapsed().as_secs(),
				"activation delivery resumed after contention"
			);
		}
		*self = Self::default();
	}
}
/// Operator view of the stream (#1203). A rising oldest-message age, or notification
/// claims that stop while recovery claims continue, means event delivery has stalled.
fn stream_gauges(status: &StreamStatus) {
	metrics::gauge!("aidash_activation_stream_messages").set(status.messages as f64);
	metrics::gauge!("aidash_activation_stream_bytes").set(status.bytes as f64);
	let age = status.oldest.map_or(0., |oldest| {
		(chrono::Utc::now() - oldest).num_milliseconds().max(0) as f64 / 1000.
	});
	metrics::gauge!("aidash_activation_oldest_message_age_seconds").set(age);
	if let Some(pending) = status.consumer_pending {
		metrics::gauge!("aidash_activation_consumer_pending").set(pending as f64);
	}
}

async fn stopped(receiver: &mut watch::Receiver<bool>) {
	while !*receiver.borrow_and_update() {
		if receiver.changed().await.is_err() {
			return;
		}
	}
}

async fn wait_stopped(receiver: &mut watch::Receiver<bool>, duration: Duration) -> bool {
	if *receiver.borrow_and_update() {
		return true;
	}
	if duration.is_zero() {
		return false;
	}
	tokio::time::timeout(duration, stopped(receiver))
		.await
		.is_ok()
}

/// Wait for a wake, a changed broker connection or `limit`, whichever is first.
/// `true` once the worker has to stop.
async fn wait_for_wake<Broker>(
	notified: Pin<&mut tokio::sync::futures::Notified<'_>>,
	broker: &mut watch::Receiver<Broker>,
	stopping: &mut watch::Receiver<bool>,
	limit: Duration,
) -> bool {
	tokio::select! {
		_ = stopped(stopping) => true,
		_ = notified => false,
		_ = broker.changed() => false,
		_ = tokio::time::sleep(limit) => false,
	}
}

async fn race_with_stop<T>(
	outside: &mut OutsideTx,
	stopping: &mut watch::Receiver<bool>,
	work: impl for<'a> FnOnce(&'a mut OutsideTx) -> Pin<Box<dyn Future<Output = T> + Send + 'a>>
	+ Send
	+ 'static,
) -> Option<T>
where
	T: Send + 'static,
{
	if *stopping.borrow_and_update() {
		return None;
	}
	let mut stop = stopping.clone();
	let mut group = TaskGroup::new();
	let supervisor = aidash_application::task_group::current_drain_supervisor()
		.expect("activation race_with_stop requires a registered DrainSupervisor");
	use aidash_application::task_group::ChildContext;
	if group
		.try_spawn_root_with_context(
			outside,
			ChildContext::new().abort_under(supervisor.clone()),
			move |child| Box::pin(async move { Some(work(child).await) }),
		)
		.is_err()
		|| group
			.try_spawn_with_context(
				outside,
				ChildContext::new().abort_under(supervisor),
				async move {
					stopped(&mut stop).await;
					None
				},
			)
			.is_err()
	{
		group.abort_and_join().await;
		return None;
	}
	group
		.join_first_unless_draining()
		.await
		.and_then(|output| output.value)
}
#[cfg(test)]
mod tests;
