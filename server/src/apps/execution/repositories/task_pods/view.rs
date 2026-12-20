//! Scratch Space reads from the Space Base, a live Task Layer, or its saved
//! tree after release (#1384 decisions 2 to 4 and 6).
use super::*;
use aidash_application::{
	capabilities::pod::version::{StoredFile, StoredTree},
	ports::capabilities::{
		execution_pod::ExecutionPodSettings, files::ScratchSource, pod_operations::PodContext,
	},
};
use aidash_domain::{RunMetadata, capabilities::Digest};
use reinhardt::query::{
	Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// The most other Tasks a Space Base read lists as holding unfolded work.
const UNFOLDED: usize = 10;

/// Where `run`'s Scratch Space read goes. `named` is the Card number or Task id
/// the call gave. A Task the Run may not read is answered as one that does not
/// exist (#1271 decision 8).
pub(crate) async fn scratch_source(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	run: &RunMetadata,
	named: Option<&str>,
) -> aidash_application::Result<ScratchSource> {
	if store.capabilities.0.runner.is_none() {
		return Ok(ScratchSource::Own);
	}
	let space =
		crate::apps::execution::repositories::operations::pods::run_space(store, access, run)
			.await?;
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
				return saved_layer(store, access, &layer).await;
			}
			return Ok(ScratchSource::Own);
		}
		let tenant = access.identity.tenant.clone();
		let version = current_base(&mut **access.tx, space).await?;
		let unfolded = unfolded(access, space, run).await?;
		let read = json!({
			"source": "space_base",
			"version": version.as_ref().map(|v| v.id),
			"note": "You have no Task Layer yet, so this is the Space Base: the work completed Tasks Folded. Work other Tasks have not Folded is not here; read it with task.",
		});
		let files = match &version {
			Some(version) => stored_files(store, &mut **access.tx, &tenant, version).await?,
			None => BTreeMap::new(),
		};
		return Ok(ScratchSource::Elsewhere {
			context: Box::new(stored(store, &tenant, space, files).await?),
			read,
			unfolded,
		});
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
		return Ok(ScratchSource::Elsewhere {
			context: Box::new(context),
			read: json!({"source": "task_layer", "task": target, "live": true}),
			unfolded: Vec::new(),
		});
	}
	let Some(layer) = task_layer(&mut **access.tx, space, target).await? else {
		return Err(Error::NotFound(format!(
			"Task {target} has no Task Layer in this Scratch Space; it has written nothing here."
		))
		.into());
	};
	saved_layer(store, access, &layer).await
}

