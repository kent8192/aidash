//! Home intent sessions keep credential, policy and intent locks through commit.
use super::ForeignGenerationGuard;
use crate::{Result, authorization::Snapshot};
use aidash_domain::{
	Task,
	generation::intent::{Intent, Prepared, guards::Record},
	identity::Principal,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[async_trait]
pub trait HomeGenerationScope: ForeignGenerationGuard {
	/// The address of the Node the Task's Thread belongs to, known once the
	/// Thread has been read through the guard.
	fn home_address(&self) -> String;
	fn replace_subjects(&mut self, subjects: Vec<String>);
	fn snapshot(&self) -> &Snapshot;
	fn snapshot_mut(&mut self) -> &mut Snapshot;
	async fn inherit_task_origin(&mut self, id: Uuid) -> Result<()>;
	async fn task(&mut self, id: Uuid) -> Result<Task>;
	/// The Task row alone, without the Read Recheck of the Task's producers.
	/// An exclusive session holds the policy row, which a producer's Node
	/// would wait on, so it reads the Task this way after a shared session
	/// has made the check (#751).
	async fn task_row(&mut self, id: Uuid) -> Result<Task>;
	async fn insert(&mut self, intent: &Intent) -> Result<()>;
	/// Idempotency reads use the original transaction without an extra row lock.
	async fn saved(&mut self, id: Uuid) -> Result<Record>;
	/// Unlike optional inspection, a missing row remains a repository error.
	async fn current(&mut self, id: Uuid) -> Result<Record>;
	async fn save_snapshot(&mut self) -> Result<()>;
	async fn set_cancelled(&mut self, id: Uuid) -> Result<()>;
}

/// Work that borrows one [`HomeGenerationScope`] and leaves the transaction with its scope.
pub type HomeGenerationScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn HomeGenerationScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait HomeGenerationRepository: Send + Sync {
	/// The local principal, or `None` for a request that a peer Node
	/// authenticated, which has no local principal.
	fn principal(&self) -> Option<&Principal>;
	/// The Deployment this repository serves.
	fn node_id(&self) -> &str;
	/// The address of the Node a peer's request arrived at, `None` for a
	/// request a local actor made.
	fn receiver(&self) -> Option<&str>;
	fn credential_id(&self) -> Option<Uuid>;
	fn now(&self) -> DateTime<Utc>;
	async fn load(&self, outside: &mut crate::OutsideTx, id: Uuid) -> Result<Record>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: HomeGenerationScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// Saved durable authority intentionally carries no browser session.
	fn with_saved<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		record: &'o Record,
		exclusive: bool,
		work: HomeGenerationScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// Called after committing the Home intent, without holding a local lease.
	/// The request is sent as `home`, the Node the Task's Thread belongs to.
	async fn prepare(&self, home: &str, target: &str, id: Uuid) -> Result<Prepared>;
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn HomeGenerationRepository,
	outside: &'o mut crate::OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn HomeGenerationScope,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("home generation slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("home generation slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}

pub async fn in_saved<'o, T: Send + 'static>(
	repository: &'o dyn HomeGenerationRepository,
	outside: &'o mut crate::OutsideTx,
	record: &'o Record,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn HomeGenerationScope,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_saved(
			outside,
			record,
			exclusive,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("home generation saved slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("home generation saved slot")
		.take()
		.expect("with_saved returned Ok without running closure"))
}
