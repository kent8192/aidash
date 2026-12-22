//! Scratch Space publication plans and resumable, digest-addressed transfers.
mod ownership;
mod reconcile;
mod staging;
#[cfg(test)]
mod tests;
use super::{dependencies, repository as db, tools::MAINTENANCE};
use crate::apps::execution::repositories::capability_objects::{PendingObject, SealedObject};
use crate::{Error, Result, authorization::access::Access, store::Store};
use crate::{
	apps::{
		execution::{
			models::RunInput,
			repositories::task_pods::{self, Unchanged},
		},
		workspaces::repositories::lineage::outputs::Source,
	},
	database::sweep,
};
use aidash_application::{
	capabilities::pod::files as pod_files,
	drive::Change,
	ports::capabilities::{
		execution_pod::{FileManifestRequest, ManifestFile},
		pod_operations::PodContext,
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	Run, RunMetadata,
	capabilities::files::FileSelector,
	drive::{self, IndexSelection, Publish, PublishBase},
	nodes::{NodeAddress, NodeName},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use ownership::Claim;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, BinOper, Expr, ExprTrait, Order, Query, SimpleExpr, types::PgBinOper,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use staging::Staging;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
struct Plan {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	exchange: Option<Exchange>,
	#[serde(default)]
	destination: String,
	/// Captured from the runtime that supplied the source manifest.
	/// Jobs accepted before Task fencing cannot safely resume publication.
	#[serde(default)]
	fence: Option<aidash_domain::scratch::execution_pod::ExecutionFence>,
	/// Freeze the managed observations when accepting the call. Later reads by
	/// the same Run belong to its next publication, including during a retry.
	#[serde(default)]
	dependencies: Vec<Uuid>,
	#[serde(default)]
	control_revision: i64,
	#[serde(default)]
	csv_keys: BTreeMap<String, String>,
	node: String,
	base: PublishBase,
	changes: Vec<Change>,
	files: Vec<ManifestFile>,
	/// The sandbox path each published path is copied from.
	#[serde(default)]
	sources: BTreeMap<String, String>,
	/// Which of those files the Task left as its Space Base has them.
	#[serde(default)]
	unchanged: Unchanged,
	requester: String,
}

impl Plan {
	/// Where each file of the proposal comes from, with the content it had there.
	/// A merge may publish other content under the same path.
	fn sources(&self) -> BTreeMap<String, Source> {
		self.changes
			.iter()
			.filter_map(|change| {
				let Change::Put {
					path, digest, size, ..
				} = change
				else {
					return None;
				};
				let from = self.sources.get(path)?;
				let source = Source::Sandbox {
					path: from.clone(),
					unchanged_in: self.unchanged.base_of(from),
					digest: digest.clone(),
					bytes: u64::try_from(*size).ok(),
				};
				Some((path.clone(), source))
			})
			.collect()
	}
}

/// The published source retains the verified blob after the originating Pod stops.
#[derive(Debug, Serialize, Deserialize)]
struct Exchange {
	root: Uuid,
	thread: Uuid,
	attachments: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
struct Job {
	id: Uuid,
	tenant: String,
	drive_id: Uuid,
	run_id: Uuid,
	task_id: Uuid,
	author: String,
	plan: Plan,
	state: String,
	result: Option<String>,
	attempts: i64,
}

#[derive(Deserialize)]
struct Digest {
	digest: String,
}

pub(super) async fn publish(
	store: &Store,
	mut access: Access,
	run: &Run,
	input: Publish,
	key: &str,
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	let operation = Uuid::new_v5(&run.id, format!("drive_publish:{key}").as_bytes());
	let node = publishing_node(&mut access, &run.metadata()).await?;
	let (drive, grant) = db::drive(&mut access, &node, false).await?;
	if !grant.may_request_work {
		return access.finish(Err(Error::Forbidden)).await;
	}
	if let Some(existing) = load(access.tx.as_mut(), &tenant, operation).await? {
		let value = status_value(&mut access, &existing).await;
		return access.finish(value).await;
	}
	// Placement releases the transaction (ADR 0255 §4), so what is read for
	// the job below is read under the one it rejoined. Phase 3 checks the
	// Drive and the grant again.
	let context = pod(store, &mut access, &run.metadata()).await?;
	let requester = requester(access.tx.as_mut(), &tenant, run.task_id, &grant.person).await?;
	let default_destination = if input.destination.trim_matches('/').is_empty() {
		byproducts_destination(&mut access, run, &grant.person).await?
	} else {
		None
	};
	access.finish(Ok(())).await?;

	let selected = manifest(&context, &input.sources).await?;
	let unchanged = task_pods::unchanged(
		store,
		&tenant,
		run.task_id,
		selected
			.values()
			.map(|file| (file.path.as_str(), file.sha256.as_str()))
			.collect(),
	)
	.await?;
	let to_index = match &input.index {
		IndexSelection::Selector(selector) => {
			manifest(&context, selector).await?.into_keys().collect()
		}
		IndexSelection::None(_) => BTreeSet::new(),
	};
	let destination = default_destination
		.as_deref()
		.unwrap_or_else(|| input.destination.trim_matches('/'));
	if !destination.is_empty() {
		aidash_domain::registry::rules::validate_path(destination)?;
	}
	let private_destination = destination.starts_with("private/");
	let mut access = recheck(store, run).await?;
	let (fresh, grant) = db::drive(&mut access, &node, true).await?;
	if fresh.id != drive.id || !grant.may_request_work {
		return access.finish(Err(Error::Forbidden)).await;
	}
	if let Some(existing) = load(access.tx.as_mut(), &tenant, operation).await? {
		let value = status_value(&mut access, &existing).await;
		return access.finish(value).await;
	}
	let mut changes = Vec::new();
	let mut sources = BTreeMap::new();
	let mut paths = BTreeSet::new();
	for file in selected.values() {
		let path = if destination.is_empty() {
			file.path.clone()
		} else {
			format!("{destination}/{}", file.path)
		};
		let path = drive::path(&path)?.to_owned();
		if !grant.authority().writes(&path)
			|| drive::private_owner(&path).is_some() && !private_destination
		{
			return access.finish(Err(Error::Forbidden)).await;
		}
		let size = i64::try_from(file.size)
			.map_err(|_| Error::Invalid("Drive file size is out of range".into()))?;
		let media_type = mime_guess::from_path(&path)
			.first_or_octet_stream()
			.to_string();
		paths.insert(path.clone());
		sources.insert(path.clone(), file.path.clone());
		changes.push(Change::Put {
			path,
			digest: file.sha256.clone(),
			size,
			media_type,
			index: to_index.contains(&file.path),
		});
	}
	if input.sources.sync {
		let mut query = db::snapshot(&fresh, &tenant, fresh.head)?;
		db::readable(&mut query, &grant);
		for entry in db::rows::<db::Entry>(access.tx.as_mut(), &query).await? {
			let path = entry.file.path;
			let relative = if destination.is_empty() {
				Some(path.as_str())
			} else {
				path.strip_prefix(destination)
					.and_then(|path| path.strip_prefix('/'))
			};
			if !paths.contains(&path)
				&& (drive::private_owner(&path).is_none() || private_destination)
				&& grant.authority().writes(&path)
				&& relative
					.is_some_and(|path| input.sources.paths.iter().any(|root| under(path, root)))
			{
				changes.push(Change::Trash { path });
			}
		}
	}
	for (path, key) in &input.csv_keys {
		if !paths.contains(path) || !path.to_ascii_lowercase().ends_with(".csv") || key.is_empty() {
			return access
				.finish(Err(Error::Invalid(
					"csv_keys must name selected CSV files and nonempty columns".into(),
				)))
				.await;
		}
	}
	let fence = context
		.runtime
		.execution_fence()
		.filter(|fence| fence.task_id == run.task_id)
		.ok_or_else(|| Error::Conflict("Drive source has no Task generation".into()))?;
	let plan = Plan {
		exchange: None,
		destination: destination.to_owned(),
		fence: Some(fence),
		control_revision: run.control_revision,
		dependencies: dependencies::observations(access.tx.as_mut(), &tenant, run.id).await?,
		csv_keys: input.csv_keys,
		node: node.to_string(),
		base: normalize_base(input.base_version)?,
		changes,
		files: selected.into_values().collect(),
		sources,
		unchanged,
		requester,
	};
	let estimated_seconds = estimate_transfer(access.tx.as_mut(), &tenant, &plan).await?;
	let result = db::insert(
		access.tx.as_mut(),
		"drive_jobs",
		[
			"id",
			"tenant",
			"drive_id",
			"run_id",
			"task_id",
			"author",
			"plan",
			"state",
			"created_at",
		],
		[
			operation.into(),
			tenant.clone().into(),
			drive.id.into(),
			run.id.into(),
			run.task_id.into(),
			grant.person.into(),
			serde_json::to_value(&plan)?.into(),
			"pending".into(),
			chrono::Utc::now().into(),
		],
	)
	.await;
	access.finish(result).await?;
	if estimated_seconds <= 60 {
		if let Some(result) = process(store, &tenant, operation).await? {
			return Ok(result);
		}
		// A competing publisher may have committed while the inline call
		// was staging. Disclose only its saved result under current access.
		let mut access = recheck(store, run).await?;
		let result = async {
			let job = load(access.tx.as_mut(), &tenant, operation)
				.await?
				.ok_or_else(|| Error::NotFound("Drive publication job not found".into()))?;
			authorize(&mut access, run, &job).await?;
			status_value(&mut access, &job).await
		}
		.await;
		let mut value = access.finish(result).await?;
		if value["status"] == "pending" {
			value["estimated_seconds"] = json!(estimated_seconds);
		}
		return Ok(value);
	}
	Ok(json!({"status":"pending","job_id":operation,"estimated_seconds":estimated_seconds}))
}

async fn estimate_transfer(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	plan: &Plan,
) -> Result<u64> {
	let mut missing: BTreeMap<_, _> = plan
		.files
		.iter()
		.map(|file| (file.sha256.as_str(), file.size))
		.collect();
	let digests: Vec<_> = missing.keys().copied().collect();
	for batch in digests.chunks(10_000) {
		let query = db::select("core_blobs", tenant)
			.and_where(db::col("digest").is_in(batch.iter().copied()))
			.to_owned();
		for known in db::rows::<Digest>(tx, &query).await? {
			missing.remove(known.digest.as_str());
		}
	}
	let bytes = missing.into_values().fold(0_u64, u64::saturating_add);
	Ok(bytes
		.div_ceil(50_000_000)
		.saturating_add((plan.changes.len() as u64).div_ceil(1000)))
}

fn normalize_base(base: PublishBase) -> Result<PublishBase> {
	let PublishBase::Paths(paths) = base else {
		return Ok(base);
	};
	let mut normalized = BTreeMap::new();
	for (path, version) in paths {
		if normalized
			.insert(drive::path(&path)?.to_owned(), version)
			.is_some()
		{
			return Err(Error::Invalid("duplicate Drive base version path".into()));
		}
	}
	Ok(PublishBase::Paths(normalized))
}

fn under(path: &str, root: &str) -> bool {
	let root = root.trim_matches('/');
	root == "."
		|| root.is_empty()
		|| path == root
		|| path
			.strip_prefix(root)
			.is_some_and(|suffix| suffix.starts_with('/'))
}

async fn byproducts_destination(
	access: &mut Access,
	run: &Run,
	requester: &str,
) -> Result<Option<String>> {
	use reinhardt::query::{PostgresQueryBuilder, QueryStatementBuilder as _};
	let mut thread = run.thread_id;
	// A conducted run uses its own Card, or a Participant has a team Thread
	// whose Card can be a planned Task under the Root Card.
	for _ in 0..3 {
		let row = crate::database::native::query(
			&Query::select()
				.columns(["card_thread_id", "conducted"].map(Alias::new))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **access.tx)
		.await?;
		if let Some(parent) = row.try_get::<Option<Uuid>>("card_thread_id")? {
			thread = parent;
		} else if row.try_get::<bool>("conducted")? {
			let root =
				crate::apps::workspaces::repositories::conducted::latest_root(access, thread)
					.await?
					.ok_or(Error::Forbidden)?;
			return Ok(Some(format!(
				"private/{requester}/tasks/{}/byproducts",
				root.id
			)));
		} else {
			break;
		}
	}
	Ok(None)
}

pub(crate) async fn require_byproducts(
	tx: &mut dyn TransactionExecutor,
	folder: &str,
	task: &str,
	required: &[String],
	producers: &[Uuid],
) -> Result<()> {
	use reinhardt::query::{JoinType, PostgresQueryBuilder, QueryStatementBuilder as _};
	for name in required {
		let path = format!("{folder}/{name}");
		let present = crate::database::native::query(
			&Query::select()
				.column((Alias::new("drive_entries"), Alias::new("id")))
				.from(Alias::new("drive_entries"))
				.join(JoinType::InnerJoin, Alias::new("drive_versions"), Expr::cust(
					"drive_versions.drive_id = drive_entries.drive_id AND drive_versions.version = drive_entries.added_in_version",
				))
				.and_where(Expr::col((Alias::new("drive_versions"), Alias::new("task_id"))).is_in(producers.iter().copied().map(Expr::value)))
				.and_where(Expr::col((Alias::new("drive_entries"), Alias::new("path"))).eq(Expr::value(path)))
				.and_where(Expr::col((Alias::new("drive_entries"), Alias::new("removed_in_version"))).is_null())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		).fetch_optional(&mut *tx).await?;
		if present.is_none() {
			return Err(Error::Refused(format!(
				"Task {task} requires {name} in Node Drive."
			)));
		}
	}
	Ok(())
}

async fn publishing_node(access: &mut Access, run: &RunMetadata) -> Result<NodeName> {
	#[derive(Deserialize)]
	struct Subnode {
		node: String,
		state: String,
		creator_run_id: Uuid,
	}
	#[derive(Deserialize)]
	struct Creator {
		root_subject: String,
	}
	let tenant = access.identity.tenant.clone();
	let query = db::select("subnodes", &tenant)
		.and_where(db::col("thread_id").eq(Expr::value(run.thread_id)))
		.to_owned();
	let Some(row) = crate::database::lock_order::queries::query_optional_model::<Subnode>(
		access.tx.as_mut(),
		crate::database::lock_order::LockResource::Subnodes,
		vec![crate::database::lock_order::LockKey::Uuid(run.thread_id)],
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
	)
	.await?
	else {
		return Ok(run.node.clone());
	};
	let query = db::select("authorization_execution", &tenant)
		.and_where(db::col("run_id").eq(Expr::value(row.creator_run_id)))
		.to_owned();
	let creator = db::rows::<Creator>(access.tx.as_mut(), &query)
		.await?
		.pop()
		.ok_or(Error::Forbidden)?;
	if row.state != "active" || creator.root_subject != access.identity.subject {
		return Err(Error::Forbidden);
	}
	let node = NodeAddress::parse(&row.node)?;
	if node.deployment.as_str() != access.node_id || node.node != run.node {
		return Err(Error::Forbidden);
	}
	Ok(node.node)
}

async fn requester(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	person: &str,
) -> Result<String> {
	#[derive(Deserialize)]
	struct Parent {
		started_by_duty: Option<Uuid>,
	}
	#[derive(Deserialize)]
	struct Duty {
		requester: String,
	}
	let query = db::select("tasks", tenant)
		.and_where(db::col("id").eq(Expr::value(task)))
		.to_owned();
	let Some(duty) = db::rows::<Parent>(tx, &query)
		.await?
		.pop()
		.and_then(|row| row.started_by_duty)
	else {
		return Ok(person.to_owned());
	};
	let query = db::select("duties", tenant)
		.and_where(db::col("id").eq(Expr::value(duty)))
		.to_owned();
	Ok(db::rows::<Duty>(tx, &query)
		.await?
		.pop()
		.map(|row| row.requester)
		.unwrap_or_else(|| person.to_owned()))
}

pub(crate) async fn archive_exchange(
	access: &mut Access,
	run: &Run,
	root: Uuid,
	id: Uuid,
	source: &aidash_domain::Message,
	files: &[crate::apps::workspaces::models::ChannelAttachment],
) -> Result<()> {
	use aidash_domain::drive::NewFile;

	let tenant = access.identity.tenant.clone();
	let node = publishing_node(access, &run.metadata()).await?;
	let (drive, grant) = db::drive(access, &node, false).await?;
	let destination = format!("private/{}/tasks/{root}/exchanges", grant.person);
	let mut changes = Vec::with_capacity(files.len());
	for file in files {
		let path = format!("{destination}/{}/{}", file.id, file.filename);
		let path = drive::path(&path)?.to_owned();
		if !grant.authority().writes(&path) {
			return Err(Error::Forbidden);
		}
		changes.push(Change::Put {
			path,
			digest: file.sha256.clone(),
			size: file.size_bytes,
			media_type: file.media_type.clone(),
			index: false,
		});
	}
	let plan = Plan {
		exchange: Some(Exchange {
			root,
			thread: source.thread_id,
			attachments: files.iter().map(|file| file.id).collect(),
		}),
		destination,
		fence: None,
		control_revision: run.control_revision,
		dependencies: dependencies::observations(access.tx.as_mut(), &tenant, run.id).await?,
		csv_keys: BTreeMap::new(),
		node: node.to_string(),
		base: PublishBase::New(NewFile::New),
		changes,
		files: vec![],
		sources: BTreeMap::new(),
		unchanged: Unchanged::default(),
		requester: grant.person.clone(),
	};
	db::insert(
		access.tx.as_mut(),
		"drive_jobs",
		[
			"id",
			"tenant",
			"drive_id",
			"run_id",
			"task_id",
			"author",
			"plan",
			"state",
			"created_at",
		],
		[
			id.into(),
			tenant.into(),
			drive.id.into(),
			run.id.into(),
			run.task_id.into(),
			grant.person.into(),
			serde_json::to_value(plan)?.into(),
			"pending".into(),
			chrono::Utc::now().into(),
		],
	)
	.await
}

pub(crate) async fn require_exchange_archives(
	tx: &mut dyn TransactionExecutor,
	root: Uuid,
) -> Result<()> {
	use reinhardt::query::{JoinType, PostgresQueryBuilder, QueryStatementBuilder as _};
	let query = Query::select()
		.columns(["id", "state", "run_id", "plan"].map(Alias::new))
		.from(Alias::new("drive_jobs"))
		.and_where(Expr::cust("plan -> 'exchange' ->> 'root'").eq(Expr::value(root.to_string())))
		.to_string(PostgresQueryBuilder);
	for job in crate::database::native::query(&query)
		.fetch_all(&mut *tx)
		.await?
	{
		let id: Uuid = job.try_get("id")?;
		let state: String = job.try_get("state")?;
		let sender: Uuid = job.try_get("run_id")?;
		let plan: Plan = serde_json::from_value(job.try_get("plan")?)?;
		for change in &plan.changes {
			let Change::Put { digest, size, .. } = change else {
				return Err(Error::Conflict("Unexpected archived file change.".into()));
			};
			// A later authorized publication by the original publisher can
			// replace an unavailable destination while proving the exact bytes.
			let present = crate::database::native::query(
				&Query::select()
					.column((Alias::new("drive_entries"), Alias::new("id")))
					.from(Alias::new("drive_entries"))
					.join(
						JoinType::InnerJoin,
						Alias::new("drive_versions"),
						drive_version_join(),
					)
					.and_where(
						Expr::col((Alias::new("drive_versions"), Alias::new("run_id")))
							.eq(Expr::value(sender)),
					)
					.and_where(
						Expr::col((Alias::new("drive_entries"), Alias::new("digest")))
							.eq(Expr::value(digest)),
					)
					.and_where(
						Expr::col((Alias::new("drive_entries"), Alias::new("size")))
							.eq(Expr::value(*size)),
					)
					.and_where(
						Expr::col((
							Alias::new("drive_entries"),
							Alias::new("removed_in_version"),
						))
						.is_null(),
					)
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *tx)
			.await?;
			if present.is_none() {
				return Err(Error::Refused(format!(
					"File exchange Drive archive {id} has no retained copy of {}; its job state is {state}.",
					change.path(),
				)));
			}
		}
	}
	Ok(())
}

fn drive_version_join() -> SimpleExpr {
	Expr::col((Alias::new("drive_versions"), Alias::new("drive_id")))
		.eq(Expr::col((
			Alias::new("drive_entries"),
			Alias::new("drive_id"),
		)))
		.and(
			Expr::col((Alias::new("drive_versions"), Alias::new("version"))).eq(Expr::col((
				Alias::new("drive_entries"),
				Alias::new("added_in_version"),
			))),
		)
}

async fn report_exchange_issue(
	deployment: &str,
	tx: &mut dyn TransactionExecutor,
	job: &Job,
) -> Result<()> {
	let Some(exchange) = &job.plan.exchange else {
		return Ok(());
	};
	let run: Option<Uuid> = crate::database::lock_order::scalar_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(job.tenant.as_str()))
			.and_where(Expr::col("task_id").eq(Expr::value(exchange.root)))
			.and_where(Expr::col("agent_id").eq(Expr::value(aidash_domain::tool::conductor::ID)))
			.and_where(Expr::col("control").eq("ACTIVE"))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(1)
			.to_owned(),
	)
	.await?;
	if let Some(run) = run {
		let key = format!(
			"{}archive:{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			job.id
		);
		let text = format!(
			"Node Drive archive {} needs attention. The original Thread Attachments remain available.",
			job.id
		);
		RunInput::admit(tx, deployment, run, "system", &text, &key, usize::MAX).await?;
	}
	Ok(())
}

async fn publish_exchange(
	access: &mut Access,
	run: &Run,
	owner: &Claim<'_>,
	exchange: &Exchange,
	node: &NodeName,
) -> Result<db::Publication> {
	let job = owner.job;
	if exchange.thread != run.thread_id || exchange.attachments.len() != job.plan.changes.len() {
		return Err(Error::Forbidden);
	}
	check_run_fence(access.tx.as_mut(), job).await?;
	for (&attachment, change) in exchange.attachments.iter().zip(&job.plan.changes) {
		let record = access
			.tool_thread_record(run.thread_id, exchange.thread, "attachment", attachment)
			.await?;
		if record["sha256"].as_str() != change.digest() {
			return Err(Error::Conflict(
				"The immutable exchange source is unavailable.".into(),
			));
		}
	}
	let (drive, grant, evidence) =
		dependencies::lock_and_validate(access, node, &job.plan.dependencies).await?;
	if drive.id != job.drive_id || grant.person != job.author || !grant.may_request_work {
		return Err(Error::Forbidden);
	}
	owner.require(access.tx.as_mut()).await?;
	let sources = exchange
		.attachments
		.iter()
		.zip(&job.plan.changes)
		.map(|(&attachment, change)| (change.path().to_owned(), Source::Attachment(attachment)))
		.collect::<BTreeMap<_, _>>();
	db::publish_checked(
		access.tx.native_mut(),
		&drive,
		&grant,
		&job.plan.base,
		job.plan.changes.clone(),
		db::Provenance {
			author: &job.author,
			requester: &job.plan.requester,
			task_id: Some(job.task_id),
			run_id: Some(job.run_id),
			operation_id: Some(job.id),
			sources: Some(&sources),
		},
		evidence,
	)
	.await
}

async fn recheck(store: &Store, run: &Run) -> Result<Access> {
	crate::apps::identity::services::execution::access_for_run(store, &run.metadata(), false)
		.await?
		.ok_or(Error::Forbidden)
}

async fn pod(store: &Store, access: &mut Access, run: &RunMetadata) -> Result<PodContext> {
	crate::apps::execution::repositories::operations::pods::tool_context(store, access, run)
		.await?
		.ok_or_else(|| Error::Conflict("Drive publishing requires an Execution Pod".into()))
}

async fn manifest(
	context: &PodContext,
	selector: &FileSelector,
) -> Result<BTreeMap<String, ManifestFile>> {
	if selector.paths.is_empty() {
		return Err(Error::Invalid(
			"Drive selector must name one or more paths".into(),
		));
	}
	let mut files = BTreeMap::new();
	for root in &selector.paths {
		let root = if matches!(root.as_str(), "" | "/" | ".") {
			"."
		} else {
			root.trim_end_matches('/')
		};
		if root != "." {
			aidash_domain::registry::rules::validate_path(root)?;
		}
		let mut request = FileManifestRequest {
			scratch_space_id: context.scratch_space_id().to_owned(),
			root: root.into(),
			ignore_files: selector.ignore_files.clone(),
			include: selector.include.clone(),
			exclude: selector.exclude.clone(),
			max_files: Some(800),
			after: Some(String::new()),
			missing_ok: selector.sync,
		};
		loop {
			let result = pod_files::manifest_page(context, &request).await?;
			let next = result.files.last().map(|file| file.path.clone());
			for file in result.files {
				files.insert(file.path.clone(), file);
			}
			if !result.truncated {
				break;
			}
			if next.is_none() || next == request.after {
				return Err(Error::upstream(
					aidash_application::upstream::Service::Runner,
					"list files",
					"Execution Pod manifest cursor did not advance",
				));
			}
			request.after = next;
		}
	}
	Ok(files)
}

async fn load(tx: &mut dyn TransactionExecutor, tenant: &str, id: Uuid) -> Result<Option<Job>> {
	let query = db::select("drive_jobs", tenant)
		.and_where(db::col("id").eq(Expr::value(id)))
		.to_owned();
	Ok(db::rows::<Job>(tx, &query).await?.pop())
}

pub(super) async fn status(access: &mut Access, run: &Run, id: Uuid) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	let job = load(access.tx.as_mut(), &tenant, id)
		.await?
		.ok_or_else(|| Error::NotFound("Drive publication job not found".into()))?;
	if job.task_id != run.task_id || job.author != access.identity.subject {
		return Err(Error::Forbidden);
	}
	let (drive, _) = db::drive(access, &NodeName::parse(&job.plan.node)?, false).await?;
	if drive.id != job.drive_id {
		return Err(Error::Forbidden);
	}
	status_value(access, &job).await
}

