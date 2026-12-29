//! Child and retry inheritance from a saved checkpoint's Checkpoint Tree
//! (ADR 0255 §2c, §3c).
//!
//! Placement runs under the Space lock and reads only the database: it picks
//! the checkpoint to inherit, asks for its tree, and adopts a ready tree by
//! version id. Whatever needs blobs (the empty base of a new Space, refusing
//! a member no restore can recreate, laying a patch over a tree or a released
//! Layer's base, laying completed children over the first lower, telling a
//! Layer's own files in its saved copy, staging the blobs that adds) is a
//! [`Preparation`] the transaction's owner runs outside any transaction before
//! it places again with the [`Prepared`] result.
use super::{
	Locked, PlacementWait, SpaceAncestor, bases,
	boot_patch::{self, BootPatch},
	fold, lifecycle,
	materialize::read::{self, ReadyTree, TreeStatus},
	publication::{Draft, NewVersion, Staged},
	stint, waits,
};
use crate::{
	Error, Result,
	apps::execution::{
		models::task_pods::{LayerCheckpoint, SpaceBaseVersion, TaskLayer, TaskPod},
		repositories::blob_fencing::staging::Purpose,
	},
	database::native::Transaction,
	store::Store,
};
use aidash_application::{scratch::space_base::LayerPatch, tenancy::TenancyScope};
use aidash_domain::{
	capabilities::Digest,
	scratch::{
		fold::children::diff,
		lifecycle::{CheckpointState, Event, LayerState, MaterializationError, PodState},
	},
};
use chrono::Utc;
use reinhardt::{
	core::exception::Error as DbError,
	db::orm::{Json, Model},
};
use std::{collections::BTreeSet, ops::ControlFlow};
use uuid::Uuid;

/// How often a placement may come back for another preparation before it
/// waits instead: a tree that changes under every attempt is still settling.
/// The first may only create the Space's empty base.
const PREPARATIONS: usize = 4;

/// One placement attempt, for [`Attempts`].
pub(crate) enum Attempt<T> {
	Done(T),
	/// The attempt rolled its transaction back to have this prepared.
	Prepare(Box<Preparation>),
}

