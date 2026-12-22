//! Child and retry inheritance from a saved checkpoint's Checkpoint Tree
//! (ADR 0239 §2c, §3c).
//!
//! Placement runs under the Space lock and reads only the database: it picks
//! the checkpoint to inherit, asks for its tree, and adopts a ready tree by
//! version id. Whatever needs blobs (refusing a member no restore can
//! recreate, laying the source's uninstalled patch over the tree, staging the
//! blobs that adds) is a [`Preparation`] the transaction's owner runs outside
//! any transaction before it places again with the [`Prepared`] result.
use super::{
	Locked, PlacementWait, bases, fold, lifecycle,
	materialize::read::{self, ReadyTree, TreeStatus},
	waits,
};
use crate::{
	Error, Result,
	apps::execution::{
		models::task_pods::{LayerCheckpoint, SpaceBaseVersion, TaskLayer},
		repositories::blob_fencing::staging::{self, Planned, Purpose, Reservations},
	},
	database::native::{self, Transaction},
	store::Store,
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobReader, BlobSource},
	scratch::space_base::LayerPatch,
	tenancy::TenancyScope,
};
use aidash_domain::{
	capabilities::Digest,
	scratch::{
		lifecycle::{CheckpointState, Event, MaterializationError},
		space_base::SpaceBaseManifest,
	},
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as DbError,
	db::orm::Model,
	query::{Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _},
};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeSet, HashMap},
	num::NonZeroUsize,
	ops::ControlFlow,
	sync::Arc,
};
use uuid::Uuid;

/// Uploads in flight while a patched tree's new blobs are staged.
const UPLOADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// How often a placement may come back for another preparation before it
/// waits instead: a tree that changes under every attempt is still settling.
const PREPARATIONS: usize = 3;

/// One placement attempt, for [`Attempts`].
pub(crate) enum Attempt<T> {
	Done(T),
	/// The attempt rolled its transaction back to have this tree prepared.
	Prepare(Box<Preparation>),
}

/// Placement attempts, each in a transaction of its own. Between them, with
/// no transaction open, the tree an attempt asked for is prepared and the
/// next attempt adopts it. Each attempt gets the latest preparation and
/// whether it may still ask for another; once it may not, it records a
/// checkpoint wait instead. A preparation the attempts did not keep is
/// released when they end.
///
/// The caller writes the loop, making each attempt an `async` block and
/// handing its result to [`Attempts::settle`]: a future an `AsyncFnMut`
/// closure returns cannot be shown `Send` for every borrow of the closure,
/// and placement runs on `Send` futures.
#[derive(Default)]
pub(crate) struct Attempts {
	prepared: Option<Prepared>,
	preparations: usize,
}

impl Attempts {
	/// The latest preparation, for the next attempt to adopt.
	pub(crate) fn prepared(&self) -> Option<&Prepared> {
		self.prepared.as_ref()
	}

	/// Whether the next attempt may still ask for a preparation.
	pub(crate) fn may_prepare(&self) -> bool {
		self.preparations < PREPARATIONS
	}

	/// Take an attempt's result: prepare the tree it asked for and continue,
	/// or end with its outcome once the preparation it no longer needs is
	/// released.
	pub(crate) async fn settle<T>(
		&mut self,
		store: &Store,
		attempt: Result<Attempt<T>>,
	) -> ControlFlow<Result<T>> {
		let outcome = match attempt {
			Ok(Attempt::Prepare(preparation)) => {
				if let Some(stale) = self.prepared.take() {
					release(store, stale).await;
				}
				self.preparations += 1;
				match prepare(store, &preparation).await {
					Ok(next) => {
						self.prepared = Some(next);
						return ControlFlow::Continue(());
					}
					Err(error) => Err(error),
				}
			}
			Ok(Attempt::Done(value)) => Ok(value),
			Err(error) => Err(error),
		};
		if let Some(prepared) = self.prepared.take() {
			release(store, prepared).await;
		}
		ControlFlow::Break(outcome)
	}
}

/// What inheriting a Layer's checkpoint gave placement.
pub(super) enum Inherited {
	/// A ready tree: the merged work and the complete restore layout.
	Adopted {
		work: SpaceBaseVersion,
		inherited: SpaceBaseVersion,
	},
	/// The checkpoint, or its tree, is on its way.
	Wait(PlacementWait),
	/// The Layer has no checkpoint to inherit and none can be asked for.
	Unsaved,
}

