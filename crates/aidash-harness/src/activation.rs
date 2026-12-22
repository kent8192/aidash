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
use tokio::{sync::watch, time::Instant};
#[derive(Clone, Debug)]
pub struct Settings {
	pub recovery: Duration,
	pub fallback: Duration,
	/// Interval between stream reads; the first read follows each connection.
	pub status: Duration,
	pub test_pause_file: Option<PathBuf>,
	pub test_after_ack_pause_file: Option<PathBuf>,
}
#[derive(Default)]
struct RecoveryPace {
	in_flight: bool,
	last_idle: Option<Instant>,
}
impl RecoveryPace {
	fn try_start(&mut self, cadence: Duration, now: Instant) -> bool {
		if self.in_flight {
			return false;
		}
		if self
			.last_idle
			.is_some_and(|at| now.saturating_duration_since(at) < cadence)
		{
			return false;
		}
		self.in_flight = true;
		true
	}
	fn window(&self, cadence: Duration, now: Instant) -> (Duration, bool) {
		if self.in_flight {
			return (cadence, true);
		}
		let remaining = self.last_idle.map_or(Duration::ZERO, |at| {
			cadence.saturating_sub(now.saturating_duration_since(at))
		});
		(remaining, false)
	}
	fn finish_claimed(&mut self) {
		self.in_flight = false;
		self.last_idle = None;
	}
	fn finish_idle(&mut self, now: Instant) {
		self.in_flight = false;
		self.last_idle = Some(now);
	}
}
struct RecoveryGuard<'a> {
	pace: &'a std::sync::Mutex<RecoveryPace>,
	finished: bool,
}
impl RecoveryGuard<'_> {
	fn finish_claimed(mut self) {
		self.finished = true;
		self.pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.finish_claimed();
	}
	fn finish_idle(mut self) {
		self.finished = true;
		self.pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.finish_idle(Instant::now());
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

pub struct Runtime {
	repository: Arc<dyn ActivationRepository>,
	connector: Arc<dyn ActivationConnector>,
	settings: Settings,
	worker: bool,
	broker: watch::Sender<Option<Arc<dyn ActivationTransport>>>,
	failed: AtomicBool,
	progress: AtomicBool,
	recovery_pace: std::sync::Mutex<RecoveryPace>,
}
impl Runtime {
	fn try_start_recovery(&self, cadence: Duration) -> Option<RecoveryGuard<'_>> {
		let started = self
			.recovery_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.try_start(cadence, Instant::now());
		started.then(|| RecoveryGuard {
			pace: &self.recovery_pace,
			finished: false,
		})
	}
	fn recovery_window(&self, cadence: Duration) -> (Duration, bool) {
		self.recovery_pace
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.window(cadence, Instant::now())
	}
	// A slot can finish a pull on a retired connection after its replacement
	// becomes ready. Serialize failure attribution with the replacement itself.
	fn install(&self, broker: Arc<dyn ActivationTransport>) {
		self.broker.send_modify(|current| {
			*current = Some(broker);
			self.failed.store(false, Ordering::Release);
		});
	}

	fn first_failure(&self, broker: &Arc<dyn ActivationTransport>) -> bool {
		let current = self.broker.borrow();
		current.as_ref().is_some_and(|b| Arc::ptr_eq(b, broker))
			&& !self.failed.swap(true, Ordering::AcqRel)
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
					loop {
						let reconciled = repository.reconcile(child).await?;
						if reconciled < activation::RECONCILE_BATCH_SIZE {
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
							match self.connector.connect().await {
								Ok(replacement) => {
									self.install(replacement.clone());
									broker = replacement;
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
	pub async fn worker(
		self: Arc<Self>,
		outside: &mut OutsideTx,
		repository: Arc<dyn ActivationRepository>,
		mut stopping: watch::Receiver<bool>,
	) -> Result<()> {
		let mut broker_rx = self.broker.subscribe();
		let mut startup = true;
		let mut contention = Contention::default();
		while !*stopping.borrow() {
			let broker = broker_rx.borrow_and_update().clone();
			let cadence = if broker.as_ref().is_some_and(|b| !b.disconnected())
				&& !self.failed.load(Ordering::Acquire)
			{
				self.settings.recovery
			} else {
				self.settings.fallback
			};
			// Step Admission (ADR 0153): wait, holding nothing, until a step this
			// slot may claim or recover can get every connection it needs. The
			// permit lasts for this pass, including the step it runs.
			let admission = repository.clone();
			let Some(admitted) = race_with_stop(outside, &mut stopping, move |_child| {
				Box::pin(async move { admission.admit_step().await })
			})
			.await
			else {
				break;
			};
			let _admitted = match admitted {
				Ok(permit) => permit,
				Err(error) => {
					tracing::warn!(%error, "step admission failed");
					tokio::time::sleep(Duration::from_millis(100)).await;
					continue;
				}
			};
			if let Some(guard) = self.try_start_recovery(cadence) {
				let mut claimed = None;
				let result = async {
					let visibility = repository.visibility().await?;
					metrics::counter!("aidash_activation_recovery_scans_total").increment(1);
					let started = Instant::now();
					let run = repository.recover(outside).await?;
					let elapsed = started.elapsed();
					metrics::gauge!("aidash_activation_last_recovery_timestamp_seconds")
						.set(chrono::Utc::now().timestamp() as f64);
					if let Some((run, token)) = run {
						claimed = Some((visibility, run, token, elapsed));
					}
					Result::Ok(())
				}
				.await;
				// Clear the idle cooldown before advancing so sibling slots can
				// immediately claim concurrent due Runs; on empty/error scans,
				// pace the next scan from completion so slow scans never spin.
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
				} else {
					guard.finish_idle();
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
				if *stopping.borrow() {
					break;
				}
			}
			let Some(broker) = broker else {
				if wait_stopped(&mut stopping, Duration::from_millis(100)).await {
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
				tokio::time::sleep(Duration::from_millis(100)).await;
				continue;
			}
			// Fetch uses no_wait: no server-side outstanding long pull can deliver
			// after this slot has switched to a recovery claim.
			let (remaining, scan_in_flight) = self.recovery_window(cadence);
			let pull_budget = if scan_in_flight {
				Duration::from_millis(400)
			} else {
				remaining.min(Duration::from_millis(400))
			};
			let capped_for_scan = !scan_in_flight && pull_budget == remaining;
			let mut stage = "fetch";
			let delivery = tokio::time::timeout(pull_budget, broker.fetch())
				.await
				.unwrap_or_else(|_| {
					if capped_for_scan || self.recovery_window(cadence).0.is_zero() {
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
					stage = "receive";
					attempted = true;
					self.receive(outside, repository.as_ref(), message.as_ref())
						.await
				}
				Ok(_) => {
					tokio::time::sleep(Duration::from_millis(25)).await;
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
					tokio::time::sleep(Duration::from_millis(100)).await;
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
					tokio::time::sleep(Duration::from_millis(100)).await;
				}
				Err(error) => {
					contention = Contention::default();
					metrics::counter!("aidash_activation_delivery_deferred_total", "stage" => stage).increment(1);
					if !error.is_external() || self.first_failure(&broker) {
						tracing::warn!(%error, stage,"activation delivery deferred");
					} else {
						tracing::debug!(%error, stage, "activation delivery deferred on failed or retired connection");
					}
					tokio::time::sleep(Duration::from_millis(100)).await;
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
