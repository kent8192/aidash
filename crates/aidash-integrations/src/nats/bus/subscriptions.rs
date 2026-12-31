use super::*;
use async_nats::{Client, Message, Subscriber};
use futures_util::stream::{AbortHandle, Abortable, SelectAll, StreamExt};
use std::collections::HashMap;

/// Run and enforcement listeners have a different lifetime from queue membership.
#[derive(Default)]
pub(super) struct Subscriptions {
	listeners: SelectAll<Abortable<Subscriber>>,
	runs: HashMap<Uuid, AbortHandle>,
	work: Option<Subscriber>,
	draining: SelectAll<Subscriber>,
}

impl Subscriptions {
	pub(super) async fn open(
		client: &Client,
		scope: &SignalScope,
		role: SignalRole,
	) -> Result<Self, async_nats::Error> {
		let mut subscriptions = Self::default();
		let subject = match role {
			SignalRole::Server => scope.demand_changed(),
			SignalRole::Worker | SignalRole::Egress => scope.enforcement(),
		};
		subscriptions.listen(client.subscribe(subject).await?);
		Ok(subscriptions)
	}

	fn listen(&mut self, subscriber: Subscriber) -> AbortHandle {
		let (handle, registration) = AbortHandle::new_pair();
		self.listeners
			.push(Abortable::new(subscriber, registration));
		handle
	}

	/// Queue UNSUB on the same connection as subsequent PUBs. Drain already
	/// delivered hints so the Worker can relay them instead of swallowing them.
	pub(super) async fn leave(&mut self) -> Result<(), async_nats::Error> {
		if let Some(mut work) = self.work.take() {
			work.drain().await?;
			self.draining.push(work);
		}
		Ok(())
	}

	pub(super) async fn update(
		&mut self,
		client: &Client,
		scope: &SignalScope,
		worker: WorkerState,
	) -> Result<bool, async_nats::Error> {
		let mut recheck = false;
		if !worker.available {
			self.leave().await?;
		} else if self.work.is_none() {
			self.work = Some(
				client
					.queue_subscribe(scope.work_ready(), WORK_QUEUE_GROUP.into())
					.await?,
			);
			recheck = true;
		}
		self.runs.retain(|id, handle| {
			if worker.runs.contains(id) {
				true
			} else {
				handle.abort();
				false
			}
		});
		for &id in worker.runs.iter() {
			if !self.runs.contains_key(&id) {
				let handle = self.listen(client.subscribe(scope.run_news(id)).await?);
				self.runs.insert(id, handle);
				recheck = true;
			}
		}
		Ok(recheck)
	}

	pub(super) async fn next(&mut self) -> Option<Message> {
		tokio::select! {
			message = self.listeners.next() => message,
			message = async { self.work.as_mut()?.next().await }, if self.work.is_some() => message,
			Some(message) = self.draining.next(), if !self.draining.is_empty() => Some(message),
		}
	}
}
