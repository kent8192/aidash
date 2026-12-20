//! A restored indexing scope owns its transaction and rolls back when cancelled.
use crate::Result;
use aidash_domain::semantic::{
	EmbeddingConfig, Source, VectorConfig,
	indexing::{IndexingEntry, IndexingPlan, UnsupportedReason},
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

/// Verified original image bytes, held only for the duration of one indexing attempt.
pub struct IndexImage {
	pub media_type: String,
	pub bytes: Vec<u8>,
	/// The Image Description embedded with a Thread Attachment image.
	pub description: Option<String>,
}
impl IndexImage {
	/// The digest its point records: the bytes, and the description if any.
	pub fn digest(&self) -> String {
		aidash_domain::semantic::indexing::image_digest(
			&aidash_domain::semantic::indexing::content_digest_bytes(&self.bytes),
			self.description.as_deref(),
		)
	}
	pub fn input(&self) -> aidash_domain::semantic::EmbeddingInput<'_> {
		match &self.description {
			None => aidash_domain::semantic::EmbeddingInput::Image {
				media_type: &self.media_type,
				bytes: &self.bytes,
			},
			Some(text) => aidash_domain::semantic::EmbeddingInput::DescribedImage {
				text,
				media_type: &self.media_type,
				bytes: &self.bytes,
			},
		}
	}
}

pub enum IndexImageRead {
	Image(IndexImage),
	TooLarge,
}

pub struct CleanupBatch {
	pub points: Vec<Uuid>,
	pub collections: Vec<String>,
}

#[async_trait]
pub trait SemanticVisibility: Send {}

#[async_trait]
pub trait SemanticIndexingSession: Send {
	fn durable(&mut self);
	async fn thread_write(&mut self, thread: Uuid) -> Result<()>;
	async fn plan(&mut self, thread: Uuid) -> Result<IndexingPlan>;
	/// Keep the original update/skip-locked selection and database-time due fence.
	async fn lock_entry(&mut self, id: Uuid) -> Result<Option<IndexingEntry>>;
	async fn authority(&mut self, id: Uuid) -> Result<Value>;
	/// Decide the requested action for the entry held by this scope.
	async fn permits(&mut self, action: &str) -> Result<bool>;
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>>;
	/// Fetch only a current, authorized image and refuse reads beyond `max_bytes`.
	async fn image(
		&mut self,
		_thread: Uuid,
		_source: &Source,
		_max_bytes: usize,
	) -> Result<Option<IndexImageRead>> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	/// Check and reserve an image embedding in this transaction; the caller
	/// sends it after [`Self::leave`].
	async fn prepare_embed_image(
		&mut self,
		_thread: Uuid,
		_config: &EmbeddingConfig,
		_image: &IndexImage,
		_entry: Uuid,
	) -> Result<Box<dyn embedding::PendingEmbedding>> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	async fn unsupported(&mut self, _id: Uuid, _reason: UnsupportedReason) -> Result<()> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	async fn set_revoked(&mut self, id: Uuid, reason: &str) -> Result<()>;
	async fn retire_points(&mut self, id: Uuid) -> Result<()>;
	async fn history(
		&mut self,
		thread: Uuid,
		id: Uuid,
		revision: i64,
		state: &str,
		detail: &str,
	) -> Result<()>;
	async fn point(&mut self, id: Uuid) -> Result<Option<(Option<String>, bool)>>;
	async fn defer(&mut self, id: Uuid) -> Result<()>;
	async fn rotate(&mut self, id: Uuid, point: Uuid) -> Result<IndexingEntry>;
	async fn schedule_point(&mut self, collection: &str) -> Result<()>;
	/// Retain the same restored authority through generation allowance accounting.
	/// Check and reserve the entry's embedding in this transaction; the
	/// caller sends it after [`Self::leave`].
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		entry: Uuid,
	) -> Result<Box<dyn embedding::PendingEmbedding>>;
	/// Hold the locked entry for `seconds` past the database clock, so no
	/// other indexer takes it while its embedding is under way, and return
	/// the claim. The entry stays due again once the claim expires.
	async fn claim(&mut self, _id: Uuid, _seconds: i64) -> Result<String> {
		Ok(String::new())
	}
	/// Lock the entry again after a provider call, but only while `claim` is
	/// still its own. `None`: the claim expired or the entry was rescheduled
	/// or removed, and the work publishes nothing.
	async fn reclaim(&mut self, id: Uuid, _claim: &str) -> Result<Option<IndexingEntry>> {
		self.lock_entry(id).await
	}
	/// Commit before the embedding call (ADR 0224).
	async fn leave(&mut self) -> Result<()> {
		Ok(())
	}
	/// Come back after the embedding call with the authority checked again.
	async fn reenter(&mut self) -> Result<()> {
		Ok(())
	}
	async fn record_digest(&mut self, point: Uuid, digest: &str) -> Result<()>;
	async fn ready(&mut self, id: Uuid) -> Result<()>;
	async fn failed(&mut self, id: Uuid, attempts: i32, delay: f64) -> Result<()>;
	async fn finish(self: Box<Self>, result: Result<bool>) -> Result<bool>;
}

#[async_trait]
pub trait SemanticCleanupSession: Send {
	async fn lock_point(&mut self, id: Uuid) -> Result<Option<(String, VectorConfig)>>;
	async fn lock_collection(&mut self, collection: &str) -> Result<Option<VectorConfig>>;
	async fn record_point(&mut self, id: Uuid, failure: Option<&str>) -> Result<()>;
	async fn record_collection(&mut self, collection: &str, failure: Option<&str>) -> Result<()>;
	async fn commit(self: Box<Self>) -> Result<()>;
}

#[async_trait]
pub trait SemanticIndexingRepository: Send + Sync {
	/// Native adapters can run bounded maintenance alongside index cleanup.
	async fn maintenance(&self) -> Result<()> {
		Ok(())
	}
	async fn begin_visibility(&self) -> Result<Box<dyn SemanticVisibility>>;
	/// Return at most 32 entries ordered by the original due time and ID.
	async fn due(&self) -> Result<Vec<Uuid>>;
	async fn initial(&self, id: Uuid) -> Result<Option<(Uuid, Value)>>;
	/// Restore the authority saved with an entry of `thread`.
	async fn restore(
		&self,
		thread: Uuid,
		authority: &Value,
	) -> Result<Box<dyn SemanticIndexingSession>>;
	async fn revoke(&self, thread: Uuid, id: Uuid, authority: &Value) -> Result<()>;
	async fn cleanup_due(&self) -> Result<CleanupBatch>;
	async fn begin_cleanup(&self) -> Result<Box<dyn SemanticCleanupSession>>;
}

pub mod mutations;

pub mod retrieval;

pub mod embedding;

pub mod memory;

pub mod visibility;

pub mod run_context;

pub mod remote_journal;

pub mod remote_status;
