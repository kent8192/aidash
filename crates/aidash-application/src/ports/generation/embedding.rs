//! Embedding authority borrows the existing lease; accounting owns one transaction.
use crate::{
	Result,
	ports::{catalog::CatalogScope, generation::publication::GenerationLive},
};
use aidash_domain::generation::{embedding::Attempt, policy::Spec, requests::Request};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait GenerationEmbeddingAuthority: Send {
	/// Return generated ancestors from current subjects, sorted by request ID.
	async fn requests(&mut self, node: &str) -> Result<Vec<Request>>;
	async fn pinned_policy(&mut self, job: &Request) -> Result<Spec>;
	fn live(&mut self) -> &mut dyn GenerationLive;
	fn catalog(&mut self) -> &mut dyn CatalogScope;
}

#[async_trait]
pub trait GenerationEmbeddingRepository: Send + Sync {
	fn node_id(&self) -> &str;
	/// Atomically charge and reserve every ancestor request, rolling back on
	/// error or drop. A request that stopped or expired, or whose approval or
	/// policy ended since it was approved, is refused in that transaction.
	async fn reserve_all(
		&self,
		outside: &mut crate::OutsideTx,
		requests: &[Uuid],
		attempt: &Attempt,
	) -> Result<()>;
	/// Atomically record reported usage for every ancestor request, rolling back on error or drop.
	async fn report_all(
		&self,
		outside: &mut crate::OutsideTx,
		requests: &[Uuid],
		attempt: Uuid,
		reported: Option<i64>,
	) -> Result<()>;
}
