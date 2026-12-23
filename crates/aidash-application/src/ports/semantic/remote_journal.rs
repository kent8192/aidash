//! Journal transactions preserve database-time fences and reservation history independently of HTTP.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::semantic::remote::{
	Operation, Receipt, SourceRead,
	journal::{Attempt, Record},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
#[async_trait]
pub trait JournalScope: Send {
	async fn insert_binding(
		&mut self,
		operation: &Operation,
		digest: &str,
		value: &Value,
	) -> Result<()>;
	async fn shared(&mut self, id: Uuid) -> Result<Record>;
	async fn locked(&mut self, id: Uuid) -> Result<Record>;
	async fn clock(&mut self) -> Result<DateTime<Utc>>;
	async fn expire_attempt(&mut self, previous: Uuid) -> Result<()>;
	async fn wait_expired(
		&mut self,
		id: Uuid,
		failures: i32,
		delay: Option<i64>,
		state: &str,
		error: &str,
	) -> Result<()>;
	async fn activate(&mut self, id: Uuid, attempt: &Attempt, record: &Record) -> Result<()>;
	async fn current(&mut self, attempt: &Attempt) -> Result<Record>;
	async fn dispatched(&mut self, attempt: &Attempt, reservations: &Value) -> Result<u64>;
	async fn record_source(&mut self, receipt: &Receipt, source: &SourceRead) -> Result<()>;
	/// Stage native dependencies in the same transaction as operation and attempt completion.
	async fn record_native(&mut self, receipt: &Receipt) -> Result<()> {
		if receipt.memory.is_some() {
			return Err(crate::Error::RemoteSemantic(
				aidash_domain::semantic::Failure::Configuration,
			));
		}
		Ok(())
	}
	async fn complete_operation(&mut self, receipt: &Receipt, corpus_digest: &str) -> Result<()>;
	async fn complete_attempt(&mut self, attempt: &Attempt) -> Result<()>;
	async fn fail_operation(
		&mut self,
		record: &Record,
		failures: i32,
		delay: Option<i64>,
		state: &str,
		error: &str,
	) -> Result<()>;
	async fn fail_attempt(&mut self, attempt: &Attempt, error: &str) -> Result<()>;
	async fn resume_records(&mut self, grant: Uuid, admission: Uuid) -> Result<Vec<Record>>;
	async fn resume_record(&mut self, record: &Record) -> Result<()>;
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()>;
}
/// Work that borrows one [`JournalScope`] and leaves the transaction with its scope.
pub type JournalScopeWork<'o> = Box<
	dyn for<'s> FnOnce(&'s mut dyn JournalScope, Within<'s, 'o>) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait JournalRepository: Send + Sync {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: JournalScopeWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
	async fn bound(&self, id: Uuid) -> Result<Record>;
	/// Forget the READY receipt stored under `fence`. A receipt that a newer
	/// attempt stored since is kept.
	async fn expire_cached(&self, id: Uuid, fence: i64) -> Result<()>;
	/// Complete `attempt` with a receipt whose provider work is already paid.
	/// An adapter whose store can refuse for a moment repeats this same save.
	async fn save(
		&self,
		outside: &mut OutsideTx,
		attempt: &Attempt,
		receipt: &Receipt,
		corpus_digest: &str,
	) -> Result<()>;
}

pub async fn with_journal<'o, T: Send + 'static>(
	repository: &'o dyn JournalRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(&'s mut dyn JournalScope, Within<'s, 'o>) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("journal scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("journal scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("journal scope lost its value".into()))
}
