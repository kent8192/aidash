//! Local inference uses the inherited authority scope and an owned ORM transaction.
use crate::Result;
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait GenerationInferenceAuthority: Send {
	/// Return generated ancestors from current subjects, sorted by request ID.
	async fn requests(&mut self, node: &str) -> Result<Vec<Uuid>>;
}
/// A completed provider call publishes one usage record for each distinct ancestor.
#[async_trait]
pub trait GenerationInferenceRepository: Send + Sync {
	fn node_id(&self) -> &str;
	async fn record(
		&self,
		outside: &mut crate::OutsideTx,
		requests: &[Uuid],
		run: Uuid,
		attempt: Uuid,
		reported: Option<i64>,
	) -> Result<()>;
}