/// Placement attempts, each in a transaction of its own. Between them, with
/// no transaction open, the blob work an attempt asked for is done and the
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

	/// Take an attempt's result: prepare what it asked for and continue,
	/// or end with its outcome once the preparation it no longer needs is
	/// released.
	pub(crate) async fn settle<T>(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		attempt: Result<Attempt<T>>,
	) -> ControlFlow<Result<T>> {
		let outcome = match attempt {
			Ok(Attempt::Prepare(preparation)) => {
				if let Some(stale) = self.prepared.take() {
					release(stale).await;
				}
				self.preparations += 1;
				match prepare(outside, store, &preparation).await {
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
			release(prepared).await;
		}
		ControlFlow::Break(outcome)
	}
}

/// What inheriting a Layer's checkpoint gave placement.
#[allow(clippy::large_enum_variant)]
pub(super) enum Inherited {
	/// A ready tree: the merged work and the complete restore layout, and the
	/// Space Base both were captured over when the copy recorded it.
	Adopted {
		work: SpaceBaseVersion,
		inherited: SpaceBaseVersion,
		space_ancestor: Option<SpaceAncestor>,
	},
	/// The checkpoint, or its tree, is on its way.
	Wait(PlacementWait),
	/// The Layer has no checkpoint to inherit and none can be asked for.
	Unsaved,
}

/// The blob work placement needs before it can record a new Layer.
#[derive(Clone, Debug)]
pub(crate) struct Preparation {
	tenant: String,
	space: Uuid,
	lower: Lower,
	/// Completed children whose results the Layer's first Stint starts with.
	children: Vec<stint::ChildInput>,
}

/// What the files a placement starts from are made of.
#[derive(Clone, Debug)]
pub(super) enum Lower {
	/// The Space has no base yet.
	Empty,
	/// A ready tree and the source Layer's uninstalled patch when placement
	/// chose it.
	Tree {
		checkpoint: Uuid,
		tree: Box<ReadyTree>,
		patch: Option<LayerPatch>,
	},
	/// The saved copy a Layer resumes from on a new volume.
	Copy(Box<CopyLower>),
	/// A released Layer's base with its saved patch and then its retained
	/// archive over it.
	Recovered(Box<RecoveredLower>),
	/// A recorded version placement can use as it is.
	Stored(SpaceBaseVersion),
}

// Keep the recovered payload out of every placement variant.
#[cfg(test)]
const _: () = assert!(std::mem::size_of::<Lower>() < 256);

#[derive(Clone, Debug)]
pub(super) struct CopyLower {
	tree: ReadyTree,
	/// The Layer's own base, which a Rebase may have replaced since the copy.
	base: SpaceBaseVersion,
	/// The Layer's patch, when the copy lacks it.
	patch: Option<BootPatch>,
}

#[derive(Clone, Debug)]
pub(super) struct RecoveredLower {
	base: SpaceBaseVersion,
	patch: Option<SpaceBaseVersion>,
	archive: Option<SpaceBaseVersion>,
}

impl Preparation {
	pub(super) fn new(tenant: &str, space: Uuid, lower: Lower) -> Box<Self> {
		Box::new(Self {
			tenant: tenant.to_owned(),
			space,
			lower,
			children: Vec::new(),
		})
	}

	/// Lay `children` over the lower too, so one preparation does both.
	pub(super) fn with_children(
		mut self: Box<Self>,
		children: Vec<stint::ChildInput>,
	) -> Box<Self> {
		self.children = children;
		self
	}

	/// The checkpoint whose tree is being prepared, if one is.
	pub(crate) fn checkpoint(&self) -> Option<Uuid> {
		match &self.lower {
			Lower::Tree { checkpoint, .. } => Some(*checkpoint),
			Lower::Copy(copy) => Some(copy.tree.checkpoint),
			Lower::Empty | Lower::Recovered(_) | Lower::Stored(_) => None,
		}
	}
}

/// Finished blob work, valid while placement sees the inputs it was done for.
#[derive(Clone, Debug)]
pub(crate) struct Prepared {
	lower: Lower,
	adoption: Adoption,
	first: Option<stint::First>,
	/// The new blobs, until a placement promotes them.
	staged: Option<Staged>,
}

#[derive(Clone, Debug)]
enum Adoption {
	/// Use the recorded versions by id.
	Recorded,
	/// A patch lies over the tree or the base: new versions whose new blobs
	/// are staged. Placement promotes them and records the versions in its own
	/// transaction, so no unreferenced version is ever committed for
	/// collection to take.
	Patched {
		work: NewVersion,
		layout: Option<NewVersion>,
	},
	/// The patch that gives a Layer its own files back on a new volume.
	Resumed(stint::NewPatch),
}

impl Prepared {
	/// Take the digest locks a promotion of the new blobs needs, before the Space.
	pub(super) async fn lock(&self, tx: &mut crate::database::native::Transaction) -> Result<()> {
		match &self.staged {
			Some(staged) => staged.lock(tx).await,
			None => Ok(()),
		}
	}

	/// The new blobs, once: the transaction that takes them promotes them.
	pub(super) fn take_staged(&mut self) -> Option<Staged> {
		self.staged.take()
	}

	/// The first Stint's children laid over `lower`, when that is what was
	/// prepared.
	pub(super) fn first(
		&self,
		lower: &SpaceBaseVersion,
		children: &[stint::ChildInput],
	) -> Option<&stint::First> {
		self.first
			.as_ref()
			.filter(|first| first.matches(lower, children))
	}

	/// What to prepare again when `version`'s children changed: the inputs
	/// the version came from, since a version recorded in a transaction that
	/// rolls back does not exist afterwards.
	pub(super) fn source_of(&self, version: &SpaceBaseVersion) -> Option<Lower> {
		match &self.adoption {
			Adoption::Patched { work, .. } if work.digest.to_string() == version.digest => {
				Some(self.lower.clone())
			}
			Adoption::Patched { .. } | Adoption::Resumed(_) | Adoption::Recorded => None,
		}
	}
}

/// Whether `layer` holds a volume whose Pod is still live before its
/// `claim_uid` is recorded (from `EnsurePod` or `PodStarted`). Until that
/// claim arrives — or the Pod ends without one — the volume may already exist
/// on the Runner, so inheritance waits instead of starting empty.
fn awaiting_claim(layer: &TaskLayer, pod: Option<&TaskPod>) -> bool {
	layer.has_volume
		&& layer.claim_uid.is_none()
		&& !layer.discarded
		&& pod.is_some_and(|p| PodState::parse(&p.state).is_some_and(PodState::live))
}

/// Inherit `layer`'s checkpoint for `waiter`. Runs under the Space lock with
/// `layer` locked by the caller.
pub(super) async fn from_layer(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	waiter: Uuid,
	layer: &TaskLayer,
	pod: Option<&TaskPod>,
) -> Result<Inherited> {
	if layer.discarded {
		return Ok(Inherited::Unsaved);
	}
	let prepared = locked.prepared().cloned();
	let tx = locked.tx();
	let Some(row) = choose(tx, Some(waiter), layer).await? else {
		// A live volume is asked for a copy; the capture it coalesces into is
		// pinned and its tree is asked for at once, so it starts on save.
		if layer.has_volume && layer.claim_uid.is_some() {
			let pinned = request_copy(tx, layer).await?;
			return Ok(Inherited::Wait(PlacementWait::Checkpoint(pinned)));
		}
		if awaiting_claim(layer, pod) {
			return Ok(Inherited::Wait(PlacementWait::Checkpoint(None)));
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
			let patch = boot_patch::uninstalled(layer, &tree)?;
			let prepared = prepared.filter(|p| {
				matches!(&p.lower, Lower::Tree { checkpoint, patch: prepared, .. }
					if *checkpoint == row.id && *prepared == patch)
			});
			match prepared {
				Some(prepared) => adopt(locked, tenant, space, tree, prepared).await,
				None => Ok(Inherited::Wait(PlacementWait::Prepare(Preparation::new(
					tenant,
					space,
					Lower::Tree {
						checkpoint: row.id,
						tree: Box::new(tree),
						patch,
					},
				)))),
			}
		}
	}
}

/// The checkpoint to inherit: the one `waiter` pinned on its first wait while
/// it is still saved or being captured, else the [`newest`]. A copy of half a
/// resume gives way to the one being given back ([`boot_patch::whole`]).
pub(super) async fn choose(
	tx: &mut Transaction,
	waiter: Option<Uuid>,
	layer: &TaskLayer,
) -> Result<Option<LayerCheckpoint>> {
	let rows = copies(tx, layer).await?;
	let pin = match waiter {
		Some(waiter) => waits::pinned_checkpoint(tx, waiter).await?,
		None => None,
	};
	rows.iter()
		.find(|row| {
			Some(row.id) == pin && (saved(row) || row.state == CheckpointState::Pending.as_str())
		})
		.or_else(|| newest_of(layer, &rows))
		.map(|copy| boot_patch::whole(&rows, copy).cloned())
		.transpose()
}

/// The copy `layer` selected once it was Stowed, else its newest saved one.
pub(super) async fn newest(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<Option<LayerCheckpoint>> {
	Ok(newest_of(layer, &copies(tx, layer).await?).cloned())
}

fn newest_of<'a>(layer: &TaskLayer, rows: &'a [LayerCheckpoint]) -> Option<&'a LayerCheckpoint> {
	let restore = layer.restore.as_deref().filter(|_| !layer.has_volume);
	rows.iter()
		.filter(|row| saved(row))
		.filter(|row| restore.is_none_or(|digest| row.digest.as_deref() == Some(digest)))
		.max_by_key(|row| row.position)
}