async fn status_value(access: &mut Access, job: &Job) -> Result<Value> {
	if let Some(result) = &job.result {
		let value: Value = serde_json::from_str(result)?;
		if let Some(evidence) = value.get("evidence") {
			dependencies::authorize_evidence(
				access,
				&serde_json::from_value::<Vec<_>>(evidence.clone())?,
			)
			.await?;
		}
		return Ok(value);
	}
	let query = db::select("drive_job_blobs", &job.tenant)
		.and_where(db::col("job_id").eq(Expr::value(job.id)))
		.to_owned();
	let complete = db::rows::<Value>(access.tx.as_mut(), &query).await?.len();
	let total = job
		.plan
		.files
		.iter()
		.map(|file| &file.sha256)
		.collect::<BTreeSet<_>>()
		.len();
	Ok(json!({"status":job.state,"job_id":job.id,"copied":complete,"total":total}))
}

pub(super) async fn tick(store: &Store) -> Result<()> {
	#[derive(Deserialize)]
	struct Candidate {
		tenant: String,
		id: Uuid,
	}

	// These are independent hints. The tenant-scoped claim reloads the plan,
	// attempt count and eligibility under the exact job lock.
	let query = Query::select()
		.columns(["tenant", "id"].map(Alias::new))
		.from(Alias::new("drive_jobs"))
		.and_where(db::col("state").eq(Expr::value("pending")))
		.and_where(db::due())
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(8)
		.to_owned();
	let jobs = store
		.pool
		.atomic(&MAINTENANCE, async |tx| {
			crate::database::lock_order::queries::query_all_models::<Candidate>(
				tx,
				crate::database::lock_order::LockResource::DriveJobs,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				query,
				Some("id"),
			)
			.await
		})
		.await?;
	for job in jobs {
		if let Err(error) = process(store, &job.tenant, job.id).await {
			tracing::warn!(job = %job.id, %error, "Drive publication will retry");
		}
	}
	Ok(())
}

