//! Index sources only under restored current authority; keep cleanup identities durable.
use crate::{
	Error, Result,
	ports::{VectorIndex, semantic::*},
};
use aidash_domain::semantic::{
	EmbeddingInputKind, Source,
	indexing::{self, IndexingSpec, UnsupportedReason},
};
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn sweep(
	outside: &mut crate::OutsideTx,
	repository: &dyn SemanticIndexingRepository,
	vector: &dyn VectorIndex,
) -> Result<usize> {
	let visibility = repository.begin_visibility(outside).await?;
	let ids = repository.due(outside).await?;
	drop(visibility);
	let mut processed = 0;
	for id in ids {
		let _visibility = repository.begin_visibility(outside).await?;
		match process(outside, repository, vector, id).await {
			Ok(true) => processed += 1,
			Ok(false) => {}
			// An Atomic Transaction committed mid-entry (ADR 0153); the entry
			// is still due, and the next sweep sees its fresh state.
			Err(crate::Error::VisibilityChanged) => {
				tracing::debug!(entry = %id, "an atomic transaction committed during indexing; next sweep");
			}
			Err(error) => return Err(error),
		}
	}
	cleanup(outside, repository, vector).await?;
	repository.maintenance(outside).await?;
	Ok(processed)
}

pub async fn process(
	outside: &mut crate::OutsideTx,
	repository: &dyn SemanticIndexingRepository,
	vector: &dyn VectorIndex,
	id: Uuid,
) -> Result<bool> {
	let Some((thread, authority)) = repository.initial(outside, id).await? else {
		return Ok(false);
	};
	// Every scope borrows the saved authority, so no closure takes it.
	let authority = &authority;
	let mut image = None;
	let mut image_reads = 0;
	let mut checked = None;
	let mut point_checks = 0;
	let phase = loop {
		let read = image.take();
		let point = checked.take();
		let prepared =
			match with_indexing_restore(repository, outside, thread, authority, |scope, _within| {
				Box::pin(async move {
					scope.durable();
					prepare_index(scope, vector, thread, id, authority, read, point).await
				})
			})
			.await
			{
				Ok(outcome) => outcome,
				Err(
					Error::Forbidden
					| Error::ForbiddenBecause(_)
					| Error::Unauthorized
					| Error::NotFound(_),
				) => {
					repository.revoke(outside, thread, id, authority).await?;
					return Ok(true);
				}
				Err(error) => return Err(error),
			};
		match prepared {
			PreparedIndexOutcome::Ready(phase) => break *phase,
			PreparedIndexOutcome::Handled => return Ok(true),
			PreparedIndexOutcome::Skipped => return Ok(false),
			// The image changes while its bytes are read only if its
			// description is edited. The entry stays due for the next sweep.
			PreparedIndexOutcome::ReadImage(_) if image_reads == IMAGE_READS => return Ok(true),
			PreparedIndexOutcome::ReadImage(planned) => {
				image_reads += 1;
				let bytes = repository.read_image(outside, &planned).await;
				image = Some(ReadImage { planned, bytes });
			}
			// The point changes while it is looked up only if the entry is
			// indexed again. The entry stays due for the next sweep.
			PreparedIndexOutcome::CheckPoint(..) if point_checks == POINT_CHECKS => {
				return Ok(true);
			}
			PreparedIndexOutcome::CheckPoint(point, read) => {
				point_checks += 1;
				let present = vector
					.present(
						outside,
						&point.vector,
						&point.collection,
						&point.tenant,
						&[point.id],
					)
					.await
					.unwrap_or(false);
				image = read;
				checked = Some(CheckedPoint { point, present });
			}
		}
	};
	// Phase 2: call the embedding provider outside both database transactions (ADR 0234).
	let embedding = match phase.pending {
		Ok(pending) => pending.embed(outside).await,
		Err(error) => Err(error),
	};
	// Phase 3: reopen a fresh scope and reclaim before publishing anything.
	match with_indexing_restore(repository, outside, thread, authority, |scope, _within| {
		Box::pin(async move {
			scope.durable();
			publish_index(
				scope,
				vector,
				thread,
				id,
				authority,
				phase.plan,
				phase.entry,
				phase.digest,
				phase.claim,
				embedding,
			)
			.await
		})
	})
	.await
	{
		Ok(result) => Ok(result),
		Err(
			Error::Forbidden
			| Error::ForbiddenBecause(_)
			| Error::Unauthorized
			| Error::NotFound(_),
		) => Ok(true),
		Err(error) => Err(error),
	}
}

