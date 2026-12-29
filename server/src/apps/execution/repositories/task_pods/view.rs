//! Scratch Space reads from the Space Base, a live Task Layer, or its saved
//! tree after release (#1384 decisions 2 to 4 and 6).
//!
//! A saved tree is read in two passes (ADR 0255 §4). Under the Run's
//! authority the first decides what to read, from the database alone, and
//! hands it to the transaction's owner as [`Read`]; the owner runs it with
//! its transaction released, where manifests and file contents are read or
//! a live Pod's Runner is called, and calls again with the [`Drawn`] answer.
//! The second pass returns that answer once the authority may still use the
//! Scratch Space and still sees the same tree.
use super::*;
use crate::apps::execution::repositories::operations::pods::{OutsideDone, OutsideWork};
use aidash_application::{
	capabilities::{
		files::{ScratchQuery, scratch_access_denied},
		pod::version::{StoredFile, StoredTree},
	},
	ports::capabilities::{
		execution_pod::ExecutionPodSettings, files::ScratchSource, pod_operations::PodContext,
	},
	scratch::space_base::LayerPatch,
	tenancy::TenancyScope,
};
use aidash_domain::agent_result::Notify;
use aidash_domain::goal::evidence::{ChangedPath, PathChangeKind};
use aidash_domain::{RunMetadata, capabilities::Digest};
use materialize::read::ReadyTree;
use reinhardt::query::{
	Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};

/// The most other Tasks a Space Base read lists as holding unfolded work.
const UNFOLDED: usize = 10;

/// What a Scratch Space read asks for, and what the owner of its authority
/// transaction drew for it when this is its second pass.
#[derive(Clone, Copy)]
pub(crate) struct Asked<'a> {
	pub(crate) query: &'a ScratchQuery,
	/// The Scratch Space's wipe generation this pass sees.
	pub(crate) wipe_generation: i64,
	pub(crate) drawn: Option<&'a OutsideDone>,
}

/// Where `run`'s Scratch Space read goes. `named` is the Card number or Task id
/// the call gave. A Task the Run may not read is answered as one that does not
/// exist (#1271 decision 8). `drawn` is what the owner of `access`'s
/// transaction drew for the read this call asked for before. Both passes check
/// that the Run may still use its Scratch Space, as placing its Pod does.
pub(crate) async fn scratch_source(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &RunMetadata,
	named: Option<&str>,
	query: &ScratchQuery,
	drawn: Option<&OutsideDone>,
) -> aidash_application::Result<ScratchSource> {
	let Some((space, wipe_generation)) =
		crate::apps::execution::repositories::operations::pods::readable_space(
			store,
			access,
			run,
			scratch_access_denied,
		)
		.await?
	else {
		return Ok(ScratchSource::Own);
	};
	let asked = Asked {
		query,
		wipe_generation,
		drawn,
	};
	let other = match named {
		Some(name) => {
			let target = resolve(access, space, run, name).await?;
			(target != run.task_id).then_some((target, name))
		}
		None => None,
	};
	let Some((target, named)) = other else {
		if let Some(layer) = task_layer(&mut **access.tx, space, run.task_id).await? {
			if !layer.has_volume || layer.discarded {
				return saved_layer(access, &layer, asked).await;
			}
			return Ok(ScratchSource::Own);
		}
		let tenant = access.identity.tenant.clone();
		let version = bases::current_version(&mut **access.tx, space).await?;
		let unfolded = unfolded(access, space, run).await?;
		let read = |named: &Named| {
			json!({
				"source": "space_base",
				"version": named.version,
				"note": "You have no Task Layer yet, so this is the Space Base: the work completed Tasks Folded. Work other Tasks have not Folded is not here; read it with task.",
			})
		};
		let source = version.map_or(Source::Nothing, Source::Version);
		let key = json!({"space_base": source.key()});
		let plan = Read::new(tenant, space, key, source, asked);
		return answer(plan, asked, read, unfolded);
	};
	let thread = task_thread(&mut **access.tx, target)
		.await?
		.ok_or_else(|| missing(named))?;
	if !access.allowed(thread, "thread.read").await? {
		return Err(missing(named).into());
	}
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(target)))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(|e| crate::Error::from(DbError::from(e)))?
		.pop();
	if let Some(pod) = &pod
		&& matches!(pod.state.as_str(), "running" | "provisioning")
	{
		let context = crate::apps::execution::repositories::operations::pods::inspection_context(
			store, access, run, target,
		)
		.await?;
		// The Runner is asked with the Run's transaction released too, and
		// its answer counts only while the Pod is the one it was asked of.
		let key = json!({"live": context.runtime.execution_fence()});
		let tenant = access.identity.tenant.clone();
		let plan = Read::new(tenant, space, key, Source::Live(Box::new(context)), asked);
		return answer(
			plan,
			asked,
			|_| json!({"source": "task_layer", "task": target, "live": true}),
			Vec::new(),
		);
	}
	let Some(layer) = task_layer(&mut **access.tx, space, target).await? else {
		return Err(Error::NotFound(format!(
			"Task {target} has no Task Layer in this Scratch Space; it has written nothing here."
		))
		.into());
	};
	saved_layer(access, &layer, asked).await
}