/// A control change while a transactional publication was staging invalidates
/// its original Run authority. Keep the row lock until the manifest commits.
async fn check_run_fence(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(db::col("tenant").eq(Expr::value(job.tenant.as_str())))
		.and_where(db::col("id").eq(Expr::value(job.run_id)))
		.and_where(db::col("task_id").eq(Expr::value(job.task_id)))
		.and_where(db::col("control").eq(Expr::value("ACTIVE")))
		.and_where(db::col("control_revision").eq(Expr::value(job.plan.control_revision)))
		.and_where(db::col("phase").is_not_in(["FAILED", "CANCELLED"]))
		.to_owned();
	if crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(job.run_id)],
		crate::database::lock_order::LockMode::Share,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
		None,
	)
	.await?
	.is_none()
	{
		return Err(Error::Conflict(
			"Drive publication Run authority changed".into(),
		));
	}
	crate::apps::execution::repositories::node_cancellations::require_run_open(tx, job.run_id).await
}

fn source_fence(job: &Job) -> Result<aidash_domain::scratch::execution_pod::ExecutionFence> {
	job.plan
		.fence
		.filter(|fence| fence.task_id == job.task_id)
		.ok_or_else(|| Error::Conflict("Drive job has no Task generation".into()))
}

async fn lock_source(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	crate::apps::execution::repositories::task_pods::lock_generation(
		tx,
		&job.tenant,
		source_fence(job)?,
	)
	.await
}