/// How often one indexing attempt reads an image that keeps changing.
const IMAGE_READS: usize = 3;
/// How often one indexing attempt looks up a point that keeps changing.
const POINT_CHECKS: usize = 3;

/// What reading a planned image's bytes returned.
struct ReadImage {
	planned: PlannedImage,
	bytes: Result<Vec<u8>>,
}

/// A physical point an entry relies on.
#[derive(PartialEq)]
struct IndexedPoint {
	vector: aidash_domain::semantic::VectorConfig,
	collection: String,
	tenant: String,
	id: Uuid,
}

/// Whether the vector backend holds the point, looked up with no transaction open.
struct CheckedPoint {
	point: IndexedPoint,
	present: bool,
}

enum PreparedIndexOutcome {
	/// The entry's image must be read before the entry can be prepared.
	ReadImage(PlannedImage),
	/// The entry's point must be looked up before the entry can be prepared.
	/// Carries back the image read for it, if any.
	CheckPoint(IndexedPoint, Option<ReadImage>),
	Ready(Box<PreparedIndex>),
	Handled,
	Skipped,
}

struct PreparedIndex {
	plan: indexing::IndexingPlan,
	entry: indexing::IndexingEntry,
	digest: String,
	claim: Option<String>,
	pending: Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>>,
}

enum IndexContent {
	Text(String),
	Image(PlannedImage, IndexImage),
}

