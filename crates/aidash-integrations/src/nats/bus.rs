//! One supervised Core NATS connection per process and Cell.
//!
//! Run the driver in the process supervisor. Publish only after commit. Consumers
//! must also scan PostgreSQL periodically, even with a healthy connection.
use super::{connection, signals::*};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

mod publisher;
mod subscriptions;
use publisher::{Outbound, Publication, Publisher, failed, publish};
use subscriptions::Subscriptions;

pub const DEFAULT_BATCH_WINDOW: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalRole {
	Server,
	Worker,
	Egress,
}

#[derive(Default, Clone)]
struct WorkerState {
	available: bool,
	runs: Arc<HashSet<Uuid>>,
}

/// Cloneable, nonblocking post-commit handle. No offline queue or replay.
#[derive(Clone)]
pub struct SignalBus {
	publisher: watch::Receiver<Option<Publisher>>,
	worker: watch::Sender<WorkerState>,
}

pub struct SignalDriver {
	url: String,
	scope: SignalScope,
	role: SignalRole,
	window: Duration,
	publisher: watch::Sender<Option<Publisher>>,
	worker: watch::Receiver<WorkerState>,
	events: mpsc::Sender<WakeEvent>,
}

impl SignalBus {
	/// A Worker starts with no free Slots and no active Runs. Start
	/// [SignalDriver::run] once and consume the returned wake events.
	pub fn new(
		url: &str,
		scope: SignalScope,
		role: SignalRole,
	) -> crate::Result<(Self, mpsc::Receiver<WakeEvent>, SignalDriver)> {
		connection::validate_address(url)?;
		let (publisher, outgoing) = watch::channel(None);
		let (worker, desired) = watch::channel(WorkerState::default());
		let (events, incoming) = mpsc::channel(4096);
		let driver = SignalDriver {
			url: url.to_owned(),
			scope,
			role,
			window: DEFAULT_BATCH_WINDOW,
			publisher,
			worker: desired,
			events,
		};
		Ok((
			Self {
				publisher: outgoing,
				worker,
			},
			incoming,
			driver,
		))
	}

	pub fn set_free_slots(&self, slots: usize) {
		let available = slots > 0;
		self.worker.send_if_modified(|state| {
			std::mem::replace(&mut state.available, available) != available
		});
	}

	pub fn set_active_runs(&self, runs: impl IntoIterator<Item = Uuid>) {
		let runs = Arc::new(runs.into_iter().collect::<HashSet<_>>());
		self.worker
			.send_if_modified(|state| std::mem::replace(&mut state.runs, runs.clone()) != runs);
	}

	fn enqueue(&self, event: WakeEvent) {
		let leave_queue =
			matches!(event, WakeEvent::WorkReady(_)) && !self.worker.borrow().available;
		if !self
			.publisher
			.borrow()
			.as_ref()
			.is_some_and(|tx| tx.enqueue(event, leave_queue))
		{
			failed(1);
		}
	}

	pub fn publish_run_news(&self, signal: RunNewsSignal) {
		self.enqueue(WakeEvent::RunNews(signal));
	}

	pub fn publish_work_ready(&self, signal: WorkReadySignal) {
		self.enqueue(WakeEvent::WorkReady(signal));
	}

	pub fn publish_demand_changed(&self, signal: DemandChangedSignal) {
		self.enqueue(WakeEvent::DemandChanged(signal));
	}

	pub fn publish_enforcement(&self, signal: EnforcementSignal) {
		self.enqueue(WakeEvent::Enforcement(signal));
	}

	/// Update free Slots first. All work publications use the same leave-before-PUB fence.
	pub fn relay_remaining_work(&self, signal: WorkReadySignal) {
		self.publish_work_ready(signal);
	}
}

impl SignalDriver {
	pub fn with_batch_window(mut self, window: Duration) -> Self {
		self.window = window;
		self
	}