fn process<'a>(
	store: &'a Store,
	tenant: &'a str,
	id: Uuid,
) -> futures_util::future::BoxFuture<'a, Result<Option<Value>>> {
	Box::pin(async move {
		let result = sweep::attempt("drive-publication", id, async {
			let Some((job, until)) = ownership::claim(store, tenant, id).await? else {
				return Ok(None);
			};
			let mut owner = Claim::new(&job, until);
			match execute(store, &mut owner).await {
				Ok(result) => Ok(Some(result)),
				Err(error) => owner.settle_error(store, error).await,
			}
		})
		.await;
		match result {
			Err(error) if sweep::busy(&error) => Ok(None),
			other => other,
		}
	})
}

async fn execute(store: &Store, owner: &mut Claim<'_>) -> Result<Value> {
	let job = owner.job;
	let scope = TenancyScope::tenant(&job.tenant)?;
	let run = store
		.pool
		.atomic(&scope, async |tx| {
			let run = RunInput::read_run(tx, job.run_id).await?;
			check_run_fence(tx, job).await?;
			Ok(run)
		})
		.await?;
	let mut access = recheck(store, &run).await?;
	let admission = authorize(&mut access, &run, job).await;
	let node = match admission {
		Ok(node) => node,
		Err(error) => return access.finish(Err(error)).await,
	};
	if let Some(exchange) = &job.plan.exchange {
		let result = async {
			let publication = publish_exchange(&mut access, &run, owner, exchange, &node).await?;
			if matches!(publication, db::Publication::Conflict { .. }) {
				report_exchange_issue(store.deployment.as_str(), access.tx.as_mut(), job).await?;
			}
			owner.published(access.tx.as_mut(), publication).await
		}
		.await;
		return access.finish(result).await;
	}
	let admission = async {
		let context = pod(store, &mut access, &run.metadata()).await?;
		// Placement released the transaction (ADR 0255 §4): admit the job
		// again under the one it rejoined before staging it.
		authorize(&mut access, &run, job).await?;
		let staging = Staging::admit(store, &run, &mut access).await?;
		Ok((staging, context))
	}
	.await;
	let (staging, context) = access.finish(admission).await?;
	if context.runtime.execution_fence() != Some(source_fence(job)?) {
		return Err(Error::Conflict(
			"Drive source Task generation changed".into(),
		));
	}
	let mut digests = BTreeSet::new();
	let files: Vec<_> = job
		.plan
		.files
		.iter()
		.filter(|&file| digests.insert(file.sha256.as_str()))
		.collect();
	for batch in files.chunks(100) {
		stage_batch(&staging, owner, &context, batch).await?;
	}
	let mut prepared = reconcile::prepare(&staging, owner).await?;
	let mut access = recheck(store, &run).await?;
	let result = publish_prepared(&mut access, &run, owner, &mut prepared).await;
	access.finish(result).await
}