/// The blob work a ready tree needs before placement can adopt it.
#[derive(Clone, Debug)]
pub(crate) struct Preparation {
	tenant: String,
	checkpoint: Uuid,
	tree: ReadyTree,
	/// The source Layer's uninstalled patch when placement chose the tree.
	patch: Option<LayerPatch>,
}

impl Preparation {
	/// The checkpoint whose tree is being prepared.
	pub(crate) fn checkpoint(&self) -> Uuid {
		self.checkpoint
	}
}

/// A prepared tree, valid while the checkpoint and the source's uninstalled
/// patch are the ones it was prepared for.
#[derive(Clone, Debug)]
pub(crate) struct Prepared {
	checkpoint: Uuid,
	patch: Option<LayerPatch>,
	adoption: Adoption,
}

#[derive(Clone, Debug)]
enum Adoption {
	/// Adopt the published tree by version id.
	Tree,
	/// The uninstalled patch lies over a tree whose upper wrote nothing under
	/// `work/`: two new versions whose new blobs are reserved. Placement
	/// promotes them and records the versions in its own transaction, so no
	/// unreferenced version is ever committed for collection to take.
	Patched {
		work: NewVersion,
		layout: NewVersion,
		reservations: Reservations,
	},
}

#[derive(Clone, Debug)]
struct NewVersion {
	digest: Digest,
	bytes: u64,
	members: BTreeSet<String>,
}

impl NewVersion {
	fn of(manifest: &SpaceBaseManifest) -> (Self, Vec<u8>) {
		let bytes = manifest.canonical_bytes();
		let version = Self {
			digest: sha(&bytes),
			bytes: bytes.len() as u64,
			members: manifest.files().map(|(_, d)| d.to_string()).collect(),
		};
		(version, bytes)
	}
}

fn sha(bytes: &[u8]) -> Digest {
	Digest::from_bytes(Sha256::digest(bytes).into())
}

/// Inherit `layer`'s checkpoint for `waiter`. Runs under the Space lock with
/// `layer` locked by the caller.
pub(super) async fn from_layer(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	waiter: Uuid,
	layer: &TaskLayer,
) -> Result<Inherited> {
	if layer.discarded {
		return Ok(Inherited::Unsaved);
	}
	let prepared = locked.prepared().cloned();
	let tx = locked.tx();
	let Some(row) = choose(tx, Some(waiter), layer).await? else {
		// A live volume is asked for a copy; the capture it coalesces into is
		// pinned and its tree is asked for at once, so it starts on save.
		if layer.has_volume && layer.claim_uid.is_some() && !layer.lost {
			let pinned = fold::request_copy_if_needed(tx, layer).await?;
			if let Some(checkpoint) = pinned {
				request(tx, layer.id, checkpoint).await?;
			}
			return Ok(Inherited::Wait(PlacementWait::Checkpoint(pinned)));
		}
		return Ok(Inherited::Unsaved);
	};
	let wait = Inherited::Wait(PlacementWait::Checkpoint(Some(row.id)));
	if row.state == CheckpointState::Pending.as_str() {
		request(tx, layer.id, row.id).await?;
		return Ok(wait);
	}
	let status = read::tree_of(&mut **tx, row.id)
		.await?
		.ok_or(Error::TransactionPending)?;
	match status {
		TreeStatus::NotRequested => {
			request(tx, layer.id, row.id).await?;
			Ok(wait)
		}
		// A tree paused on a full Tenant is asked for again by maintenance
		// once its retry delay passed; asking here would restart it on every
		// placement attempt.
		TreeStatus::Pending | TreeStatus::QuotaBlocked => Ok(wait),
		TreeStatus::Failed(error) => Err(failed(layer.task_id, row.id, &error)),
		TreeStatus::Ready(tree) => {
			let patch = fold::uninstalled_patch(layer)?;
			match prepared.filter(|p| p.checkpoint == row.id && p.patch == patch) {
				Some(prepared) => adopt(locked.tx(), tenant, space, tree, prepared).await,
				None => Ok(Inherited::Wait(PlacementWait::Inherit(Box::new(
					Preparation {
						tenant: tenant.to_owned(),
						checkpoint: row.id,
						tree,
						patch,
					},
				)))),
			}
		}
	}
}

