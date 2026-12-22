//! Build a claimed checkpoint's tree and publish it (ADR 0255 §3b).
//!
//! 1. Derive the four artifacts from the archive spool, outside any
//!    transaction.
//! 2. Phase A, one short transaction: find or create each of the three
//!    version rows by `(Space, digest)`. A finalized row is adopted. A new
//!    row, or one abandoned by a tree that is no longer pending, is marked
//!    `constructing_for` this checkpoint, which keeps it from collection while
//!    the tree is pending. A row another pending tree is building makes the
//!    attempt wait.
//! 3. Phase B, per [`staging::CHUNK`] digests: reserve, upload outside any
//!    transaction, then promote and record the version members in one short
//!    transaction. No transaction is open during blob I/O. These transactions
//!    grow with the tree, so they use the pool of background work and leave
//!    the control pool to claims and state transitions (ADR 0152).
//! 4. Phase C ([`finalize`]), one transaction fenced by the claim: verify the
//!    versions, finish their construction, apply `Materialized` through the
//!    seam and delete the command.
use super::super::{bases, lifecycle, snapshot};
use super::{
	Claimed, Failure, checkpoint_row, claim,
	derive::{self, Derived, TreeVersion},
	lost, provenance, publishable,
};
use crate::{
	Error, Result,
	apps::execution::{
		models::task_pods::SpaceBaseVersion,
		repositories::blob_fencing::staging::{self, Planned, Purpose},
	},
	database::native::{self, query, query_scalar},
	store::Store,
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobReader, BlobSource},
};
use aidash_domain::{
	capabilities::Digest,
	scratch::lifecycle::{CheckpointTree, Event, MaterializationErrorKind, MaterializationState},
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as DbError,
	db::orm::Model,
	query::{
		Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	},
};
use std::{
	collections::{BTreeSet, HashMap},
	num::NonZeroUsize,
	sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::watch;
use uuid::Uuid;

/// Uploads in flight per chunk.
const UPLOADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// A tree whose blobs and version members are durable.
pub(super) struct Built {
	/// Id, member count and digest of the Upper manifest, effective work and
	/// inherited layout, in that order.
	versions: [(Uuid, usize, Digest); 3],
	pub(super) tree: CheckpointTree,
}

/// Derive and construct the claimed checkpoint's tree.
pub(super) async fn run(
	store: &Store,
	claimed: &Claimed,
	permit: Option<snapshot::SpoolPermit>,
	capacity: u64,
	lost: Arc<AtomicBool>,
	stopping: &watch::Receiver<bool>,
) -> std::result::Result<Built, Failure> {
	let transient = |error| Failure::classify(error, MaterializationErrorKind::Transient);
	let mut tx = store
		.control_pool
		.begin(&claim::scope())
		.await
		.map_err(transient)?;
	let row = checkpoint_row(&mut *tx, claimed.checkpoint)
		.await
		.map_err(transient)?
		.filter(publishable)
		.ok_or(Failure::Stale)?;
	let inputs = provenance(&mut *tx, &row).await;
	tx.commit().await.map_err(transient)?;
	let inputs = inputs?;
	let Some(permit) = permit else {
		return Err(Failure::Failed(
			MaterializationErrorKind::Transient,
			format!(
				"the {}-byte archive exceeds the {capacity}-byte archive spool budget",
				inputs.archive_bytes
			),
		));
	};
	if permit.bytes() < inputs.archive_bytes {
		// Claimed beside a smaller reservation; reserve again.
		return Err(Failure::Busy("archive spool reservation too small".into()));
	}
	let store = store.clone();
	let claimed = claimed.clone();
	let stopping = stopping.clone();
	crate::database::provider_io::blob_io(move |outside| {
		Box::pin(
			async move { build(&store, outside, &claimed, permit, inputs, &lost, &stopping).await },
		)
	})
	.await
}

#[allow(clippy::too_many_arguments)] // Each argument is one input of the build.
async fn build(
	store: &Store,
	outside: &mut OutsideTx,
	claimed: &Claimed,
	permit: snapshot::SpoolPermit,
	inputs: super::Provenance,
	claim_lost: &AtomicBool,
	stopping: &watch::Receiver<bool>,
) -> std::result::Result<Built, Failure> {
	let transient = |error| Failure::classify(error, MaterializationErrorKind::Transient);
	let blobs = store.capabilities.blob_store().await.map_err(transient)?;
	let (work, layout) = derive::inputs(
		blobs.as_ref(),
		&claimed.tenant,
		(&inputs.base.digest, manifest_bytes(&inputs.base)),
		inputs
			.inherited
			.as_ref()
			.map(|version| (version.digest.as_str(), manifest_bytes(version))),
	)
	.await?;
	let spool =
		snapshot::spool_reserved_blob(permit, blobs.as_ref(), &claimed.tenant, inputs.archive)
			.await
			.map_err(|error| Failure::classify(error, MaterializationErrorKind::Archive))?;
	if spool.len() != inputs.archive_bytes {
		return Err(Failure::Failed(
			MaterializationErrorKind::Archive,
			format!(
				"the archive is {} bytes; the capture recorded {}",
				spool.len(),
				inputs.archive_bytes
			),
		));
	}
	let derived = derive::derive(spool, work, layout).await?;
	let interrupted = || {
		if lost(claim_lost) {
			Some(Failure::Stale)
		} else if *stopping.borrow() {
			Some(Failure::Busy("the server is stopping".into()))
		} else {
			None
		}
	};
	if let Some(failure) = interrupted() {
		return Err(failure);
	}

	// Phase A. Versions are taken in digest order and the pass stops at the
	// first one another pending tree is building. Ownership outlives the
	// transaction, so two trees sharing versions taken in different orders
	// would each keep one and wait on the other forever; one global order
	// means the tree holding the lowest shared version always proceeds.
	let scope = claim::scope();
	let slots = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let versions = derived.versions();
			let mut order = [0, 1, 2];
			order.sort_by_key(|&index| versions[index].digest);
			let mut slots: [Option<Slot>; 3] = [None, None, None];
			for index in order {
				let slot = ensure_version(tx, claimed, versions[index]).await?;
				let busy = matches!(slot, Slot::Busy(_));
				slots[index] = Some(slot);
				if busy {
					break;
				}
			}
			Ok(slots)
		})
		.await
		.map_err(transient)?;
	let mut built = Vec::with_capacity(3);
	let mut constructing = Vec::new();
	for (slot, version) in slots.into_iter().zip(derived.versions()) {
		match slot {
			Some(Slot::Adopted(row)) => built.push((row.id, version.members.len(), version.digest)),
			Some(Slot::Constructing(row)) => {
				built.push((row.id, version.members.len(), version.digest));
				constructing.push((row, version));
			}
			Some(Slot::Busy(detail)) => return Err(Failure::Busy(detail)),
			// Left behind the busy version.
			None => continue,
		}
	}
	if built.len() < 3 {
		return Err(Failure::Busy(
			"another pending tree is constructing a shared version".into(),
		));
	}

	// Phase B.
	let plan = plan(store, outside, claimed, &derived, &constructing).await?;
	let source: Arc<dyn BlobSource> = Arc::new(TreeSource {
		spool: derived.spool.clone(),
		ranges: derived.ranges.clone(),
		memory: derived.memory.clone(),
	});
	let runtime = store.capabilities.clone();
	for chunk in plan.chunks(staging::CHUNK) {
		if let Some(failure) = interrupted() {
			return Err(failure);
		}
		let mut reservations = staging::reserve(
			&runtime,
			&store.pool,
			outside,
			&claimed.tenant,
			Purpose::CheckpointTree,
			claimed.checkpoint,
			chunk,
			&HashMap::new(),
		)
		.await?;
		let staged = async {
			staging::upload(
				&store.pool,
				blobs.clone(),
				outside,
				&mut reservations,
				source.clone(),
				UPLOADS,
			)
			.await?;
			let digests: BTreeSet<Digest> = chunk.iter().map(|planned| planned.digest).collect();
			store
				.pool
				.scoped_with(outside, &scope, async |tx| {
					staging::promote(tx, &reservations)
						.await
						.map_err(Error::from)?;
					for (row, version) in &constructing {
						let members: BTreeSet<String> = version
							.members
							.intersection(&digests)
							.map(Digest::to_string)
							.collect();
						bases::insert_members(
							&mut **tx,
							&claimed.tenant,
							claimed.space,
							row,
							members,
						)
						.await?;
					}
					Ok(())
				})
				.await
				.map_err(staging::StagingError::from)
		}
		.await;
		if let Err(error) = staged {
			if let Err(cleanup) = staging::abandon(&store.pool, outside, &reservations).await {
				tracing::warn!(error = %cleanup, "Checkpoint Tree reservations left to lapse");
			}
			return Err(error.into());
		}
	}
	let [upper, work, layout] = [built[0], built[1], built[2]];
	Ok(Built {
		versions: [upper, work, layout],
		tree: CheckpointTree {
			upper_manifest: upper.0,
			effective_work: work.0,
			inherited_layout: layout.0,
			retained_bytes: derived.retained_bytes,
			restore_bytes: derived.restore_bytes,
		},
	})
}

