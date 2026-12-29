//! Incorporate newer Space and completed child versions only at Stint boundaries.
use super::{
	boot_patch::BootPatch,
	fold::{Files, Loaded, RestoreSource},
	materialize::read::{self, ReadyTree, TreeStatus},
	publication::{Draft, NewVersion, Staged, contended},
	*,
};
use crate::apps::execution::repositories::{
	blob_fencing::staging::Purpose, operations::pods::RunAuthority,
};
use crate::database::native::Transaction;
use aidash_application::{scratch::space_base::LayerPatch, tenancy::TenancyScope};
use aidash_domain::agent_result::{CompletionNotice, PodNotice};
use aidash_domain::scratch::fold::children::{ChildConflict, diff};
use aidash_domain::{
	capabilities::Digest,
	merge::{Resolution, merge_path},
	scratch::ScratchSpace,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn version(tx: &mut Transaction, id: Uuid) -> Result<SpaceBaseVersion> {
	SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::Conflict("Task Layer ancestor missing".into()))
}

/// How often a rebase is computed again after its inputs changed.
const REBASES: usize = 3;

/// Freeze pending results as clearable child leftovers on an unsuccessful ending.
pub(crate) async fn park_pending(
	tx: &mut dyn TransactionExecutor,
	task: &aidash_domain::Task,
) -> Result<()> {
	let (_, space) = Locked::thread_in(tx, task.thread_id).await?;
	locks::layers(tx, space, task.id, true).await?;
	if matches!(
		task.status,
		aidash_domain::TaskStatus::Cancelled
			| aidash_domain::TaskStatus::Failed
			| aidash_domain::TaskStatus::Abandoned
	) {
		retire_provisioning(tx, space, task.id).await?;
	}
	let parent = task.id;
	let children = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
		.to_owned();
	crate::database::native::query(
		&Query::update()
			.table("execution_task_layers")
			.value("result_parked", true)
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("task_id").in_subquery(children))
			.and_where(Expr::col("result_version_id").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}
fn pending_layers(space: Uuid, parent: Uuid) -> reinhardt::query::SelectStatement {
	let children = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
		.to_owned();
	Query::select()
		.column("id")
		.from("execution_task_layers")
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
		.and_where(Expr::col("task_id").in_subquery(children))
		.and_where(Expr::col("result_version_id").is_not_null())
		.and_where(Expr::col("result_parked").is_null())
		.to_owned()
}

/// First placement under Tool protection and later Stints need the whole
/// result set. Reserve it in order with NOWAIT before reading any snapshots.
pub(super) async fn pending(
	tx: &mut Transaction,
	space: Uuid,
	parent: Uuid,
) -> Result<Vec<TaskLayer>> {
	let ids = crate::database::lock_order::scalar_all::<Uuid>(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		pending_layers(space, parent)
			.order_by_expr(heartbeat::activity(), reinhardt::query::Order::Asc)
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
	)
	.await?;
	locks::fold_children(&mut **tx, &ids).await?;
	let mut result = Vec::new();
	for id in ids {
		if let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.pop()
		{
			if layer.result_version_id.is_none() || layer.result_parked == Some(true) {
				continue;
			}
			let sequence = completion_order(tx, &layer).await?;
			result.push((sequence, layer));
		}
	}
	result.sort_by_key(|(order, _)| *order);
	Ok(result.into_iter().map(|(_, layer)| layer).collect())
}

/// The results of `parent`'s children a running parent may take in now, and
/// the completed children whose own Fold has not settled. Results merge in
/// completion order and the last writer of a shared file wins, so an
/// unsettled child holds back every result that completed after it.
async fn ready(
	tx: &mut Transaction,
	space: Uuid,
	parent: Uuid,
) -> Result<(Vec<TaskLayer>, Vec<TaskLayer>)> {
	let mut waiting = pending(tx, space, parent).await?;
	let unfolded = fold::unfolded_children(tx, space, parent).await?;
	let mut first = None;
	for child in &unfolded {
		let order = completion_order(tx, child).await?;
		first = Some(first.map_or(order, |first| order.min(first)));
	}
	if let Some(first) = first {
		let mut taken = 0;
		for child in &waiting {
			if completion_order(tx, child).await? >= first {
				break;
			}
			taken += 1;
		}
		waiting.truncate(taken);
	}
	Ok((waiting, unfolded))
}

async fn completion_order(
	tx: &mut Transaction,
	layer: &TaskLayer,
) -> Result<crate::apps::execution::models::event_records::CompletionOrder> {
	crate::apps::execution::models::event_records::completion_order(
		&mut **tx,
		layer.id,
		layer.task_id,
		layer.completion_sequence,
	)
	.await
}

pub(super) async fn reconcile(
	draft: &mut Draft,
	base: &Files,
	incoming: &Files,
	current: &mut Files,
	shared_wins: bool,
	special: &BTreeSet<String>,
) -> Result<Vec<(String, String)>> {
	let mut conflicts = Vec::new();
	let paths: BTreeSet<_> = base
		.keys()
		.chain(incoming.keys())
		.filter(|p| base.get(*p) != incoming.get(*p))
		.collect();
	let mut paths: Vec<_> = paths.into_iter().collect();
	paths.sort_by_key(|p| incoming.contains_key(*p));
	for p in paths {
		let old = base.get(p).copied();
		let ours = incoming.get(p).copied();
		let theirs = current.get(p).copied();
		let lww = shared_wins
			&& (p.starts_with("shared/") || p.starts_with(".aidash/saved-plugin-data/"));
		if ours.is_some()
			&& (aidash_domain::scratch::fold::file_directory_conflict(current, p)
				|| special.contains("")
				|| special.contains(p)
				|| p.match_indices('/').any(|(i, _)| special.contains(&p[..i])))
		{
			conflicts.push((p.clone(), "file_directory".into()));
			continue;
		}
		let mut loaded = Loaded(BTreeMap::new());
		if !lww
			&& old != theirs
			&& ours != theirs
			&& let (Some(b), Some(o), Some(t)) = (old, ours, theirs)
		{
			for digest in [b, o, t] {
				loaded
					.0
					.insert(digest.to_string(), draft.read(digest, 2 << 30).await?);
			}
		}
		let result = if lww {
			Resolution::TakeOurs
		} else {
			merge_path(
				p,
				old.map(|d| d.to_string()).as_deref(),
				ours.map(|d| d.to_string()).as_deref(),
				theirs.map(|d| d.to_string()).as_deref(),
				None,
				&loaded,
			)?
		};
		match result {
			Resolution::TakeOurs => {
				if let Some(d) = ours {
					current.insert(p.clone(), d);
				} else {
					current.remove(p);
				}
			}
			Resolution::Merged(bytes) => {
				current.insert(p.clone(), draft.add(bytes));
			}
			Resolution::Conflict(c) => conflicts.push((
				p.clone(),
				serde_json::to_value(c.kind)?.as_str().unwrap().to_owned(),
			)),
			_ => {}
		}
	}
	Ok(conflicts)
}

/// The version that carries changes to a mounted upper.
#[derive(Clone, Debug)]
pub(super) struct NewPatch {
	version: NewVersion,
	/// What installing it writes: each path gets a file of its own, although
	/// the version holds equal contents once. Only the names that a resumed copy
	/// had for one file share it, and the size of that copy counts it.
	restore_bytes: i64,
}

/// The patch that carries `changes` to a mounted upper; `None` when there are
/// none.
async fn patch(
	outside: &mut aidash_application::OutsideTx,
	draft: &mut Draft,
	changes: BTreeMap<String, Option<Digest>>,
) -> Result<Option<NewPatch>> {
	if changes.is_empty() {
		return Ok(None);
	}
	patch_beyond(outside, draft, changes, &Files::new())
		.await
		.map(Some)
}

/// The patch that carries `changes` to a new volume. The files it finds in
/// `restored` are in the size of the copy that volume is made for already.
pub(super) async fn patch_beyond(
	outside: &mut aidash_application::OutsideTx,
	draft: &mut Draft,
	changes: BTreeMap<String, Option<Digest>>,
	restored: &Files,
) -> Result<NewPatch> {
	let written: Vec<Digest> = changes
		.iter()
		.filter(|(path, digest)| restored.get(*path) != digest.as_ref())
		.filter_map(|(_, digest)| *digest)
		.collect();
	let sizes = fold::blob_sizes(outside, draft, written.iter().copied().collect()).await?;
	let mut restore_bytes = 0u64;
	for digest in &written {
		let size = sizes
			.get(digest)
			.ok_or_else(|| Error::NotFound(format!("missing patch object {digest} size")))?;
		restore_bytes = restore_bytes.saturating_add(*size);
	}
	let paths: BTreeMap<_, _> = changes
		.iter()
		.map(|(p, d)| (p, d.map(|d| d.to_string())))
		.collect();
	let digest = draft.add(serde_json::to_vec(&paths)?);
	let mut manifest: Files = changes
		.into_values()
		.flatten()
		.map(|d| (format!("files/{d}"), d))
		.collect();
	manifest.insert("paths.json".into(), digest);
	Ok(NewPatch {
		version: draft.version(manifest)?,
		restore_bytes: i64::try_from(restore_bytes)
			.map_err(|_| Error::Invalid("patch size overflow".into()))?,
	})
}

/// Give `layer` a promoted patch to install before its next command, which
/// `resumes` a checkpoint when it gives back the files of that copy.
pub(super) async fn set_patch(
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	patch: &NewPatch,
	resumes: Option<Uuid>,
) -> Result<()> {
	let row = patch
		.version
		.record(tx, &layer.tenant, layer.scratch_space_id)
		.await?;
	layer.patch_version_id = Some(row.id);
	BootPatch::new(&row, patch.restore_bytes, resumes).save(layer)
}

/// A completed child's result and the base it was written over.
#[derive(Clone, Debug)]
pub(super) struct ChildInput {
	layer: Uuid,
	task: Uuid,
	before: SpaceBaseVersion,
	after: SpaceBaseVersion,
}

impl ChildInput {
	fn key(&self) -> (Uuid, Uuid, Uuid) {
		(self.layer, self.before.id, self.after.id)
	}
}

/// Whether both name the same results in the same completion order.
pub(super) fn same_children(a: &[ChildInput], b: &[ChildInput]) -> bool {
	a.iter()
		.map(ChildInput::key)
		.eq(b.iter().map(ChildInput::key))
}

/// The versions merging `pending` reads, from the database alone.
pub(super) async fn child_inputs(
	tx: &mut Transaction,
	pending: &[TaskLayer],
) -> Result<Vec<ChildInput>> {
	let mut inputs = Vec::with_capacity(pending.len());
	for child in pending {
		inputs.push(ChildInput {
			layer: child.id,
			task: child.task_id,
			before: version(tx, child.base_version_id).await?,
			after: version(
				tx,
				child.result_version_id.ok_or(Error::Internal(
					"a child Task Layer has no result version".into(),
				))?,
			)
			.await?,
		});
	}
	Ok(inputs)
}

/// What merging one child's result left to record when it is consumed.
#[derive(Clone, Debug)]
pub(super) struct ChildFold {
	layer: Uuid,
	/// The files the parent took, with the content the child gave them.
	folded: BTreeMap<String, String>,
	/// Paths the merge refused.
	conflicts: Vec<String>,
	/// The conflicts, told to the parent and the child.
	pub notice: Option<PodNotice>,
}

/// Lay each child's changes over `current` in completion order. Reads blobs
/// through `draft` and records nothing.
pub(super) async fn merge_children(
	draft: &mut Draft,
	children: &[ChildInput],
	current: &mut Files,
	special: &BTreeSet<String>,
) -> Result<(Vec<ChildFold>, Vec<ChildConflict>)> {
	let mut folds = Vec::with_capacity(children.len());
	let mut conflicted = Vec::new();
	for child in children {
		let before = draft.files(&child.before).await?;
		let incoming = draft.files(&child.after).await?;
		let conflicts = reconcile(draft, &before, &incoming, current, true, special).await?;
		let refused: BTreeSet<&str> = conflicts.iter().map(|(path, _)| path.as_str()).collect();
		let folded = incoming
			.iter()
			.filter(|(path, digest)| {
				before.get(*path) != Some(*digest) && !refused.contains(path.as_str())
			})
			.map(|(path, digest)| (path.clone(), digest.to_string()))
			.collect();
		let notice = (!conflicts.is_empty()).then(|| PodNotice::FoldConflicts {
			child: child.task,
			conflicts: conflicts
				.iter()
				.map(|(path, kind)| format!("{path} ({kind})"))
				.collect(),
		});
		folds.push(ChildFold {
			layer: child.layer,
			folded,
			conflicts: conflicts.iter().map(|(path, _)| path.clone()).collect(),
			notice,
		});
		conflicted.extend(conflicts.into_iter().map(|(path, kind)| ChildConflict {
			child: child.task,
			child_content: incoming.get(&path).copied(),
			parent_content: current.get(&path).copied(),
			path,
			kind,
		}));
	}
	Ok((folds, conflicted))
}

/// Consume merged results in the transaction that records what they became.
/// `pending` are the locked rows [`merge_children`] was given the versions of.
pub(super) async fn consume_children(
	tx: &mut Transaction,
	pending: Vec<TaskLayer>,
	folds: &[ChildFold],
	finishing: bool,
) -> Result<()> {
	for mut child in pending {
		let fold = folds
			.iter()
			.find(|fold| fold.layer == child.id)
			.ok_or(Error::TransactionPending)?;
		crate::apps::workspaces::repositories::lineage::outputs::record_folded_in(
			&mut **tx,
			&child.tenant,
			child.task_id,
			&fold.folded,
		)
		.await?;
		if let Some(notice) = &fold.notice {
			if !finishing
				&& let Some(receipt) = &mut child.cleanup_receipt
				&& let Some(paths) = receipt.0.as_object_mut()
			{
				for path in &fold.conflicts {
					paths.remove(path);
				}
			}
			// Append once, atomically with consuming the result.
			let key = Query::select()
				.column("completion_key")
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(child.task_id)))
				.to_owned();
			let thread = Query::select()
				.column("thread_id")
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(child.task_id)))
				.to_owned();
			crate::database::native::query(
				&Query::update()
					.table("messages")
					.value_expr(
						"completion",
						Expr::cust_with_values(
							"jsonb_set(completion, '{report}', \
							 COALESCE(completion -> 'report', '[]'::jsonb) || CAST(? AS jsonb))",
							[Expr::value(serde_json::to_string(&[
								CompletionNotice::Files(notice.clone()),
							])?)],
						),
					)
					.and_where(Expr::col("thread_id").in_subquery(thread))
					.and_where(Expr::col("idempotency_key").in_subquery(key))
					.and_where(Expr::col("completion").is_not_null())
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		if child.retained_version_id.is_none()
			&& TaskPod::objects()
				.filter(TaskPod::field_layer_id().eq(Some(child.id)))
				.limit(1)
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.is_empty()
		{
			TaskLayer::objects()
				.delete_with_executor(&mut **tx, child.id)
				.await
				.map_err(DbError::from)?;
			continue;
		}
		child.result_version_id = None;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &child)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}

