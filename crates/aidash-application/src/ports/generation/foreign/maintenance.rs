//! Durable cancellation retry slots and bounded foreign lifecycle reconciliation.
use crate::{Error, Result, ports::generation::provisioning::GenerationTerminalScope};
use aidash_domain::{RunPhase, generation::requests::Request};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

/// Keeps a Visibility Epoch active until dropped.
pub trait ForeignGenerationVisibility: Send {}

/// Work that borrows one [`GenerationTerminalScope`] and leaves the transaction with its scope.
pub type GenerationTerminalScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationTerminalScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait ForeignGenerationMaintenance: Send + Sync {
	fn now(&self) -> DateTime<Utc>;
	async fn begin_visibility(&self) -> Result<Box<dyn ForeignGenerationVisibility>>;
	/// Claim the original database-time, thirty-second retry slot atomically.
	async fn reserve_retry(&self, id: Uuid) -> Result<u64>;
	async fn send_cancel(&self, target: &str, id: Uuid) -> Result<bool>;
	async fn mark_delivered(&self, id: Uuid) -> Result<()>;
	async fn pending(&self) -> Result<Vec<(Uuid, Value)>>;
	async fn jobs(&self) -> Result<Vec<Request>>;
	async fn cancel_job(&self, source: &str, id: Uuid) -> Result<Option<Request>>;
	async fn run_phase(&self, id: Uuid) -> Result<RunPhase>;
	/// Acquire the policy writer lock before reloading the request under its lock.
	fn with_terminal<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		job: &'o Request,
		work: GenerationTerminalScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	fn warn_cancel(&self, id: Uuid, error: &Error, retry: bool);
	fn notify(&self);
}