/// The read of `layer`'s saved tree, for a Task that is not running it.
pub(super) async fn saved_layer(
	access: &mut crate::authorization::access::Access,
	layer: &TaskLayer,
	asked: Asked<'_>,
) -> aidash_application::Result<ScratchSource> {
	let tenant = access.identity.tenant.clone();
	let target = layer.task_id;
	let space = layer.scratch_space_id;
	// A person discarded a Layer that could not be saved: no copy exists. A
	// discarded missing volume still reads what preservation kept (#1710).
	if let (false, Some(at), Some(by)) = (
		layer.lost,
		layer.discarded_at,
		layer.discarded_by.as_deref(),
	) {
		let notice = unsaved::discarded_notice(target, by, at).notice().render();
		return Err(Error::NotFound(notice).into());
	}
	// A stopped or released Layer is read from its last saved tree; one that
	// never saved anything shows what it started from. A Stowed Layer reads
	// the tree of the checkpoint its restore selected over the lowers it has
	// now, as resume mounts them: a Rebase may have replaced its base since
	// the capture.
	let notice = inspection::reason(layer);
	let source = if let Some(reason) = notice {
		Source::Inspected {
			layer: Box::new(layer.clone()),
			reason,
		}
	} else if layer.state == LayerState::Stowed.as_str() && layer.restore.is_some() {
		match inherit::stowed(access.tx.native_mut(), layer).await? {
			inherit::Stowed::Ready(tree) => {
				let tx = access.tx.native_mut();
				let inherited = match layer.inherited_version_id {
					Some(id) => Some(stint::version(tx, id).await?),
					None => None,
				};
				Source::Stowed(Box::new(StowedTree {
					patch: boot_patch::uninstalled(layer, &tree)?,
					tree,
					base: stint::version(tx, layer.base_version_id).await?,
					inherited,
					patch_version: layer.patch_version_id,
				}))
			}
			inherit::Stowed::Waiting(wait) => Source::Request {
				layer: layer.id,
				wait,
			},
			inherit::Stowed::Failed(error) => return Err(error.into()),
			inherit::Stowed::Unsaved => Source::Recovered(Box::new(layer.clone())),
		}
	} else if let Some(id) = whole(layer) {
		Source::Version(stint::version(access.tx.native_mut(), id).await?)
	} else {
		Source::Recovered(Box::new(layer.clone()))
	};
	let key = json!({
		"layer": layer.id,
		"state": layer.state,
		"has_volume": layer.has_volume,
		"lost": layer.lost,
		"discarded": layer.discarded,
		"restore": layer.restore,
		"base": layer.base_version_id,
		"patch": layer.patch_version_id,
		"inherited": layer.inherited_version_id,
		"result": layer.result_version_id,
		"retained": layer.retained_version_id,
		"stint": layer.last_stint_id,
		"boot_patch": layer.boot_patch,
		"source": source.key(),
	});
	let read = |named: &Named| {
		json!({
			"source": "task_layer",
			"task": target,
			"live": false,
			"released": !layer.has_volume,
			"as_of": layer.last_active_at,
			"version": named.version,
			"composed_of": named.composed_of,
			"volume_status": inspection::volume_status(layer),
			"volume_reason": notice,
			"readable_version": true,
			"note": notice.map_or_else(|| "This Task's Pod is not running, so this is its last saved tree.".to_owned(),
				|reason| format!("{reason} This earlier saved tree may lack final changes.")),
		})
	};
	let plan = Read::new(tenant, space, key, source, asked);
	answer(plan, asked, read, Vec::new())
}

/// A saved tree a Scratch Space read needs, for the owner of the read's
/// authority transaction to draw with that transaction released.
pub(crate) struct Read {
	tenant: String,
	space: Uuid,
	/// What the authority saw; the read made again must see the same.
	key: String,
	source: Source,
	query: ScratchQuery,
}

/// What names the files a read answered from.
#[derive(Clone, Debug, Default)]
struct Named {
	/// The one recorded version that holds exactly these files.
	version: Option<Uuid>,
	/// The recorded parts the files were laid together from when no single
	/// version holds them.
	composed_of: Option<Value>,
}

impl Named {
	fn version(id: Uuid) -> Self {
		Self {
			version: Some(id),
			composed_of: None,
		}
	}
}

/// A Stowed Layer's ready Checkpoint Tree and what its next mount lays under
/// and over the tree's upper.
struct StowedTree {
	tree: ReadyTree,
	base: SpaceBaseVersion,
	inherited: Option<SpaceBaseVersion>,
	patch: Option<LayerPatch>,
	patch_version: Option<Uuid>,
}

enum Source {
	/// A Space without a base yet: an empty tree.
	Nothing,
	/// The running Pod of another Task, asked through its Runner.
	Live(Box<PodContext>),
	/// A recorded version: the Space Base, or a Layer's kept result.
	Version(SpaceBaseVersion),
	/// A stopped Layer's newest saved tree that is still readable.
	Inspected {
		layer: Box<TaskLayer>,
		reason: &'static str,
	},
	/// A released Layer's last verified tree: a kept result, or its base with
	/// its saved patch over it.
	Recovered(Box<TaskLayer>),
	Stowed(Box<StowedTree>),
	/// A Stowed Layer whose tree is not built yet: ask for it.
	Request {
		layer: Uuid,
		wait: inherit::TreeWait,
	},
}

impl Source {
	fn key(&self) -> Value {
		match self {
			Self::Nothing | Self::Live(_) => Value::Null,
			Self::Version(version) => json!({"version": version.id}),
			Self::Inspected { .. } => json!("inspected"),
			Self::Recovered(_) => json!("recovered"),
			Self::Stowed(stowed) => json!({
				"checkpoint": stowed.tree.checkpoint,
				"work": stowed.tree.effective_work.id,
				"upper": stowed.tree.upper_manifest.id,
				"patch": stowed.patch,
			}),
			Self::Request { wait, .. } => json!({"requested": wait.checkpoint}),
		}
	}
}

impl std::fmt::Debug for Read {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Read")
			.field("space", &self.space)
			.field("key", &self.key)
			.finish_non_exhaustive()
	}
}

/// What drawing a [`Read`] gave the read made again.
#[derive(Clone)]
pub(crate) struct Drawn {
	key: String,
	outcome: Outcome,
}

#[derive(Clone)]
enum Outcome {
	/// The answer to the query.
	Answer { named: Named, value: Value },
	/// The Stowed Layer's tree was asked for.
	Requested(inherit::TreeWait),
}

impl Read {
	fn new(tenant: String, space: Uuid, key: Value, source: Source, asked: Asked<'_>) -> Self {
		Self {
			tenant,
			space,
			key: json!([asked.wipe_generation, key]).to_string(),
			source,
			query: asked.query.clone(),
		}
	}

