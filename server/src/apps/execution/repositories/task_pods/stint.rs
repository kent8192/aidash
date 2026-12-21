//! Incorporate newer Space and completed child versions only at Stint boundaries.
use super::{
	fold::{Files, Loaded},
	*,
};
use crate::database::native::Transaction;
use aidash_application::ports::blob_store::BlobStore;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::scratch::fold::children::{ChildConflict, diff};
use aidash_domain::{
	Run,
	capabilities::Digest,
	merge::{Resolution, merge_path},
};
use reinhardt::db::backends::TransactionExecutor;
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
async fn files(blobs: &dyn BlobStore, tenant: &str, row: &SpaceBaseVersion) -> Result<Files> {
	fold::load_base_with(blobs, tenant, &row.digest, row.manifest_bytes as u64).await
}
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
	let ids = crate::database::native::query_scalar::<Uuid>(
		&pending_layers(space, parent)
			.order_by("last_active_at", reinhardt::query::Order::Asc)
			.order_by("id", reinhardt::query::Order::Asc)
			.lock(reinhardt::query::LockType::Update)
			.lock_behavior(reinhardt::query::LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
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
			let sequence = crate::apps::execution::models::event_records::completion_order(
				&mut **tx,
				layer.id,
				layer.task_id,
				layer.completion_sequence,
			)
			.await?;
			result.push((sequence, layer));
		}
	}
	result.sort_by_key(|(order, _)| *order);
	Ok(result.into_iter().map(|(_, layer)| layer).collect())
}

