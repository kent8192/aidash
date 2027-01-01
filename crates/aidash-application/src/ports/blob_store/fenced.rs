//! Generation-scoped blob I/O that requires a lent `&mut OutsideTx`
//! (ADR 0255 §1a–§1d).
//!
//! Every method lends the caller's token, checks the task root through
//! `OutsideTx::assert_current_task` (which also runs the backend's
//! open-transaction check, so `aidash-application` and
//! `aidash-integrations` enforce the same invariant as the server), and
//! finishes consuming any response stream before the loan ends.
use std::{num::NonZeroUsize, ops::Range, sync::Arc};

use aidash_domain::{WorkspaceId, capabilities::Digest};
use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use super::{BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration};
use crate::{
	Error, OutsideTx, Result,
	task_group::{TaskGroup, TaskGroupError},
};

fn integrity() -> Error {
	Error::Conflict("OBJECT_INTEGRITY".into())
}

fn read_error(error: std::io::Error) -> Error {
	Error::upstream(
		crate::upstream::Service::BlobStore,
		"read blob",
		error.to_string(),
	)
}

/// One digest the reservation layer decided this caller must upload, under
/// the generation its reservation bound (ADR 0255 §1c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedUpload {
	pub digest: Digest,
	pub size: u64,
	pub generation: StorageGeneration,
}

/// What [`upload_missing`] stored for one planned digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadOutcome {
	pub digest: Digest,
	pub generation: StorageGeneration,
	pub put: PutResult,
}

/// Opens the bytes of a planned digest, for example a range of a verified
/// archive spool. Called at most once per digest, inside the lent operation.
#[async_trait]
pub trait BlobSource: Send + Sync {
	async fn open(&self, digest: Digest, size: u64) -> Result<BlobReader>;
}

/// Generation-scoped operations of every [`BlobStore`]. The blanket
/// implementation cannot be overridden, so the task-root check always runs.
#[async_trait]
pub trait FencedBlobs: BlobStore {
	/// Store under exactly `generation`'s key.
	async fn put_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult>;

	/// Copy exactly `generation`'s object (or `range` of it) into `sink`
	/// before the loan ends. Returns the number of bytes copied, or `None`
	/// when the object does not exist.
	async fn read_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
		sink: &mut (dyn AsyncWrite + Send + Unpin),
	) -> Result<Option<u64>>;

	/// Read back exactly `generation`'s object and check its size and SHA-256.
	/// `false` when it is absent; an integrity conflict when it differs.
	async fn verify_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		size: u64,
	) -> Result<bool>;

	async fn exists_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool>;

	/// Idempotently remove exactly `generation`'s object. Collection calls it
	/// only behind a committed deleting marker naming that generation.
	async fn delete_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()>;

	/// Phase 1 of two-phase stream publication: write `input` to a temporary
	/// object while hashing it, without exposing a final key.
	async fn stage_stream(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		input: BlobReader,
	) -> Result<StagedBlob>;

	/// Phase 3: copy a staged object to the generation its reservation
	/// bound, then remove the temporary object.
	async fn publish_staged(
		&self,
		outside: &mut OutsideTx,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult>;

	/// Remove a staged temporary object after a refused or conflicting
	/// reservation, or when the digest is already catalogued.
	async fn abort_staged(&self, outside: &mut OutsideTx, staged: StagedBlob) -> Result<()>;
}

/// Hash `reader` to its end, refusing more than `size` bytes.
async fn hashes_to(mut reader: BlobReader, digest: Digest, size: u64) -> Result<bool> {
	let mut hash = Sha256::new();
	let mut count = 0_u64;
	let mut buffer = vec![0; 64 * 1024];
	loop {
		let read = reader.read(&mut buffer).await.map_err(read_error)?;
		if read == 0 {
			break;
		}
		count = count.saturating_add(read as u64);
		if count > size {
			return Ok(false);
		}
		hash.update(&buffer[..read]);
	}
	Ok(count == size && hash.finalize().as_slice() == digest.as_bytes())
}