	/// Answer the query, with no transaction of the calling task open:
	/// manifests and file contents are read here, and any database work runs
	/// in short transactions of its own.
	pub(crate) async fn run(
		self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<Drawn> {
		crate::database::provider_io::require_no_transaction("Scratch Space saved tree read");
		let tenant = self.tenant.as_str();
		let (named, files) = match self.source {
			Source::Nothing => (Named::default(), BTreeMap::new()),
			Source::Live(context) => {
				return Ok(Drawn {
					key: self.key,
					outcome: Outcome::Answer {
						named: Named::default(),
						value: self.query.run(outside, &context).await?,
					},
				});
			}
			Source::Version(version) => files_of(store, tenant, &version).await?,
			Source::Inspected { layer, reason } => {
				let mut tx = store
					.control_pool
					.begin_with(outside, &TenancyScope::tenant(tenant)?)
					.await?;
				let version = inspection::readable(&mut **tx, &layer).await?;
				let tree = match &version {
					Some(version)
						if Some(version.id) == layer.retained_version_id
							&& fold::final_children::archived(&layer) =>
					{
						Some(SavedTree::archived(&mut tx, &layer, version.clone()).await?)
					}
					_ => None,
				};
				tx.commit().await?;
				let version = version.ok_or_else(|| {
					Error::NotFound(format!(
						"{reason} No saved tree is readable for Task {}.",
						layer.task_id
					))
				})?;
				match tree {
					Some(tree) => (tree.names(), tree.draw(store).await?.0),
					None => files_of(store, tenant, &version).await?,
				}
			}
			Source::Recovered(layer) => {
				let mut tx = store
					.control_pool
					.begin_with(outside, &TenancyScope::tenant(tenant)?)
					.await?;
				let tree = SavedTree::of(&mut tx, &layer).await?;
				tx.commit().await?;
				(tree.names(), tree.draw(store).await?.0)
			}
			Source::Stowed(stowed) => {
				let StowedTree {
					tree,
					base,
					inherited,
					patch,
					patch_version,
				} = *stowed;
				let work = inherit::stowed_work(
					store,
					tenant,
					&tree,
					&base,
					inherited.as_ref(),
					patch.as_ref(),
				)
				.await?;
				let named = if work.patched || tree.captured_base != Some(base.id) {
					Named {
						version: None,
						composed_of: Some(json!({
							"base": base.id,
							"checkpoint": tree.checkpoint,
							"upper": tree.upper_manifest.id,
							"patch": patch_version.filter(|_| work.patched),
						})),
					}
				} else {
					Named::version(tree.effective_work.id)
				};
				(named, work.files)
			}
			Source::Request { layer, wait } => {
				inherit::request_stowed(outside, store, tenant, layer, &wait).await?;
				return Ok(Drawn {
					key: self.key,
					outcome: Outcome::Requested(wait),
				});
			}
		};
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		let files = sized(&mut **tx, tenant, files).await?;
		tx.commit().await?;
		let context = stored(store, tenant, self.space, files).await?;
		Ok(Drawn {
			key: self.key,
			outcome: Outcome::Answer {
				named,
				value: self.query.run(outside, &context).await?,
			},
		})
	}
}

async fn files_of(
	store: &Store,
	tenant: &str,
	version: &SpaceBaseVersion,
) -> Result<(Named, fold::Files)> {
	Ok((
		Named::version(version.id),
		fold::load_base(
			store,
			tenant,
			&version.digest,
			version.manifest_bytes as u64,
		)
		.await?,
	))
}

/// The first pass hands `plan` to the owner of `access`'s transaction. The
/// second, with what that drew, answers once the authority still sees the
/// same tree: a tree still being built is a wait the Run retries, distinct
/// from a terminal failure.
fn answer(
	plan: Read,
	asked: Asked<'_>,
	read: impl FnOnce(&Named) -> Value,
	unfolded: Vec<Value>,
) -> aidash_application::Result<ScratchSource> {
	let Some(OutsideDone::Read(drawn)) = asked.drawn else {
		return Err(
			crate::Error::OutsideTransaction(crate::error::HandedBack::new(OutsideWork::Read(
				Box::new(plan),
			)))
			.into(),
		);
	};
	if drawn.key != plan.key {
		return Err(Error::Conflict(
			"SCRATCH_CONTEXT_CHANGED: the saved tree changed while it was read. Read it again."
				.into(),
		)
		.into());
	}
	match &drawn.outcome {
		Outcome::Requested(wait) => Err(wait.pending().into()),
		Outcome::Answer { named, value } => Ok(ScratchSource::Elsewhere {
			value: value.clone(),
			read: read(named),
			unfolded,
		}),
	}
}

fn missing(named: &str) -> Error {
	Error::NotFound(format!("Task {named} is unavailable."))
}

async fn task_layer(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	task: Uuid,
) -> Result<Option<TaskLayer>> {
	Ok(TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop())
}

async fn task_thread(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<Option<Uuid>> {
	crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("thread_id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

// A Card owns its direct team, planned Threads and their workers.
fn card_tree(root: Uuid) -> reinhardt::query::SimpleExpr {
	Expr::col(("threads", "card_thread_id"))
		.eq(Expr::value(root))
		.or(Expr::col(("threads", "id")).eq(Expr::value(root)))
		.or(Expr::col(("threads", "card_thread_id")).in_subquery(
			Query::select()
				.column("id")
				.from("threads")
				.and_where(Expr::col("card_thread_id").eq(Expr::value(root)))
				.to_owned(),
		))
}

/// A Task id, or a Card number of the Run's Card tree: the Task of that Card
/// with the most recent Task Layer in this Scratch Space.
async fn resolve(
	access: &mut crate::authorization::access::Access,
	space: Uuid,
	run: &RunMetadata,
	named: &str,
) -> Result<Uuid> {
	if let Ok(id) = named.trim().parse::<Uuid>() {
		return Ok(id);
	}
	let number: i64 = named
		.trim()
		.trim_start_matches('#')
		.parse()
		.map_err(|_| Error::Invalid("task must be a Card number or a Task id".into()))?;
	let root = root_thread(access, run.thread_id).await?;
	let rows = crate::database::native::query(
		&Query::select()
			.column(("execution_task_layers", "task_id"))
			.column(("tasks", "thread_id"))
			.from("execution_task_layers")
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("execution_task_layers", "task_id")),
			)
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(
				Expr::col(("execution_task_layers", "scratch_space_id")).eq(Expr::value(space)),
			)
			.and_where(card_tree(root))
			.and_where(Expr::exists(
				Query::select()
					.column("id")
					.from("threads")
					.and_where(Expr::col("id").eq(Expr::value(root)))
					.and_where(Expr::col("card_number").eq(Expr::value(number)))
					.to_owned(),
			))
			.order_by_expr(heartbeat::activity(), Order::Desc)
			.order_by(("execution_task_layers", "task_id"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for row in rows {
		let thread: Uuid = row.try_get("thread_id")?;
		if access.allowed(thread, "thread.read").await? {
			return row.try_get("task_id");
		}
	}
	Err(missing(named))
}

/// The top of the Run's Card tree: a nested Thread's Card, then that Card's.
async fn root_thread(
	access: &mut crate::authorization::access::Access,
	thread: Uuid,
) -> Result<Uuid> {
	let chain =
		crate::apps::identity::services::execution::conductor::teams::delivery_proof_threads(
			access, thread,
		)
		.await?;
	Ok(*chain.last().unwrap_or(&thread))
}

/// Other Tasks of the Run's Card tree that are still running with a Task Layer
/// here, which the Run may read: their work is not in the Space Base yet.
async fn unfolded(
	access: &mut crate::authorization::access::Access,
	space: Uuid,
	run: &RunMetadata,
) -> Result<Vec<Value>> {
	let root = root_thread(access, run.thread_id).await?;
	let rows = crate::database::native::query(
		&Query::select()
			.column(("tasks", "id"))
			.column(("tasks", "thread_id"))
			.column(("tasks", "title"))
			.column(("threads", "card_number"))
			.expr_as(heartbeat::activity(), "last_active_at")
			.from("execution_task_layers")
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("execution_task_layers", "task_id")),
			)
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(
				Expr::col(("execution_task_layers", "scratch_space_id")).eq(Expr::value(space)),
			)
			.and_where(Expr::col(("execution_task_layers", "has_volume")).eq(Expr::value(true)))
			.and_where(Expr::col(("tasks", "id")).ne(Expr::value(run.task_id)))
			.and_where(Expr::col(("tasks", "status")).is_not_in([
				"COMPLETED",
				"CANCELLED",
				"ABANDONED",
				"FAILED",
			]))
			.and_where(card_tree(root))
			.order_by_expr(heartbeat::activity(), Order::Desc)
			.limit((UNFOLDED * 2) as u64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut listed = Vec::new();
	for row in rows {
		if listed.len() == UNFOLDED {
			break;
		}
		let thread: Uuid = row.try_get("thread_id")?;
		if !access.allowed(thread, "thread.read").await? {
			continue;
		}
		let id: Uuid = row.try_get("id")?;
		let title: String = row.try_get("title")?;
		let card: Option<i64> = row.try_get("card_number")?;
		let last: DateTime<Utc> = row.try_get("last_active_at")?;
		listed.push(json!({"task": id, "card": card, "title": title, "last_write": last}));
	}
	Ok(listed)
}

/// Preserve the manifest even if the catalogue cannot size every file.
/// Only a query that needs one of those files should fail.
async fn sized(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	files: fold::Files,
) -> Result<BTreeMap<String, Option<StoredFile>>> {
	let keys: Vec<_> = files
		.values()
		.map(ToString::to_string)
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	let sizes = blob_sizes(tx, tenant, &keys).await?;
	Ok(files
		.into_iter()
		.map(|(path, digest)| {
			let file = sizes
				.get(&digest.to_string())
				.and_then(|&size| u64::try_from(size).ok())
				.map(|size| StoredFile { digest, size });
			(path, file)
		})
		.collect())
}

const MAX_CHANGED_PATHS: usize = 100;

/// Proof tying an observed [`LayerDiff`] to the exact Scratch Space,
/// BaseVersion, and live placement or saved tree that produced it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LayerDiffKey {
	pub space: Uuid,
	pub base_version_id: Uuid,
	pub source: LayerDiffKeySource,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LayerDiffKeySource {
	LivePod {
		layer: Uuid,
		pod: Uuid,
		pod_generation: u64,
		task: Uuid,
		task_generation: u64,
	},
	Saved(SavedTreeKey),
}

/// `(old_digest, new_digest)` content identity by path.
type LayerDigests = BTreeMap<String, (Option<String>, Option<String>)>;

/// Result of comparing a Task Layer against its baseline Space Base version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LayerDiff {
	pub paths: Vec<ChangedPath>,
	pub omitted: usize,
	/// Internal `(old_digest, new_digest)` content identity for every changed
	/// path, including paths beyond `MAX_CHANGED_PATHS`.
	pub digests: LayerDigests,
}

pub(crate) enum PlannedLayerDiff {
	Diff(LayerDiffPlan),
	Request(TreeRequest),
}

pub(crate) struct LayerDiffPlan {
	tenant: String,
	space: Uuid,
	base: SpaceBaseVersion,
	source: LayerDiffSource,
}

impl LayerDiffPlan {
	pub(crate) fn proof(&self) -> LayerDiffKey {
		let source = match &self.source {
			LayerDiffSource::LivePod { binding } => LayerDiffKeySource::LivePod {
				layer: binding.layer_id,
				pod: binding.fence.pod_id,
				pod_generation: binding.fence.pod_generation.get(),
				task: binding.fence.task_id,
				task_generation: binding.fence.task_generation.get(),
			},
			LayerDiffSource::Saved(tree) => LayerDiffKeySource::Saved(tree.key()),
		};
		LayerDiffKey {
			space: self.space,
			base_version_id: self.base.id,
			source,
		}
	}
}

enum LayerDiffSource {
	LivePod {
		binding: Box<aidash_application::scratch::space_base::TaskPlacement>,
	},
	Saved(Box<SavedTree>),
}

/// Plan a read-only comparison between `task_id`'s current Task Layer tree
/// and its starting `SpaceBaseVersion` using the database alone.
pub(crate) async fn plan_layer_diff(
	tx: &mut crate::database::native::Transaction,
	store: &Store,
	tenant: &str,
	space: Uuid,
	task_id: Uuid,
) -> Result<Option<PlannedLayerDiff>> {
	let Some(layer) = task_layer(&mut **tx, space, task_id).await? else {
		return Ok(None);
	};
	if layer.discarded || layer.discarded_at.is_some() || layer.thread_deleted {
		return Ok(None);
	}
	let pod = TaskPod::objects()
		.filter(TaskPod::field_tenant().eq(tenant.to_owned()))
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task_id)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.max_by_key(|p| {
			(
				matches!(p.state.as_str(), "running" | "provisioning"),
				p.generation,
			)
		});
	let base = stint::version(tx, layer.base_version_id).await?;
	let live = pod
		.as_ref()
		.is_some_and(|p| matches!(p.state.as_str(), "running" | "provisioning"));
	if live && store.capabilities.0.runner.is_some() {
		let binding = match super::existing(&mut **tx, space, task_id).await {
			Ok(binding) => binding,
			Err(
				Error::NotFound(_)
				| Error::Conflict(_)
				| Error::ForbiddenBecause(_)
				| Error::Unavailable(_),
			) => return Ok(None),
			Err(error) => return Err(error),
		};
		return Ok(Some(PlannedLayerDiff::Diff(LayerDiffPlan {
			tenant: tenant.to_owned(),
			space,
			base,
			source: LayerDiffSource::LivePod {
				binding: Box::new(binding),
			},
		})));
	}
	let draining_pod = pod.as_ref().is_some_and(|pod| {
		pod.state == aidash_domain::scratch::lifecycle::PodState::Draining.as_str()
	}) && layer.has_volume
		&& !layer.lost
		&& layer.state != LayerState::Unsaved.as_str()
		&& layer.result_version_id.is_none()
		&& layer.retained_version_id.is_none();
	if draining_pod {
		return Ok(None);
	}
	match saved_tree(tx, &layer).await? {
		Ok(tree) => Ok(Some(PlannedLayerDiff::Diff(LayerDiffPlan {
			tenant: tenant.to_owned(),
			space,
			base,
			source: LayerDiffSource::Saved(Box::new(tree)),
		}))),
		Err(Unserved::Pending(Some(request))) => Ok(Some(PlannedLayerDiff::Request(request))),
		Err(Unserved::Pending(None) | Unserved::Answer(_)) => Ok(None),
	}
}

/// Compare the Task Layer against its baseline outside any transaction,
/// returning up to 100 sorted [`ChangedPath`] entries, the omitted count, and
/// internal content digests for every changed path.
pub(crate) async fn compute_layer_diff(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	plan: LayerDiffPlan,
) -> Result<LayerDiff> {
	use aidash_application::ports::capabilities::execution_pod::{
		ExecutionPodRuntime, FileManifestRequest,
	};

	crate::database::provider_io::require_no_transaction("Goal evidence Task Layer diff");
	let mut baseline = match fold::load_base(
		store,
		&plan.tenant,
		&plan.base.digest,
		plan.base.manifest_bytes as u64,
	)
	.await
	{
		Ok(files) => files,
		Err(Error::NotFound(_)) => return Ok(LayerDiff::default()),
		Err(error) => return Err(error),
	};
	// Match the live Runner manifest's `.git` metadata exclusion across both
	// live and saved comparisons so switching sources never invents deletions.
	baseline.retain(|path, _| !is_git_metadata_path(path));

	let mut current: BTreeMap<String, (Option<Digest>, Option<u64>)> = BTreeMap::new();
	match plan.source {
		LayerDiffSource::LivePod { binding } => {
			let runner = match super::bound_runner(store, &plan.tenant, *binding).await {
				Ok(runner) => runner,
				Err(
					Error::NotFound(_)
					| Error::Conflict(_)
					| Error::ForbiddenBecause(_)
					| Error::Unavailable(_)
					| Error::Invalid(_),
				) => return Ok(LayerDiff::default()),
				Err(error) => return Err(error),
			};
			let mut request = FileManifestRequest {
				scratch_space_id: plan.space.to_string(),
				root: ".".into(),
				ignore_files: Vec::new(),
				exclude: Vec::new(),
				include: Vec::new(),
				max_files: Some(800),
				after: Some(String::new()),
				missing_ok: true,
			};
			loop {
				let result = match runner.file_manifest(outside, &request).await {
					Ok(result) => result,
					Err(_) => return Ok(LayerDiff::default()),
				};
				let next = result.files.last().map(|file| file.path.clone());
				for file in result.files {
					if is_git_metadata_path(&file.path) {
						continue;
					}
					let digest = file.sha256.parse::<Digest>().ok();
					current.insert(file.path, (digest, Some(file.size)));
				}
				if !result.truncated {
					break;
				}
				// An incomplete inventory cannot establish which files were deleted.
				if next.is_none() || next == request.after {
					return Ok(LayerDiff::default());
				}
				request.after = next;
			}
		}
		LayerDiffSource::Saved(tree) => {
			let (files, _special) = match tree.draw(store).await {
				Ok(drawn) => drawn,
				Err(Error::NotFound(_)) => return Ok(LayerDiff::default()),
				Err(error) => return Err(error),
			};
			for (path, digest) in files {
				if is_git_metadata_path(&path) {
					continue;
				}
				current.insert(path, (Some(digest), None));
			}
		}
	}

	let (pending, omitted, digests) = build_pending_layer_diff(&baseline, &current);
	if pending.is_empty() {
		return Ok(LayerDiff::default());
	}
	let needed_digests = needed_layer_diff_digests(&pending);
	let sizes = if needed_digests.is_empty() {
		BTreeMap::new()
	} else {
		let keys: Vec<String> = needed_digests.into_iter().collect();
		blob_sizes_in_scope(outside, &store.control_pool, &plan.tenant, &keys).await?
	};
	Ok(LayerDiff {
		paths: finalize_layer_diff(pending, &sizes),
		omitted,
		digests,
	})
}

fn is_git_metadata_path(path: &str) -> bool {
	path.split('/').any(|segment| segment == ".git")
}

struct PendingLayerChange {
	path: String,
	kind: PathChangeKind,
	old_digest: Option<Digest>,
	new_digest: Option<Digest>,
	new_size: Option<u64>,
}

fn build_pending_layer_diff(
	baseline: &BTreeMap<String, Digest>,
	current: &BTreeMap<String, (Option<Digest>, Option<u64>)>,
) -> (Vec<PendingLayerChange>, usize, LayerDigests) {
	let mut pending = Vec::new();
	for (path, (new_digest, new_size)) in current {
		match baseline.get(path) {
			None => pending.push(PendingLayerChange {
				path: path.clone(),
				kind: PathChangeKind::Added,
				old_digest: None,
				new_digest: *new_digest,
				new_size: *new_size,
			}),
			Some(old_digest) if Some(*old_digest) != *new_digest => {
				pending.push(PendingLayerChange {
					path: path.clone(),
					kind: PathChangeKind::Modified,
					old_digest: Some(*old_digest),
					new_digest: *new_digest,
					new_size: *new_size,
				})
			}
			Some(_) => {}
		}
	}
	for (path, old_digest) in baseline {
		if !current.contains_key(path) {
			pending.push(PendingLayerChange {
				path: path.clone(),
				kind: PathChangeKind::Deleted,
				old_digest: Some(*old_digest),
				new_digest: None,
				new_size: None,
			});
		}
	}
	pending.sort_by(|a, b| a.path.cmp(&b.path));
	// Preserve observed content identity for every changed path before applying
	// the judge-facing display cap.
	let digests = pending
		.iter()
		.map(|change| {
			(
				change.path.clone(),
				(
					change.old_digest.map(|d| d.to_string()),
					change.new_digest.map(|d| d.to_string()),
				),
			)
		})
		.collect();
	let total = pending.len();
	let omitted = total.saturating_sub(MAX_CHANGED_PATHS);
	pending.truncate(MAX_CHANGED_PATHS);
	(pending, omitted, digests)
}

fn needed_layer_diff_digests(pending: &[PendingLayerChange]) -> BTreeSet<String> {
	let mut needed_digests = BTreeSet::new();
	for change in pending {
		if let Some(old) = change.old_digest {
			needed_digests.insert(old.to_string());
		}
		if change.new_size.is_none()
			&& let Some(new) = change.new_digest
		{
			needed_digests.insert(new.to_string());
		}
	}
	needed_digests
}

fn finalize_layer_diff(
	pending: Vec<PendingLayerChange>,
	sizes: &BTreeMap<String, i64>,
) -> Vec<ChangedPath> {
	let size_of = |digest: Option<Digest>, known: Option<u64>| -> Option<u64> {
		known.or_else(|| {
			digest.and_then(|d| {
				sizes
					.get(&d.to_string())
					.and_then(|&sz| u64::try_from(sz).ok())
			})
		})
	};
	pending
		.into_iter()
		.map(|change| {
			let old_size = size_of(change.old_digest, None);
			let new_size = size_of(change.new_digest, change.new_size);
			let byte_delta = match change.kind {
				PathChangeKind::Added => new_size.and_then(|s| i64::try_from(s).ok()),
				PathChangeKind::Modified => match (new_size, old_size) {
					(Some(n), Some(o)) => i64::try_from(n)
						.ok()
						.and_then(|n| i64::try_from(o).ok().map(|o| n - o)),
					_ => None,
				},
				PathChangeKind::Deleted => old_size.and_then(|s| i64::try_from(s).ok().map(|s| -s)),
			};
			ChangedPath {
				path: change.path,
				change: change.kind,
				added_lines: None,
				deleted_lines: None,
				byte_delta,
			}
		})
		.collect()
}

/// Snapshot metadata for one regular file inside a persisted [`TaskLayer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskLayerFileLookup {
	Found {
		version: String,
		sha256: String,
		size: u64,
	},
	Missing,
	Unavailable,
}

fn blob_sizes_query(tenant: &str, batch: &[String]) -> String {
	Query::select()
		.columns(["digest", "size"])
		.from("core_blobs")
		.and_where(Expr::col("tenant").eq(tenant.to_owned()))
		.and_where(Expr::col("digest").is_in(batch.iter().cloned()))
		.to_string(PostgresQueryBuilder)
}

async fn blob_sizes(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	keys: &[String],
) -> Result<BTreeMap<String, i64>> {
	let mut sizes: BTreeMap<String, i64> = BTreeMap::new();
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(&blob_sizes_query(tenant, batch))
			.fetch_all(&mut *tx)
			.await?;
		for row in rows {
			sizes.insert(row.try_get("digest")?, row.try_get("size")?);
		}
	}
	Ok(sizes)
}

async fn blob_sizes_in_scope(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	tenant: &str,
	keys: &[String],
) -> Result<BTreeMap<String, i64>> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut sizes: BTreeMap<String, i64> = BTreeMap::new();
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(&blob_sizes_query(tenant, batch))
			.fetch_all(pool.in_scope_with(outside, &scope))
			.await?;
		for row in rows {
			sizes.insert(row.try_get("digest")?, row.try_get("size")?);
		}
	}
	Ok(sizes)
}