async fn prepare_index(
	scope: &mut dyn SemanticIndexingSession,
	vector: &dyn VectorIndex,
	thread: Uuid,
	id: Uuid,
	authority: &Value,
	read: Option<ReadImage>,
	checked: Option<CheckedPoint>,
) -> Result<PreparedIndexOutcome> {
	let thread_allowed = match scope.thread_write(thread).await {
		Ok(()) => true,
		Err(Error::Forbidden | Error::ForbiddenBecause(_)) => false,
		Err(error) => return Err(error),
	};
	let plan = scope.plan(thread).await?;
	let Some(mut entry) = scope.lock_entry(id).await? else {
		return Ok(PreparedIndexOutcome::Skipped);
	};
	if scope.authority(id).await? != *authority {
		return Ok(PreparedIndexOutcome::Skipped);
	}
	let spec: IndexingSpec = serde_json::from_value(plan.spec.clone())?;
	let source = (!aidash_domain::semantic::retired_working_image(&entry.source))
		.then(|| indexing::source(&entry))
		.transpose()?;
	let permitted = thread_allowed
		&& scope.permits("semantic.write").await?
		&& scope.permits("semantic.read").await?;
	let content = if let Some(source) = source.filter(|_| permitted && spec.enabled) {
		match &source {
			Source::AttachmentImage { .. } => {
				let supported = spec.embedding.inputs.contains(&EmbeddingInputKind::Image);
				let limit = if supported { spec.max_image_bytes } else { 0 };
				let image = match scope.image(thread, &source, limit).await {
					Ok(Some(IndexImageRead::Planned(planned)))
						if supported
							&& usize::try_from(planned.size)
								.is_ok_and(|size| size <= spec.max_image_bytes) =>
					{
						match read {
							Some(read) if read.planned == planned => read.bytes.map(|bytes| {
								let image = planned.with_bytes(bytes);
								Some((planned, image))
							}),
							_ => return Ok(PreparedIndexOutcome::ReadImage(planned)),
						}
					}
					Ok(Some(_)) => {
						let reason = if supported {
							UnsupportedReason::TooLarge
						} else {
							UnsupportedReason::Modality
						};
						scope.unsupported(id, reason).await?;
						scope.retire_points(id).await?;
						scope
							.history(thread, id, entry.revision, "UNSUPPORTED", reason.as_str())
							.await?;
						return Ok(PreparedIndexOutcome::Handled);
					}
					Ok(None) => Ok(None),
					Err(error) => Err(error),
				};
				match image {
					Ok(image) => image.map(|(planned, image)| IndexContent::Image(planned, image)),
					Err(
						Error::Forbidden
						| Error::ForbiddenBecause(_)
						| Error::Unauthorized
						| Error::NotFound(_),
					) => None,
					Err(_) => {
						let (attempts, delay) = indexing::retry(entry.attempts);
						scope.failed(id, attempts, delay).await?;
						scope
							.history(
								thread,
								id,
								entry.revision,
								"ERROR",
								"image source unavailable; durable retry scheduled",
							)
							.await?;
						return Ok(PreparedIndexOutcome::Handled);
					}
				}
			}
			_ => scope.source(thread, &source).await?.map(IndexContent::Text),
		}
	} else {
		None
	};
	let Some(content) = content else {
		scope
			.set_revoked(
				id,
				if spec.enabled {
					"source authority revoked or source removed"
				} else {
					"semantic index disabled"
				},
			)
			.await?;
		scope.retire_points(id).await?;
		if entry.state != "REVOKED" {
			scope
				.history(
					thread,
					id,
					entry.revision,
					"REVOKED",
					"indexing authority or source unavailable",
				)
				.await?;
		}
		return Ok(PreparedIndexOutcome::Handled);
	};
	let digest = match &content {
		IndexContent::Text(text) => indexing::content_digest(text),
		IndexContent::Image(_, image) => image.digest(),
	};
	let old = scope.point(entry.point_id).await?;
	if indexing::has_current_point(&entry, &old, &digest) {
		let point = IndexedPoint {
			vector: spec.vector.clone(),
			collection: plan.collection.clone(),
			tenant: plan.tenant.clone(),
			id: entry.point_id,
		};
		match checked {
			Some(checked) if checked.point == point => {
				if checked.present {
					scope.defer(id).await?;
					return Ok(PreparedIndexOutcome::Handled);
				}
			}
			_ => {
				let read = match content {
					IndexContent::Text(_) => None,
					IndexContent::Image(planned, image) => Some(ReadImage {
						planned,
						bytes: Ok(image.bytes),
					}),
				};
				return Ok(PreparedIndexOutcome::CheckPoint(point, read));
			}
		}
	}
	if indexing::needs_new_point(&old, &digest) {
		entry = scope.rotate(id, Uuid::new_v4()).await?;
		scope.schedule_point(&plan.collection).await?;
		scope
			.history(
				thread,
				id,
				entry.revision,
				"PENDING",
				"linked source changed or authority restored",
			)
			.await?;
		// The fresh physical identity commits before any external write.
		return Ok(PreparedIndexOutcome::Handled);
	}
	let pending = async {
		match &content {
			IndexContent::Text(text) => indexing::validate_text(text, spec.max_input_bytes)?,
			IndexContent::Image(_, image) => image.input().validate(&spec.embedding)?,
		}
		vector
			.ensure_collection(&spec.vector, &plan.collection, spec.embedding.dimensions)
			.await?;
		match &content {
			IndexContent::Text(text) => {
				scope.prepare_embed(thread, &spec.embedding, text, id).await
			}
			IndexContent::Image(_, image) => {
				scope
					.prepare_embed_image(thread, &spec.embedding, image, id)
					.await
			}
		}
	}
	.await;
	let claim = match &pending {
		Ok(_) => Some(scope.claim(id, INDEX_CLAIM_SECONDS).await?),
		Err(_) => None,
	};
	Ok(PreparedIndexOutcome::Ready(Box::new(PreparedIndex {
		plan,
		entry,
		digest,
		claim,
		pending,
	})))
}