/// Tool placement must acquire the child results and their dependents
/// before preparing the first Stint's Base from the saved snapshot.
pub(super) async fn pending_for(
	tx: &mut Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<Vec<TaskLayer>> {
	if inspection::task_info(&mut **tx, task, false)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(Vec::new());
	}
	Ok(ready(tx, space, task).await?.0)
}

/// Completed children laid over the lower a new Layer starts from.
#[derive(Clone, Debug)]
pub(super) struct First {
	/// The manifest digest of that lower.
	lower: String,
	children: Vec<ChildInput>,
	folds: Vec<ChildFold>,
	patch: Option<NewPatch>,
}

impl First {
	pub(super) fn matches(&self, lower: &SpaceBaseVersion, children: &[ChildInput]) -> bool {
		self.lower == lower.digest && same_children(&self.children, children)
	}
}

/// Merge `children` over `files`, the lower with manifest digest `lower`,
/// before the placement that records the Layer.
pub(super) async fn prepare_first(
	outside: &mut aidash_application::OutsideTx,
	draft: &mut Draft,
	lower: String,
	files: Files,
	children: Vec<ChildInput>,
) -> Result<First> {
	let mut view = files.clone();
	let (folds, _) = merge_children(draft, &children, &mut view, &BTreeSet::new()).await?;
	Ok(First {
		lower,
		children,
		folds,
		patch: patch(outside, draft, diff(&files, &view)).await?,
	})
}