async fn found_digest_stat(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	version_id: Uuid,
	digest: Digest,
) -> Result<TaskLayerFileLookup> {
	let sha256 = digest.to_string();
	let sizes = blob_sizes(tx, tenant, std::slice::from_ref(&sha256)).await?;
	let Some(&size) = sizes.get(&sha256) else {
		return Ok(TaskLayerFileLookup::Unavailable);
	};
	let Ok(size) = u64::try_from(size) else {
		return Ok(TaskLayerFileLookup::Unavailable);
	};
	Ok(TaskLayerFileLookup::Found {
		version: format!("{version_id}:{sha256}"),
		sha256,
		size,
	})
}

/// The recorded versions a Layer without a readable volume shows its files
/// from, read from the database so that a transaction can name them and the
/// blobs behind them be read with none open.
#[derive(Clone, Debug)]
pub(crate) struct SavedTree {
	tenant: String,
	/// The version an answer from this tree cites.
	named: Uuid,
	base: SpaceBaseVersion,
	/// Laid over `base`.
	patch: Option<SpaceBaseVersion>,
	/// What the Layer inherited beside it.
	inherited: Option<SpaceBaseVersion>,
	/// What the Layer's Fold left out, laid over all of it.
	archive: Option<SpaceBaseVersion>,
	/// The tree of the Layer's saved copy, whose upper lies over `base` and
	/// `inherited`; no other part is set beside those.
	copy: Option<Box<CopyTree>>,
}

