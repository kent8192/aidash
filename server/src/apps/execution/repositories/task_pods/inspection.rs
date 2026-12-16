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
	pub volume_status: Option<String>,
	pub volume_reason: Option<String>,
	/// Why preserving the missing volume is blocked, from its last attempt.
	/// Retries continue; a person may discard the Layer meanwhile (#1710).
	pub preservation_blocked: Option<String>,
	pub readable_version: Option<bool>,
}

/// A saved archive covers one Stint. It cannot establish the last write.
/// Only a file tree already available to the read path counts as readable.
pub(super) fn reason(layer: &TaskLayer) -> Option<&'static str> {
	let status = layer.volume_status.as_deref()?;
	if layer.discarded_at.is_some() {
		return Some(
			"The Task Layer volume is missing. A person discarded what could not be preserved, and its storage reservation was released.",
		);
	}
	Some(match status {
		"preserving" => {
			"The Task Layer volume is missing. Storage stays reserved until preservation and the final checks succeed."
		}
		"unidentified" => {
			"The claim returned, but its original volume could not be verified. Capture and release are paused."
		}
		_ => "The Task Layer volume is missing. Its storage reservation was released.",
	})
}

pub(super) async fn readable(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
) -> Result<Option<SpaceBaseVersion>> {
	for id in [layer.result_version_id, layer.retained_version_id]
		.into_iter()
		.flatten()
	{
		let Some(version) = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(id))
			.filter(SpaceBaseVersion::field_tenant().eq(layer.tenant.clone()))
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(layer.scratch_space_id))
			.all_with_executor(tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			continue;
		};
		let blobs = store.capabilities.blob_store().await?;
		let manifest = version
			.digest
			.parse()
			.map_err(|_| Error::Invalid("invalid saved tree digest".into()))?;
		if !blobs.exists(&layer.tenant, manifest).await? {
			continue;
		}
		let files = fold::load_base(
			store,
			&layer.tenant,
			&version.digest,
			version.manifest_bytes as u64,
		)
		.await?;
		let mut present = true;
		for digest in files.values() {
			if !blobs.exists(&layer.tenant, *digest).await? {
				present = false;
				break;
			}
		}
		if present {
			return Ok(Some(version));
		}
	}
	Ok(None)
}

pub(crate) async fn restart_notice(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Option<String>> {
	let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	let Some(reason) = reason(&layer) else {
		return Ok(None);
	};
	let availability = match readable(store, tx, &layer).await {
		Ok(Some(_)) => "An earlier saved tree is readable. It may lack final changes.",
		Ok(None) => "No saved tree is readable.",
		Err(_) => "Saved tree availability could not be confirmed.",
	};
	Ok(Some(format!("{reason} {availability}")))
}

pub(super) fn require_complete(layer: &TaskLayer) -> Result<()> {
	if let Some(reason) = reason(layer) {
		return Err(Error::Conflict(format!(
			"{reason} Final writes cannot be verified. Choose from: \"fresh\" to start from the Space Base."
		)));
	}
	Ok(())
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
			Some(pod) if layer.volume_status.is_none() => {
				Some(pinned_placement(&mut **access.tx, &pod).await?)
			}
			_ => None,
		};
		let task_id = layer.task_id;
		let details = task_info(&mut **access.tx, task_id, false).await?;
		let (may_clear, may_discard) = if let Some((thread, status)) = details {
			let ended = status.is_terminal();
			let participant = ended
				&& access.allowed(thread, "thread.read").await?
				&& access.allowed(thread, "message.create").await?;
			let open = ((layer.volume_status.is_none() && layer.unsaved_at.is_some())
				|| super::unsaved::stuck(&layer))
				&& layer.released_at.is_none()
				&& layer.discarded_at.is_none();
			let may_clear =
				participant && (layer.volume_status.is_none() || layer.released_at.is_some());
			(may_clear, ended && open && (administrator || participant))
		} else {
			(false, false)
		};
		let readable_version = if layer.volume_status.is_some() {
			readable(store, &mut **access.tx, &layer)
				.await
				.ok()
				.map(|v| v.is_some())
		} else {
			None
		};
		layers.push((binding, layer, may_clear, may_discard, readable_version));
	}
	let mut results: Vec<_> = stream::iter(layers)
		.map(
			|(binding, layer, may_clear, may_discard, readable_version)| async move {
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
					None if layer.volume_status.is_some() && layer.released_at.is_none() => None,
					None => Some(retained),
				};
				Ok::<_, Error>(LayerUsage {
					layer_id: layer.id,
					volume_reason: reason(&layer).map(str::to_owned),
					readable_version,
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
					volume_status: layer.volume_status,
					preservation_blocked: layer.preservation_blocked,
				})
			},
		)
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
		if crate::database::sweep::active() {
			query
				.lock(LockType::Update)
				.lock_behavior(reinhardt::query::LockBehavior::Nowait);
		} else {
			// lock-wait: interactive edits serialize this required row through commit.
			query.lock(LockType::Update);
		}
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
		let held = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
			.all_with_executor(tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		if held.volume_status.is_some() {
			return Err(Error::Conflict(
				"Waiting for Task Layer preservation and volume verification".into(),
			));
		}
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
			use reinhardt::query::{
				Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
			};
			for table in ["execution_layer_captures", "execution_layer_checkpoints"] {
				crate::database::native::query(
					&Query::delete()
						.from_table(table)
						.and_where(Expr::col("layer_id").eq(Expr::value(layer.id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
			}
			layer.stint_delta = None;
			layer.volume_status = None;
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
