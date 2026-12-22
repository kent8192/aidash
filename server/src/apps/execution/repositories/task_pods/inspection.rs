//! Inspect and clear Task-affine layers under the Scratch Space access transaction.
use super::*;
use crate::authorization::access::Access;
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
	pub may_save_again: bool,
	pub discarded_at: Option<chrono::DateTime<chrono::Utc>>,
	pub discarded_by: Option<String>,
	/// `preserving` while a missing volume's newest copy is verified, then
	/// `missing`; absent while the volume is fine (#1710). A Layer that no
	/// sandbox used ends `empty`, which is not a fault and has no status.
	pub volume_status: Option<String>,
	pub volume_reason: Option<String>,
	/// Kept for readers of the earlier shape; the Layer machine retries a
	/// missing volume's checks without a block reason (#1731).
	pub preservation_blocked: Option<String>,
	pub readable_version: Option<bool>,
}

/// A saved archive covers one Stint. It cannot establish the last write.
/// Only a file tree already available to the read path counts as readable.
/// A fault only when a volume vanished before it was saved: a Layer that no
/// sandbox used released with outcome `empty`, and nothing was lost.
pub(super) fn reason(layer: &TaskLayer) -> Option<&'static str> {
	if !layer.lost {
		return None;
	}
	if layer.discarded {
		return Some(
			"The Task Layer volume is missing. A person discarded what could not be preserved, and its storage reservation was released.",
		);
	}
	Some(match LayerState::parse(&layer.state) {
		Some(LayerState::Recovering) => {
			"The Task Layer volume is missing. Storage stays reserved until its newest saved copy is verified."
		}
		_ => "The Task Layer volume is missing. Its storage reservation was released.",
	})
}

