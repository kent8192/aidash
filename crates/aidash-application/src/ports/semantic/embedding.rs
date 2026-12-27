//! Embedding allowance remains charged until an approved complete response settles it.
use crate::Result;
use aidash_domain::{generation::embedding::Origin, semantic::EmbeddingConfig};
use async_trait::async_trait;
use uuid::Uuid;

/// An embedding whose authority, Data Protection and allowance were checked
/// in the caller's Read transaction. Sending it runs outside all transactions
/// with `&mut OutsideTx` (ADR 0224, ADR 0234).
#[async_trait]
pub trait PendingEmbedding: Send {
	async fn embed(self: Box<Self>, outside: &mut crate::OutsideTx) -> Result<Vec<f32>>;
}

/// An embedding whose answer is already known, for a session that sends
/// nothing, such as a test's.
pub struct Ready(pub Result<Vec<f32>>);

#[async_trait]
impl PendingEmbedding for Ready {
	async fn embed(self: Box<Self>, outside: &mut crate::OutsideTx) -> Result<Vec<f32>> {
		outside.require_disposed("PendingEmbedding::Ready::embed")?;
		outside.assert_current_task("PendingEmbedding::Ready::embed");
		self.0
	}
}

#[async_trait]
pub trait EmbeddingAllowance: Send {
	async fn settle(
		self: Box<Self>,
		outside: &mut crate::OutsideTx,
		reported: Option<u64>,
	) -> Result<()>;
}
#[async_trait]
pub trait SemanticEmbeddingScope: Send {
	/// Reserve against the restored authority lease before provider I/O.
	/// A missing receipt means this authority has no generated ancestors.
	async fn reserve(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
		origin: Origin,
	) -> Result<Option<Box<dyn EmbeddingAllowance>>>;
}

/// Indexing operations with a repeat-charge policy fence the irreversible step
/// after local validation, provider selection and allowance reservation.
#[async_trait]
pub trait EmbeddingDispatch: Send + Sync {
	/// Commit a single dispatch before the first byte can leave the process.
	///
	/// Pass `outside` whenever the caller has one: the records are transactions,
	/// and only it learns when one ended without confirmation (ADR 0234). The one
	/// send that runs under a policy lease has none.
	async fn begin(&self, outside: Option<&mut crate::OutsideTx>) -> Result<()>;
	/// Undo [`Self::begin`] for a dispatch that was refused before it was sent.
	/// Its charge, and the approval it spent, count as never used.
	async fn withdraw(&self, outside: Option<&mut crate::OutsideTx>) -> Result<()>;
	/// Persist the validated receipt even if subsequent settlement fails.
	async fn received(&self, outside: Option<&mut crate::OutsideTx>, vector: &[f32]) -> Result<()>;
}