fn saved(row: &LayerCheckpoint) -> bool {
	row.state == CheckpointState::Saved.as_str() && row.digest.is_some()
}

async fn copies(tx: &mut Transaction, layer: &TaskLayer) -> Result<Vec<LayerCheckpoint>> {
	Ok(LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?)
}

/// Ask for `checkpoint`'s tree through the Layer's reducer. A capture still
/// in flight records the request and starts the tree once it is saved.
pub(super) async fn request(tx: &mut Transaction, layer: Uuid, checkpoint: Uuid) -> Result<()> {
	lifecycle::apply(
		tx,
		layer,
		&Event::MaterializationRequested { checkpoint },
		Utc::now(),
	)
	.await?;
	Ok(())
}

/// Ask a Layer that holds its volume for a copy, and at once for the tree of
/// the checkpoint that answers it, so the tree starts on save. Names that
/// checkpoint, or `None` when the Layer cannot be asked.
pub(super) async fn request_copy(tx: &mut Transaction, layer: &TaskLayer) -> Result<Option<Uuid>> {
	let pinned = fold::request_copy_if_needed(tx, layer).await?;
	if let Some(checkpoint) = pinned {
		request(tx, layer.id, checkpoint).await?;
	}
	Ok(pinned)
}

/// Ask a Layer that can be copied now for the copy `copy`, whatever it was
/// asked for before, and at once for its tree, so the tree starts on save. A
/// Layer that is already being saved has its final copy on the way instead.
pub(super) async fn request_fresh_copy(
	tx: &mut Transaction,
	layer: &TaskLayer,
	copy: Uuid,
) -> Result<()> {
	if layer.state != LayerState::Active.as_str() {
		return Ok(());
	}
	lifecycle::apply(
		tx,
		layer.id,
		&Event::FreshCopyNeeded { id: copy },
		Utc::now(),
	)
	.await?;
	request(tx, layer.id, copy).await
}