async fn saved_layer(
	store: &Store,
	access: &mut crate::authorization::access::Access,
	layer: &TaskLayer,
) -> aidash_application::Result<ScratchSource> {
	let tenant = &access.identity.tenant;
	let target = layer.task_id;
	let space = layer.scratch_space_id;
	// A person discarded a Layer that could not be saved: no copy exists. A
	// discarded missing volume still reads what preservation kept (#1710).
	if let (false, Some(at), Some(by)) = (
		layer.lost,
		layer.discarded_at,
		layer.discarded_by.as_deref(),
	) {
		return Err(Error::NotFound(unsaved::discarded_notice(target, by, at)).into());
	}
	// A stopped or released Layer is read from its last saved tree; one that
	// never saved anything shows what it started from.
	let tx = access.tx.native_mut();
	let notice = inspection::reason(layer);
	let version = if let Some(reason) = notice {
		inspection::readable(store, &mut **tx, layer)
			.await?
			.ok_or_else(|| {
				Error::NotFound(format!(
					"{reason} No saved tree is readable for Task {target}."
				))
			})?
	} else {
		match fold::recovered_version(store, tx, tenant, space, layer).await? {
			Some(version) => version,
			None => stint::version(tx, layer.base_version_id).await?,
		}
	};
	let files = stored_files(store, &mut **access.tx, tenant, &version).await?;
	Ok(ScratchSource::Elsewhere {
		context: Box::new(stored(store, tenant, space, files).await?),
		read: json!({
			"source": "task_layer",
			"task": target,
			"live": false,
			"released": !layer.has_volume,
			"as_of": layer.last_active_at,
			"version": version.id,
			"volume_status": inspection::volume_status(layer),
			"volume_reason": notice,
			"readable_version": true,
			"note": notice.map_or_else(|| "This Task's Pod is not running, so this is its last saved tree.".to_owned(),
				|reason| format!("{reason} This earlier saved tree may lack final changes.")),
		}),
		unfolded: Vec::new(),
	})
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

async fn current_base(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
) -> Result<Option<SpaceBaseVersion>> {
	Ok(SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_is_current().eq(true))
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
	let found = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column(("execution_task_layers", "task_id"))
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
			.and_where(Expr::col(("threads", "card_number")).eq(Expr::value(number)))
			.and_where(
				Expr::col(("threads", "card_thread_id"))
					.eq(Expr::value(root))
					.or(Expr::col(("threads", "id")).eq(Expr::value(root))),
			)
			.order_by(("execution_task_layers", "last_active_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	found.ok_or_else(|| missing(named))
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
			.column(("execution_task_layers", "last_active_at"))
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
			.and_where(
				Expr::col(("threads", "card_thread_id"))
					.eq(Expr::value(root))
					.or(Expr::col(("threads", "id")).eq(Expr::value(root)))
					.or(Expr::col(("threads", "card_thread_id")).in_subquery(
						Query::select()
							.column("id")
							.from("threads")
							.and_where(Expr::col("card_thread_id").eq(Expr::value(root)))
							.to_owned(),
					)),
			)
			.order_by(("execution_task_layers", "last_active_at"), Order::Desc)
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

async fn stored_files(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	version: &SpaceBaseVersion,
) -> Result<BTreeMap<String, StoredFile>> {
	let files = fold::load_base(
		store,
		tenant,
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await?;
	let keys: Vec<String> = files
		.values()
		.map(ToString::to_string)
		.collect::<std::collections::BTreeSet<String>>()
		.into_iter()
		.collect();
	let sizes = blob_sizes(tx, tenant, &keys).await?;
	Ok(files
		.into_iter()
		.filter_map(|(path, digest): (String, Digest)| {
			let size = *sizes.get(&digest.to_string())?;
			Some((
				path,
				StoredFile {
					digest,
					size: size as u64,
				},
			))
		})
		.collect())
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
	/// A non-discarded, non-`unsaved` Task Layer with a volume and active
	/// history is still waiting for its checkpoint or Fold version to commit.
	Pending,
	Unavailable,
}

async fn blob_sizes(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	keys: &[String],
) -> Result<BTreeMap<String, i64>> {
	let mut sizes: BTreeMap<String, i64> = BTreeMap::new();
	for batch in keys.chunks(512) {
		let rows = crate::database::native::query(
			&Query::select()
				.columns(["digest", "size"])
				.from("core_blobs")
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("digest").is_in(batch.iter().cloned()))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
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

async fn load_version_files(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	version_id: Uuid,
) -> Result<Option<super::fold::Files>> {
	let version = match super::stint::version(tx, version_id).await {
		Ok(v) => v,
		Err(Error::NotFound(_)) => return Ok(None),
		Err(error) => return Err(error),
	};
	match super::fold::load_base(
		store,
		tenant,
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await
	{
		Ok(files) => Ok(Some(files)),
		Err(Error::NotFound(_)) => Ok(None),
		Err(error) => Err(error),
	}
}

/// Inspect one regular file inside a persisted [`TaskLayer`] without mutating state.
pub(crate) async fn task_layer_file_stat(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	layer: &TaskLayer,
	path: &str,
) -> Result<TaskLayerFileLookup> {
	if layer.discarded
		|| layer.discarded_at.is_some()
		|| layer.thread_deleted
		|| layer.state == LayerState::Unsaved.as_str()
	{
		return Ok(TaskLayerFileLookup::Unavailable);
	}
	if layer.fold_pending
		&& layer.has_volume
		&& !layer.lost
		&& layer.state != LayerState::Released.as_str()
		&& layer.state != LayerState::Recovering.as_str()
	{
		return Ok(TaskLayerFileLookup::Pending);
	}
	if let Some(version_id) = layer.result_version_id.or(layer.retained_version_id) {
		let Some(files) = load_version_files(store, tx, tenant, version_id).await? else {
			return Ok(TaskLayerFileLookup::Unavailable);
		};
		let Some(&digest) = files.get(path) else {
			return Ok(TaskLayerFileLookup::Missing);
		};
		return found_digest_stat(tx, tenant, version_id, digest).await;
	}
	if !layer.has_volume
		|| (layer.last_stint_id.is_none()
			&& (layer.patch_version_id.is_some() || layer.inherited_version_id.is_some()))
	{
		let Some(ancestor) = load_version_files(store, tx, tenant, layer.base_version_id).await?
		else {
			return Ok(TaskLayerFileLookup::Unavailable);
		};
		let (work, special) =
			match super::fold::recovered_work(store, tx, tenant, layer, &ancestor).await {
				Ok(recovered) => recovered,
				Err(Error::NotFound(_)) => return Ok(TaskLayerFileLookup::Unavailable),
				Err(error) => return Err(error),
			};
		if special.contains(path) {
			return Ok(TaskLayerFileLookup::Missing);
		}
		let Some(&digest) = work.get(path) else {
			return Ok(TaskLayerFileLookup::Missing);
		};
		let version_id = layer.patch_version_id.unwrap_or(layer.base_version_id);
		return found_digest_stat(tx, tenant, version_id, digest).await;
	}
	if layer.last_stint_id.is_none()
		&& layer.patch_version_id.is_none()
		&& layer.inherited_version_id.is_none()
		&& layer.has_volume
	{
		return Ok(TaskLayerFileLookup::Missing);
	}
	if layer.has_volume
		&& layer.last_stint_id.is_some()
		&& !layer.lost
		&& layer.state != LayerState::Released.as_str()
		&& layer.state != LayerState::Recovering.as_str()
	{
		return Ok(TaskLayerFileLookup::Pending);
	}
	Ok(TaskLayerFileLookup::Unavailable)
}

async fn stored(
	store: &Store,
	tenant: &str,
	space: Uuid,
	files: BTreeMap<String, StoredFile>,
) -> Result<PodContext> {
	let blobs = store.capabilities.blob_store().await?;
	Ok(PodContext {
		runtime: Arc::new(StoredTree::new(blobs, tenant, files)),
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