/// The checkpoint to inherit: the one `waiter` pinned on its first wait while
/// it is still saved or being captured, else the copy a restore of `layer`
/// would read (its selected copy once Stowed, else its newest saved one).
async fn choose(
	tx: &mut Transaction,
	waiter: Option<Uuid>,
	layer: &TaskLayer,
) -> Result<Option<LayerCheckpoint>> {
	let rows = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let saved = |row: &&LayerCheckpoint| {
		row.state == CheckpointState::Saved.as_str() && row.digest.is_some()
	};
	if let Some(waiter) = waiter
		&& let Some(pin) = waits::pinned_checkpoint(tx, waiter).await?
		&& let Some(row) = rows.iter().find(|row| {
			row.id == pin && (saved(row) || row.state == CheckpointState::Pending.as_str())
		}) {
		return Ok(Some(row.clone()));
	}
	let restore = layer.restore.as_deref().filter(|_| !layer.has_volume);
	Ok(rows
		.iter()
		.filter(saved)
		.filter(|row| restore.is_none_or(|digest| row.digest.as_deref() == Some(digest)))
		.max_by_key(|row| row.position)
		.cloned())
}

/// Ask for `checkpoint`'s tree through the Layer's reducer. A capture still
/// in flight records the request and starts the tree once it is saved.
async fn request(tx: &mut Transaction, layer: Uuid, checkpoint: Uuid) -> Result<()> {
	lifecycle::apply(
		tx,
		layer,
		&Event::MaterializationRequested { checkpoint },
		Utc::now(),
	)
	.await?;
	Ok(())
}

/// The explicit inheritance failure of a tree that will never be built. The
/// checkpoint stays saved; no consumer falls back to an empty base.
fn failed(source: Uuid, checkpoint: Uuid, error: &MaterializationError) -> Error {
	Error::Conflict(format!(
		"CHECKPOINT_TREE_FAILED: the saved checkpoint {checkpoint} of Task {source}'s Task Layer cannot be read ({}: {}). This Task cannot inherit it; a newer checkpoint of that Layer can.",
		error.kind.as_str(),
		error.detail
	))
}

async fn adopt(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	tree: ReadyTree,
	prepared: Prepared,
) -> Result<Inherited> {
	match prepared.adoption {
		Adoption::Tree => Ok(Inherited::Adopted {
			work: tree.effective_work,
			inherited: tree.inherited_layout,
		}),
		Adoption::Patched {
			work,
			layout,
			reservations,
		} => {
			// The new manifests and the patch's blobs become durable here, in
			// the transaction that records the versions naming them. The
			// tree's own members are owned by its versions, which the
			// checkpoint keeps while the caller holds the source Layer.
			staging::promote(tx, &reservations)
				.await
				.map_err(Error::from)?;
			let work = bases::record_prepared(
				&mut **tx,
				tenant,
				space,
				work.digest,
				work.bytes,
				work.members,
			)
			.await?;
			let inherited = bases::record_prepared(
				&mut **tx,
				tenant,
				space,
				layout.digest,
				layout.bytes,
				layout.members,
			)
			.await?;
			Ok(Inherited::Adopted { work, inherited })
		}
	}
}