async fn verify_at<S: BlobStore + ?Sized>(
	store: &S,
	io: OutsideIo<'_>,
	workspace_id: WorkspaceId,
	digest: Digest,
	generation: StorageGeneration,
	size: u64,
) -> Result<bool> {
	let Some(reader) = store
		.get_at(io, workspace_id, digest, generation, None)
		.await?
	else {
		return Ok(false);
	};
	if hashes_to(reader, digest, size).await? {
		Ok(true)
	} else {
		Err(integrity())
	}
}

#[async_trait]
impl<T: BlobStore + ?Sized> FencedBlobs for T {
	async fn put_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult> {
		let io = OutsideIo::lend(outside, "BlobStore::put_generation")?;
		self.put_if_absent_at(io, workspace_id, digest, size, generation, input)
			.await
	}

	async fn read_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
		sink: &mut (dyn AsyncWrite + Send + Unpin),
	) -> Result<Option<u64>> {
		let io = OutsideIo::lend(outside, "BlobStore::read_generation")?;
		let Some(mut reader) = self
			.get_at(io, workspace_id, digest, generation, range)
			.await?
		else {
			return Ok(None);
		};
		let copied = tokio::io::copy(&mut reader, sink)
			.await
			.map_err(read_error)?;
		sink.flush().await.map_err(read_error)?;
		Ok(Some(copied))
	}

	async fn verify_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		size: u64,
	) -> Result<bool> {
		let io = OutsideIo::lend(outside, "BlobStore::verify_generation")?;
		verify_at(self, io, workspace_id, digest, generation, size).await
	}

	async fn exists_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool> {
		let io = OutsideIo::lend(outside, "BlobStore::exists_generation")?;
		self.exists_at(io, workspace_id, digest, generation).await
	}

	async fn delete_generation(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()> {
		let io = OutsideIo::lend(outside, "BlobStore::delete_generation")?;
		self.delete_at(io, workspace_id, digest, generation).await
	}

	async fn stage_stream(
		&self,
		outside: &mut OutsideTx,
		workspace_id: WorkspaceId,
		input: BlobReader,
	) -> Result<StagedBlob> {
		let io = OutsideIo::lend(outside, "BlobStore::stage_stream")?;
		self.stage_stream_at(io, workspace_id, input).await
	}

	async fn publish_staged(
		&self,
		outside: &mut OutsideTx,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult> {
		let io = OutsideIo::lend(outside, "BlobStore::publish_staged")?;
		self.publish_staged_at(io, staged, generation).await
	}

	async fn abort_staged(&self, outside: &mut OutsideTx, staged: StagedBlob) -> Result<()> {
		let io = OutsideIo::lend(outside, "BlobStore::abort_staged")?;
		self.abort_staged_at(io, staged).await
	}
}

/// Upload one planned digest with the caller's token, verifying an
/// `AlreadyPresent` object by reading it back.
async fn upload_one(
	blobs: &dyn BlobStore,
	outside: &mut OutsideTx,
	workspace_id: WorkspaceId,
	planned: PlannedUpload,
	source: &dyn BlobSource,
) -> Result<UploadOutcome> {
	let input = source.open(planned.digest, planned.size).await?;
	let put = blobs
		.put_generation(
			outside,
			workspace_id,
			planned.digest,
			planned.size,
			planned.generation,
			input,
		)
		.await?;
	if put == PutResult::AlreadyPresent
		&& !blobs
			.verify_generation(
				outside,
				workspace_id,
				planned.digest,
				planned.generation,
				planned.size,
			)
			.await?
	{
		// Reported present, then gone: the reservation that protects this
		// generation was lost. The caller re-reserves.
		return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
	}
	Ok(UploadOutcome {
		digest: planned.digest,
		generation: planned.generation,
		put,
	})
}

/// Upload every planned digest outside any transaction, at most
/// `concurrency` at once. An `AlreadyPresent` generation object is not yet
/// catalogued, so its bytes are read back and verified before the caller may
/// promote it (the `store_verified` guarantee).
///
/// Concurrent uploads run as isolated child tasks of a [`TaskGroup`], each
/// with its own task root and token (ADR 0234 forbids multiplexing them on
/// the caller's task); a batch of at most `concurrency` children finishes
/// before the next starts. Outcomes are returned in plan order.
pub async fn upload_missing(
	blobs: Arc<dyn BlobStore>,
	outside: &mut OutsideTx,
	workspace_id: WorkspaceId,
	plan: &[PlannedUpload],
	source: Arc<dyn BlobSource>,
	concurrency: NonZeroUsize,
) -> Result<Vec<UploadOutcome>> {
	outside.require_disposed("upload_missing")?;
	let mut outcomes = Vec::with_capacity(plan.len());
	if concurrency.get() == 1 {
		for planned in plan {
			outcomes.push(
				upload_one(
					blobs.as_ref(),
					outside,
					workspace_id,
					*planned,
					source.as_ref(),
				)
				.await?,
			);
		}
		return Ok(outcomes);
	}
	for batch in plan.chunks(concurrency.get()) {
		let mut group = TaskGroup::new();
		for planned in batch.iter().copied() {
			let blobs = blobs.clone();
			let source = source.clone();

			group.spawn_root(outside, move |child| {
				Box::pin(async move {
					upload_one(
						blobs.as_ref(),
						child,
						workspace_id,
						planned,
						source.as_ref(),
					)
					.await
				})
			});
		}
		match group.join_fail_fast().await {
			Ok(done) => outcomes.extend(done.into_iter().map(|output| output.value)),
			Err(TaskGroupError::Failed(failure)) => return Err(failure.into_error()),
			Err(TaskGroupError::Cancelled { detail }) => {
				return Err(Error::Conflict(format!(
					"UPLOAD_RESERVATION_CHANGED: an upload task was cancelled: {detail}"
				)));
			}
		}
	}
	Ok(outcomes)
}

#[cfg(test)]
mod tests {
	use super::*;
	mod failures;

	const ONE: WorkspaceId = WorkspaceId::new(uuid::Uuid::from_u128(1));
	const TWO: WorkspaceId = WorkspaceId::new(uuid::Uuid::from_u128(2));
	use crate::ports::blob_store::memory::MemoryBlobStore;
	use std::{
		collections::HashMap,
		panic::AssertUnwindSafe,
		sync::{
			Arc, Mutex,
			atomic::{AtomicUsize, Ordering},
		},
	};

	fn digest_of(bytes: &[u8]) -> Digest {
		Digest::from_bytes(Sha256::digest(bytes).into())
	}

	fn generation(value: i64) -> StorageGeneration {
		StorageGeneration::new(value).unwrap()
	}

	async fn with_token<T>(work: impl for<'a> AsyncFnOnce(&'a mut OutsideTx) -> T) -> T {
		OutsideTx::with_owner(OutsideTx::with_root(|_| {}, work)).await
	}

	struct Files {
		bytes: HashMap<Digest, Vec<u8>>,
		open: AtomicUsize,
		peak: AtomicUsize,
		opened: Mutex<Vec<Digest>>,
	}

	struct Open<'a>(&'a Files);
	impl Drop for Open<'_> {
		fn drop(&mut self) {
			self.0.open.fetch_sub(1, Ordering::SeqCst);
		}
	}

	#[async_trait]
	impl BlobSource for Files {
		async fn open(&self, digest: Digest, _size: u64) -> Result<BlobReader> {
			let now = self.open.fetch_add(1, Ordering::SeqCst) + 1;
			self.peak.fetch_max(now, Ordering::SeqCst);
			let _open = Open(self);
			// Yield so concurrent opens overlap deterministically.
			tokio::task::yield_now().await;
			self.opened.lock().unwrap().push(digest);
			Ok(Box::pin(std::io::Cursor::new(
				self.bytes.get(&digest).cloned().unwrap(),
			)))
		}
	}

	#[test]
	fn generations_are_positive() {
		assert_eq!(StorageGeneration::new(0), None);
		assert_eq!(StorageGeneration::new(-3), None);
		assert_eq!(StorageGeneration::new(7).unwrap().get(), 7);
		assert_eq!(StorageGeneration::from_column(9).unwrap(), generation(9));
		assert!(StorageGeneration::from_column(0).is_err());
	}

	#[tokio::test]
	async fn generation_keys_are_isolated_from_each_other() {
		let store = MemoryBlobStore::default();
		let bytes = b"abc";
		let digest = digest_of(bytes);
		with_token(async |outside| {
			let put = |generation| {
				let input: BlobReader = Box::pin(std::io::Cursor::new(bytes.to_vec()));
				(generation, input)
			};
			let (g1, input) = put(generation(1));
			assert_eq!(
				store
					.put_generation(outside, ONE, digest, 3, g1, input)
					.await
					.unwrap(),
				PutResult::Inserted
			);
			let (g2, input) = put(generation(2));
			assert_eq!(
				store
					.put_generation(outside, ONE, digest, 3, g2, input)
					.await
					.unwrap(),
				PutResult::Inserted
			);
			// A delayed delete of generation 1 leaves generation 2 intact.
			store
				.delete_generation(outside, ONE, digest, generation(1))
				.await
				.unwrap();
			assert!(
				!store
					.exists_generation(outside, ONE, digest, generation(1))
					.await
					.unwrap()
			);
			assert!(
				store
					.verify_generation(outside, ONE, digest, generation(2), 3)
					.await
					.unwrap()
			);
			// A digest-only read answers from the surviving generation.
			let mut read = Vec::new();
			store
				.get(ONE, digest, None)
				.await
				.unwrap()
				.unwrap()
				.read_to_end(&mut read)
				.await
				.unwrap();
			assert_eq!(read, bytes);
			assert!(!store.exists(TWO, digest).await.unwrap());
			let mut sink = Vec::new();
			assert_eq!(
				store
					.read_generation(outside, ONE, digest, generation(2), Some(1..3), &mut sink)
					.await
					.unwrap(),
				Some(2)
			);
			assert_eq!(sink, b"bc");
			// A digest-only writer is key-exact: the surviving generation does
			// not stand in for the one it stores at.
			assert_eq!(
				store
					.put_if_absent(
						ONE,
						digest,
						3,
						Box::pin(std::io::Cursor::new(bytes.to_vec()))
					)
					.await
					.unwrap(),
				PutResult::Inserted
			);
			assert!(
				store
					.exists_generation(outside, ONE, digest, StorageGeneration::UNFENCED)
					.await
					.unwrap()
			);
		})
		.await;
	}

	#[tokio::test]
	async fn staged_streams_publish_only_to_the_bound_generation_and_abort_cleanly() {
		let store = MemoryBlobStore::default();
		let bytes = b"snapshot archive";
		let digest = digest_of(bytes);
		with_token(async |outside| {
			let staged = store
				.stage_stream(outside, ONE, Box::pin(std::io::Cursor::new(bytes.to_vec())))
				.await
				.unwrap();
			assert_eq!(
				(staged.digest(), staged.size()),
				(digest, bytes.len() as u64)
			);
			let foreign = || {
				StagedBlob::new_for_test(
					TWO,
					staged.handle().to_owned(),
					staged.digest(),
					staged.size(),
				)
			};
			assert!(
				store
					.publish_staged(outside, foreign(), generation(5))
					.await
					.is_err()
			);
			store.abort_staged(outside, foreign()).await.unwrap();
			// Staging exposes no final key. The other Workspace cannot publish
			// or discard the original, even given its temporary handle.
			assert!(!store.exists(ONE, digest).await.unwrap());
			assert_eq!(store.staged_count(), 1);
			assert_eq!(
				store
					.publish_staged(outside, staged, generation(5))
					.await
					.unwrap(),
				PutResult::Inserted
			);
			assert_eq!(store.staged_count(), 0);
			assert!(
				store
					.verify_generation(outside, ONE, digest, generation(5), 16)
					.await
					.unwrap()
			);
			let again = store
				.stage_stream(outside, ONE, Box::pin(std::io::Cursor::new(bytes.to_vec())))
				.await
				.unwrap();
			assert_eq!(
				store
					.publish_staged(outside, again, generation(5))
					.await
					.unwrap(),
				PutResult::AlreadyPresent
			);
			let refused = store
				.stage_stream(outside, ONE, Box::pin(std::io::Cursor::new(bytes.to_vec())))
				.await
				.unwrap();
			store.abort_staged(outside, refused).await.unwrap();
			assert_eq!(store.staged_count(), 0);
		})
		.await;
	}

	#[tokio::test]
	async fn uploads_are_bounded_and_verify_uncatalogued_already_present_objects() {
		let store = Arc::new(MemoryBlobStore::default());
		let mut bytes = HashMap::new();
		let mut plan = Vec::new();
		for index in 0..6_u8 {
			let content = vec![index; 10 + usize::from(index)];
			let digest = digest_of(&content);
			plan.push(PlannedUpload {
				digest,
				size: content.len() as u64,
				generation: generation(40 + i64::from(index)),
			});
			bytes.insert(digest, content);
		}
		let files = Arc::new(Files {
			bytes: bytes.clone(),
			open: AtomicUsize::new(0),
			peak: AtomicUsize::new(0),
			opened: Mutex::new(Vec::new()),
		});
		with_token(async |outside| {
			// A crashed earlier attempt already stored the first object.
			let first = plan[0];
			store
				.put_generation(
					outside,
					ONE,
					first.digest,
					first.size,
					first.generation,
					Box::pin(std::io::Cursor::new(bytes[&first.digest].clone())),
				)
				.await
				.unwrap();
			let outcomes = upload_missing(
				store.clone(),
				outside,
				ONE,
				&plan,
				files.clone(),
				NonZeroUsize::new(2).unwrap(),
			)
			.await
			.unwrap();
			assert_eq!(outcomes.len(), plan.len());
			let present = outcomes
				.iter()
				.filter(|outcome| outcome.put == PutResult::AlreadyPresent)
				.count();
			assert_eq!(present, 1);
			assert!(files.peak.load(Ordering::SeqCst) <= 2);
			for planned in &plan {
				assert!(
					store
						.verify_generation(
							outside,
							ONE,
							planned.digest,
							planned.generation,
							planned.size,
						)
						.await
						.unwrap()
				);
			}
		})
		.await;
		assert_eq!(files.opened.lock().unwrap().len(), plan.len());
	}

	#[tokio::test]
	async fn a_corrupt_already_present_generation_is_refused() {
		let store = Arc::new(MemoryBlobStore::default());
		let content = b"expected".to_vec();
		let digest = digest_of(&content);
		store.corrupt_for_test(ONE, digest, generation(3), b"tampered".to_vec());
		let files = Arc::new(Files {
			bytes: HashMap::from([(digest, content.clone())]),
			open: AtomicUsize::new(0),
			peak: AtomicUsize::new(0),
			opened: Mutex::new(Vec::new()),
		});
		let error = with_token(async |outside| {
			upload_missing(
				store.clone(),
				outside,
				ONE,
				&[PlannedUpload {
					digest,
					size: content.len() as u64,
					generation: generation(3),
				}],
				files.clone(),
				NonZeroUsize::new(1).unwrap(),
			)
			.await
			.unwrap_err()
		})
		.await;
		assert!(error.to_string().contains("OBJECT_INTEGRITY"), "{error}");
	}

	#[tokio::test]
	async fn fenced_operations_refuse_a_task_holding_a_transaction() {
		fn open_transaction(operation: &'static str) {
			if operation.starts_with("BlobStore::") {
				panic!("{operation} started while this task holds 1 open database transaction(s)");
			}
		}
		let store = MemoryBlobStore::default();
		let digest = digest_of(b"abc");
		let refused = AssertUnwindSafe(OutsideTx::with_owner(OutsideTx::with_root(
			open_transaction,
			async |outside| {
				store
					.delete_generation(outside, ONE, digest, generation(1))
					.await
			},
		)))
		.catch_unwind()
		.await
		.unwrap_err();
		let message = refused.downcast::<String>().unwrap();
		assert!(
			message.contains("BlobStore::delete_generation started while this task holds"),
			"{message}"
		);
	}

	use futures_util::FutureExt as _;
}
