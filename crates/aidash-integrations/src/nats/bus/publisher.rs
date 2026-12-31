use super::*;
use std::collections::{HashMap, VecDeque};
use tokio::time::{Instant, sleep_until};

/// Bound memory even if the broker stops reading or a Task produces a burst.
const CAPACITY: usize = 4096;
type Task = (Uuid, Uuid);

pub(super) fn failed(count: usize) {
	if count != 0 {
		metrics::counter!("aidash_nats_publish_failures_total").increment(count as u64);
	}
}

pub(super) struct Publisher {
	normal: mpsc::Sender<RunNewsSignal>,
	immediate: mpsc::Sender<Publication>,
}

pub(super) struct Publication {
	pub event: WakeEvent,
	// A Slot can return between scheduling a relay and writing it to the socket.
	pub leave_queue: bool,
}

impl Publisher {
	pub(super) fn enqueue(&self, event: WakeEvent, leave_queue: bool) -> bool {
		match event {
			WakeEvent::RunNews(news) if news.priority == NoticePriority::Normal => {
				self.normal.try_send(news).is_ok()
			}
			_ => self
				.immediate
				.try_send(Publication { event, leave_queue })
				.is_ok(),
		}
	}
}

pub(super) struct Outbound {
	immediate: mpsc::Receiver<Publication>,
	normal: mpsc::Receiver<RunNewsSignal>,
	window: Duration,
	deadlines: VecDeque<(Instant, Task)>,
	tasks: HashMap<Task, HashMap<Uuid, RunNewsSignal>>,
	ready: Vec<RunNewsSignal>,
	pending: usize,
}

impl Outbound {
	pub(super) fn channel(window: Duration) -> (Publisher, Self) {
		let (immediate, fast) = mpsc::channel(CAPACITY);
		let (normal, slow) = mpsc::channel(CAPACITY);
		(
			Publisher { immediate, normal },
			Self {
				immediate: fast,
				normal: slow,
				window,
				deadlines: VecDeque::new(),
				tasks: HashMap::new(),
				ready: Vec::new(),
				pending: 0,
			},
		)
	}

	// A fixed deadline per Task, never extended by another arrival. Only replace
	// the hint for the same destination. Every unread event remains in PostgreSQL.
	fn batch(&mut self, news: RunNewsSignal) {
		let key = (news.workspace_id, news.task_id);
		let runs = self.tasks.entry(key).or_insert_with(|| {
			self.deadlines
				.push_back((Instant::now() + self.window, key));
			HashMap::new()
		});
		if runs.insert(news.run_id, news).is_none() {
			self.pending += 1;
		}
	}

	pub(super) async fn next(&mut self) -> Publication {
		loop {
			let deadline = self.deadlines.front().copied();
			tokio::select! {
				Some(event) = self.immediate.recv() => return event,
				_ = std::future::ready(()), if !self.ready.is_empty() => {
					self.pending -= 1;
					return Publication {
						event: WakeEvent::RunNews(self.ready.pop().expect("ready batch")),
						leave_queue: false,
					};
				}
				_ = async { if let Some((at, _)) = deadline { sleep_until(at).await } },
					if deadline.is_some() => {
					let (_, key) = self.deadlines.pop_front().expect("scheduled batch");
					if let Some(runs) = self.tasks.remove(&key) {
						self.ready.extend(runs.into_values());
					}
				}
				Some(news) = self.normal.recv(), if self.pending < CAPACITY => self.batch(news),
			}
		}
	}
}

impl Drop for Outbound {
	fn drop(&mut self) {
		failed(self.pending + self.immediate.len() + self.normal.len());
	}
}

pub(super) async fn publish(client: &async_nats::Client, scope: &SignalScope, event: WakeEvent) {
	if let Some((subject, payload)) = scope.encode(event)
		&& client.connection_state() == async_nats::connection::State::Connected
		&& client.publish(subject, payload).await.is_ok()
	{
		// Core NATS accepts the send locally. It has no delivery acknowledgement.
		metrics::counter!("aidash_nats_signals_published_total").increment(1);
	} else {
		failed(1);
	}
}