#[allow(clippy::too_many_arguments)]
async fn reconcile(
	blobs: &dyn BlobStore,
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
					fold::blob_with(blobs, tenant, digest, 2 << 30).await?,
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
				bases::store_content_with(
					blobs,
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
	blobs: &dyn BlobStore,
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
	bases::store_content_with(
		blobs,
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
	let row = bases::version_with(
		blobs,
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

pub(super) async fn children_with(
	blobs: &dyn BlobStore,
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
		let incoming = files(blobs, tenant, &after).await?;
		let conflicts = reconcile(
			blobs,
			tx,
			tenant,
			&files(blobs, tenant, &before).await?,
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
	pending(tx, space, task).await
}

pub(super) async fn first(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	lower: &SpaceBaseVersion,
	waiting: Vec<TaskLayer>,
) -> Result<()> {
	if waiting.is_empty() {
		return Ok(());
	}
	let before = files(blobs, &layer.tenant, lower).await?;
	let mut view = before.clone();
	let notices = children_with(
		blobs,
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
	patch(blobs, tx, layer, diff(&before, &view)).await
}

/// Shown when a Stint Rebase cannot confirm the layer is idle and is retried at the next Stint.
pub(crate) const RUNNER_PIN_NOTICE: &str = "The Task is pinned to its previous Space Base because the Runner could not confirm the layer is idle.";

pub(crate) async fn start(
	store: &Store,
	run: &Run,
	tenant: &str,
	stint: Uuid,
) -> Result<Vec<String>> {
	start_task(store, run.task_id, tenant, stint).await
}

enum StartOutcome {
	Done(Vec<String>),
	PrepareEffective(Box<fold::EffectiveWorkPlan>),
	MeasureCheckpoint(Digest),
}

pub(super) async fn start_task(
	store: &Store,
	task_id: Uuid,
	tenant: &str,
	stint: Uuid,
) -> Result<Vec<String>> {
	let scope = TenancyScope::tenant(tenant)?;
	let blobs = store.capabilities.blob_store().await?;
	let mut prepared_effective: Option<fold::PreparedEffectiveWork> = None;
	let mut precomputed_checkpoint: Option<(Digest, Option<i64>)> = None;
	let mut force_upload = false;
	let mut attempts = 0usize;
	loop {
		let mut tx = store.control_pool.begin(&scope).await?;
		let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(task_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(Vec::new());
		};
		if inspection::task_info(&mut *tx, task_id, true)
			.await?
			.is_some_and(|(_, s)| s.is_terminal())
		{
			return Ok(Vec::new());
		}
		let space = layer.scratch_space_id;
		locks::space(&mut *tx, tenant, space)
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
		locks::layers(&mut *tx, space, task_id, true).await?;
		let mut locked = Locked::space(tx, tenant, space)
			.await?
			.with_blobs(blobs.clone());
		match start_locked(
			&mut locked,
			tenant,
			space,
			&layer,
			stint,
			prepared_effective.as_ref(),
			precomputed_checkpoint,
		)
		.await
		{
			Ok(StartOutcome::Done(notices)) => {
				locked.commit().await?;
				outbox::wake();
				return Ok(notices);
			}
			Ok(StartOutcome::PrepareEffective(plan)) => {
				drop(locked);
				if attempts >= fold::MAX_MATERIALIZE_ATTEMPTS {
					return Err(Error::TransactionPending);
				}
				attempts += 1;
				let reuse = prepared_effective
					.take()
					.filter(|p| p.plan.matches(&plan) && !force_upload);
				prepared_effective = Some(match reuse {
					Some(existing) => existing,
					None => {
						Box::pin(fold::prepare_effective_work(store, &plan, force_upload)).await?
					}
				});
				force_upload = false;
			}
			Ok(StartOutcome::MeasureCheckpoint(digest)) => {
				drop(locked);
				if attempts >= fold::MAX_MATERIALIZE_ATTEMPTS {
					return Err(Error::TransactionPending);
				}
				attempts += 1;
				let measured =
					fold::measure_checkpoint_restore_bytes(blobs.as_ref(), tenant, digest).await?;
				precomputed_checkpoint = Some((digest, measured));
			}
			Err(err)
				if bases::is_missing_blob(&err) && attempts < fold::MAX_MATERIALIZE_ATTEMPTS =>
			{
				drop(locked);
				attempts += 1;
				prepared_effective = None;
				force_upload = true;
			}
			Err(err) => return Err(err),
		}
	}
}

async fn start_locked(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	expected: &TaskLayer,
	stint: Uuid,
	prepared_effective: Option<&fold::PreparedEffectiveWork>,
	precomputed_checkpoint: Option<(Digest, Option<i64>)>,
) -> Result<StartOutcome> {
	let owned = locked.blob_arc()?;
	let blobs = owned.as_ref();
	let tx = locked.tx();
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(expected.id)))
		.filter(TaskPod::field_task_id().eq(Some(expected.task_id)))
		.select_for_update()
		.nowait()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(expected.id))
		.filter(TaskLayer::field_task_id().eq(expected.task_id))
		.filter(TaskLayer::field_task_generation().eq(expected.task_generation))
		.select_for_update()
		.nowait()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::TransactionPending)?;
	if layer.last_stint_id == Some(stint) {
		return Ok(StartOutcome::Done(notices(&layer)?));
	}
	if pod.is_none() && layer.has_volume {
		return Ok(StartOutcome::Done(Vec::new()));
	}
	let current = base_with(blobs, tx, tenant, space).await?;
	let previous = layer.space_ancestor_id.unwrap_or(layer.base_version_id);
	let waiting = pending(tx, space, layer.task_id).await?;
	let mut notices = if layer.last_stint_id.is_none() {
		notices(&layer)?
	} else {
		Vec::new()
	};
	if current.id != previous || !waiting.is_empty() {
		// A kept upper (the volume or its saved copy) takes a patch over it;
		// a fresh start mounts only the lowers and the whole patch.
		let mut kept_upper = false;
		let read = if layer.has_volume && pod.as_ref().is_some_and(live) {
			lifecycle::apply(tx, layer.id, &Event::IdleStop, Utc::now()).await?;
			fold::request_copy_if_needed(tx, &layer).await?;
			notices.push(RUNNER_PIN_NOTICE.into());
			None
		} else if let Some(digest) = snapshot::saved_copy(&mut **tx, &layer).await? {
			kept_upper = true;
			let binding = snapshot::stored_placement(&mut **tx, &layer).await?;
			let pending_patch = fold::uninstalled_patch(&layer)?;
			let plan =
				fold::EffectiveWorkPlan::from_layer(tenant, &layer, digest, binding, pending_patch);
			let Some(prepared) = prepared_effective.filter(|p| p.plan.matches(&plan)) else {
				return Ok(StartOutcome::PrepareEffective(Box::new(plan)));
			};
			Some(fold::register_effective_work(blobs, tx, tenant, prepared).await?)
		} else if layer.has_volume && layer.claim_uid.is_some() {
			fold::request_copy_if_needed(tx, &layer).await?;
			notices.push(RUNNER_PIN_NOTICE.into());
			None
		} else {
			Some(unkept_work(blobs, tx, tenant, &layer).await?)
		};
		if let Some((observed, special)) = read {
			let old = files(blobs, tenant, &version(tx, previous).await?).await?;
			let new = files(blobs, tenant, &current).await?;
			let lower = files(blobs, tenant, &version(tx, layer.base_version_id).await?).await?;
			let mut next_lower = lower.clone();
			let mut next = observed.clone();
			let lower_conflicts = reconcile(
				blobs,
				tx,
				tenant,
				&old,
				&new,
				&mut next_lower,
				false,
				&special,
			)
			.await?;
			let conflicts =
				reconcile(blobs, tx, tenant, &old, &new, &mut next, false, &special).await?;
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
				layer.base_version_id = bases::version_with(
					blobs,
					tx,
					tenant,
					space,
					&SpaceBaseManifest::new(next_lower.clone())?,
					false,
				)
				.await?
				.id;
			}
			notices.extend(
				children_with(blobs, tx, tenant, waiting, &mut next, &special, false)
					.await?
					.notices,
			);
			if kept_upper {
				// The Pod is stopped here: a live one would have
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
				patch(blobs, tx, &mut layer, diff(&projected, &next)).await?;
			} else {
				let next_patch = diff(&next_lower, &next);
				if next_patch.is_empty() {
					layer.patch_version_id = None;
					layer.boot_patch = None;
				} else {
					patch(blobs, tx, &mut layer, next_patch).await?;
				}
				if !layer.has_volume {
					if let Some(digest) = fold::restore_checkpoint_digest(tx, &layer).await?
						&& !precomputed_checkpoint.is_some_and(|(pre, _)| pre == digest)
					{
						return Ok(StartOutcome::MeasureCheckpoint(digest));
					}
					layer.restore_bytes = fold::compute_restore_bytes_with(
						blobs,
						tx,
						tenant,
						&layer,
						precomputed_checkpoint,
					)
					.await?;
				}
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
	Ok(StartOutcome::Done(notices))
}

/// The work of a Layer whose upper was not kept (no Pod, or Stowed without a
/// copy): its lowers with its patch applied.
async fn unkept_work(
	blobs: &dyn BlobStore,
	tx: &mut Transaction,
	tenant: &str,
	layer: &TaskLayer,
) -> Result<(Files, BTreeSet<String>)> {
	let base_row = version(tx, layer.base_version_id).await?;
	let base_work = files(blobs, tenant, &base_row).await?;
	fold::recovered_work_with(blobs, tx, tenant, layer, &base_work).await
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
	.scalar_one(&mut *tx)
	.await
}

pub(crate) async fn mounted(store: &Store, tenant: &str, fence: ExecutionFence) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	lock_generation(&mut *tx, tenant, fence).await?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	if !matches!(
		PodState::parse(&pod.state),
		Some(PodState::Provisioning | PodState::Running)
	) {
		return Err(Error::Conflict("stale Task Pod generation".into()));
	}
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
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