async fn authorize(access: &mut Access, run: &Run, job: &Job) -> Result<NodeName> {
	let node = publishing_node(access, &run.metadata()).await?;
	if job.run_id != run.id
		|| job.task_id != run.task_id
		|| job.tenant != access.identity.tenant
		|| node.as_str() != job.plan.node
		|| access.identity.subject != job.author
	{
		return Err(Error::Forbidden);
	}
	let (drive, grant) = db::drive(access, &node, false).await?;
	if drive.id != job.drive_id
		|| !grant.may_request_work
		|| job
			.plan
			.changes
			.iter()
			.any(|change| !grant.authority().writes(change.path()))
	{
		return Err(Error::Forbidden);
	}
	Ok(node)
}

async fn publish_prepared(
	access: &mut Access,
	run: &Run,
	owner: &Claim<'_>,
	prepared: &mut reconcile::Prepared,
) -> Result<Value> {
	let job = owner.job;
	let current_node = publishing_node(access, &run.metadata()).await?;
	if current_node.as_str() != job.plan.node {
		return Err(Error::Forbidden);
	}
	prepared.recheck_goal(access, run).await?;
	check_run_fence(access.tx.as_mut(), job).await?;
	lock_source(access.tx.as_mut(), job).await?;
	let (drive, grant, mut evidence) =
		dependencies::lock_and_validate(access, &current_node, &job.plan.dependencies).await?;
	if drive.id != job.drive_id || grant.person != job.author || !grant.may_request_work {
		return Err(Error::Forbidden);
	}
	owner.require(access.tx.as_mut()).await?;
	prepared.revalidate(access, run, &drive, &grant).await?;
	evidence.append(&mut prepared.evidence);
	let sources = job.plan.sources();
	let mut result = db::publish_checked(
		access.tx.native_mut(),
		&drive,
		&grant,
		&prepared.base,
		std::mem::take(&mut prepared.changes),
		db::Provenance {
			author: &job.author,
			requester: &job.plan.requester,
			task_id: Some(job.task_id),
			run_id: Some(job.run_id),
			operation_id: Some(job.id),
			sources: Some(&sources),
		},
		evidence,
	)
	.await?;
	reconcile::describe_write_conflicts(access, &drive, &grant, job, &mut result).await?;
	if matches!(result, db::Publication::Published { .. }) {
		reconcile::save_keys(access.tx.as_mut(), &drive, &grant, &job.plan.csv_keys).await?;
	}
	owner.published(access.tx.as_mut(), result).await
}