/// The ready tree of a saved copy, and the patch it lacks, which the next
/// mount lays over it.
#[derive(Clone, Debug)]
struct CopyTree {
	tree: ReadyTree,
	patch: Option<LayerPatch>,
}

/// Why a Layer's files come from no [`SavedTree`].
#[derive(Clone, Debug)]
pub(crate) enum Unserved {
	/// The answer for every path.
	Answer(TaskLayerFileLookup),
	/// The Layer's newest copy, or its tree, is on its way: ask again later.
	/// Somebody must ask for a tree nobody asked for yet.
	Pending(Option<TreeRequest>),
}

/// The tree of a saved copy that a read waits for.
#[derive(Clone, Debug)]
pub(crate) struct TreeRequest {
	tenant: String,
	layer: Uuid,
	wait: inherit::TreeWait,
}

impl TreeRequest {
	/// Ask for the tree unless it is being built. The caller holds no
	/// transaction.
	pub(crate) async fn ask(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<()> {
		inherit::request_stowed(outside, store, &self.tenant, self.layer, &self.wait).await
	}
}

/// Names a [`SavedTree`]. Recorded versions never change, so equal keys
/// show equal files.
pub(crate) type SavedTreeKey = (Uuid, [Option<Uuid>; 5]);

/// The one recorded version that holds `layer`'s kept files. A retained
/// archive is none: it holds only what the Fold left out.
fn whole(layer: &TaskLayer) -> Option<Uuid> {
	layer.result_version_id.or(layer
		.retained_version_id
		.filter(|_| !fold::final_children::archived(layer)))
}

impl SavedTree {
	/// A folded or retained result, else the Layer's base with its saved
	/// patch and what its Fold left out.
	async fn of(tx: &mut crate::database::native::Transaction, layer: &TaskLayer) -> Result<Self> {
		if let Some(id) = whole(layer) {
			return Ok(Self {
				tenant: layer.tenant.clone(),
				named: id,
				base: stint::version(tx, id).await?,
				patch: None,
				inherited: None,
				archive: None,
				copy: None,
			});
		}
		match layer.retained_version_id {
			Some(id) => {
				let archive = stint::version(tx, id).await?;
				Self::archived(tx, layer, archive).await
			}
			None => Self::composed(tx, layer).await,
		}
	}