#[allow(clippy::too_many_arguments)]
async fn publish_index(
	scope: &mut dyn SemanticIndexingSession,
	vector: &dyn VectorIndex,
	thread: Uuid,
	id: Uuid,
	authority: &Value,
	plan: indexing::IndexingPlan,
	entry: indexing::IndexingEntry,
	digest: String,
	claim: Option<String>,
	embedding: Result<Vec<f32>>,
) -> Result<bool> {
	let spec: IndexingSpec = serde_json::from_value(plan.spec.clone())?;
	// Match configuration and Unit writers: Thread, index, then entry.
	let current_plan = scope.plan(thread).await?;
	let current = match &claim {
		Some(claim) => scope.reclaim(id, claim).await?,
		None => scope.lock_entry(id).await?,
	};
	let Some(current) = current else {
		return Ok(true);
	};
	if current_plan.revision != plan.revision
		|| !unchanged(scope, thread, id, authority, &entry, &current).await?
	{
		scope.defer(id).await?;
		return Ok(true);
	}
	let result = match embedding {
		Ok(embedding) => {
			vector
				.upsert(
					&spec.vector,
					&plan.collection,
					entry.point_id,
					&embedding,
					json!({"entry_id":id,"revision":entry.revision,"index_revision":plan.revision,"thread_id":thread,"tenant":plan.tenant}),
				)
				.await
		}
		Err(error) => Err(error),
	};
	match result {
		Ok(()) => {
			scope.record_digest(entry.point_id, &digest).await?;
			scope.ready(id).await?;
			scope
				.history(
					thread,
					id,
					entry.revision,
					"READY",
					"vector write acknowledged",
				)
				.await?;
		}
		// No retry helps until the Thread switches to an embedding model
		// that meets the Data Protection Level (#963).
		Err(Error::RemoteSemantic(aidash_domain::semantic::Failure::DataProtection)) => {
			let reason = UnsupportedReason::DataProtection;
			scope.unsupported(id, reason).await?;
			scope
				.history(
					thread,
					id,
					entry.revision,
					"UNSUPPORTED",
					"data_protection: the embedding model cannot meet the Data Protection Level; switch the embedding model",
				)
				.await?;
		}
		Err(_) => {
			let (attempts, delay) = indexing::retry(entry.attempts);
			scope.failed(id, attempts, delay).await?;
			scope
				.history(
					thread,
					id,
					entry.revision,
					"ERROR",
					"indexing failed; durable retry scheduled",
				)
				.await?;
		}
	}
	Ok(true)
}

/// How long an entry stays claimed while its embedding is under way. It is
/// longer than an embedding call may take; an indexer that stopped during
/// the call leaves the entry due again when it expires.
pub const INDEX_CLAIM_SECONDS: i64 = 300;

/// Whether the entry an indexer claimed before its embedding call is still
/// the one it embedded: same revision and point, same saved authority, the
/// same index generation, and the indexer may still write it.
async fn unchanged(
	scope: &mut dyn SemanticIndexingSession,
	thread: Uuid,
	id: Uuid,
	authority: &Value,
	before: &indexing::IndexingEntry,
	current: &indexing::IndexingEntry,
) -> Result<bool> {
	if current.revision != before.revision || current.point_id != before.point_id {
		return Ok(false);
	}
	if scope.authority(id).await? != *authority {
		return Ok(false);
	}
	match scope.thread_write(thread).await {
		Ok(()) => {}
		Err(Error::Forbidden | Error::ForbiddenBecause(_)) => return Ok(false),
		Err(error) => return Err(error),
	}
	Ok(scope.permits("semantic.write").await? && scope.permits("semantic.read").await?)
}

pub async fn cleanup(
	outside: &mut crate::OutsideTx,
	repository: &dyn SemanticIndexingRepository,
	vector: &dyn VectorIndex,
) -> Result<()> {
	let visibility = repository.begin_visibility(outside).await?;
	let batch = repository.cleanup_due(outside).await?;
	drop(visibility);
	// Each tombstone keeps its original lock through deletion and acknowledgement.
	// Each independent effect starts a new Visibility Epoch.
	for id in batch.points {
		let _visibility = repository.begin_visibility(outside).await?;
		with_indexing_cleanup(repository, outside, |scope, _within| {
			Box::pin(async move {
				if let Some((collection, config)) = scope.lock_point(id).await? {
					let failure = vector
						.delete_point(&config, &collection, id)
						.await
						.is_err()
						.then_some("vector deletion failed; retry scheduled");
					scope.record_point(id, failure).await?;
				}
				Ok(())
			})
		})
		.await?;
	}
	for collection in batch.collections {
		let _visibility = repository.begin_visibility(outside).await?;
		let collection = collection.clone();
		with_indexing_cleanup(repository, outside, |scope, _within| {
			Box::pin(async move {
				if let Some(config) = scope.lock_collection(&collection).await? {
					let failure = vector
						.delete_collection(&config, &collection)
						.await
						.is_err()
						.then_some("collection deletion failed; retry scheduled");
					scope.record_collection(&collection, failure).await?;
				}
				Ok(())
			})
		})
		.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;

pub mod mutations;

pub mod retrieval;

pub mod embedding;

pub mod memory;

pub mod visibility;

pub mod remote_journal;

pub mod remote_status;