async fn stage_batch(
	staging: &Staging<'_>,
	owner: &mut Claim<'_>,
	context: &PodContext,
	files: &[&ManifestFile],
) -> Result<()> {
	let job = owner.job;
	let store = staging.store;
	let (_slot, mut tx) = owner.during(store, staging.begin()).await?;
	let query = db::select("drive_job_blobs", &job.tenant)
		.and_where(db::col("job_id").eq(Expr::value(job.id)))
		.and_where(db::col("digest").is_in(files.iter().map(|file| file.sha256.as_str())))
		.to_owned();
	let staged: BTreeSet<_> = db::rows::<Digest>(tx.as_mut(), &query)
		.await?
		.into_iter()
		.map(|row| row.digest)
		.collect();
	let files: Vec<_> = files
		.iter()
		.copied()
		.filter(|file| !staged.contains(&file.sha256))
		.collect();
	if files.is_empty() {
		return Ok(());
	}
	let query = db::select("core_blobs", &job.tenant)
		.and_where(db::col("digest").is_in(files.iter().map(|file| file.sha256.as_str())))
		.to_owned();
	let existing: BTreeSet<_> = db::rows::<Digest>(tx.as_mut(), &query)
		.await?
		.into_iter()
		.map(|row| row.digest)
		.collect();
	let sealed = owner
		.during(store, async {
			let mut uploads = FuturesUnordered::new();
			for file in files.iter().filter(|file| !existing.contains(&file.sha256)) {
				let pending = store
					.capabilities
					.begin_object_for(&mut tx, &job.tenant, None, "drive", file.size, true)
					.await?;
				uploads.push(upload(context, file, pending));
			}
			let mut sealed = Vec::with_capacity(uploads.len());
			while let Some(result) = uploads.next().await {
				sealed.push(result?);
			}
			Ok(sealed)
		})
		.await?;
	let digests: Vec<_> = files.iter().map(|file| file.sha256.as_str()).collect();
	staging.adopt(tx, owner, &digests).await?;
	drop(sealed);
	Ok(())
}

