//! Incorporate newer Space and completed child versions only at Stint boundaries.
use super::{
	fold::{Files, Loaded},
	snapshot::Snapshot,
	*,
};
use crate::database::native::Transaction;
use aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::scratch::fold::children::{ChildConflict, diff};
use aidash_domain::{
	Run,
	capabilities::Digest,
	merge::{Resolution, merge_path},
};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::{Digest as _, Sha256};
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
async fn files(store: &Store, tenant: &str, row: &SpaceBaseVersion) -> Result<Files> {
	fold::load_base(store, tenant, &row.digest, row.manifest_bytes as u64).await
}
/// Freeze pending results as clearable child leftovers on an unsuccessful ending.
pub(crate) async fn park_pending(tx: &mut Transaction, task: &aidash_domain::Task) -> Result<()> {
	let (_, space) = lock_thread_space(tx, task.thread_id).await?;
	if matches!(
		task.status,
		aidash_domain::TaskStatus::Cancelled | aidash_domain::TaskStatus::Failed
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
	.execute(&mut **tx)
	.await?;
	Ok(())
}
pub(super) async fn pending(
	tx: &mut Transaction,
	space: Uuid,
	parent: Uuid,
) -> Result<Vec<TaskLayer>> {
	let children = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
		.to_owned();
	let ids = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("task_id").in_subquery(children))
			.and_where(Expr::col("result_version_id").is_not_null())
			.and_where(Expr::col("result_parked").is_null())
			.order_by("last_active_at", reinhardt::query::Order::Asc)
			.order_by("id", reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	let mut result = Vec::new();
	for id in ids {
		if let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(id))
			.select_for_update()
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.pop()
		{
			if layer.result_version_id.is_none() || layer.result_parked == Some(true) {
				continue;
			}
			let sequence = if layer.completion_sequence.is_some() {
				layer.completion_sequence
			} else {
				// Results created before the sequence column still have a completion event.
				crate::database::native::query_scalar::<i64>(
					&Query::select()
						.column("sequence")
						.from("events")
						.and_where(Expr::col("kind").eq("task.completed"))
						.and_where(Expr::cust_with_values(
							"data -> 'task' ->> 'id' = ?",
							[layer.task_id.to_string()],
						))
						.order_by("sequence", reinhardt::query::Order::Desc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?
			};
			result.push((sequence, layer));
		}
	}
	result.sort_by_key(|(seq, _)| *seq);
	Ok(result.into_iter().map(|(_, layer)| layer).collect())
}

#[allow(clippy::too_many_arguments)]
async fn reconcile(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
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
				loaded.0.insert(
					digest.to_string(),
					fold::blob(store, tenant, digest, 2 << 30).await?,
				);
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
				let d = Digest::from_bytes(Sha256::digest(&bytes).into());
				bases::store_content(
					store,
					tx,
					tenant,
					d,
					bytes.len() as u64,
					Box::pin(std::io::Cursor::new(bytes)),
				)
				.await?;
				current.insert(p.clone(), d);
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

pub(super) async fn patch(
	store: &Store,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	changes: BTreeMap<String, Option<Digest>>,
) -> Result<()> {
	if changes.is_empty() {
		return Ok(());
	}
	let paths: BTreeMap<_, _> = changes
		.iter()
		.map(|(p, d)| (p, d.map(|d| d.to_string())))
		.collect();
	let bytes = serde_json::to_vec(&paths)?;
	let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	bases::store_content(
		store,
		tx,
		&layer.tenant,
		digest,
		bytes.len() as u64,
		Box::pin(std::io::Cursor::new(bytes)),
	)
	.await?;
	let mut manifest: Files = changes
		.into_values()
		.flatten()
		.map(|d| (format!("files/{d}"), d))
		.collect();
	manifest.insert("paths.json".into(), digest);
	let row = bases::version(
		store,
		tx,
		&layer.tenant,
		layer.scratch_space_id,
		&SpaceBaseManifest::new(manifest)?,
		false,
	)
	.await?;
	layer.patch_version_id = Some(row.id);
	layer.boot_patch = Some(reinhardt::db::orm::Json(
		serde_json::json!({"id":Uuid::new_v4(),"digest":row.digest,"manifest_bytes":row.manifest_bytes}),
	));
	Ok(())
}

#[derive(Default)]
pub(super) struct ChildFolds {
	pub notices: Vec<String>,
	pub conflicts: Vec<ChildConflict>,
}

pub(super) async fn children(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	pending: Vec<TaskLayer>,
	current: &mut Files,
	special: &BTreeSet<String>,
	finishing: bool,
) -> Result<ChildFolds> {
	let mut folds = ChildFolds::default();
	for mut child in pending {
		let before = version(tx, child.base_version_id).await?;
		let after = version(tx, child.result_version_id.ok_or(Error::Forbidden)?).await?;
		let incoming = files(store, tenant, &after).await?;
		let conflicts = reconcile(
			store,
			tx,
			tenant,
			&files(store, tenant, &before).await?,
			&incoming,
			current,
			true,
			special,
		)
		.await?;
		if !conflicts.is_empty() {
			if !finishing
				&& let Some(receipt) = &mut child.cleanup_receipt
				&& let Some(paths) = receipt.0.as_object_mut()
			{
				for (path, _) in &conflicts {
					paths.remove(path);
				}
			}
			let notice = format!(
				"Child Task {} Fold conflicts:\n{}",
				child.task_id,
				conflicts
					.iter()
					.map(|(p, k)| format!("{p} ({k})"))
					.collect::<Vec<_>>()
					.join("\n")
			);
			folds.notices.push(notice.clone());
			folds
				.conflicts
				.extend(conflicts.into_iter().map(|(path, kind)| ChildConflict {
					child: child.task_id,
					child_content: incoming.get(&path).copied(),
					parent_content: current.get(&path).copied(),
					path,
					kind,
				}));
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
						"content",
						Expr::cust_with_values(
							"content || ?",
							[Expr::value(format!("\n\n{notice}"))],
						),
					)
					.and_where(Expr::col("thread_id").in_subquery(thread))
					.and_where(Expr::col("idempotency_key").in_subquery(key))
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
	Ok(folds)
}

pub(super) async fn first(
	store: &Store,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	lower: &SpaceBaseVersion,
) -> Result<()> {
	if inspection::task_info(&mut **tx, layer.task_id, false)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(());
	}
	let waiting = pending(tx, layer.scratch_space_id, layer.task_id).await?;
	if waiting.is_empty() {
		return Ok(());
	}
	let before = files(store, &layer.tenant, lower).await?;
	let mut view = before.clone();
	let notices = children(
		store,
		tx,
		&layer.tenant,
		waiting,
		&mut view,
		&BTreeSet::new(),
		false,
	)
	.await?;
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(
		notices.notices,
	)?));
	patch(store, tx, layer, diff(&before, &view)).await
}

/// Shown when a Stint Rebase cannot confirm the layer is idle and is retried at the next Stint.
pub(crate) const RUNNER_PIN_NOTICE: &str = "The Task is pinned to its previous Space Base because the Runner could not confirm the layer is idle.";

/// Whether the Runner, not the database or the request, failed: it refused a placement it
/// has not adopted, did not answer in time, or could not be reached.
fn runner_side(error: &Error) -> bool {
	match error {
		Error::Runner(refusal) => matches!(
			refusal.code,
			ExecutionPodErrorCode::StaleGeneration | ExecutionPodErrorCode::Timeout
		),
		Error::RunnerTimeout(_) => true,
		// A failed connection or response to the Runner (ADR 0196).
		Error::Upstream(failure) => {
			matches!(
				failure.service,
				aidash_application::upstream::Service::Runner
			)
		}
		_ => false,
	}
}

pub(crate) async fn start(
	store: &Store,
	run: &Run,
	tenant: &str,
	stint: Uuid,
) -> Result<Vec<String>> {
	start_task(store, run.task_id, tenant, stint).await
}

/// The report a successful quiesce stands for: the Runner stopped `pod`.
fn quiesced(pod: &TaskPod, task_generation: i64) -> Result<Event> {
	use aidash_domain::scratch::lifecycle::{Observation, ObservationKind, PodEndReason};
	let generation = |value: i64| {
		u64::try_from(value)
			.ok()
			.and_then(NonZeroU64::new)
			.ok_or_else(|| Error::Conflict("Task Pod generation out of range".into()))
	};
	Ok(Event::Observed(Observation {
		pod_id: Some(pod.id),
		task_layer_id: pod.layer_id,
		pod_generation: Some(generation(pod.generation)?),
		task_generation: Some(generation(task_generation)?),
		observed_at: Utc::now(),
		kind: ObservationKind::PodGone {
			uid: pod.uid.clone().unwrap_or_default(),
			reason: PodEndReason::Stopped,
		},
	}))
}

pub(super) async fn start_task(
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	stint: Uuid,
) -> Result<Vec<String>> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin(&scope).await?;
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(Vec::new());
	};
	if layer.last_stint_id == Some(stint) {
		return notices(&layer);
	}
	if inspection::task_info(&mut *tx, task_id, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(Vec::new());
	}
	let space = layer.scratch_space_id;
	lock_space(&mut *tx, tenant, space).await?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer.id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	if pod.is_none() && layer.has_volume {
		return Ok(Vec::new());
	}
	let current = base(store, &mut tx, tenant, space).await?;
	let previous = layer.space_ancestor_id.unwrap_or(layer.base_version_id);
	let waiting = pending(&mut tx, space, layer.task_id).await?;
	let mut notices = if layer.last_stint_id.is_none() {
		notices(&layer)?
	} else {
		Vec::new()
	};
	if layer.last_stint_id != Some(stint) && (current.id != previous || !waiting.is_empty()) {
		// A kept upper (the volume or its saved copy) takes a patch over it;
		// a fresh start mounts only the lowers and the whole patch.
		let mut kept_upper = false;
		let read = if let Some(live_pod) = &pod {
			// A Layer without a volume (Stowed, or Recovering from a saved
			// copy) has no Pod to quiesce; it is read from its copy below.
			if layer.has_volume && !matches!(live_pod.state.as_str(), "stopped" | "lost") {
				let binding = pinned_placement(&mut *tx, live_pod).await?;
				let runner = crate::bootstrap::operation_runner(store)?;
				match runner.quiesce_layer(&binding).await {
					Ok(true) => {
						// The Runner stopped the idle Pod: a report like any
						// other `pod_gone`, so the Pod machine ends the
						// incarnation and advances the fence.
						let event = quiesced(live_pod, layer.task_generation)?;
						lifecycle::apply(&mut tx, layer.id, &event, Utc::now()).await?;
						tx.commit().await?;
						return Box::pin(start_task(store, task_id, tenant, stint)).await;
					}
					Ok(false) => notices.push("The Task is pinned to its previous Space Base while a command or Live preview uses the layer.".into()),
					Err(error) => {
						let error = Error::from(error);
						if !runner_side(&error) {
							return Err(error);
						}
						notices.push(RUNNER_PIN_NOTICE.into());
					}
				}
			}
			if !notices.is_empty() {
				None
			} else if let Some(snapshot) = Snapshot::of_layer(store, &mut *tx, live_pod).await? {
				kept_upper = true;
				let pending_patch = fold::uninstalled_patch(&layer)?;
				let read =
					fold::effective_work(store, &mut tx, tenant, &snapshot, pending_patch.as_ref())
						.await;
				match read {
					Ok(read) => Some(read),
					Err(error) if runner_side(&error) => {
						notices.push(RUNNER_PIN_NOTICE.into());
						None
					}
					Err(error) => return Err(error),
				}
			} else {
				// Stowed without a copy: the next incarnation starts fresh
				// from the lowers and the patch, as a Layer without a Pod.
				Some(unkept_work(store, &mut tx, tenant, &layer).await?)
			}
		} else {
			Some(unkept_work(store, &mut tx, tenant, &layer).await?)
		};
		if let Some((observed, special)) = read {
			let old = files(store, tenant, &version(&mut tx, previous).await?).await?;
			let new = files(store, tenant, &current).await?;
			let lower = files(
				store,
				tenant,
				&version(&mut tx, layer.base_version_id).await?,
			)
			.await?;
			let mut next_lower = lower.clone();
			let mut next = observed.clone();
			let lower_conflicts = reconcile(
				store,
				&mut tx,
				tenant,
				&old,
				&new,
				&mut next_lower,
				false,
				&special,
			)
			.await?;
			let conflicts = reconcile(
				store, &mut tx, tenant, &old, &new, &mut next, false, &special,
			)
			.await?;
			if !lower_conflicts.is_empty() || !conflicts.is_empty() {
				let paths: BTreeSet<_> = lower_conflicts.into_iter().chain(conflicts).collect();
				notices.push(format!(
					"Task Layer remains pinned to its previous Space Base. Conflicts: {}",
					paths
						.into_iter()
						.map(|(p, k)| format!("{p} ({k})"))
						.collect::<Vec<_>>()
						.join(", ")
				));
				next = observed.clone();
				next_lower = lower.clone();
			} else {
				layer.space_ancestor_id = Some(current.id);
				layer.base_version_id = bases::version(
					store,
					&mut tx,
					tenant,
					space,
					&SpaceBaseManifest::new(next_lower.clone())?,
					false,
				)
				.await?
				.id;
			}
			notices.extend(
				children(store, &mut tx, tenant, waiting, &mut next, &special, false)
					.await?
					.notices,
			);
			if kept_upper {
				// The Pod is stopped here: a live one was quiesced above or
				// pinned the Layer. Its next incarnation mounts the new lowers
				// over the upper its volume or saved copy keeps.
				let mut projected = next_lower;
				for (p, d) in diff(&lower, &observed) {
					if let Some(d) = d {
						projected.insert(p, d);
					} else {
						projected.remove(&p);
					}
				}
				patch(store, &mut tx, &mut layer, diff(&projected, &next)).await?;
			} else {
				let next_patch = diff(&next_lower, &next);
				if next_patch.is_empty() {
					layer.patch_version_id = None;
					layer.boot_patch = None;
				} else {
					patch(store, &mut tx, &mut layer, next_patch).await?;
				}
				if !layer.has_volume {
					layer.restore_bytes =
						fold::compute_restore_bytes(store, &mut tx, tenant, &layer).await?;
				}
			}
		}
	}
	layer.last_stint_id = Some(stint);
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(&notices)?));
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	bases::collect_versions(&mut *tx, space).await?;
	tx.commit().await?;
	Ok(notices)
}