/// The volume status of the earlier read shape, derived from the state.
pub(super) fn volume_status(layer: &TaskLayer) -> Option<String> {
	if !layer.lost {
		return None;
	}
	Some(if layer.state == LayerState::Recovering.as_str() {
		"preserving".into()
	} else {
		"missing".into()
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

pub(crate) struct PreparedLayer {
	binding: Option<TaskPlacement>,
	layer: TaskLayer,
	may_clear: bool,
	may_discard: bool,
	may_save_again: bool,
	readable_version: Option<bool>,
	storage_notice: Option<String>,
}

pub(crate) async fn prepare_list(
	store: &Store,
	access: &mut Access,
	space: Uuid,
	administrator: bool,
) -> Result<Vec<PreparedLayer>> {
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
			Some(pod) if layer.has_volume && !layer.lost => {
				Some(pinned_placement(&mut **access.tx, &pod).await?)
			}
			_ => None,
		};
		let task_id = layer.task_id;
		let details = task_info(&mut **access.tx, task_id, false).await?;
		let (may_clear, may_discard, may_save_again) = if let Some((thread, status)) = details {
			let ended = status.is_terminal();
			let unsaved = layer.state == LayerState::Unsaved.as_str();
			// Ask for the Thread permissions only when an action could follow.
			let can_act = (ended || unsaved)
				&& access.allowed(thread, "thread.read").await?
				&& access.allowed(thread, "message.create").await?;
			let participant = ended && can_act;
			let open = super::unsaved::discardable(&layer);
			let may_clear = participant && layer.state == LayerState::Released.as_str();
			let may_discard = ended && open && (administrator || participant);
			let may_save_again = unsaved && (administrator || can_act);
			(may_clear, may_discard, may_save_again)
		} else {
			(false, false, false)
		};
		let readable_version = if layer.lost {
			readable(store, &mut **access.tx, &layer)
				.await
				.ok()
				.map(|v| v.is_some())
		} else {
			None
		};
		let storage_notice = storage::notice(&layer)?;
		layers.push(PreparedLayer {
			binding,
			layer,
			may_clear,
			may_discard,
			may_save_again,
			readable_version,
			storage_notice,
		});
	}
	Ok(layers)
}

pub(crate) async fn finish_list(
	store: &Store,
	space: Uuid,
	layers: Vec<PreparedLayer>,
) -> Result<Vec<LayerUsage>> {
	let mut results: Vec<_> = stream::iter(layers)
		.map(
			|PreparedLayer {
			     binding,
			     layer,
			     may_clear,
			     may_discard,
			     may_save_again,
			     readable_version,
			     storage_notice,
			 }| async move {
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
					None if layer.lost && layer.state != LayerState::Released.as_str() => None,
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
					storage_notice,
					offloaded: layer.state == LayerState::Stowed.as_str()
						&& layer.restore.is_some(),
					may_clear,
					unsaved: layer.state == LayerState::Unsaved.as_str(),
					may_discard,
					may_save_again,
					volume_status: volume_status(&layer),
					discarded_at: layer.discarded_at,
					discarded_by: layer.discarded_by,
					preservation_blocked: None,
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
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut query = Query::select();
	query
		.columns(["thread_id", "status"])
		.from("tasks")
		.and_where(Expr::col("id").eq(Expr::value(task)));
	let row = if lock {
		crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			query,
			None,
		)
		.await?
	} else {
		crate::database::native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(tx)
			.await?
	};
	row.map(|row| {
		Ok((
			row.try_get("thread_id")?,
			serde_json::from_value(serde_json::Value::String(row.try_get("status")?))?,
		))
	})
	.transpose()
}

pub(crate) async fn clear(access: &mut Access, space: Uuid, task: Uuid) -> Result<()> {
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
		task_info(&mut **access.tx, parent, true)
			.await?
			.is_some_and(|(_, status)| !status.is_terminal())
	} else {
		false
	};
	locks::space(&mut **access.tx, &tenant, space).await?;
	purge(&mut access.tx, space, task, preserve).await
}

/// Forget the Released Layer of an ended Task (ADR 0180): its rows and
/// stored copies go, or, when `preserve_result` and its parent still needs
/// the Folded result, only the copies. Refused while the Layer is still being
/// saved or released.
pub(super) async fn purge(
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
	preserve_result: bool,
) -> Result<()> {
	locks::before_delete(&mut **tx, space, task).await?;
	locks::versions(&mut **tx, space).await?;
	let Some(found) = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut rows) = lifecycle::load(tx, found.id).await? else {
		return Ok(());
	};
	if preserve_result
		&& rows.layer.result_version_id.is_some()
		&& rows.layer.result_parked != Some(true)
	{
		use reinhardt::query::{
			Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		lifecycle::forget_copies(tx, &rows).await?;
		crate::database::native::query(
			&Query::delete()
				.from_table("execution_layer_captures")
				.and_where(Expr::col("layer_id").eq(Expr::value(rows.layer.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		rows.layer.stint_delta = None;
		rows.layer.retained_version_id = None;
		rows.layer.retained_bytes = None;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &rows.layer)
			.await
			.map_err(DbError::from)?;
	} else {
		lifecycle::forget_released(tx, rows).await?;
	}
	bases::collect_versions(&mut **tx, space).await?;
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

pub(crate) struct SystemChangesPlan(SystemSource);

enum SystemSource {
	Ready(Vec<SystemChange>),
	Copy(Box<super::snapshot::Snapshot>),
	Volume {
		binding: Box<TaskPlacement>,
		claim_uid: Option<String>,
	},
}

pub(crate) async fn prepare_system_changes(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<SystemChangesPlan> {
	// The volume is read wherever the Layer holds it, live or not; a Layer
	// without one answers from its saved copy, else from what it inherited.
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|pod| pod.layer_id.is_some());
	if let Some(pod) = pod
		&& let Some(copy) = super::snapshot::Snapshot::of_copy(store, &mut **tx, &pod).await?
	{
		return Ok(SystemChangesPlan(SystemSource::Copy(Box::new(copy))));
	}
	let (binding, claim_uid) = match super::volume_placement(&mut **tx, space, task).await {
		Err(Error::NotFound(_)) => {
			if let Some(layer) = TaskLayer::objects()
				.filter(TaskLayer::field_scratch_space_id().eq(space))
				.filter(TaskLayer::field_task_id().eq(task))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.pop()
			{
				if !layer.discarded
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
						return Ok(SystemChangesPlan(SystemSource::Ready(
							layout
								.into_iter()
								.filter(|(p, _)| is_system_change_path(p))
								.map(|(path, item)| SystemChange {
									path: format!("/{path}"),
									removed: item["kind"].as_str() == Some("deleted"),
								})
								.collect(),
						)));
					}
				}
				return Ok(SystemChangesPlan(SystemSource::Ready(Vec::new())));
			}
			return Err(Error::NotFound("Task Pod".into()));
		}
		result => result?,
	};
	Ok(SystemChangesPlan(SystemSource::Volume {
		binding: Box::new(binding),
		claim_uid,
	}))
}

pub(crate) async fn finish_system_changes(
	store: &Store,
	plan: SystemChangesPlan,
) -> Result<Vec<SystemChange>> {
	match plan.0 {
		SystemSource::Ready(changes) => Ok(changes),
		SystemSource::Copy(snapshot) => system_changes_of(&snapshot).await,
		SystemSource::Volume { binding, claim_uid } => {
			let snapshot = super::snapshot::Snapshot::from_volume(
				crate::bootstrap::operation_runner(store)?,
				*binding,
				claim_uid,
			);
			system_changes_of(&snapshot).await
		}
	}
}

async fn system_changes_of(snapshot: &super::snapshot::Snapshot) -> Result<Vec<SystemChange>> {
	let entries = snapshot.entries().await?;
	Ok(entries
		.into_iter()
		.filter(|(p, _)| is_system_change_path(p))
		.map(|(path, entry)| SystemChange {
			path: format!("/{path}"),
			removed: matches!(entry, super::snapshot::Entry::Deleted),
		})
		.collect())
}