async fn upload(
	context: &PodContext,
	file: &ManifestFile,
	mut pending: PendingObject,
) -> Result<SealedObject> {
	let mut offset = 0;
	while offset < file.size {
		let bytes = pod_files::read_part(context, file, offset).await?;
		pending.write_block(&bytes).await?;
		offset += bytes.len() as u64;
	}
	pending.seal(Some(&file.sha256)).await
}

fn permanent_failure(error: &Error) -> bool {
	// A digest under collection can be published once its marker clears.
	!crate::apps::execution::repositories::blob_fencing::is_deleting(error)
		&& matches!(
			error,
			Error::Forbidden
				| Error::ForbiddenBecause(_)
				| Error::Conflict(_)
				| Error::Invalid(_)
				| Error::NotFound(_)
		)
}

fn failed_publication(id: Uuid, error: &Error) -> Value {
	let code = match error {
		Error::Forbidden | Error::ForbiddenBecause(_) => "forbidden",
		Error::Conflict(_) => "conflict",
		Error::NotFound(_) => "not_found",
		Error::Invalid(_) => "invalid",
		_ => "drive_publish_failed",
	};
	json!({"status":"failed", "job_id":id, "error":error.to_string(), "error_code":code})
}

pub(crate) async fn publication_attempts(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task_id: Uuid,
) -> Result<Vec<aidash_domain::goal::evidence::PublishAttempt>> {
	use aidash_domain::goal::evidence::{PublishAttempt, PublishFailure};
	#[derive(Deserialize)]
	struct Attempt {
		destination: Option<String>,
		state: String,
		result: Option<String>,
		created_at: chrono::DateTime<chrono::Utc>,
	}
	let mut query = Query::select();
	query
		.expr_as(
			Expr::col("plan").binary(
				BinOper::PgOperator(PgBinOper::JsonGetAsText),
				Expr::value("destination"),
			),
			Alias::new("destination"),
		)
		.columns(["state", "result", "created_at"].map(Alias::new))
		.from(Alias::new("drive_jobs"))
		.and_where(db::col("tenant").eq(tenant))
		.and_where(db::col("task_id").eq(Expr::value(task_id)))
		.and_where(db::col("state").is_in(["failed", "finished"]))
		.order_by(Alias::new("created_at"), Order::Desc);
	db::rows::<Attempt>(tx, &query)
		.await?
		.into_iter()
		.map(|attempt| {
			let result: Value = attempt
				.result
				.as_deref()
				.map(serde_json::from_str)
				.transpose()?
				.unwrap_or_default();
			let at = attempt.created_at;
			Ok(PublishAttempt {
				destination: attempt.destination.unwrap_or_default(),
				at,
				failure: match result["status"].as_str() {
					Some("published") => None,
					Some("conflict") => Some(PublishFailure {
						code: "conflict".into(),
						message: format!("Drive base version conflicts at {}", result["paths"])
							.chars()
							.take(300)
							.collect(),
					}),
					_ if attempt.state == "failed" => Some(PublishFailure {
						code: result["error_code"]
							.as_str()
							.unwrap_or("drive_publish_failed")
							.to_owned(),
						message: result["error"]
							.as_str()
							.unwrap_or("Drive publication failed")
							.chars()
							.take(300)
							.collect(),
					}),
					_ => Some(PublishFailure {
						code: "invalid_publication_result".into(),
						message: "Drive job has no confirmed publication".into(),
					}),
				},
			})
		})
		.collect()
}
