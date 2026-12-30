//! Inspect and clear Task-affine layers under the Scratch Space access transaction.
use super::*;
use crate::authorization::access::Access;
use aidash_domain::agent_result::{PodNotice, SavedTree};
use aidash_domain::{TaskStatus, scratch::lifecycle::MaterializationState};
use materialize::read::ReadyTree;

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

/// Whether the volume `layer` last had vanished before it was saved. `lost`
/// alone also covers a Layer that started afresh since and has a new volume.
fn volume_missing(layer: &TaskLayer) -> bool {
	layer.lost && !layer.has_volume
}

/// A saved archive covers one Stint. It cannot establish the last write.
/// Only a file tree already available to the read path counts as readable.
/// A fault only when a volume vanished before it was saved: a Layer that no
/// sandbox used released with outcome `empty`, and nothing was lost.
pub(super) fn reason(layer: &TaskLayer) -> Option<&'static str> {
	if !volume_missing(layer) {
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
	if !volume_missing(layer) {
		return None;
	}
	Some(if layer.state == LayerState::Recovering.as_str() {
		"preserving".into()
	} else {
		"missing".into()
	})
}

/// The newest of `layer`'s folded and retained trees whose manifest and files
/// are all stored. Answered from the catalogue alone: a blob is stored while
/// it is catalogued and no deletion fences it (ADR 0255 §1a).
pub(super) async fn readable(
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
		if !stored(&mut *tx, &version).await? {
			continue;
		}
		// An archive is read over the base and the patch it was kept for.
		if Some(version.id) == layer.retained_version_id
			&& fold::final_children::archived(layer)
			&& !lowers_stored(&mut *tx, layer).await?
		{
			continue;
		}
		return Ok(Some(version));
	}
	Ok(None)
}

/// Whether the base and the saved patch `layer` names are stored.
async fn lowers_stored(tx: &mut dyn TransactionExecutor, layer: &TaskLayer) -> Result<bool> {
	for id in [Some(layer.base_version_id), layer.patch_version_id]
		.into_iter()
		.flatten()
	{
		let version = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(id))
			.filter(SpaceBaseVersion::field_tenant().eq(layer.tenant.clone()))
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(layer.scratch_space_id))
			.all_with_executor(tx)
			.await
			.map_err(DbError::from)?
			.pop();
		match version {
			Some(version) if stored(&mut *tx, &version).await? => {}
			_ => return Ok(false),
		}
	}
	Ok(true)
}

/// Whether the catalogue holds `version`'s manifest and every file it names.
async fn stored(tx: &mut dyn TransactionExecutor, version: &SpaceBaseVersion) -> Result<bool> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut wanted = bases::members(&mut *tx, version.id).await?;
	wanted.insert(version.digest.clone());
	let wanted: Vec<_> = wanted.into_iter().collect();
	for chunk in wanted.chunks(512) {
		let fenced = Query::select()
			.expr(Expr::value(1))
			.from("core_blob_deletions")
			.and_where(
				Expr::col(("core_blob_deletions", "tenant")).equals(("core_blobs", "tenant")),
			)
			.and_where(
				Expr::col(("core_blob_deletions", "digest")).equals(("core_blobs", "digest")),
			)
			.to_owned();
		let held = crate::database::native::query_scalar::<String>(
			&Query::select()
				.column("digest")
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(version.tenant.clone()))
				.and_where(Expr::col("digest").is_in(chunk.iter().cloned()))
				.and_where(Expr::not_exists(fenced))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		if held.len() != chunk.len() {
			return Ok(false);
		}
	}
	Ok(true)
}

