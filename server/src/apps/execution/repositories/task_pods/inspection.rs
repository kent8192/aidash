//! Inspect and clear Task-affine layers under the Scratch Space access transaction.
use super::*;
use crate::authorization::access::Access;
use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime;
use aidash_domain::TaskStatus;
use futures_util::{StreamExt as _, stream};

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct LayerUsage {
	pub layer_id: Uuid,
	pub task_id: Uuid,
	/// Allocated PVC bytes, absent if the measurement could not be obtained.
	pub used_bytes: Option<u64>,
	/// The full Space charge, including an outstanding growth reservation.
	pub allocated_bytes: u64,
	pub storage_ceiling_bytes: Option<u64>,
	pub storage_notice: Option<String>,
	pub offloaded: bool,
	pub may_clear: bool,
	/// The ended Task's checkpoint could not be saved, so its volume is kept
	/// until a person discards it (#1402).
	pub unsaved: bool,
	pub may_discard: bool,
	pub discarded_at: Option<chrono::DateTime<chrono::Utc>>,
	pub discarded_by: Option<String>,
}

pub(crate) async fn list(
	store: &Store,
	access: &mut Access,
	space: Uuid,
	administrator: bool,
) -> Result<Vec<LayerUsage>> {
	let stored = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?;
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_layer_id().is_not_null())
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?;
	let mut pods: std::collections::HashMap<_, _> = pods
		.into_iter()
		.filter_map(|p| p.layer_id.map(|id| (id, p)))
		.collect();
	let mut layers = Vec::new();
	for layer in stored {
		let binding = match pods.remove(&layer.id) {
			Some(pod) => Some(pinned_placement(&mut **access.tx, &pod).await?),
			None => None,
		};
		let task_id = layer.task_id;
		let details = task_info(&mut **access.tx, task_id, false).await?;
		let (may_clear, may_discard) = if let Some((thread, status)) = details {
			let ended = status.is_terminal();
			let participant = ended
				&& access.allowed(thread, "thread.read").await?
				&& access.allowed(thread, "message.create").await?;
			let open = layer.unsaved_at.is_some()
				&& layer.released_at.is_none()
				&& layer.discarded_at.is_none();
			(participant, ended && open && (administrator || participant))
		} else {
			(false, false)
		};
		layers.push((binding, layer, may_clear, may_discard));
	}
	let mut results: Vec<_> = stream::iter(layers)
		.map(|(binding, layer, may_clear, may_discard)| async move {
			let task_id = layer.task_id;
			let retained = layer.retained_bytes.unwrap_or_default() as u64;
			let allocated_bytes = binding.as_ref().map_or(0, |b| b.capacity.storage_bytes);
			let used_bytes = match binding {
				Some(binding) => bound_runner(store, &layer.tenant, binding)
					.await?
					.scratch_bytes(space)
					.await
					.ok()
					.map(|bytes| bytes.saturating_add(retained)),
				None => Some(retained),
			};
			Ok::<_, Error>(LayerUsage {
				layer_id: layer.id,
				task_id,
				used_bytes,
				allocated_bytes,
				storage_ceiling_bytes: layer.storage_ceiling_bytes.map(|n| n as u64),
				storage_notice: storage::notice(&layer)?,
				offloaded: layer.released_at.is_some()
					&& layer.restore_bytes.is_some()
					&& layer.discarded_at.is_none(),
				may_clear,
				unsaved: layer.unsaved_at.is_some(),
				may_discard,
				discarded_at: layer.discarded_at,
				discarded_by: layer.discarded_by,
			})
		})
		.buffer_unordered(4)
		.collect::<Vec<_>>()
		.await
		.into_iter()
		.collect::<Result<_>>()?;
	results.sort_by_key(|layer| layer.task_id);
	Ok(results)
}

pub(super) async fn task_info(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	lock: bool,
) -> Result<Option<(Uuid, TaskStatus)>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut query = Query::select();
	query
		.columns(["thread_id", "status"])
		.from("tasks")
		.and_where(Expr::col("id").eq(Expr::value(task)));
	if lock {
		query.lock(LockType::Update);
	}
	let row = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(tx)
		.await?;
	row.map(|row| {
		Ok((
			row.try_get("thread_id")?,
			serde_json::from_value(serde_json::Value::String(row.try_get("status")?))?,
		))
	})
	.transpose()
}