/// The work of a Layer whose upper was not kept (no Pod, or Stowed without a
/// copy): its lowers with its patch applied.
async fn unkept_work(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
) -> Result<(Files, BTreeSet<String>)> {
	let base_row = version(tx, layer.base_version_id).await?;
	let base_work = files(store, tenant, &base_row).await?;
	fold::recovered_work(store, tx, tenant, layer, &base_work).await
}

fn notices(layer: &TaskLayer) -> Result<Vec<String>> {
	layer
		.stint_notices
		.as_ref()
		.map(|v| serde_json::from_value(v.0.clone()).map_err(Into::into))
		.unwrap_or_else(|| Ok(Vec::new()))
}

/// A child freezes its parent's view on admission, even if its first tool never opens a Pod.
/// A committed patch must be installed before a second Stint or a completion snapshot.
pub(crate) async fn needs_mount(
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
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(layer) = layer {
		return Ok(layer.boot_patch.is_some_and(|v| v.0["installed"] != true));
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
	.scalar_optional(&mut *tx)
	.await?
	.is_some();
	Ok(is_child || !pending(&mut tx, space, task).await?.is_empty())
}

pub(crate) async fn mounted(store: &Store, tenant: &str, fence: ExecutionFence) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	lock_generation(&mut *tx, tenant, fence).await?;
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(fence.task_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	if let Some(p) = &mut layer.boot_patch {
		p.0["installed"] = true.into();
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	tx.commit().await?;
	Ok(())
}