	/// Re-read the Workload Certificate and verify the mapped user on every
	/// physical connection. Dropping all bus handles stops the driver.
	pub async fn run(mut self) {
		let closed = self.publisher.clone();
		tokio::select! {
			_ = closed.closed() => {}
			_ = self.supervise() => {}
		}
	}

	async fn supervise(&mut self) {
		let mut retry = 0;
		let mut reconnect = false;
		loop {
			let (lost, mut disconnect) = mpsc::channel(1);
			let connect = connection::connect_with(&self.url, |options| {
				options
					.ping_interval(Duration::from_secs(2))
					.event_callback(move |event| {
						use async_nats::Event;
						match event {
							Event::Disconnected
							| Event::Closed
							| Event::LameDuckMode
							| Event::SlowConsumer(_) => {
								let _ = lost.try_send(());
							}
							Event::ServerError(error) => {
								if error.to_string().to_ascii_lowercase().contains("publish") {
									failed(1);
								}
								let _ = lost.try_send(());
							}
							_ => {}
						}
						std::future::ready(())
					})
			});
			if let Ok(Ok(client)) = timeout(Duration::from_secs(5), connect).await {
				if reconnect {
					metrics::counter!("aidash_nats_reconnects_total").increment(1);
				}
				let started = tokio::time::Instant::now();
				let rotation = connection::connection_lifetime() - Duration::from_secs(1);
				let rotated = tokio::select! {
					_ = sleep(rotation) => true,
					_ = disconnect.recv() => false,
					_ = self.session(&client) => false,
				};
				self.publisher.send_replace(None);
				reconnect = true;
				if started.elapsed() >= Duration::from_secs(5) {
					retry = 0;
				}
				if rotated {
					continue;
				}
				metrics::counter!("aidash_nats_disconnects_total").increment(1);
			}
			let base = 100_u64 << retry;
			let jitter = Uuid::new_v4().as_u128() as u64 % base;
			sleep(Duration::from_millis(base + jitter)).await;
			retry = (retry + 1).min(5);
		}
	}

	async fn session(&mut self, client: &async_nats::Client) -> Result<(), async_nats::Error> {
		let mut subscriptions = Subscriptions::open(client, &self.scope, self.role).await?;
		let (publisher, mut outbound) = Outbound::channel(self.window);
		self.publisher.send_replace(Some(publisher));
		let mut recheck = true;
		loop {
			if self.role == SignalRole::Worker {
				let state = self.worker.borrow_and_update().clone();
				recheck |= subscriptions.update(client, &self.scope, state).await?;
			}
			if recheck {
				client.flush().await?;
			}
			loop {
				// A slow consumer may delay reads, but must not prevent queue
				// departure, relays or outgoing enforcement.
				let Publication { event, leave_queue } = tokio::select! {
					change = self.worker.changed(), if self.role == SignalRole::Worker => {
						change?;
						break;
					}
					sent = self.events.send(WakeEvent::RecheckPostgres), if recheck => {
						sent?;
						recheck = false;
						continue;
					}
					publication = outbound.next() => publication,
					(permit, message) = async {
						(self.events.reserve().await, subscriptions.next().await)
					}, if !recheck => {
						let Some(message) = message else { return Ok(()) };
						let Some(event) = self.scope.decode(&message.subject, &message.payload) else {
							continue;
						};
						if let WakeEvent::RunNews(news) = event
							&& !self.worker.borrow().runs.contains(&news.run_id) {
							continue;
						}
						if !matches!(event, WakeEvent::WorkReady(_)) || self.worker.borrow().available {
							permit?.send(event);
							continue;
						}
						// A delivery crossed the last Slot acquisition. Pass it on.
						Publication { event, leave_queue: true }
					}
				};
				let leave = self.role == SignalRole::Worker
					&& matches!(event, WakeEvent::WorkReady(_))
					&& (leave_queue || !self.worker.borrow().available);
				if leave {
					subscriptions.leave().await?;
				}
				publish(client, &self.scope, event).await;
				if leave {
					break;
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;
