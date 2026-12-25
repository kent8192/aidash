//! Inference admission and usage attribution under the current execution authority.
use crate::Result;
use async_trait::async_trait;
use uuid::Uuid;
#[async_trait]
pub trait InferenceAdmissionRepository<R: Send>: Send + Sync {
	async fn local_attribution(
		&self,
		outside: &mut crate::OutsideTx,
		attempt: Uuid,
	) -> Result<Option<R>>;
	fn remote(&self) -> bool;
	async fn admit_remote(
		&self,
		outside: &mut crate::OutsideTx,
		attempt: Uuid,
		digest: String,
		summary: bool,
	) -> Result<R>;
}