/// Start `layer` with the merged children, in the placement transaction that
/// promoted `first`'s blobs.
pub(super) async fn apply_first(
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	first: &First,
	waiting: Vec<TaskLayer>,
) -> Result<()> {
	consume_children(tx, waiting, &first.folds, false).await?;
	let notices: Vec<_> = first
		.folds
		.iter()
		.filter_map(|f| f.notice.clone())
		.collect();
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(notices)?));
	if let Some(patch) = &first.patch {
		set_patch(tx, layer, patch, None).await?;
	}
	Ok(())
}

/// The Stint a worker opened, and the Run's authority under the worker's lease
/// and that Stint. Starting a Stint reads blobs, uploads and calls the Runner
/// with the lease released (ADR 0255 §4), so whatever such work records checks
/// all of it again ([`RunAuthority::hold`]).
#[derive(Clone, Debug)]
pub(crate) struct Claim {
	stint: Uuid,
	authority: RunAuthority,
}

impl Claim {
	/// `authority` as the worker holding the Run under `token` with `stint`
	/// open has it.
	pub(crate) fn new(authority: RunAuthority, token: Uuid, stint: Uuid) -> Self {
		Self {
			stint,
			authority: authority.leased(token, Some(stint)),
		}
	}

	/// What the Run's work is recorded under.
	pub(crate) fn authority(&self) -> &RunAuthority {
		&self.authority
	}
}