fn manifest_bytes(version: &SpaceBaseVersion) -> u64 {
	u64::try_from(version.manifest_bytes).unwrap_or_default()
}

/// What phase A found for one version.
enum Slot {
	/// A finished version with this digest already exists.
	Adopted(SpaceBaseVersion),
	/// This tree constructs it.
	Constructing(SpaceBaseVersion),
	/// Another pending tree is constructing it.
	Busy(String),
}

async fn ensure_version(
	tx: &mut native::Transaction,
	claimed: &Claimed,
	version: &TreeVersion,
) -> Result<Slot> {
	let digest = version.digest.to_string();
	let bytes = i64::try_from(version.bytes)
		.map_err(|_| Error::Invalid("Space Base manifest size overflow".into()))?;
	query(
		&Query::insert()
			.into_table(Alias::new("execution_space_base_versions"))
			.columns(
				[
					"id",
					"tenant",
					"scratch_space_id",
					"digest",
					"manifest_bytes",
					"is_current",
					"created_at",
					"constructing_for",
				]
				.map(Alias::new),
			)
			.values(vec![
				Uuid::new_v4().into(),
				claimed.tenant.clone().into(),
				claimed.space.into(),
				digest.clone().into(),
				bytes.into(),
				false.into(),
				Utc::now().into(),
				claimed.checkpoint.into(),
			])
			.map_err(Error::Invalid)?
			.on_conflict(
				OnConflict::columns(["tenant", "scratch_space_id", "digest"])
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	let mut row = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(claimed.space))
		.filter(SpaceBaseVersion::field_digest().eq(digest))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		// Collected between the insert and the read: try again.
		.ok_or(Error::TransactionPending)?;
	match row.constructing_for {
		None => Ok(Slot::Adopted(row)),
		Some(owner) if owner == claimed.checkpoint => Ok(Slot::Constructing(row)),
		Some(owner) => {
			let owner_pending =
				super::checkpoint_row(&mut **tx, owner)
					.await?
					.is_some_and(|other| {
						other.materialization_state == MaterializationState::Pending.as_str()
					});
			if owner_pending {
				return Ok(Slot::Busy(format!(
					"Checkpoint Tree {owner} is constructing Space Base version {}",
					row.id
				)));
			}
			// Abandoned by a tree that stopped: take it over.
			row.constructing_for = Some(claimed.checkpoint);
			SpaceBaseVersion::objects()
				.save_with_executor(&mut **tx, &row)
				.await
				.map_err(DbError::from)?;
			Ok(Slot::Constructing(row))
		}
	}
}

/// Every digest the constructed versions need, with its size: the archive's
/// files, the small blobs the tree adds, and the base and inherited files
/// already in the catalogue.
async fn plan(
	store: &Store,
	outside: &mut OutsideTx,
	claimed: &Claimed,
	derived: &Derived,
	constructing: &[(SpaceBaseVersion, &TreeVersion)],
) -> std::result::Result<Vec<Planned>, Failure> {
	let mut needed: BTreeSet<Digest> = BTreeSet::new();
	for (_, version) in constructing {
		needed.extend(version.members.iter().copied());
		needed.insert(version.digest);
	}
	let mut sizes: HashMap<Digest, u64> = HashMap::new();
	let mut catalogued = Vec::new();
	for digest in &needed {
		if let Some(bytes) = derived.memory.get(digest) {
			sizes.insert(*digest, bytes.len() as u64);
		} else if let Some(&(_, size)) = derived.ranges.get(digest) {
			sizes.insert(*digest, size);
		} else {
			catalogued.push(digest.to_string());
		}
	}
	for chunk in catalogued.chunks(staging::CHUNK) {
		let found = store
			.pool
			.scoped_with(outside, &claim::scope(), async |tx| {
				let rows = query(
					&Query::select()
						.columns(["digest", "size"])
						.from("core_blobs")
						.and_where(Expr::col("tenant").eq(claimed.tenant.clone()))
						.and_where(Expr::col("digest").is_in(chunk.iter().cloned()))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **tx)
				.await?;
				rows.into_iter()
					.map(|row| {
						let digest: String = row.try_get("digest")?;
						let size: i64 = row.try_get("size")?;
						Ok((digest, size))
					})
					.collect::<Result<Vec<_>>>()
			})
			.await
			.map_err(|error| Failure::classify(error, MaterializationErrorKind::Transient))?;
		for (digest, size) in found {
			let parsed: Digest = digest
				.parse()
				.map_err(|_| Failure::Failed(MaterializationErrorKind::Input, digest.clone()))?;
			sizes.insert(parsed, u64::try_from(size).unwrap_or_default());
		}
	}
	needed
		.into_iter()
		.map(|digest| {
			sizes
				.get(&digest)
				.map(|&size| Planned { digest, size })
				.ok_or_else(|| {
					Failure::Failed(
						MaterializationErrorKind::Input,
						format!("capture input blob {digest} is not stored"),
					)
				})
		})
		.collect()
}

/// The archive's ranges and the tree's own small blobs.
struct TreeSource {
	spool: snapshot::VerifiedSpool,
	ranges: HashMap<Digest, (u64, u64)>,
	memory: HashMap<Digest, Arc<Vec<u8>>>,
}

#[async_trait::async_trait]
impl BlobSource for TreeSource {
	async fn open(&self, digest: Digest, _size: u64) -> aidash_application::Result<BlobReader> {
		if let Some(bytes) = self.memory.get(&digest) {
			return Ok(Box::pin(std::io::Cursor::new(bytes.as_ref().clone())));
		}
		if let Some(&(offset, size)) = self.ranges.get(&digest) {
			let reader = self.spool.reader(offset, size)?;
			return Ok(Box::pin(reader));
		}
		Err(aidash_application::Error::NotFound(format!(
			"Checkpoint Tree blob {digest}"
		)))
	}
}

/// Phase C: publish the built tree in one transaction fenced by the claim. `Ok`
/// means that this attempt committed it.
pub(super) async fn finalize(
	store: &Store,
	claimed: &Claimed,
	built: Built,
) -> std::result::Result<(), Failure> {
	let transient = |error| Failure::classify(error, MaterializationErrorKind::Transient);
	let mut tx = store
		.control_pool
		.begin(&claim::scope())
		.await
		.map_err(transient)?;
	let rows = lifecycle::load(&mut *tx, claimed.layer)
		.await
		.map_err(transient)?
		.ok_or(Failure::Stale)?;
	if !claim::hold(&mut *tx, claimed).await.map_err(transient)? {
		// The claim lapsed: whoever holds it now publishes.
		return Err(Failure::Stale);
	}
	if !rows
		.checkpoints
		.iter()
		.any(|row| row.id == claimed.checkpoint && publishable(row))
	{
		return Err(Failure::Stale);
	}
	// Phase A's lock order, so two trees sharing versions never deadlock
	// here and lose a finished build.
	let mut versions = built.versions;
	versions.sort_by_key(|&(_, _, digest)| digest);
	for (id, members, _) in versions {
		let mut row = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(id))
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)
			.map_err(|error| transient(error.into()))?
			.pop()
			// An adopted version was collected before the tree named it.
			.ok_or_else(|| Failure::Busy(format!("Space Base version {id} was collected")))?;
		match row.constructing_for {
			None => {}
			Some(owner) if owner == claimed.checkpoint => {
				let recorded = query_scalar::<i64>(
					&Query::select()
						.expr(Expr::cust("count(*)"))
						.from("execution_space_base_blobs")
						.and_where(Expr::col("version_id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut *tx)
				.await
				.map_err(transient)?;
				if usize::try_from(recorded).ok() != Some(members) {
					return Err(Failure::Failed(
						MaterializationErrorKind::Transient,
						format!("Space Base version {id} records {recorded} of {members} members"),
					));
				}
				row.constructing_for = None;
				SpaceBaseVersion::objects()
					.save_with_executor(&mut *tx, &row)
					.await
					.map_err(DbError::from)
					.map_err(|error| transient(error.into()))?;
			}
			Some(owner) => {
				return Err(Failure::Busy(format!(
					"Checkpoint Tree {owner} took over Space Base version {id}"
				)));
			}
		}
	}
	let applied = lifecycle::apply_rows(
		&mut *tx,
		rows,
		&Event::Materialized {
			checkpoint: claimed.checkpoint,
			tree: built.tree,
		},
		Utc::now(),
	)
	.await
	.map_err(transient)?;
	if applied.step.ignored.is_some() {
		// Rolled back with the dropped transaction.
		return Err(Failure::Stale);
	}
	claim::finish(&mut *tx, claimed).await.map_err(transient)?;
	tx.commit().await.map_err(transient)?;
	super::super::wait_release::notify();
	Ok(())
}
