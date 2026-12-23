use super::*;
use futures_util::StreamExt;

#[derive(Debug, PartialEq, Eq)]
enum SubscriptionEnd {
	Shutdown,
	Rotate,
	Fault,
}

impl Service {
	async fn listen(
		&self,
		node: &str,
		mut messages: impl futures_util::Stream<Item = async_nats::Message> + Unpin,
		mut failed: watch::Receiver<bool>,
		stopping: &mut watch::Receiver<bool>,
		local_stopping: &mut watch::Receiver<bool>,
	) -> SubscriptionEnd {
		let retire =
			tokio::time::sleep(aidash_integrations::nats::connection::connection_lifetime());
		tokio::pin!(retire);
		loop {
			tokio::select! {
				biased;
				_ = crate::lifecycle::stopped(stopping) => return SubscriptionEnd::Shutdown,
				_ = crate::lifecycle::stopped(local_stopping) => return SubscriptionEnd::Shutdown,
				_ = failed.changed() => return SubscriptionEnd::Fault,
				_ = &mut retire => return SubscriptionEnd::Rotate,
				message = messages.next() => {
					let Some(message) = message else { return SubscriptionEnd::Fault; };
					self.hint(&message.payload, node);
				}
			}
		}
	}

	pub fn shutdown(&self) {
		self.inner.stopping.send_replace(true);
	}

	/// Independent ordinary subscriptions fan out to every HTTP replica.
	pub async fn run(
		&self,
		url: &str,
		node: &str,
		mut stopping: watch::Receiver<bool>,
	) -> Result<()> {
		aidash_domain::nodes::DeploymentId::parse(node)?;
		metrics::gauge!("aidash_sse_subscriber_ready").set(0.0);
		let subject = format!(
			"aidash.{}.events",
			node.strip_prefix("aidash://").expect("validated Node")
		);
		let mut delay = Duration::from_millis(250);
		let mut local_stopping = self.inner.stopping.subscribe();
		loop {
			if *stopping.borrow() || *local_stopping.borrow() {
				break;
			}
			let (fault, failed) = watch::channel(false);
			let connect = async {
				let client = aidash_integrations::nats::connection::connect_with(url, |options| options
					.connection_timeout(Duration::from_secs(5))
					.subscription_capacity(256)
					// Recreate and flush the subscription after every disconnect;
					// a client Connected callback alone cannot prove readiness.
					.event_callback(move |event| {
						let fault = fault.clone();
						async move {
							if matches!(event, async_nats::Event::Disconnected | async_nats::Event::Closed | async_nats::Event::SlowConsumer(_) | async_nats::Event::ServerError(_) | async_nats::Event::ClientError(_)) {
								fault.send_replace(true);
							}
						}
					}))
					.await
					.map_err(|_| ())?;
				let messages = client.subscribe(subject.clone()).await.map_err(|_| ())?;
				client.flush().await.map_err(|_| ())?;
				Ok::<_, ()>((client, messages))
			};
			// allow-same-task-mux: pure NATS subscriber connect racing shutdown watches; no DB tx, provider, or Runner work
			let connected = tokio::select! {
				biased;
				_ = crate::lifecycle::stopped(&mut stopping) => break,
				_ = crate::lifecycle::stopped(&mut local_stopping) => break,
				result = tokio::time::timeout(Duration::from_secs(5), connect) => result,
			};
			let healthy = !*failed.borrow();
			let end = if let Ok(Ok((_client, messages))) = connected
				&& healthy
			{
				self.inner.counts.ready.store(true, Ordering::Relaxed);
				metrics::gauge!("aidash_sse_subscriber_ready").set(1.0);
				metrics::gauge!("aidash_sse_last_subscription_timestamp_seconds").set(timestamp());
				self.notify(None, true);
				tracing::info!(
					"SSE notification subscription ready; reconciling connected streams"
				);
				delay = Duration::from_millis(250);
				self.listen(node, messages, failed, &mut stopping, &mut local_stopping)
					.await
			} else {
				SubscriptionEnd::Fault
			};
			if self.inner.counts.ready.swap(false, Ordering::Relaxed) {
				self.notify(None, true);
			}
			metrics::gauge!("aidash_sse_subscriber_ready").set(0.0);
			if *stopping.borrow() || *local_stopping.borrow() {
				break;
			}
			match end {
				SubscriptionEnd::Shutdown => break,
				// A planned certificate refresh should not incur fault backoff.
				// The new subscription still reconciles any missed hints.
				SubscriptionEnd::Rotate => continue,
				SubscriptionEnd::Fault => {}
			}
			metrics::counter!("aidash_sse_subscriber_retries_total").increment(1);
			tracing::warn!(
				"SSE notification transport unavailable; canonical reconciliation remains active"
			);
			let jitter = u64::from(Uuid::new_v4().as_bytes()[0]);
			let millis = 250 + jitter * (delay.as_millis() as u64 - 250) / 255;
			// allow-same-task-mux: pure NATS reconnect backoff sleep racing shutdown watches; no DB tx, provider, or Runner work
			tokio::select! {
				_ = crate::lifecycle::stopped(&mut stopping) => break,
				_ = crate::lifecycle::stopped(&mut local_stopping) => break,
				_ = tokio::time::sleep(Duration::from_millis(millis)) => {},
			}
			delay = (delay * 2).min(Duration::from_secs(5));
		}
		self.inner.counts.ready.store(false, Ordering::Relaxed);
		metrics::gauge!("aidash_sse_subscriber_ready").set(0.0);
		self.shutdown();
		Ok(())
	}

	fn hint(&self, payload: &[u8], node: &str) {
		// Unknown fields, including a potentially large data body, are skipped.
		// Neither sequence nor dataref is used to move a cursor or fetch data.
		match serde_json::from_slice::<Hint>(payload) {
			Ok(hint)
				if hint.specversion == "1.0"
					&& aidash_domain::nodes::deployment_of(&hint.source) == node
					&& !hint.id.is_nil() =>
			{
				self.inner
					.counts
					.notifications
					.fetch_add(1, Ordering::Relaxed);
				metrics::counter!("aidash_sse_notifications_total").increment(1);
				self.notify(hint.subject, false);
			}
			_ => {
				self.inner.counts.rejected.fetch_add(1, Ordering::Relaxed);
				metrics::counter!("aidash_sse_rejected_notifications_total").increment(1);
			}
		}
	}
}

pub(crate) use crate::apps::workspaces::sse::serializers::broker::Hint;

#[cfg(test)]
#[path = "../tests/services_broker_tests.rs"]
mod tests;
