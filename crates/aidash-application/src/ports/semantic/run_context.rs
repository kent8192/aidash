//! Retrieved semantic text is disclosed only after its durable Run dependency journal commits.
use crate::{Result, semantic::retrieval::ThreadContext};
use aidash_domain::{Task, semantic::InputRead};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait RunSemanticScope: Send {
	/// `partial`: the step may go on with the READY part of an incomplete index
	/// (ADR 0129). Otherwise an incomplete index stops before any embedding.
	async fn retrieve(
		&mut self,
		outside: &mut crate::OutsideTx,
		query: &str,
		budget: usize,
		partial: bool,
	) -> Result<ThreadContext>;
	/// Authority and source locks remain held by this scope while journaling
	/// every retrieved `(entry_id, revision)` dependency atomically.
	async fn record_dependencies(
		&mut self,
		outside: &mut crate::OutsideTx,
		entries: &[(Uuid, i64)],
	) -> Result<()>;
}
#[async_trait]
pub trait RunSemanticRepository: Send + Sync {
	fn remote(&self) -> bool;
	async fn remote_context(
		&self,
		outside: &mut crate::OutsideTx,
		task: &Task,
		inputs: &[(InputRead, String)],
		query: &str,
		budget: usize,
	) -> Result<Option<Value>>;
	async fn refresh_remote(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	async fn local_scope(&self) -> Result<Box<dyn RunSemanticScope + '_>>;
}