/// Prepare a ready tree outside any transaction: refuse a member no restore
/// can recreate, as a live hand-off does, and when the source's uninstalled
/// patch applies (its upper wrote nothing under `work/`), lay it over the
/// tree and stage the new blobs that adds.
pub(crate) async fn prepare(store: &Store, preparation: &Preparation) -> Result<Prepared> {
	crate::database::provider_io::require_no_transaction("Checkpoint Tree inheritance");
	let blobs = store.capabilities.blob_store().await?;
	let tenant = preparation.tenant.as_str();
	let tree = &preparation.tree;
	let mut layout = read::inherited_layout(blobs.as_ref(), tenant, tree).await?;
	let prepared = |adoption| Prepared {
		checkpoint: preparation.checkpoint,
		patch: preparation.patch.clone(),
		adoption,
	};
	let Some(patch) = &preparation.patch else {
		return Ok(prepared(Adoption::Tree));
	};
	let upper = read::upper_manifest(blobs.as_ref(), tenant, tree).await?;
	if upper.keys().any(|path| path.starts_with("work/")) {
		return Ok(prepared(Adoption::Tree));
	}
	let original = read::effective_work(blobs.as_ref(), tenant, tree).await?;
	let mut work = original.clone();
	fold::apply_uninstalled_patch_with(blobs.as_ref(), tenant, patch, &mut work, &mut layout)
		.await?;
	let introduced: BTreeSet<Digest> = work
		.values()
		.filter(|digest| !original.values().any(|known| known == *digest))
		.copied()
		.collect();
	let layout_bytes = serde_json::to_vec(&layout)?;
	let layout_digest = sha(&layout_bytes);
	let mut objects = fold::Files::new();
	for member in layout.values() {
		if let Some(digest) = member["digest"].as_str() {
			objects.insert(
				format!("files/{digest}"),
				digest
					.parse()
					.map_err(|_| Error::Invalid("invalid inherited blob digest".into()))?,
			);
		}
	}
	objects.insert("layout.json".into(), layout_digest);
	let (work, work_bytes) = NewVersion::of(&SpaceBaseManifest::new(work)?);
	let (layout, layout_manifest) = NewVersion::of(&SpaceBaseManifest::new(objects)?);
	let memory: HashMap<Digest, Arc<Vec<u8>>> = [
		(layout_digest, layout_bytes),
		(work.digest, work_bytes),
		(layout.digest, layout_manifest),
	]
	.into_iter()
	.map(|(digest, bytes)| (digest, Arc::new(bytes)))
	.collect();
	let store = store.clone();
	let tenant = tenant.to_owned();
	let reservations = crate::database::provider_io::blob_io(move |outside| {
		Box::pin(async move { stage(&store, outside, &tenant, introduced, memory).await })
	})
	.await?;
	Ok(prepared(Adoption::Patched {
		work,
		layout,
		reservations,
	}))
}

/// Reserve the new blobs and pin the patch's files, which only the patch
/// owns, then upload what is missing.
async fn stage(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: &str,
	introduced: BTreeSet<Digest>,
	memory: HashMap<Digest, Arc<Vec<u8>>>,
) -> Result<Reservations> {
	let mut planned: Vec<Planned> = memory
		.iter()
		.map(|(digest, bytes)| Planned {
			digest: *digest,
			size: bytes.len() as u64,
		})
		.collect();
	let introduced: Vec<String> = introduced
		.into_iter()
		.filter(|digest| !memory.contains_key(digest))
		.map(|digest| digest.to_string())
		.collect();
	for chunk in introduced.chunks(staging::CHUNK) {
		let sizes = store
			.control_pool
			.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				native::query_as::<(String, i64)>(
					&Query::select()
						.columns(["digest", "size"])
						.from("core_blobs")
						.and_where(Expr::col("tenant").eq(tenant.to_owned()))
						.and_where(Expr::col("digest").is_in(chunk.iter().cloned()))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["digest", "size"])
				.fetch_all(&mut **tx)
				.await
			})
			.await?;
		if sizes.len() != chunk.len() {
			return Err(Error::NotFound(
				"a file of the Task Layer's uninstalled patch is not stored".into(),
			));
		}
		for (digest, size) in sizes {
			planned.push(Planned {
				digest: digest
					.parse()
					.map_err(|_| Error::Invalid("invalid patch blob digest".into()))?,
				size: u64::try_from(size).unwrap_or_default(),
			});
		}
	}
	let blobs = store.capabilities.blob_store().await?;
	let mut reservations = staging::reserve(
		&store.capabilities,
		&store.control_pool,
		outside,
		tenant,
		Purpose::SpaceBase,
		Uuid::new_v4(),
		&planned,
		&HashMap::new(),
	)
	.await?;
	if let Err(error) = staging::upload(
		blobs,
		outside,
		&mut reservations,
		Arc::new(Memory(memory)),
		UPLOADS,
	)
	.await
	{
		if let Err(cleanup) = staging::abandon(&store.control_pool, outside, &reservations).await {
			tracing::warn!(error = %cleanup, "inheritance reservations left to lapse");
		}
		return Err(error.into());
	}
	Ok(reservations)
}

/// The new blobs of a patched tree, held in memory.
struct Memory(HashMap<Digest, Arc<Vec<u8>>>);