	/// The tree `archive`, `layer`'s retained version, was kept for.
	async fn archived(
		tx: &mut crate::database::native::Transaction,
		layer: &TaskLayer,
		archive: SpaceBaseVersion,
	) -> Result<Self> {
		Ok(Self {
			named: archive.id,
			archive: Some(archive),
			..Self::composed(tx, layer).await?
		})
	}

	/// The Layer's base with its saved patch.
	async fn composed(
		tx: &mut crate::database::native::Transaction,
		layer: &TaskLayer,
	) -> Result<Self> {
		let patch = match layer.patch_version_id {
			Some(id) => Some(stint::version(tx, id).await?),
			None => None,
		};
		let inherited = match layer.inherited_version_id {
			Some(id) => Some(stint::version(tx, id).await?),
			None => None,
		};
		Ok(Self {
			tenant: layer.tenant.clone(),
			named: patch
				.as_ref()
				.map_or(layer.base_version_id, |patch| patch.id),
			base: stint::version(tx, layer.base_version_id).await?,
			patch,
			inherited,
			archive: None,
			copy: None,
		})
	}

	/// The tree of a saved copy over the lowers `layer` has now, as the next
	/// mount lays them: a Rebase may have replaced its base since the capture.
	async fn copied(
		tx: &mut crate::database::native::Transaction,
		layer: &TaskLayer,
		tree: ReadyTree,
	) -> Result<Self> {
		Ok(Self {
			named: tree.effective_work.id,
			patch: None,
			copy: Some(Box::new(CopyTree {
				patch: boot_patch::uninstalled(layer, &tree)?,
				tree,
			})),
			..Self::composed(tx, layer).await?
		})
	}

