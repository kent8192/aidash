//! Event service adapter; publication and admission are application use cases.
use crate::{Error, Result, federation::Federation};
use aidash_integrations::nats::NatsBus;
use std::time::Duration;
#[derive(Clone)]
pub struct EventBus {
	transport: NatsBus,
}
impl std::ops::Deref for EventBus {
	type Target = NatsBus;
	fn deref(&self) -> &Self::Target {
		&self.transport
	}
}
impl EventBus {
	/// Retry outages in the background. A rejected workload identity is fatal.
	pub async fn run(f: Federation) -> Result<()> {
		loop {
			let bus = tokio::time::timeout(
				Duration::from_secs(15),
				Self::connect(&f.config.nats_url, f.config.deployment.as_str()),
			)
			.await
			.map_err(|_| {
				Error::upstream(
					aidash_application::upstream::Service::Nats,
					"connect",
					"event bus connection timed out",
				)
			});
			let result = match bus {
				Ok(Ok(bus)) => {
					let publisher_bus = bus.clone();
					let publisher_f = f.clone();
					let consumer_bus = bus.clone();
					let consumer_f = f.clone();
					let run_both = crate::database::provider_io::try_isolated_root(move |child| {
						Box::pin(async move {
							let mut group = aidash_application::TaskGroup::new();
							group.spawn(child, async move {
								publisher_bus.publisher(publisher_f).await
							});
							group.spawn_root(child, move |outside| {
								Box::pin(crate::database::disposal::run_owner(async move {
									consumer_bus.consumer(outside, consumer_f).await
								}))
							});
							let outcome = group.join_first().await;
							outcome.apply_refusal_note();
							outcome.value
						})
					});
					match tokio::time::timeout(
						aidash_integrations::nats::connection::connection_lifetime(),
						run_both,
					)
					.await
					{
						Ok(Ok(result)) => result,
						Ok(Err(_)) | Err(_) => Ok(()),
					}
				}
				Ok(Err(error @ Error::Invalid(_))) => return Err(error),
				Ok(Err(error)) | Err(error) => Err(error),
			};
			if let Err(error) = result {
				tracing::warn!(%error, "event bus unavailable; durable state retained for retry");
			}
			tokio::time::sleep(Duration::from_secs(2)).await;
		}
	}
	pub async fn connect(url: &str, node_id: &str) -> Result<Self> {
		Ok(Self {
			transport: crate::bootstrap::nats_transport(url, node_id).await?,
		})
	}
	pub async fn publish_once(&self, f: &Federation) -> Result<usize> {
		let outbox = crate::bootstrap::event_outbox(&f.store);
		let broker: std::sync::Arc<dyn aidash_application::ports::events::EventPublisher> =
			std::sync::Arc::new(self.transport.clone());
		crate::database::provider_io::try_isolated_root(move |child| {
			Box::pin(
				async move { aidash_application::events::publish(child, &outbox, broker).await },
			)
		})
		.await
		.map_err(|_| Error::Unavailable("event publication draining".into()))?
		.map_err(Into::into)
	}
	pub async fn publisher(&self, f: Federation) -> Result<()> {
		let mut active_until = tokio::time::Instant::now();
		loop {
			let published = self.publish_once(&f).await;
			let delay = match published {
				Ok(count) => {
					if count > 0 {
						active_until = tokio::time::Instant::now() + Duration::from_secs(1);
					}
					// Spread sustained notifications across smaller batches instead
					// of bursting every 250 ms into serialized per-frame audits.
					// Quiescent publishers retain their existing idle scan cadence.
					if tokio::time::Instant::now() < active_until {
						Duration::from_millis(50)
					} else {
						Duration::from_millis(250)
					}
				}
				Err(e) => {
					tracing::warn!(error=%e,"outbox publish failed; retained for retry");
					Duration::from_millis(250)
				}
			};
			tokio::time::sleep(delay).await;
		}
	}
	pub async fn consumer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: Federation,
	) -> Result<()> {
		let inbox = crate::bootstrap::event_inbox(&f.store)?;
		let mut subscription = self.transport.subscribe().await?;
		loop {
			aidash_application::events::receive(outside, &inbox, &mut subscription, &f).await?;
		}
	}
}
