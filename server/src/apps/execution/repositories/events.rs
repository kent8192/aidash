//! Native event publication and inbox admission retain their original fences.
use crate::{
	apps::execution::models::{Event as Record, Inbox},
	database::visibility::VisibilityEpoch,
	store::Store,
};
use aidash_application::{Result, ports::events::*, task_group::ExpectedVisibilityEpoch};
use aidash_domain::Event;
use async_trait::async_trait;
use uuid::Uuid;

pub(crate) struct Outbox {
	pub store: Store,
}
struct Batch {
	records: Vec<Record>,
	pool: crate::database::native::Pool,
	expected_epoch: Option<ExpectedVisibilityEpoch>,
	_visibility: VisibilityEpoch,
}
#[async_trait]
impl EventOutbox for Outbox {
	async fn claim(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<dyn EventOutboxBatch>> {
		let visibility = VisibilityEpoch::begin_for(outside, &self.store, "outbox").await?;
		let records = Record::claim_outbox(outside, &self.store.pool).await?;
		Ok(Box::new(Batch {
			records,
			pool: self.store.pool.clone(),
			expected_epoch: crate::database::visibility::inherited(),
			_visibility: visibility,
		}))
	}
}
#[async_trait]
impl EventOutboxBatch for Batch {
	fn publication_pool_size(&self) -> usize {
		self.pool.usage().max as usize
	}
	fn events(&self) -> Vec<Event> {
		self.records.iter().cloned().map(Event::from).collect()
	}
	fn expected_epoch(&self) -> Option<ExpectedVisibilityEpoch> {
		self.expected_epoch
	}
	async fn finish(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
		error: Option<String>,
	) -> Result<bool> {
		let record = self
			.records
			.iter()
			.find(|record| record.id == id)
			.ok_or_else(|| {
				aidash_application::Error::Conflict("event is not in the claimed batch".into())
			})?;
		record
			.finish_publication(outside, &self.pool, error)
			.await
			.map_err(Into::into)
	}
}
pub(crate) struct NativeInbox {
	pub pool: crate::database::native::Pool,
}
#[async_trait]
impl EventInbox for NativeInbox {
	async fn receive(&self, outside: &mut aidash_application::OutsideTx, id: Uuid) -> Result<bool> {
		Inbox::receive(outside, &self.pool, id)
			.await
			.map_err(Into::into)
	}
}
impl EventWakeup for crate::federation::Federation {
	fn wake(&self) {
		self.notify.notify_waiters();
	}
}