#[async_trait::async_trait]
impl BlobSource for Memory {
	async fn open(&self, digest: Digest, _size: u64) -> aidash_application::Result<BlobReader> {
		let bytes = self.0.get(&digest).ok_or_else(|| {
			aidash_application::Error::NotFound(format!("inherited tree blob {digest}"))
		})?;
		Ok(Box::pin(std::io::Cursor::new(bytes.as_ref().clone())))
	}
}

/// Give up a preparation: reservations a placement did not promote are
/// expired and collection removes what nothing else needs. Promoted ones are
/// gone, so this is a no-op for a preparation a committed placement used.
/// Runs outside any transaction. A failure is logged rather than returned
/// over the placement's own outcome: an unexpired reservation still lapses
/// with its lease.
async fn release(store: &Store, prepared: Prepared) {
	let Adoption::Patched { reservations, .. } = prepared.adoption else {
		return;
	};
	let pool = store.control_pool.clone();
	let released = crate::database::provider_io::blob_io(move |outside| {
		Box::pin(async move { staging::abandon(&pool, outside, &reservations).await })
	})
	.await;
	if let Err(error) = released {
		tracing::warn!(
			%error,
			checkpoint = %prepared.checkpoint,
			"could not expire a Checkpoint Tree preparation's reservations; their lease lapses"
		);
	}
}

/// What a read of a Stowed Layer's selected checkpoint finds (ADR 0239 §2c,
/// consumer 6).
pub(super) enum Stowed {
	Ready(ReadyTree),
	/// The tree is not built yet, and asked for since `since`: the read asks
	/// for it again, which a pending tree ignores, and is retried.
	Waiting {
		checkpoint: Uuid,
		since: Option<chrono::DateTime<Utc>>,
	},
	/// It will never be built: a terminal failure distinct from waiting.
	Failed(Error),
	/// The Layer selected no checkpoint that exists.
	Unsaved,
}

/// The tree of the checkpoint a Stowed `layer` selected for its restore.
pub(super) async fn stowed(tx: &mut Transaction, layer: &TaskLayer) -> Result<Stowed> {
	if layer.discarded {
		return Ok(Stowed::Unsaved);
	}
	let Some(row) = choose(tx, None, layer).await? else {
		return Ok(Stowed::Unsaved);
	};
	let Some(status) = read::tree_of(&mut **tx, row.id).await? else {
		return Ok(Stowed::Unsaved);
	};
	Ok(match status {
		TreeStatus::Ready(tree) => Stowed::Ready(tree),
		TreeStatus::NotRequested | TreeStatus::Pending | TreeStatus::QuotaBlocked => {
			Stowed::Waiting {
				checkpoint: row.id,
				since: row.materialization_requested_at,
			}
		}
		TreeStatus::Failed(error) => Stowed::Failed(failed(layer.task_id, row.id, &error)),
	})
}

/// Ask for a Stowed Layer's tree in a short transaction of its own, then
/// wake the Materializer. The caller holds no transaction.
pub(super) async fn request_stowed(
	store: &Store,
	tenant: &str,
	layer: Uuid,
	checkpoint: Uuid,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("Checkpoint Tree request");
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	request(&mut tx, layer, checkpoint).await?;
	tx.commit().await?;
	super::materialize::wake();
	Ok(())
}

/// The work files a Stowed Layer's ready tree reads as, with the Layer's
/// uninstalled patch laid over it when its upper wrote nothing under
/// `work/`, as a restore would install it. Reads blobs; the caller holds no
/// transaction.
pub(super) async fn stowed_work(
	store: &Store,
	tenant: &str,
	tree: &ReadyTree,
	patch: Option<&LayerPatch>,
) -> Result<fold::Files> {
	crate::database::provider_io::require_no_transaction("Checkpoint Tree read");
	let blobs = store.capabilities.blob_store().await?;
	let mut work = read::effective_work(blobs.as_ref(), tenant, tree).await?;
	if let Some(patch) = patch {
		let upper = read::upper_manifest(blobs.as_ref(), tenant, tree).await?;
		if !upper.keys().any(|path| path.starts_with("work/")) {
			let mut layout = std::collections::BTreeMap::new();
			fold::apply_uninstalled_patch_with(
				blobs.as_ref(),
				tenant,
				patch,
				&mut work,
				&mut layout,
			)
			.await?;
		}
	}
	Ok(work)
}