	/// What names the files [`SavedTree::draw`] gives.
	fn names(&self) -> Named {
		let patch = self.patch.as_ref().map(|patch| patch.id);
		let composed_of = match (&self.archive, patch) {
			(None, None) => return Named::version(self.named),
			(None, Some(patch)) => json!({"base": self.base.id, "patch": patch}),
			(Some(archive), patch) => {
				json!({"base": self.base.id, "patch": patch, "retained": archive.id})
			}
		};
		Named {
			version: None,
			composed_of: Some(composed_of),
		}
	}

	pub(crate) fn key(&self) -> SavedTreeKey {
		let id = |version: &Option<SpaceBaseVersion>| version.as_ref().map(|v| v.id);
		let copy = self.copy.as_ref();
		(
			self.base.id,
			[
				id(&self.patch),
				id(&self.inherited),
				id(&self.archive),
				copy.map(|copy| copy.tree.upper_manifest.id),
				copy.and_then(|copy| Some(copy.patch.as_ref()?.id)),
			],
		)
	}

	/// The files, and the paths an inherited member hides. Reads blobs; the
	/// caller holds no transaction.
	async fn draw(&self, store: &Store) -> Result<(fold::Files, BTreeSet<String>)> {
		if let Some(copy) = &self.copy {
			let work = inherit::stowed_work(
				store,
				&self.tenant,
				&copy.tree,
				&self.base,
				self.inherited.as_ref(),
				copy.patch.as_ref(),
			)
			.await?;
			return Ok((work.files, work.special));
		}
		let draft = publication::Draft::new(store, &self.tenant).await?;
		let base = draft.files(&self.base).await?;
		let (mut files, special) =
			fold::recovered_work(&draft, base, self.patch.as_ref(), self.inherited.as_ref())
				.await?;
		if let Some(archive) = &self.archive {
			fold::final_children::restore(&draft, archive, &mut files).await?;
		}
		Ok((files, special))
	}

	/// The digest of each of `paths` that is a regular file here; `None` when
	/// a stored blob of the tree is gone.
	pub(crate) async fn digests(
		&self,
		store: &Store,
		paths: &BTreeSet<String>,
	) -> Result<Option<BTreeMap<String, Digest>>> {
		let (files, special) = match self.draw(store).await {
			Ok(drawn) => drawn,
			Err(Error::NotFound(_)) => return Ok(None),
			Err(error) => return Err(error),
		};
		Ok(Some(
			paths
				.iter()
				.filter(|path| !special.contains(*path))
				.filter_map(|path| Some((path.clone(), *files.get(path)?)))
				.collect(),
		))
	}