/// The wipe generation of the Scratch Space a Run may use now, which must be
/// `expected`, the one its Task Layer is in.
fn same_space(held: &ScratchSpace, expected: Uuid) -> Result<i64> {
	if held.id != expected {
		return Err(Error::Conflict(
			"SCRATCH_CONTEXT_CHANGED: the Run's Scratch Space changed".into(),
		));
	}
	Ok(held.wipe_generation)
}

/// Start `claim`'s Stint on the Layer of `task_id`, its Run's Task.
pub(crate) async fn start(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	claim: &Claim,
) -> Result<Vec<PodNotice>> {
	start_with(outside, store, task_id, tenant, claim.stint, Some(claim)).await
}

/// [`start`] for a Task no worker runs.
#[cfg(test)]
pub(super) async fn start_task(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	stint: Uuid,
) -> Result<Vec<PodNotice>> {
	start_with(outside, store, task_id, tenant, stint, None).await
}

/// Rebase `task_id`'s Layer at a Stint boundary. The first transaction plans
/// from the database alone, the blobs are read, merged and staged with no
/// transaction open, and the last one applies the result only while the
/// Layer, its generations, its checkpoint, the Space Base and the waiting
/// children are still the ones that were read, and `claim` still holds the Run
/// and its authority over the Scratch Space.
async fn start_with(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	stint: Uuid,
	claim: Option<&Claim>,
) -> Result<Vec<PodNotice>> {
	let mut rebased: Option<Rebased> = None;
	for _ in 0..=REBASES {
		let step = attempt(
			outside,
			store,
			task_id,
			tenant,
			stint,
			claim,
			rebased.as_ref(),
		)
		.await;
		let computed = rebased.take();
		let retry = computed.is_some();
		if let Some(staged) = computed.and_then(|rebased| rebased.staged) {
			staged.release().await;
		}
		match step {
			Ok(Step::Done(notices)) => return Ok(notices),
			Ok(Step::NoBase(space)) => {
				bases::ensure(outside, store, tenant, space).await?;
			}
			Ok(Step::Rebase(inputs)) => {
				rebased = Some(rebase(outside, store, tenant, *inputs).await?)
			}
			Err(error) if retry && contended(&error) => {}
			Err(error) => return Err(error),
		}
	}
	if let Some(staged) = rebased.and_then(|rebased| rebased.staged) {
		staged.release().await;
	}
	Err(Error::TransactionPending)
}

