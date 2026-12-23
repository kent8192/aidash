//! Mutation scopes retain their original index, credential, and policy locks.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::semantic::{
	Source,
	indexing::IndexingSpec,
	mutations::{Entry, History, Index},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Work that borrows one [`SemanticConfigurationSession`] and leaves the transaction with its scope.
pub type SemanticConfigurationSessionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn SemanticConfigurationSession,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

pub trait SemanticConfigurationRepository: Send + Sync {
	/// Resolve credentials and validate the existing local provider contract before opening a scope.
	fn validate(&self, spec: &IndexingSpec) -> Result<()>;
	fn with_session<'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		work: SemanticConfigurationSessionWork<'o>,
	) -> BoxFuture<'o, Result<()>>;
}

pub async fn with_configuration<'o, T: Send + 'static>(
	repository: &'o dyn SemanticConfigurationRepository,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn SemanticConfigurationSession,
		Within<'s, 'o>,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_session(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("configuration scope slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("configuration scope slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("configuration scope lost its value".into()))
}

#[async_trait]
pub trait SemanticConfigurationSession: Send {
	async fn lock_thread(&mut self, thread: Uuid) -> Result<()>;
	/// Decides in this transaction whether the caller may configure the
	/// Thread's index (`semantic.index.manage`, #360).
	async fn authorize(&mut self, _thread: Uuid) -> Result<()> {
		Ok(())
	}
	async fn tenant(&mut self, thread: Uuid) -> Result<String>;
	/// Fence the Tenant's active generation before locking its Thread.
	async fn lock_active_embedding(
		&mut self,
		tenant: &str,
	) -> Result<aidash_domain::semantic::EmbeddingConfig>;
	async fn index(&mut self, thread: Uuid) -> Result<Option<Index>>;
	async fn counts(&mut self, thread: Uuid) -> Result<(i64, usize)>;
	async fn replace(
		&mut self,
		thread: Uuid,
		tenant: &str,
		revision: i64,
		spec: Value,
		collection: &str,
	) -> Result<Index>;
	async fn retire_collections(&mut self, thread: Uuid) -> Result<()>;
	async fn record_collection(
		&mut self,
		thread: Uuid,
		collection: &str,
		vector: Value,
	) -> Result<()>;
	async fn active(&mut self, thread: Uuid) -> Result<Vec<Uuid>>;
	async fn reconfigure(&mut self, id: Uuid, revision: i64) -> Result<Entry>;
	async fn schedule(&mut self, entry: &Entry, collection: &str) -> Result<()>;
	/// Re-evaluate image quota assignments in publication order for this generation.
	async fn rebuild_images(&mut self, thread: Uuid, max_images: usize) -> Result<()>;
	/// Built-in Memory facts admitted before the index was enabled enter it (#1123).
	async fn backfill_memory(&mut self, _thread: Uuid) -> Result<()> {
		Ok(())
	}
	/// Built-in Memory facts with an embedding projection in this Thread.
	async fn memory_embeddings(&mut self, _thread: Uuid) -> Result<i64> {
		Ok(0)
	}
	async fn history(&mut self, thread: Uuid, revision: i64) -> Result<()>;
}

#[async_trait]
pub trait SemanticEntriesSession:
	Send + crate::ports::authorization::visibility::RowOutcome
{
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()>;
	async fn index(&mut self, thread: Uuid, exclusive: bool) -> Result<Index>;
	async fn by_key(&mut self, thread: Uuid, key: &str) -> Result<Option<Entry>>;
	fn saved(&mut self) -> Result<Value>;
	async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool>;
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>>;
	/// Confirm that an image pointer still belongs to an Area the caller can read.
	async fn image_visible(&mut self, _thread: Uuid, _source: &Source) -> Result<bool> {
		Ok(false)
	}
	async fn count(&mut self, thread: Uuid) -> Result<i64>;
	async fn put(&mut self, entry: Entry, authority: Value) -> Result<Entry>;
	async fn schedule(&mut self, entry: &Entry, collection: &str) -> Result<()>;
	async fn history(
		&mut self,
		thread: Uuid,
		id: Uuid,
		revision: i64,
		state: &str,
		detail: &str,
	) -> Result<()>;
	async fn list(&mut self, thread: Uuid) -> Result<Vec<Entry>>;
	async fn lock_entry(&mut self, thread: Uuid, id: Uuid) -> Result<Option<Entry>>;
	async fn reindex_replay(&mut self, id: Uuid, revision: i64) -> Result<bool>;
	async fn change(
		&mut self,
		thread: Uuid,
		id: Uuid,
		point: Uuid,
		index_revision: i64,
		delete: bool,
		authority: Value,
	) -> Result<Entry>;
	/// Preserve descending candidate pages of 200 and advance past denied rows.
	async fn history_page(&mut self, thread: Uuid, cursor: i64) -> Result<Vec<History>>;
	async fn history_entry(&mut self, id: Uuid) -> Result<Entry>;
}