/// The explicit failure of a tree that will never be built. The checkpoint
/// stays saved; no consumer falls back to an empty base.
fn failed(source: Uuid, checkpoint: Uuid, error: &MaterializationError) -> Error {
	Error::Conflict(format!(
		"CHECKPOINT_TREE_FAILED: the saved checkpoint {checkpoint} of Task {source}'s Task Layer cannot be read ({}: {}). No Task can start from it; a newer checkpoint of that Layer can.",
		error.kind.as_str(),
		error.detail
	))
}

async fn adopt(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	tree: ReadyTree,
	prepared: Prepared,
) -> Result<Inherited> {
	match prepared.adoption {
		Adoption::Patched {
			work,
			layout: Some(layout),
		} => {
			// The new manifests and the patch's blobs become durable here, in
			// the transaction that records the versions naming them. The
			// tree's own members are owned by its versions, which the
			// checkpoint keeps while the caller holds the source Layer.
			locked.promote_prepared().await?;
			let work = work.record(locked.tx(), tenant, space).await?;
			let inherited = layout.record(locked.tx(), tenant, space).await?;
			Ok(Inherited::Adopted {
				work,
				inherited,
				space_ancestor: tree.space_ancestor,
			})
		}
		Adoption::Recorded | Adoption::Resumed(_) | Adoption::Patched { layout: None, .. } => {
			Ok(Inherited::Adopted {
				work: tree.effective_work,
				inherited: tree.inherited_layout,
				space_ancestor: tree.space_ancestor,
			})
		}
	}
}