enum Step {
	/// The Stint may start with these notices.
	Done(Vec<PodNotice>),
	/// The Space has no base yet.
	NoBase(Uuid),
	/// The Layer rebases onto these inputs, or other ones than were computed.
	Rebase(Box<Inputs>),
}

/// What a rebase reads, as one transaction saw it.
struct Inputs {
	layer: Uuid,
	/// The incarnation the inputs were read from.
	generations: Generations,
	upper: Upper,
	/// The Layer's own base.
	lower: SpaceBaseVersion,
	/// The Space Base the Layer last took in, and the current one.
	old: SpaceBaseVersion,
	new: SpaceBaseVersion,
	inherited: Option<SpaceBaseVersion>,
	children: Vec<ChildInput>,
	/// What a Layer without a volume restores once nothing lies over its base.
	restore: Option<RestoreSource>,
	/// A Pod that never got ready may have written some of the patch the upper
	/// lacks to the volume.
	begun: bool,
}

/// The Layer's and its Pod's generations and the Space's wipe generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Generations {
	task: i64,
	/// `None` once no Pod is recorded.
	pod: Option<(Uuid, i64)>,
	wipe: Option<i64>,
}

enum Upper {
	/// The volume or its saved copy keeps the upper: a patch lies over it.
	Kept {
		tree: Box<ReadyTree>,
		uninstalled: Option<LayerPatch>,
	},
	/// No upper was kept: the Layer mounts its lowers and the whole patch.
	Unkept {
		patch: Option<SpaceBaseVersion>,
		/// That patch, when it gives back the files of a copy.
		resuming: Option<BootPatch>,
	},
}

impl Upper {
	fn same(&self, other: &Self) -> bool {
		match (self, other) {
			(
				Self::Kept { tree, uninstalled },
				Self::Kept {
					tree: other,
					uninstalled: installed,
				},
			) => {
				tree.checkpoint == other.checkpoint
					&& tree.upper_manifest.id == other.upper_manifest.id
					&& uninstalled == installed
			}
			(
				Self::Unkept { patch, resuming },
				Self::Unkept {
					patch: other,
					resuming: resumed,
				},
			) => patch.as_ref().map(|v| v.id) == other.as_ref().map(|v| v.id) && resuming == resumed,
			_ => false,
		}
	}
}

impl Inputs {
	fn same(&self, other: &Self) -> bool {
		self.layer == other.layer
			&& self.generations == other.generations
			&& self.upper.same(&other.upper)
			&& self.lower.id == other.lower.id
			&& self.old.id == other.old.id
			&& self.new.id == other.new.id
			&& self.inherited.as_ref().map(|v| v.id) == other.inherited.as_ref().map(|v| v.id)
			&& same_children(&self.children, &other.children)
			&& self.restore == other.restore
			&& self.begun == other.begun
	}
}

enum PatchChange {
	Keep,
	Clear,
	Set(NewPatch),
}

/// A computed rebase, valid for the inputs it was computed from.
struct Rebased {
	inputs: Inputs,
	/// The new lower; `None` leaves the Layer on its previous Space Base.
	lower: Option<NewVersion>,
	patch: PatchChange,
	folds: Vec<ChildFold>,
	notices: Vec<PodNotice>,
	/// The restore size of a Layer that kept no upper and has no volume.
	restore_bytes: Option<Option<i64>>,
	staged: Option<Staged>,
}

async fn attempt(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	stint: Uuid,
	claim: Option<&Claim>,
	rebased: Option<&Rebased>,
) -> Result<Step> {
	let scope = TenancyScope::tenant(tenant)?;
	let checks = match claim {
		Some(claim) => {
			claim
				.authority
				.preflight(outside, &store.control_pool, &scope)
				.await?
		}
		None => None,
	};
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	tx.origins = checks;
	let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(Step::Done(Vec::new()));
	};
	let held = match claim {
		Some(claim) => Some(claim.authority.hold(&mut tx).await?),
		None => None,
	};
	if inspection::task_info(&mut **tx, task_id, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(Step::Done(Vec::new()));
	}
	let space = layer.scratch_space_id;
	let wipe = held.map(|held| same_space(&held, space)).transpose()?;
	if let Some(staged) = rebased.and_then(|rebased| rebased.staged.as_ref()) {
		staged.lock(&mut tx).await?;
	}
	locks::space(&mut **tx, tenant, space)
		.await
		.map_err(|error| match error {
			Error::TransactionPending => {
				// The advisory try-lock returned false. Like NOWAIT on the Layer,
				// retry the Stint, without parking an unsent Tool placement.
				use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
				Error::Framework(
					DatabaseError::new(
						DatabaseErrorKind::Transaction,
						"Space capacity ledger is locked",
					)
					.with_code("55P03")
					.into(),
				)
			}
			other => other,
		})?;
	locks::layers(&mut **tx, space, task_id, true).await?;
	let mut locked = Locked::space(tx, tenant, space).await?;
	let step = start_locked(&mut locked, space, &layer, stint, wipe, rebased).await?;
	if matches!(step, Step::Done(_)) {
		locked.commit().await?;
		wake_checkpoint_work();
	}
	Ok(step)
}

