//! Durable events are retained on publication failure and deduplicated before wakeup.
use crate::{OutsideTx, Result, TaskGroup, ports::events::*, task_group::ChildContext};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub async fn publish(
	outside: &mut OutsideTx,
	outbox: &dyn EventOutbox,
	broker: Arc<dyn EventPublisher>,
) -> Result<usize> {
	let batch: Arc<dyn EventOutboxBatch> = Arc::from(outbox.claim(outside).await?);
	// Leave half of the publication pool for other work.
	let semaphore = Arc::new(Semaphore::new((batch.publication_pool_size() / 2).max(1)));
	let context = ChildContext {
		expected_visibility_epoch: batch.expected_epoch(),
		..ChildContext::default()
	};
	let mut group = TaskGroup::new();
	for event in batch.events() {
		let batch = Arc::clone(&batch);
		let broker = Arc::clone(&broker);
		let semaphore = Arc::clone(&semaphore);
		group
			.try_spawn_root_with_context(outside, context.clone(), move |outside| {
				Box::pin(async move {
					let _permit = semaphore
						.acquire_owned()
						.await
						.expect("event publication semaphore remains open");
					match broker.publish(&event).await {
						Ok(()) => Ok::<usize, crate::Error>(usize::from(
							batch.finish(outside, event.id, None).await?,
						)),
						Err(error) => {
							batch
								.finish(outside, event.id, Some(error.to_string()))
								.await?;
							tracing::warn!(event_id=%event.id, %error, "outbox event retained for retry");
							Ok(0)
						}
					}
				})
			})
			.expect("a child without a supervisor of its own is never refused");
	}
	let mut published = 0;
	while let Some(item) = group.join_next().await {
		item.apply_refusal_note();
		match item.value {
			Ok(count) if !item.visibility_stale => published += count,
			// An Atomic Transaction committed mid-batch (ADR 0153). Events
			// published but not yet marked are sent again after the claim's
			// retry delay, and receivers drop duplicates.
			Ok(_) | Err(crate::Error::VisibilityChanged) => {
				tracing::debug!(
					"an atomic transaction committed during outbox publication; next pass"
				);
				group.abort_and_join().await;
				break;
			}
			Err(error) => {
				group.abort_and_join().await;
				return Err(error);
			}
		}
	}
	Ok(published)
}

pub async fn receive(
	outside: &mut crate::OutsideTx,
	inbox: &dyn EventInbox,
	subscription: &mut dyn EventSubscription,
	wakeup: &dyn EventWakeup,
) -> Result<()> {
	let delivery = subscription.next().await?;
	let Some(id) = delivery.event_id() else {
		delivery.discard().await?;
		tracing::warn!("discarded malformed broker event");
		return Ok(());
	};
	if inbox.receive(outside, id).await? {
		wakeup.wake();
	}
	// A crash after commit is recovered by the worker's durable scan. A replay
	// acknowledges the existing inbox entry without triggering duplicate work.
	delivery.acknowledge().await
}

#[cfg(test)]
mod tests;