pub(crate) async fn clear(
	store: &Store,
	access: &mut Access,
	space: Uuid,
	task: Uuid,
) -> Result<()> {
	let (thread, status) = task_info(&mut **access.tx, task, true)
		.await?
		.ok_or(Error::Forbidden)?;
	access.require_thread(thread, "thread.read").await?;
	access.require_thread(thread, "message.create").await?;
	if !status.is_terminal() {
		return Err(Error::Conflict(
			"Only an ended Task Layer can be cleared".into(),
		));
	}
	let tenant = access.identity.tenant.clone();
	lock_space(&mut **access.tx, &tenant, space).await?;
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let parent = crate::database::native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column("parent_id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?
	.flatten();
	let preserve = if let Some(parent) = parent {
		task_info(&mut **access.tx, parent, false)
			.await?
			.is_some_and(|(_, status)| !status.is_terminal())
	} else {
		false
	};
	purge(store, &mut **access.tx, &tenant, space, task, preserve).await
}

pub(super) async fn purge(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	preserve_result: bool,
) -> Result<()> {
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(pod) = pod {
		let binding = pinned_placement(&mut *tx, &pod).await?;
		bound_runner(store, tenant, binding)
			.await?
			.delete(&space.to_string())
			.await
			.map_err(Error::from)?;
		TaskPod::objects()
			.delete_with_executor(&mut *tx, pod.id)
			.await
			.map_err(DbError::from)?;
	}
	if let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
	{
		if preserve_result && layer.result_version_id.is_some() && layer.result_parked != Some(true)
		{
			layer.retained_version_id = None;
			layer.retained_bytes = None;
			TaskLayer::objects()
				.save_with_executor(tx, &layer)
				.await
				.map_err(DbError::from)?;
		} else {
			TaskLayer::objects()
				.delete_with_executor(tx, layer.id)
				.await
				.map_err(DbError::from)?;
		}
		bases::collect_versions(tx, space).await?;
	}
	Ok(())
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SystemChange {
	pub path: String,
	pub removed: bool,
}

fn is_system_change_path(p: &str) -> bool {
	![
		"work",
		"scratch",
		"proc",
		"sys",
		"dev",
		"run",
		"tmp",
		".aidash-helpers",
		"var/lib/docker",
		"var/cache/aidash-packages",
	]
	.iter()
	.any(|root| p == *root || p.strip_prefix(root).is_some_and(|v| v.starts_with('/')))
}

pub(crate) async fn system_changes(
	store: &Store,
	access: &mut Access,
	space: Uuid,
	task: Uuid,
) -> Result<Vec<SystemChange>> {
	system_changes_in(store, access.tx.native_mut(), space, task).await
}

pub(super) async fn system_changes_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<Vec<SystemChange>> {
	let binding = match existing(&mut **tx, space, task).await {
		Err(Error::NotFound(_)) => {
			if let Some(layer) = TaskLayer::objects()
				.filter(TaskLayer::field_scratch_space_id().eq(space))
				.filter(TaskLayer::field_task_id().eq(task))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.pop()
			{
				if layer.discarded_at.is_none()
					&& let Some(inherited_id) = layer.inherited_version_id
				{
					let inherited = stint::version(tx, inherited_id).await?;
					let manifest = fold::load_base(
						store,
						&layer.tenant,
						&inherited.digest,
						inherited.manifest_bytes as u64,
					)
					.await?;
					if let Some(layout_digest) = manifest.get("layout.json") {
						let layout: std::collections::BTreeMap<String, serde_json::Value> =
							serde_json::from_slice(
								&fold::blob(
									store,
									&layer.tenant,
									*layout_digest,
									aidash_domain::scratch::fold::MAX_BYTES,
								)
								.await?,
							)?;
						return Ok(layout
							.into_iter()
							.filter(|(p, _)| is_system_change_path(p))
							.map(|(path, item)| SystemChange {
								path: format!("/{path}"),
								removed: item["kind"].as_str() == Some("deleted"),
							})
							.collect());
					}
				}
				return Ok(Vec::new());
			}
			return Err(Error::NotFound("Task Pod".into()));
		}
		result => result?,
	};
	let snapshot = super::snapshot::Snapshot {
		runner: crate::bootstrap::operation_runner(store)?,
		binding,
		id: Uuid::new_v4(),
	};
	let entries = snapshot.entries().await;
	let release = snapshot.release().await;
	let entries = entries?;
	release?;
	Ok(entries
		.into_iter()
		.filter(|(p, _)| is_system_change_path(p))
		.map(|(path, entry)| SystemChange {
			path: format!("/{path}"),
			removed: matches!(entry, super::snapshot::Entry::Deleted),
		})
		.collect())
}