async fn start_locked(
	locked: &mut Locked<'_>,
	space: Uuid,
	expected: &TaskLayer,
	stint: Uuid,
	wipe: Option<i64>,
	rebased: Option<&Rebased>,
) -> Result<Step> {
	let tx = locked.tx();
	let pod: Option<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("layer_id").eq(Expr::value(expected.id)))
			.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(expected.task_id)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?
	.pop();
	let mut layer: TaskLayer = crate::database::lock_order::queries::query_optional_model(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		vec![crate::database::lock_order::LockKey::Uuid(expected.id)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(expected.id)))
			.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(expected.task_id)))
			.and_where(reinhardt::query::Expr::col("task_generation").eq(expected.task_generation))
			.to_owned(),
	)
	.await?
	.ok_or(Error::TransactionPending)?;
	if layer.last_stint_id == Some(stint) {
		return notices(&layer).map(Step::Done);
	}
	if pod.is_none() && layer.has_volume {
		return Ok(Step::Done(Vec::new()));
	}
	let Some(current) = bases::current_version(&mut **tx, space).await? else {
		return Ok(Step::NoBase(space));
	};
	let ancestor = SpaceAncestor::current(tx, &current).await?;
	let previous = SpaceAncestor::of(&layer).id;
	if current.id == previous {
		// Folds may have brought the same files back since. The lowers stay as they
		// are, but what the Task left alone now is what the last of them published.
		layer.space_ancestor_seq = ancestor.seq;
	}
	let (waiting, unfolded) = ready(tx, space, layer.task_id).await?;
	let mut notices = if layer.last_stint_id.is_none() {
		notices(&layer)?
	} else {
		Vec::new()
	};
	for child in unfolded {
		notices.push(PodNotice::ChildPreparing {
			child: child.task_id,
		});
	}
	notices.extend(
		fold::take_failed_children(tx, layer.task_id)
			.await?
			.into_iter()
			.map(fold::withheld_child),
	);
	if current.id != previous || !waiting.is_empty() {
		match observe(tx, &layer, pod.as_ref()).await? {
			Observed::Pinned(notice) => notices.push(notice),
			Observed::Upper(upper) => {
				let inherited = match layer.inherited_version_id {
					Some(id) => Some(version(tx, id).await?),
					None => None,
				};
				let restore = if matches!(upper, Upper::Unkept { .. }) && !layer.has_volume {
					Some(fold::restore_source(tx, &layer).await?)
				} else {
					None
				};
				let begun = layer.has_volume
					&& BootPatch::of(&layer)?.is_some_and(|patch| !patch.installed);
				let inputs = Inputs {
					layer: layer.id,
					generations: Generations {
						task: layer.task_generation,
						pod: pod.as_ref().map(|pod| (pod.id, pod.generation)),
						wipe,
					},
					upper,
					lower: version(tx, layer.base_version_id).await?,
					old: version(tx, previous).await?,
					new: current,
					inherited,
					children: child_inputs(tx, &waiting).await?,
					restore,
					begun,
				};
				let Some(rebased) = rebased.filter(|rebased| rebased.inputs.same(&inputs)) else {
					return Ok(Step::Rebase(Box::new(inputs)));
				};
				apply(tx, &mut layer, ancestor, waiting, rebased).await?;
				notices.extend(rebased.notices.iter().cloned());
			}
		}
	}
	layer.last_stint_id = Some(stint);
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(&notices)?));
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	bases::collect_versions(&mut **tx, space).await?;
	Ok(Step::Done(notices))
}

enum Observed {
	Upper(Upper),
	/// The upper cannot be read now: the Layer stays on its Space Base.
	Pinned(PodNotice),
}

/// Where a rebase reads the Layer's upper. An upper that must first be saved
/// or prepared is asked for once, and the Layer stays pinned until a later
/// Stint finds it (ADR 0219 D5, ADR 0255 §3c).
async fn observe(
	tx: &mut Transaction,
	layer: &TaskLayer,
	pod: Option<&TaskPod>,
) -> Result<Observed> {
	if layer.has_volume && pod.is_some_and(live) {
		lifecycle::apply(tx, layer.id, &Event::IdleStop, Utc::now()).await?;
		inherit::request_copy(tx, layer).await?;
		return Ok(Observed::Pinned(PodNotice::RunnerPin));
	}
	let resuming = BootPatch::of(layer)?.filter(|patch| patch.resumes.is_some());
	let made_from = resuming.as_ref().and_then(|patch| patch.resumes);
	let saved = if layer.discarded {
		None
	} else {
		// The volume may hold more than the copy it was made from.
		inherit::choose(tx, None, layer)
			.await?
			.filter(|copy| !layer.has_volume || made_from != Some(copy.id))
	};
	if let Some(checkpoint) = saved {
		let status = read::tree_of(&mut **tx, checkpoint.id)
			.await?
			.ok_or(Error::TransactionPending)?;
		return Ok(match status {
			TreeStatus::Ready(tree) => Observed::Upper(Upper::Kept {
				uninstalled: boot_patch::uninstalled(layer, &tree)?,
				tree: Box::new(tree),
			}),
			TreeStatus::NotRequested => {
				inherit::request(tx, layer.id, checkpoint.id).await?;
				Observed::Pinned(PodNotice::TreePin)
			}
			TreeStatus::Pending | TreeStatus::QuotaBlocked => Observed::Pinned(PodNotice::TreePin),
			// Asking again would fail the same way; a newer checkpoint is
			// independent of this one.
			TreeStatus::Failed(error) => Observed::Pinned(PodNotice::CheckpointUnreadable {
				error: format!("{}: {}", error.kind.as_str(), error.detail),
			}),
		});
	}
	if layer.has_volume && layer.claim_uid.is_some() {
		inherit::request_copy(tx, layer).await?;
		return Ok(Observed::Pinned(PodNotice::RunnerPin));
	}
	let patch = match layer.patch_version_id {
		Some(id) => Some(version(tx, id).await?),
		None => None,
	};
	Ok(Observed::Upper(Upper::Unkept { patch, resuming }))
}