	/// The metadata of a file [`SavedTree::digests`] found.
	pub(crate) async fn stat(
		&self,
		tx: &mut dyn TransactionExecutor,
		digest: Digest,
	) -> Result<TaskLayerFileLookup> {
		found_digest_stat(tx, &self.tenant, self.named, digest).await
	}
}

/// Where the files of `layer`, which no live Pod serves, are read from, or why
/// that is no stored tree.
pub(crate) async fn saved_tree(
	tx: &mut crate::database::native::Transaction,
	layer: &TaskLayer,
) -> Result<std::result::Result<SavedTree, Unserved>> {
	let answer = |answer| Ok(Err(Unserved::Answer(answer)));
	if layer.discarded || layer.thread_deleted || layer.state == LayerState::Unsaved.as_str() {
		return answer(TaskLayerFileLookup::Unavailable);
	}
	if (layer.fold_pending || layer.state == LayerState::Recovering.as_str())
		&& whole(layer).is_none()
	{
		// Its files are being published, or its last copy is being checked.
		return Ok(Err(Unserved::Pending(None)));
	}
	if layer.result_version_id.is_some() || layer.retained_version_id.is_some() {
		return Ok(Ok(SavedTree::of(tx, layer).await?));
	}
	let restores = layer.state == LayerState::Stowed.as_str() && layer.restore.is_some();
	if !layer.has_volume && !restores {
		return Ok(Ok(SavedTree::of(tx, layer).await?));
	}
	match newest_copy(tx, layer).await? {
		NewestCopy::Settling => return Ok(Err(Unserved::Pending(None))),
		NewestCopy::Missing => return answer(TaskLayerFileLookup::Unavailable),
		NewestCopy::Never => {}
		NewestCopy::Saved => match inherit::stowed(tx, layer).await? {
			inherit::Stowed::Ready(tree) => {
				return Ok(Ok(SavedTree::copied(tx, layer, tree).await?));
			}
			inherit::Stowed::Waiting(wait) => {
				return Ok(Err(Unserved::Pending(Some(TreeRequest {
					tenant: layer.tenant.clone(),
					layer: layer.id,
					wait,
				}))));
			}
			inherit::Stowed::Failed(_) | inherit::Stowed::Unsaved => {
				return answer(TaskLayerFileLookup::Unavailable);
			}
		},
	}
	if layer.last_stint_id.is_some() {
		return answer(TaskLayerFileLookup::Unavailable);
	}
	if layer.patch_version_id.is_some() || layer.inherited_version_id.is_some() {
		return Ok(Ok(SavedTree::of(tx, layer).await?));
	}
	answer(TaskLayerFileLookup::Missing)
}

/// What the checkpoints of a Layer say about its newest copy.
enum NewestCopy {
	/// A stop or a capture that can still change it is running.
	Settling,
	Saved,
	/// The Layer's last Stint was not saved and will not be.
	Missing,
	/// The Layer has neither a copy nor an ended Stint.
	Never,
}

/// Whether a Pod of `layer` may still write: it was told to stop and the
/// Runner has not shown it gone.
async fn stopping(
	tx: &mut crate::database::native::Transaction,
	layer: &TaskLayer,
) -> Result<bool> {
	use crate::apps::execution::models::task_pods::TaskPod;
	use aidash_domain::scratch::lifecycle::PodState;

	let pods = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	Ok(pods.iter().any(|pod| {
		pod.state == PodState::Draining.as_str()
			|| pod.retiring.0.as_array().is_some_and(|old| !old.is_empty())
	}))
}

async fn newest_copy(
	tx: &mut crate::database::native::Transaction,
	layer: &TaskLayer,
) -> Result<NewestCopy> {
	use crate::apps::execution::models::task_pods::{LayerCheckpoint, LayerStintEnd};
	use aidash_domain::scratch::lifecycle::CheckpointState;

	if stopping(tx, layer).await? {
		return Ok(NewestCopy::Settling);
	}
	let ended = LayerStintEnd::objects()
		.filter(LayerStintEnd::field_layer_id().eq(layer.id))
		.limit(1)
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	if !ended.is_empty() {
		return Ok(NewestCopy::Settling);
	}
	let checkpoints = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let is = |row: &LayerCheckpoint, state: CheckpointState| row.state == state.as_str();
	let saved = checkpoints
		.iter()
		.filter(|row| is(row, CheckpointState::Saved) && row.digest.is_some())
		.map(|row| row.position)
		.max();
	// An older capture that is still retried cannot replace a newer copy.
	let newer = |row: &&LayerCheckpoint| saved.is_none_or(|saved| row.position > saved);
	if checkpoints.iter().filter(newer).any(|row| {
		is(row, CheckpointState::Pending)
			|| (is(row, CheckpointState::Lost) && row.retry_at.is_some())
	}) {
		return Ok(NewestCopy::Settling);
	}
	// The last Stint's own copy shows whether the newest one includes it.
	// Without one, the Layer was already stopping when that Stint ended and its
	// final copy includes it, unless the volume was lost before.
	let final_copy = checkpoints.iter().any(|row| {
		Some(row.position) == saved && row.final_generation == Some(layer.task_generation)
	});
	let current = layer.last_stint_id.is_none_or(|stint| {
		match checkpoints.iter().find(|row| row.stint_id == Some(stint)) {
			Some(row) => saved.is_some_and(|saved| row.position <= saved),
			None => final_copy || !layer.lost,
		}
	});
	Ok(match saved {
		Some(_) if current => NewestCopy::Saved,
		None if layer.last_stint_id.is_none() => NewestCopy::Never,
		Some(_) | None => NewestCopy::Missing,
	})
}

async fn stored(
	store: &Store,
	tenant: &str,
	space: Uuid,
	files: BTreeMap<String, Option<StoredFile>>,
) -> Result<PodContext> {
	let blobs = store.capabilities.blob_store().await?;
	Ok(PodContext {
		runtime: Arc::new(StoredTree::from_catalogue(blobs, tenant, files)),
		admission: None,
		settings: ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 0,
			scratch_space_id: space.to_string(),
			image: String::new(),
			cpu: 0,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 0,
			capacity_bytes: 0,
			docker_enabled: false,
			tenant_id: Some(tenant.to_owned()),
		},
		credential: None,
		browser_credential: String::new(),
	})
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod layer_diff_tests {
	use super::*;

	fn digest(hex_char: char) -> Digest {
		hex_char.to_string().repeat(64).parse().unwrap()
	}

	#[test]
	fn layer_diff_filters_git_metadata_paths_consistently() {
		assert!(is_git_metadata_path(".git/HEAD"));
		assert!(is_git_metadata_path("subrepo/.git/config"));
		assert!(is_git_metadata_path(".git"));
		assert!(!is_git_metadata_path(".gitignore"));
		assert!(!is_git_metadata_path("src/git_helper.rs"));
	}

	#[test]
	fn layer_diff_classifies_added_modified_deleted_and_caps_at_100() {
		let d_old = digest('a');
		let d_same = digest('b');
		let d_new = digest('c');
		let d_del = digest('d');

		let mut baseline = BTreeMap::from([
			("kept.txt".into(), d_same),
			("modified.rs".into(), d_old),
			("removed.txt".into(), d_del),
		]);
		let mut current = BTreeMap::from([
			("kept.txt".into(), (Some(d_same), Some(10))),
			("modified.rs".into(), (Some(d_new), Some(250))),
			("added.rs".into(), (Some(d_new), Some(80))),
		]);
		let sizes = BTreeMap::from([
			(d_old.to_string(), 100),
			(d_del.to_string(), 40),
			(d_new.to_string(), 250),
		]);
		let (pending, omitted, digests) = build_pending_layer_diff(&baseline, &current);
		assert_eq!(omitted, 0);
		assert_eq!(
			digests.get("modified.rs"),
			Some(&(Some(d_old.to_string()), Some(d_new.to_string())))
		);
		let paths = finalize_layer_diff(pending, &sizes);
		assert_eq!(
			paths,
			vec![
				ChangedPath {
					path: "added.rs".into(),
					change: PathChangeKind::Added,
					added_lines: None,
					deleted_lines: None,
					byte_delta: Some(80),
				},
				ChangedPath {
					path: "modified.rs".into(),
					change: PathChangeKind::Modified,
					added_lines: None,
					deleted_lines: None,
					byte_delta: Some(150),
				},
				ChangedPath {
					path: "removed.txt".into(),
					change: PathChangeKind::Deleted,
					added_lines: None,
					deleted_lines: None,
					byte_delta: Some(-40),
				},
			]
		);

		for i in 0..105 {
			let name = format!("extra_{i:03}.txt");
			current.insert(name, (Some(d_new), Some(10)));
		}
		baseline.insert("z_removed.txt".into(), d_del);
		let (capped, omitted, all_digests) = build_pending_layer_diff(&baseline, &current);
		assert_eq!(capped.len(), MAX_CHANGED_PATHS);
		assert_eq!(omitted, 9);
		assert_eq!(all_digests.len(), MAX_CHANGED_PATHS + omitted);
		assert!(all_digests.contains_key("z_removed.txt"));
	}
}
