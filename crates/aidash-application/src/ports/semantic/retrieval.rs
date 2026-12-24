//! A retrieval scope keeps the original credential, index, entry, and source locks.
use crate::{OutsideTx, Result, outside_tx::Within};
use aidash_domain::semantic::{
	EmbeddingConfig, Source,
	mutations::{Entry, Index},
};
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[async_trait]
pub trait SemanticRetrievalSession:
	Send + crate::ports::authorization::visibility::RowOutcome
{
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()>;
	/// Retain the same shared index lock through candidate and delivery checks.
	async fn index(&mut self, thread: Uuid) -> Result<Index>;
	/// Lock nondeleted entries in ascending ID order before any provider effect.
	/// Read optional auto-context configuration with the same shared index lock.
	async fn configured(&mut self, thread: Uuid) -> Result<Option<Index>>;
	async fn candidates(&mut self, thread: Uuid) -> Result<Vec<Entry>>;
	async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool>;
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>>;
	/// Return only metadata for the currently authorized File version, never its bytes.
	async fn image_pointer(&mut self, _thread: Uuid, _source: &Source) -> Result<Option<Value>> {
		Ok(None)
	}
	/// Whether the query's Run itself selected this attachment, with these
	/// bytes, for its own inference.
	async fn attachment_seen(
		&mut self,
		_query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> Result<bool> {
		Ok(false)
	}
	/// Name a selected attachment under its Run's current message authority.
	async fn query_attachment(
		&mut self,
		_thread: Uuid,
		_query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		_max_bytes: usize,
	) -> Result<super::PlannedImage> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Check and reserve an image query embedding in the Read transaction; the
	/// caller closes the Read scope and sends it with `&mut OutsideTx`.
	async fn prepare_embed_image(
		&mut self,
		_thread: Uuid,
		_config: &EmbeddingConfig,
		_image: &super::IndexImage,
		_run: Option<Uuid>,
	) -> Result<Box<dyn super::embedding::PendingEmbedding>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// A missing or retired point has the same empty digest as the old query.
	async fn digest(&mut self, point: Uuid) -> Result<String>;
	/// Check and reserve the query embedding under this authority; the caller
	/// closes the Read scope, sends it with `&mut OutsideTx`, and opens a fresh
	/// scope to recheck and deliver.
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		run: Option<Uuid>,
	) -> Result<Box<dyn super::embedding::PendingEmbedding>>;
}

/// Work that borrows one [`SemanticRetrievalSession`] and leaves the transaction with its scope.
pub type SemanticRetrievalSessionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn SemanticRetrievalSession,
			Within<'s, 'o>,
		) -> BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// Runs short-lived Read or Verify retrieval sessions inside closure-scoped
/// transactions, ensuring no database transaction spans the query embedding
/// call (ADR 0234).
pub trait SemanticRetrievalPhases: Send {
	fn with_phase<'o>(
		&'o mut self,
		outside: &'o mut OutsideTx,
		work: SemanticRetrievalSessionWork<'o>,
	) -> BoxFuture<'o, Result<()>>;

	/// Read an image a phase named, once that phase has ended.
	fn read_image<'o>(
		&'o mut self,
		outside: &'o mut OutsideTx,
		image: &'o super::PlannedImage,
	) -> BoxFuture<'o, Result<Vec<u8>>>;
}

pub async fn with_retrieval_phase<'o, T: Send + 'o>(
	phases: &'o mut impl SemanticRetrievalPhases,
	outside: &'o mut OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn SemanticRetrievalSession,
		Within<'s, 'o>,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	phases
		.with_phase(
			outside,
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("retrieval phase slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("retrieval phase slot")
		.take()
		.ok_or_else(|| crate::Error::Internal("retrieval phase lost its value".into()))
}