/// Merge the new Space Base and the children outside any transaction and
/// stage what that adds.
async fn rebase(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	inputs: Inputs,
) -> Result<Rebased> {
	let mut draft = Draft::new(store, tenant).await?;
	let lower = draft.files(&inputs.lower).await?;
	// `kept` is what the next incarnation finds without a new patch: an
	// uninstalled patch is not in the upper, so a new one must carry it.
	let (observed, kept, special) = match &inputs.upper {
		Upper::Kept { tree, uninstalled } => {
			let upper = read::upper_manifest(draft.blobs(), tenant, tree).await?;
			let work = fold::effective_work(
				&draft,
				&lower,
				inputs.inherited.as_ref(),
				&upper,
				uninstalled.as_ref(),
			)
			.await?;
			(work.files, Some((work.kept, work.patched)), work.special)
		}
		Upper::Unkept { patch, .. } => {
			let (work, special) = fold::recovered_work(
				&draft,
				lower.clone(),
				patch.as_ref(),
				inputs.inherited.as_ref(),
			)
			.await?;
			(work, None, special)
		}
	};
	// A patch that takes the place of one a Pod began to write, or of one that
	// gives back a copy, writes each path of it: nothing else would undo what
	// is on the volume or in that copy.
	let again: BTreeSet<String> = match &inputs.upper {
		Upper::Kept {
			uninstalled: Some(patch),
			..
		} if inputs.begun => fold::uninstalled_changes(&draft, patch).await?,
		Upper::Unkept {
			patch: Some(patch),
			resuming,
		} if inputs.begun || resuming.is_some() => fold::patch_changes(&draft, patch).await?,
		_ => BTreeMap::new(),
	}
	.into_keys()
	.collect();
	let changed = |from: &Files, next: &Files| {
		let mut changes = diff(from, next);
		for path in &again {
			changes
				.entry(path.clone())
				.or_insert_with(|| next.get(path).copied());
		}
		changes
	};
	let old = draft.files(&inputs.old).await?;
	let new = draft.files(&inputs.new).await?;
	let mut notices = Vec::new();
	let mut next_lower = lower.clone();
	let mut next = observed.clone();
	let lower_conflicts =
		reconcile(&mut draft, &old, &new, &mut next_lower, false, &special).await?;
	let conflicts = reconcile(&mut draft, &old, &new, &mut next, false, &special).await?;
	let rebased_lower = if !lower_conflicts.is_empty() || !conflicts.is_empty() {
		let paths: BTreeSet<_> = lower_conflicts.into_iter().chain(conflicts).collect();
		notices.push(PodNotice::RebaseConflicts {
			paths: paths
				.into_iter()
				.map(|(path, kind)| format!("{path} ({kind})"))
				.collect(),
		});
		next = observed.clone();
		next_lower = lower.clone();
		None
	} else {
		Some(draft.version(next_lower.clone())?)
	};
	let (folds, _) = merge_children(&mut draft, &inputs.children, &mut next, &special).await?;
	notices.extend(folds.iter().filter_map(|fold| fold.notice.clone()));
	let mut restore_bytes = None;
	let patch = if let Some((kept, patched)) = kept {
		// The Pod is stopped here: a live one would have
		// pinned the Layer. Its next incarnation mounts the new lowers
		// over the upper its volume or saved copy keeps.
		let mut projected = next_lower;
		for (p, d) in diff(&lower, &kept) {
			if let Some(d) = d {
				projected.insert(p, d);
			} else {
				projected.remove(&p);
			}
		}
		match patch(outside, &mut draft, changed(&projected, &next)).await? {
			Some(patch) => PatchChange::Set(patch),
			// The new lower already shows what the old patch changed;
			// installing that patch later would undo a newer base.
			None if patched => PatchChange::Clear,
			None => PatchChange::Keep,
		}
	} else {
		let changes = changed(&next_lower, &next);
		if let Some(source) = &inputs.restore {
			restore_bytes = Some(
				fold::restore_bytes(
					outside,
					&draft,
					source,
					&next_lower,
					inputs.inherited.as_ref(),
					&changes,
				)
				.await?,
			);
		}
		match &inputs.upper {
			Upper::Unkept {
				resuming: Some(given),
				..
			} => {
				let mut patch = patch_beyond(outside, &mut draft, changes, &observed).await?;
				patch.restore_bytes = patch.restore_bytes.saturating_add(given.restore_bytes()?);
				PatchChange::Set(patch)
			}
			_ => patch(outside, &mut draft, changes)
				.await?
				.map_or(PatchChange::Clear, PatchChange::Set),
		}
	};
	let staged = if draft.is_empty() {
		None
	} else {
		// Every other file the new versions name belongs to a version the
		// inputs name, and those are the same rows when this is applied.
		Some(
			draft
				.stage(
					Purpose::StintRebase,
					BTreeSet::new(),
					"a rebased file is not stored",
				)
				.await?,
		)
	};
	Ok(Rebased {
		inputs,
		lower: rebased_lower,
		patch,
		folds,
		notices,
		restore_bytes,
		staged,
	})
}