/// The tree of the copy a new volume of `layer` starts from; `None` for a
/// Layer that selected none. A tree nobody asked for yet is asked for in the
/// caller's transaction, which commits that with the wait.
pub(super) async fn restored(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<std::result::Result<Option<ReadyTree>, PlacementWait>> {
	if layer.restore.is_none() {
		return Ok(Ok(None));
	}
	match stowed(tx, layer).await? {
		Stowed::Ready(tree) => Ok(Ok(Some(tree))),
		Stowed::Waiting(wait) => {
			if wait.unrequested {
				request(tx, layer.id, wait.checkpoint).await?;
			}
			Ok(Err(PlacementWait::Checkpoint(Some(wait.checkpoint))))
		}
		Stowed::Failed(error) => Err(error),
		Stowed::Unsaved => Err(Error::Conflict(format!(
			"The saved copy Task {}'s Task Layer resumes from is no longer recorded, so the Task cannot continue with its files.",
			layer.task_id
		))),
	}
}

/// Give the new volume of `layer` what the Layer held in `copy`, its saved
/// copy (ADR 0255 §2c). The whole layout of the copy lies under the volume.
/// The Layer's own work files come as the patch its Pod writes before the
/// first command, so that the volume holds them as the Task's own changes,
/// which a Fold publishes. Runs under the Space lock; telling those files
/// needs blobs, so it is a [`Preparation`].
pub(super) async fn resume(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	layer: &mut TaskLayer,
	copy: Option<ReadyTree>,
) -> Result<std::result::Result<(), PlacementWait>> {
	let Some(tree) = copy else {
		// Nothing was saved, so the new volume lacks what the last one had.
		boot_patch::mark(layer, false)?;
		return Ok(Ok(()));
	};
	let patch = boot_patch::lacking(layer, tree.checkpoint, tree.patch.as_ref())?;
	let base = stint::version(locked.tx(), layer.base_version_id).await?;
	let files =
		locked
			.prepared()
			.and_then(|prepared| match (&prepared.lower, &prepared.adoption) {
				(Lower::Copy(copy), Adoption::Resumed(files))
					if copy.tree.checkpoint == tree.checkpoint
						&& copy.base.id == base.id
						&& copy.patch == patch =>
				{
					Some(files.clone())
				}
				_ => None,
			});
	let Some(files) = files else {
		return Ok(Err(PlacementWait::Prepare(Preparation::new(
			tenant,
			space,
			Lower::Copy(Box::new(CopyLower { tree, base, patch })),
		))));
	};
	// The copy's tree, and until now the Layer's own patch, own every file the
	// new patch names; the caller holds the Layer that keeps both.
	locked.promote_prepared().await?;
	let layout = &tree.inherited_layout;
	layer.inherited_version_id = Some(layout.id);
	layer.inherited_snapshot = Some(inherited_snapshot(layout));
	stint::set_patch(locked.tx(), layer, &files, Some(tree.checkpoint)).await?;
	Ok(Ok(()))
}

/// The layout version a Layer inherits, as its placement names it.
pub(super) fn inherited_snapshot(layout: &SpaceBaseVersion) -> Json<serde_json::Value> {
	Json(serde_json::json!({
		"id": layout.id,
		"digest": layout.digest,
		"manifest_bytes": layout.manifest_bytes,
	}))
}

/// The last verified tree of a Layer without a readable volume: its folded
/// result, a retained result, or its base with the latest observed patch
/// and what its Fold left out applied. `None` when it never wrote anything
/// verifiable. Runs under the Space lock; laying the patch and the archive
/// over the base is a [`Preparation`].
pub(super) async fn recovered(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	layer: &TaskLayer,
) -> Result<std::result::Result<Option<SpaceBaseVersion>, PlacementWait>> {
	let tx = locked.tx();
	let archived = fold::final_children::archived(layer);
	if let Some(id) = layer
		.result_version_id
		.or(layer.retained_version_id.filter(|_| !archived))
	{
		return Ok(Ok(Some(stint::version(tx, id).await?)));
	}
	let base = stint::version(tx, layer.base_version_id).await?;
	let patch = match layer.patch_version_id {
		Some(id) => Some(stint::version(tx, id).await?),
		None => None,
	};
	let archive = match layer.retained_version_id {
		Some(id) => Some(stint::version(tx, id).await?),
		None => None,
	};
	if patch.is_none() && archive.is_none() {
		return Ok(Ok(
			(base.digest != bases::empty_digest().to_string()).then_some(base)
		));
	}
	let id = |version: &Option<SpaceBaseVersion>| version.as_ref().map(|v| v.id);
	// The base, the patch and the archive own every file the new version
	// names, and the caller holds the Layer that keeps them.
	let work = locked
		.prepared()
		.and_then(|prepared| match (&prepared.lower, &prepared.adoption) {
			(Lower::Recovered(lower), Adoption::Patched { work, .. })
				if lower.base.id == base.id
					&& id(&lower.patch) == id(&patch)
					&& id(&lower.archive) == id(&archive) =>
			{
				Some(work.clone())
			}
			_ => None,
		});
	let Some(work) = work else {
		return Ok(Err(PlacementWait::Prepare(Preparation::new(
			tenant,
			space,
			Lower::Recovered(Box::new(RecoveredLower {
				base,
				patch,
				archive,
			})),
		))));
	};
	locked.promote_prepared().await?;
	Ok(Ok(Some(work.record(locked.tx(), tenant, space).await?)))
}

/// Do a preparation's blob work outside any transaction.
///
/// A ready tree refuses a member no restore can recreate, as a live hand-off
/// does, and a patch its copy lacks lies over it. A released Layer's patch and
/// retained archive lie over its base. Completed children lie over whichever
/// lower results. The new blobs all this adds are staged together.
pub(crate) async fn prepare(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	preparation: &Preparation,
) -> Result<Prepared> {
	crate::database::provider_io::require_no_transaction("Task Layer placement preparation");
	let tenant = preparation.tenant.as_str();
	let mut draft = Draft::new(store, tenant).await?;
	let mut pins = BTreeSet::new();
	let (adoption, lower) = match &preparation.lower {
		Lower::Empty => {
			bases::ensure(outside, store, tenant, preparation.space).await?;
			return Ok(Prepared {
				lower: Lower::Empty,
				adoption: Adoption::Recorded,
				first: None,
				staged: None,
			});
		}
		Lower::Tree { tree, patch, .. } => {
			let adoption = prepare_tree(&mut draft, tree, patch.as_ref(), &mut pins).await?;
			(adoption, tree.effective_work.clone())
		}
		Lower::Copy(copy) => {
			let files = own_files(outside, &mut draft, copy).await?;
			(Adoption::Resumed(files), copy.base.clone())
		}
		Lower::Recovered(lower) => {
			let RecoveredLower {
				base,
				patch,
				archive,
			} = lower.as_ref();
			let mut files = draft.files(base).await?;
			if let Some(patch) = patch {
				fold::apply_patch(&draft, patch, &mut files).await?;
			}
			if let Some(archive) = archive {
				fold::final_children::restore(&draft, archive, &mut files).await?;
			}
			let work = draft.version(files)?;
			(Adoption::Patched { work, layout: None }, base.clone())
		}
		Lower::Stored(version) => (Adoption::Recorded, version.clone()),
	};
	let first = if preparation.children.is_empty() {
		None
	} else {
		let (digest, files) = match &adoption {
			Adoption::Patched { work, .. } => {
				(work.digest.to_string(), work.files.as_ref().clone())
			}
			Adoption::Recorded | Adoption::Resumed(_) => {
				(lower.digest.clone(), draft.files(&lower).await?)
			}
		};
		Some(
			stint::prepare_first(
				outside,
				&mut draft,
				digest,
				files,
				preparation.children.clone(),
			)
			.await?,
		)
	};
	let staged = if draft.is_empty() {
		None
	} else {
		Some(
			draft
				.stage(
					Purpose::SpaceBase,
					pins,
					"a file of the Task Layer's uninstalled patch is not stored",
				)
				.await?,
		)
	};
	Ok(Prepared {
		lower: preparation.lower.clone(),
		adoption,
		first,
		staged,
	})
}

/// The work files of `copy` that are the Layer's own, as the patch that writes
/// them to its new volume: what differs from its base, every file the copy
/// holds itself, which is an output of the Task also where the base has the
/// same, and what the patch that the copy lacks changed in it.
async fn own_files(
	outside: &mut aidash_application::OutsideTx,
	draft: &mut Draft,
	copy: &CopyLower,
) -> Result<stint::NewPatch> {
	let tenant = draft.tenant().to_owned();
	// Refuses a member the new volume cannot show.
	let layout = read::inherited_layout(draft.blobs(), &tenant, &copy.tree).await?;
	let upper = read::upper_manifest(draft.blobs(), &tenant, &copy.tree).await?;
	let base = draft.files(&copy.base).await?;
	let mut shown = base.clone();
	shown.retain(|path, _| !fold::replaced(&layout, path));
	let patch = copy.patch.as_ref().map(|patch| &patch.patch);
	let work = fold::effective_work(draft, &shown, None, &upper, patch).await?;
	let mut changes = diff(&base, &work.files);
	for (member, entry) in &upper {
		if entry["kind"] == "file"
			&& let Some(path) = member.strip_prefix("work/")
			&& let Some(digest) = work.files.get(path)
		{
			changes.insert(path.to_owned(), Some(*digest));
		}
	}
	// This patch takes the place of the one the copy lacks. A file which that one
	// deleted would be back for whoever lays only this one over the copy.
	changes.extend(diff(&work.kept, &work.files));
	stint::patch_beyond(outside, draft, changes, &work.kept).await
}

/// Lay the patch the copy lacks over `tree`. `pins` gets the patch's files,
/// which only the patch owns.
async fn prepare_tree(
	draft: &mut Draft,
	tree: &ReadyTree,
	patch: Option<&LayerPatch>,
	pins: &mut BTreeSet<Digest>,
) -> Result<Adoption> {
	let tenant = draft.tenant().to_owned();
	let mut layout = read::inherited_layout(draft.blobs(), &tenant, tree).await?;
	let Some(patch) = patch else {
		return Ok(Adoption::Recorded);
	};
	let original = read::effective_work(draft.blobs(), &tenant, tree).await?;
	let mut work = original.clone();
	fold::apply_uninstalled_patch_with(draft.blobs(), &tenant, patch, &mut work, &mut layout)
		.await?;
	let known: BTreeSet<Digest> = original.values().copied().collect();
	pins.extend(work.values().filter(|digest| !known.contains(digest)));
	let layout_digest = draft.add(serde_json::to_vec(&layout)?);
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
	Ok(Adoption::Patched {
		work: draft.version(work)?,
		layout: Some(draft.version(objects)?),
	})
}

/// Give up a preparation: what a placement did not promote is released.
async fn release(prepared: Prepared) {
	if let Some(staged) = prepared.staged {
		staged.release().await;
	}
}

/// What a read of a Stowed Layer's selected checkpoint finds (ADR 0255 §2c,
/// consumer 6).
#[allow(clippy::large_enum_variant)]
pub(super) enum Stowed {
	Ready(ReadyTree),
	/// The tree is not built yet: the read asks for it and is retried.
	Waiting(TreeWait),
	/// It will never be built: a terminal failure distinct from waiting.
	Failed(Error),
	/// The Layer selected no checkpoint that exists.
	Unsaved,
}

/// A saved checkpoint whose tree a read waits for.
#[derive(Clone, Copy, Debug)]
pub(super) struct TreeWait {
	pub checkpoint: Uuid,
	/// When the tree was asked for; `None` when nobody did.
	pub since: Option<chrono::DateTime<Utc>>,
	/// Nobody asked for the tree yet, so the read must.
	unrequested: bool,
}

impl TreeWait {
	/// The retryable answer of the read that waits.
	pub(super) fn pending(&self) -> Error {
		let waited = self
			.since
			.and_then(|since| (Utc::now() - since).to_std().ok())
			.unwrap_or_default();
		Error::TaskPodCapacityPending(aidash_application::CapacityPending {
			reason: format!(
				"CHECKPOINT_TREE_PENDING: saved checkpoint {} is still being prepared for reading.",
				self.checkpoint
			),
			waited_seconds: waited.as_secs(),
		})
	}
}

/// The tree of the checkpoint a Layer without a volume restores.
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
		status @ (TreeStatus::NotRequested | TreeStatus::Pending | TreeStatus::QuotaBlocked) => {
			Stowed::Waiting(TreeWait {
				checkpoint: row.id,
				since: row.materialization_requested_at,
				unrequested: matches!(status, TreeStatus::NotRequested),
			})
		}
		TreeStatus::Failed(error) => Stowed::Failed(failed(layer.task_id, row.id, &error)),
	})
}

