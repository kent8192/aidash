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

/// An image its reader may use, before its bytes are read. They are read with
/// no transaction open and must match `sha256`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedImage {
	pub media_type: String,
	pub description: Option<String>,
	pub sha256: String,
	pub size: i64,
	pub bytes: ImageBytes,
}
impl PlannedImage {
	pub fn with_bytes(&self, bytes: Vec<u8>) -> IndexImage {
		IndexImage {
			media_type: self.media_type.clone(),
			bytes,
			description: self.description.clone(),
		}
	}
}

/// Where an image's bytes are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageBytes {
	/// A legacy attachment keeps them in its row.
	Row(Vec<u8>),
	Object {
		tenant: String,
		id: Uuid,
	},
}

pub enum IndexImageRead {
	Planned(PlannedImage),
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
	/// Name only a current, authorized image of at most `max_bytes`.
	async fn image(
		&mut self,
		_thread: Uuid,
		_source: &Source,
		_max_bytes: usize,
	) -> Result<Option<IndexImageRead>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Check and reserve an image embedding in the Read transaction; the caller
	/// commits/finishes the Read session and sends it outside both transactions.
	async fn prepare_embed_image(
		&mut self,
		_thread: Uuid,
		_config: &EmbeddingConfig,
		_image: &IndexImage,
		_entry: Uuid,
	) -> Result<Box<dyn embedding::PendingEmbedding>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn unsupported(&mut self, _id: Uuid, _reason: UnsupportedReason) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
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
	/// Check and reserve the entry's embedding in the Read transaction; the
	/// caller finishes the Read session and sends it outside both transactions.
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
	/// Lock the entry again in a fresh Write transaction after the provider call,
	/// only while `claim` is still its own. `None`: the claim expired or the entry
	/// was rescheduled or removed, and the work publishes nothing.
	async fn reclaim(&mut self, id: Uuid, _claim: &str) -> Result<Option<IndexingEntry>> {
		self.lock_entry(id).await
	}
	async fn record_digest(&mut self, point: Uuid, digest: &str) -> Result<()>;
	async fn ready(&mut self, id: Uuid) -> Result<()>;
	async fn failed(&mut self, id: Uuid, attempts: i32, delay: f64) -> Result<()>;
}

#[async_trait]
pub trait SemanticCleanupSession: Send {
	async fn lock_point(&mut self, id: Uuid) -> Result<Option<(String, VectorConfig)>>;
	async fn lock_collection(&mut self, collection: &str) -> Result<Option<VectorConfig>>;
	async fn record_point(&mut self, id: Uuid, failure: Option<&str>) -> Result<()>;
	async fn record_collection(&mut self, collection: &str, failure: Option<&str>) -> Result<()>;
}

/// Work that borrows one [`SemanticCleanupSession`] and leaves the transaction with its scope.
pub type SemanticCleanupSessionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn SemanticCleanupSession,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// Work that borrows one [`SemanticIndexingSession`] and leaves the transaction with its scope.
pub type SemanticIndexingSessionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn SemanticIndexingSession,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait SemanticIndexingRepository: Send + Sync {
	/// Native adapters can run bounded maintenance alongside index cleanup.
	async fn maintenance(&self, _outside: &mut crate::OutsideTx) -> Result<()> {
		Ok(())
	}
	async fn begin_visibility(
		&self,
		outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn SemanticVisibility>>;
	/// Return at most 32 entries ordered by the original due time and ID.
	async fn due(&self, outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>>;
	async fn initial(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
	) -> Result<Option<(Uuid, Value)>>;
	/// Run `work` inside the restored authority for an entry of `thread`,
	/// committing on `Ok` and rolling back on `Err` (ADR 0234).
	fn with_restore<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		thread: Uuid,
		authority: &'o Value,
		work: SemanticIndexingSessionWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	async fn revoke(
		&self,
		outside: &mut crate::OutsideTx,
		thread: Uuid,
		id: Uuid,
		authority: &Value,
	) -> Result<()>;
	/// Read an image a restored scope planned, once that scope has ended.
	async fn read_image(
		&self,
		outside: &mut crate::OutsideTx,
		image: &PlannedImage,
	) -> Result<Vec<u8>>;
	async fn cleanup_due(&self, outside: &mut crate::OutsideTx) -> Result<CleanupBatch>;
	fn with_cleanup<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: SemanticCleanupSessionWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}

pub async fn with_indexing_restore<'o, T: Send + 'static>(
	repository: &'o dyn SemanticIndexingRepository,
	outside: &'o mut crate::OutsideTx,
	thread: Uuid,
	authority: &'o Value,
	work: impl for<'s> FnOnce(
		&'s mut dyn SemanticIndexingSession,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_restore(
			outside,
			thread,
			authority,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("indexing scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("indexing scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("indexing scope lost its value".into()))
}

pub async fn with_indexing_cleanup<'o, T: Send + 'static>(
	repository: &'o dyn SemanticIndexingRepository,
	outside: &'o mut crate::OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn SemanticCleanupSession,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_cleanup(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("cleanup scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("cleanup scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("cleanup scope lost its value".into()))
}

pub mod mutations;

pub mod retrieval;

pub mod embedding;

pub mod memory;

pub mod visibility;

pub mod run_context;

pub mod remote_journal;

pub mod remote_status;