/// Record a computed rebase onto `ancestor` whose inputs still hold.
async fn apply(
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	ancestor: SpaceAncestor,
	waiting: Vec<TaskLayer>,
	rebased: &Rebased,
) -> Result<()> {
	if let Some(staged) = &rebased.staged {
		staged.promote(tx).await?;
	}
	if let Some(lower) = &rebased.lower {
		layer.space_ancestor_id = Some(ancestor.id);
		layer.space_ancestor_seq = ancestor.seq;
		layer.base_version_id = lower
			.record(tx, &layer.tenant, layer.scratch_space_id)
			.await?
			.id;
	}
	match &rebased.patch {
		PatchChange::Keep => {}
		PatchChange::Clear => {
			layer.patch_version_id = None;
			layer.boot_patch = None;
		}
		PatchChange::Set(patch) => {
			let resumes = match &rebased.inputs.upper {
				Upper::Unkept { resuming, .. } => resuming.as_ref().and_then(|patch| patch.resumes),
				Upper::Kept { .. } => None,
			};
			set_patch(tx, layer, patch, resumes).await?
		}
	}
	if let Some(bytes) = rebased.restore_bytes {
		layer.restore_bytes = bytes;
	}
	consume_children(tx, waiting, &rebased.folds, false).await
}

fn notices(layer: &TaskLayer) -> Result<Vec<PodNotice>> {
	layer
		.stint_notices
		.as_ref()
		.map(|v| serde_json::from_value(v.0.clone()).map_err(Into::into))
		.unwrap_or_else(|| Ok(Vec::new()))
}

/// A child freezes its parent's view on admission, even if its first tool never opens a Pod.
/// A committed patch must be installed before a second Stint or a completion snapshot. One that
/// only gives back a copy waits for the next command: until then that copy shows the same files.
pub(crate) async fn needs_mount(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	first: bool,
) -> Result<bool> {
	if store.capabilities.0.runner.is_none() {
		return Ok(false);
	}
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(layer) = layer {
		return Ok(
			BootPatch::of(&layer)?.is_some_and(|patch| !patch.installed && patch.resumes.is_none())
		);
	}
	if !first {
		return Ok(false);
	}
	let is_child = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("parent_id").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.is_some();
	if is_child {
		return Ok(true);
	}
	// This is only a hint before placement. The Stint transaction will
	// acquire and re-read the children if it actually needs to rebase.
	crate::database::native::query_scalar::<bool>(
		&Query::select()
			.expr(Expr::exists(pending_layers(space, task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await
}

/// Record that the Runner staged `placement` for a Stint: its patch is
/// installed. Staging ran with the Run's lease released, so this holds only
/// for the placement and the patch that were staged, while `claim` still
/// holds the Run and its authority over the Scratch Space (ADR 0255 §4).
pub(crate) async fn mounted(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	placement: &TaskPlacement,
	claim: Option<&Claim>,
) -> Result<()> {
	let fence = placement.fence;
	let scope = TenancyScope::tenant(tenant)?;
	let checks = match claim {
		Some(claim) => {
			claim
				.authority
				.preflight(outside, &store.control_pool, &scope)
				.await?
		}
		None => None,
	};
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	tx.origins = checks;
	if let Some(claim) = claim {
		let held = claim.authority.hold(&mut tx).await?;
		same_space(&held, placement.scratch_space_id)?;
	}
	lock_generation(&mut **tx, tenant, fence).await?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(fence.pod_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Internal("a mounted Task Pod is missing".into()))?;
	if !matches!(
		PodState::parse(&pod.state),
		Some(PodState::Provisioning | PodState::Running)
	) {
		return Err(Error::Conflict("stale Task Pod generation".into()));
	}
	let mut layer = TaskLayer::objects()
		.filter(
			TaskLayer::field_id().eq(pod
				.layer_id
				.ok_or(Error::Internal("a Task Pod has no Task Layer".into()))?),
		)
		.filter(TaskLayer::field_task_id().eq(fence.task_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Internal("a Task Layer is missing".into()))?;
	if let Some(current) = BootPatch::of(&layer)? {
		if layer.id != placement.layer_id || placement.patch.as_ref() != Some(&current.patch) {
			return Err(Error::Conflict("stale Task Layer patch".into()));
		}
		boot_patch::mark(&mut layer, true)?;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	tx.commit().await?;
	Ok(())
}