pub(crate) async fn restart_notice(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Option<PodNotice>> {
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
	let saved = match readable(tx, &layer).await {
		Ok(Some(_)) => SavedTree::Readable,
		Ok(None) => SavedTree::Absent,
		Err(_) => SavedTree::Unconfirmed,
	};
	Ok(Some(PodNotice::Restart {
		reason: reason.to_string(),
		saved,
	}))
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
			Some(pod) if layer.has_volume => Some(pinned_placement(&mut **access.tx, &pod).await?),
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
				&& access.allowed_shown(thread, "message.create").await?;
			let participant = ended && can_act;
			let open = super::unsaved::discardable(&layer);
			let may_clear = participant
				&& layer.state == LayerState::Released.as_str()
				&& !folding(access.tx.native_mut(), &layer, status).await?;
			let may_discard = ended && open && (administrator || participant);
			let may_save_again = unsaved && (administrator || can_act);
			(may_clear, may_discard, may_save_again)
		} else {
			(false, false, false)
		};
		let readable_version = if volume_missing(&layer) {
			readable(&mut **access.tx, &layer)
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
	let outcomes = crate::database::provider_io::map_isolated_roots(
		layers,
		4,
		|PreparedLayer {
		     binding,
		     layer,
		     may_clear,
		     may_discard,
		     may_save_again,
		     readable_version,
		     storage_notice,
		 }| {
			let store = store.clone();
			move |outside| {
				Box::pin(async move {
					let task_id = layer.task_id;
					let retained = layer.retained_bytes.unwrap_or_default() as u64;
					let allocated_bytes = binding.as_ref().map_or(0, |b| b.capacity.storage_bytes);
					let used_bytes = match binding {
						Some(binding) => {
							let runner = bound_runner(&store, &layer.tenant, binding).await?;
							runner
								.scratch_bytes(outside, space)
								.await
								.ok()
								.map(|bytes| bytes.saturating_add(retained))
						}
						None if volume_missing(&layer)
							&& layer.state != LayerState::Released.as_str() =>
						{
							None
						}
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
				})
			}
		},
	)
	.await;
	let mut results = outcomes
		.into_iter()
		.map(|outcome| outcome.map_err(|error| Error::Conflict(error.to_string()))?)
		.collect::<Result<Vec<_>>>()?;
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
	crate::apps::workspaces::repositories::conducted::hold_of_task(&mut access.tx, task).await?;
	let (thread, status) =
		task_info(&mut **access.tx, task, true)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
	access.require_thread(thread, "thread.read").await?;
	access.require_thread(thread, "message.create").await?;
	if !status.is_terminal() {
		return Err(Error::Conflict(
			"Only an ended Task Layer can be cleared".into(),
		));
	}
	let tenant = access.identity.tenant.clone();
	clear_ended(access.tx.native_mut(), &tenant, space, task, status).await
}

/// Clear the Layer of `task`, which ended with `status`. The caller holds
/// that Task's row and has checked who asks.
pub(super) async fn clear_ended(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	status: TaskStatus,
) -> Result<()> {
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
	.scalar_optional(&mut **tx)
	.await?
	.flatten();
	let running = if let Some(parent) = parent {
		task_info(&mut **tx, parent, true)
			.await?
			.is_some_and(|(_, status)| !status.is_terminal())
	} else {
		false
	};
	locks::space(&mut **tx, tenant, space).await?;
	// A completed parent still needs the result until its own Fold took it
	// in. That Fold settles under the Space lock, so ask only while holding it.
	let preserve = running
		|| match parent {
			Some(parent) => fold::folding(tx, space, parent).await?,
			None => false,
		};
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(layer) = &layer
		&& folding(tx, layer, status).await?
	{
		return Err(Error::Conflict(
			"The Task Layer's changes are still being folded. Clear it once they are.".into(),
		));
	}
	purge(tx, space, task, preserve).await
}

/// Whether a completed Task's Layer still holds changes that are about to be
/// folded; clearing it now would lose them. One whose newest copy waits for
/// storage can be cleared: no Fold is due until its tree is built, and clearing
/// may be what frees the storage.
async fn folding(
	tx: &mut crate::database::native::Transaction,
	layer: &TaskLayer,
	status: TaskStatus,
) -> Result<bool> {
	if !layer.fold_pending || status != TaskStatus::Completed {
		return Ok(false);
	}
	let copy = if layer.discarded {
		None
	} else {
		inherit::newest(tx, layer).await?
	};
	Ok(copy.is_none_or(|copy| {
		copy.materialization_state != MaterializationState::QuotaBlocked.as_str()
	}))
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
	// Acquire the Scratch Space advisory lock before locking task-pod rows so
	// lifecycle::load's space lock follows the canonical order even when purge
	// is called directly without clear_ended.
	locks::space(&mut **tx, &found.tenant, space).await?;
	locks::before_delete(&mut **tx, space, task).await?;
	locks::versions(&mut **tx, space).await?;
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

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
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
	/// The upper of a saved copy.
	Copy {
		tenant: String,
		tree: Box<ReadyTree>,
	},
	/// A saved copy whose tree is not ready: asked for, then retried.
	Waiting {
		tenant: String,
		layer: Uuid,
		wait: inherit::TreeWait,
	},
	/// A saved copy that will never be readable.
	Failed(Error),
	/// Nothing was saved: what the Layer inherited.
	Inherited {
		tenant: String,
		version: Box<SpaceBaseVersion>,
	},
	Volume {
		binding: Box<TaskPlacement>,
		claim_uid: Option<String>,
	},
}

/// Decide where `task`'s system changes are read from, using the database
/// alone. A volume is read wherever the Layer holds it, live or not, so
/// writes after its last checkpoint are seen. A Layer without one answers
/// from its saved copy, else from what it inherited.
pub(crate) async fn prepare_system_changes(
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<SystemChangesPlan> {
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(layer) = layer.as_ref().filter(|layer| !layer.has_volume) {
		let tenant = layer.tenant.clone();
		match inherit::stowed(tx, layer).await? {
			inherit::Stowed::Ready(tree) => {
				return Ok(SystemChangesPlan(SystemSource::Copy {
					tenant,
					tree: Box::new(tree),
				}));
			}
			inherit::Stowed::Waiting(wait) => {
				return Ok(SystemChangesPlan(SystemSource::Waiting {
					tenant,
					layer: layer.id,
					wait,
				}));
			}
			inherit::Stowed::Failed(error) => {
				return Ok(SystemChangesPlan(SystemSource::Failed(error)));
			}
			inherit::Stowed::Unsaved => {}
		}
	}
	match super::volume_placement(&mut **tx, space, task).await {
		Err(Error::NotFound(_)) => {}
		found => {
			let (binding, claim_uid) = found?;
			return Ok(SystemChangesPlan(SystemSource::Volume {
				binding: Box::new(binding),
				claim_uid,
			}));
		}
	}
	let layer = layer.ok_or_else(|| Error::NotFound("Task Pod".into()))?;
	Ok(SystemChangesPlan(
		match layer.inherited_version_id.filter(|_| !layer.discarded) {
			Some(id) => SystemSource::Inherited {
				version: Box::new(stint::version(tx, id).await?),
				tenant: layer.tenant,
			},
			None => SystemSource::Ready(Vec::new()),
		},
	))
}

/// Read what [`prepare_system_changes`] planned, with no transaction open.
pub(crate) async fn finish_system_changes(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	plan: SystemChangesPlan,
) -> Result<Vec<SystemChange>> {
	crate::database::provider_io::require_no_transaction("Task Layer system changes");
	match plan.0 {
		SystemSource::Ready(changes) => Ok(changes),
		SystemSource::Copy { tenant, tree } => {
			let blobs = store.capabilities.blob_store().await?;
			let upper = materialize::read::upper_manifest(blobs.as_ref(), &tenant, &tree).await?;
			Ok(system_changes_in(upper))
		}
		SystemSource::Waiting {
			tenant,
			layer,
			wait,
		} => {
			inherit::request_stowed(outside, store, &tenant, layer, &wait).await?;
			Err(wait.pending())
		}
		SystemSource::Failed(error) => Err(error),
		SystemSource::Inherited { tenant, version } => {
			let manifest = fold::load_base(
				store,
				&tenant,
				&version.digest,
				version.manifest_bytes as u64,
			)
			.await?;
			let Some(layout) = manifest.get("layout.json") else {
				return Ok(Vec::new());
			};
			Ok(system_changes_in(serde_json::from_slice(
				&fold::blob(
					store,
					&tenant,
					*layout,
					aidash_domain::scratch::fold::MAX_BYTES,
				)
				.await?,
			)?))
		}
		SystemSource::Volume { binding, claim_uid } => {
			let snapshot = super::snapshot::Snapshot::from_volume(
				crate::bootstrap::operation_runner(store)?,
				*binding,
				claim_uid,
			);
			system_changes_of(outside, &snapshot).await
		}
	}
}

/// The system changes a stored layout or Upper manifest lists.
fn system_changes_in(
	layout: std::collections::BTreeMap<String, serde_json::Value>,
) -> Vec<SystemChange> {
	layout
		.into_iter()
		.filter(|(p, _)| is_system_change_path(p))
		.map(|(path, item)| SystemChange {
			path: format!("/{path}"),
			removed: item["kind"].as_str() == Some("deleted"),
		})
		.collect()
}

async fn system_changes_of(
	outside: &mut aidash_application::OutsideTx,
	snapshot: &super::snapshot::Snapshot,
) -> Result<Vec<SystemChange>> {
	let entries = snapshot.entries(outside).await?;
	Ok(entries
		.into_iter()
		.filter(|(p, _)| is_system_change_path(p))
		.map(|(path, entry)| SystemChange {
			path: format!("/{path}"),
			removed: matches!(entry, super::snapshot::Entry::Deleted),
		})
		.collect())
}