/// Ask for the tree a read waits for, in a short transaction of its own when
/// nobody did yet, then wake the Materializer. The caller holds no
/// transaction. A tree paused on a full Tenant is asked for again by
/// maintenance, not by every read.
pub(super) async fn request_stowed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	layer: Uuid,
	wait: &TreeWait,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("Checkpoint Tree request");
	if wait.unrequested {
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		request(&mut tx, layer, wait.checkpoint).await?;
		tx.commit().await?;
	}
	super::materialize::wake();
	Ok(())
}

/// Ask, in the caller's transaction, for the tree of the copy `layer`
/// restores. `None` when that tree is ready or will never be.
pub(super) async fn request_restored(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<Option<Uuid>> {
	let Stowed::Waiting(wait) = stowed(tx, layer).await? else {
		return Ok(None);
	};
	if wait.unrequested {
		request(tx, layer.id, wait.checkpoint).await?;
	}
	Ok(Some(wait.checkpoint))
}

/// The work files a Stowed Layer's ready tree reads as: the tree's upper laid
/// over the base the Layer has now, which a Rebase may have replaced since the
/// capture, and the patch that copy lacks over both, as the resumed Task will
/// see them. Reads blobs; the caller holds no transaction.
pub(super) async fn stowed_work(
	store: &Store,
	tenant: &str,
	tree: &ReadyTree,
	base: &SpaceBaseVersion,
	inherited: Option<&SpaceBaseVersion>,
	patch: Option<&LayerPatch>,
) -> Result<fold::Work> {
	crate::database::provider_io::require_no_transaction("Checkpoint Tree read");
	let draft = Draft::new(store, tenant).await?;
	let lower = draft.files(base).await?;
	let upper = read::upper_manifest(draft.blobs(), tenant, tree).await?;
	fold::effective_work(&draft, &lower, inherited, &upper, patch).await
}
