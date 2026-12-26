//! Scratch Space publication plans and resumable, digest-addressed transfers.
mod ownership;
mod reconcile;
pub(crate) mod review;
mod staging;
#[cfg(test)]
mod tests;
use super::{dependencies, repository as db, tools::MAINTENANCE};
use crate::{Error, Result, authorization::access::Access, store::Store};
use crate::{
	apps::{
		execution::{
			models::RunInput,
			repositories::{
				operations::pods,
				task_pods::{self, Unchanged},
			},
		},
		workspaces::repositories::lineage::outputs::Source,
	},
	database::sweep,
};
use aidash_application::{
	OutsideTx, TaskGroup,
	capabilities::pod::files as pod_files,
	drive::Change,
	ports::capabilities::{
		execution_pod::{FileManifestRequest, ManifestFile},
		pod_operations::PodContext,
	},
	task_group::{DrainSupervisor, TaskGroupError, current_drain_supervisor},
	tenancy::TenancyScope,
};
use aidash_domain::agent_result::{Notify, TeamNotice};
use aidash_domain::drive::refusal::{DriveReason, DriveRefusal};
use aidash_domain::{
	Run, RunMetadata,
	capabilities::{faults::FaultKind, files::FileSelector},
	drive::{self, IndexSelection, Publish, PublishBase},
	nodes::{NodeAddress, NodeName},
};
use ownership::Claim;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, BinOper, Expr, ExprTrait, Order, Query, SimpleExpr, types::PgBinOper,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use staging::Staging;
use std::{
	collections::{BTreeMap, BTreeSet},
	ops::ControlFlow,
	sync::Arc,
};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

const STAGE_CONCURRENCY: usize = 4;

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

enum Publishing {
	/// The status of the job this call already created.
	Existing(Value),
	New(Box<AdmittedPublish>),
}

struct AdmittedPublish {
	node: NodeName,
	drive: db::Drive,
	context: PodContext,
	requester: String,
	default_destination: Option<String>,
}

/// Phase 1 of a publication, in one short transaction.
async fn admit_publish(
	store: &Store,
	access: &mut Access,
	run: &Run,
	input: &Publish,
	operation: Uuid,
	placed: Option<&pods::OutsideDone>,
) -> Result<Publishing> {
	let tenant = access.identity.tenant.clone();
	let node = publishing_node(access, &run.metadata()).await?;
	let (drive, grant) = db::drive(access, &node, false).await?;
	if !grant.may_request_work {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	if let Some(existing) = load(access.tx.as_mut(), &tenant, operation).await? {
		return status_value(access, &existing)
			.await
			.map(Publishing::Existing);
	}
	let context = pod(store, access, &run.metadata(), placed).await?;
	let requester = requester(access.tx.as_mut(), &tenant, run.task_id, &grant.person).await?;
	let default_destination = if input.destination.trim_matches('/').is_empty() {
		byproducts_destination(access, run, &grant.person).await?
	} else {
		None
	};
	Ok(Publishing::New(Box::new(AdmittedPublish {
		node,
		drive,
		context,
		requester,
		default_destination,
	})))
}

pub(super) async fn publish(
	outside: &mut OutsideTx,
	store: &Store,
	mut access: Access,
	run: &Run,
	input: Publish,
	key: &str,
) -> Result<Value> {
	let tenant = access.identity.tenant.clone();
	let operation = Uuid::new_v5(&run.id, format!("drive_publish:{key}").as_bytes());
	let metadata = run.metadata();
	// Placing the Task Pod runs with no transaction open (ADR 0255 §4), so
	// what is read for the job is read again after it. Phase 3 checks the
	// Drive and the grant once more.
	let mut rounds = pods::Rounds::default();
	let first = admit_publish(store, &mut access, run, &input, operation, None).await;
	let mut attempt = access.finish(first).await;
	let admitted = loop {
		if let ControlFlow::Break(admitted) = rounds.settle(outside, store, attempt).await {
			break admitted;
		}
		attempt = crate::apps::identity::services::execution::with_run_access(
			outside,
			store,
			&metadata,
			false,
			async |access| {
				admit_publish(store, access, run, &input, operation, rounds.placed()).await
			},
		)
		.await
		.and_then(|admitted| {
			admitted.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
		});
	};
	let admitted = match admitted {
		Ok(admitted) => admitted,
		Err(error) => {
			// An earlier attempt of this call may have created the job before the refusal.
			if super::tools::refusal_of(&error).is_some()
				&& recorded(outside, store, &tenant, operation).await?
			{
				return Ok(super::tools::unread(operation, &error));
			}
			return Err(error);
		}
	};
	let AdmittedPublish {
		node,
		drive,
		context,
		requester,
		default_destination,
	} = match admitted {
		Publishing::Existing(value) => return Ok(value),
		Publishing::New(admitted) => *admitted,
	};

	let selected = manifest(outside, &context, &input.sources).await?;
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
		IndexSelection::Selector(selector) => manifest(outside, &context, selector)
			.await?
			.into_keys()
			.collect(),
		IndexSelection::None(_) => BTreeSet::new(),
	};
	let destination = default_destination
		.as_deref()
		.unwrap_or_else(|| input.destination.trim_matches('/'));
	if !destination.is_empty() {
		aidash_domain::registry::rules::validate_path(destination)?;
	}
	let private_destination = destination.starts_with("private/");
	enum Enqueued {
		Existing(Value),
		Created { estimated_seconds: u64 },
	}
	let enqueued = crate::apps::identity::services::execution::with_run_access(
		outside,
		store,
		&metadata,
		false,
		async |access| {
			let (fresh, grant) = db::drive(access, &node, true).await?;
			if fresh.id != drive.id || !grant.may_request_work {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::DriveAccessDenied,
				));
			}
			if let Some(existing) = load(access.tx.as_mut(), &tenant, operation).await? {
				return Ok(Enqueued::Existing(status_value(access, &existing).await?));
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
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::DriveAccessDenied,
					));
				}
				let size = i64::try_from(file.size)
					.map_err(|_| super::tools::because(DriveReason::FileSizeRange))?;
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
						&& relative.is_some_and(|path| {
							input.sources.paths.iter().any(|root| under(path, root))
						}) {
						changes.push(Change::Trash { path });
					}
				}
			}
			for (path, key) in &input.csv_keys {
				if !paths.contains(path)
					|| !path.to_ascii_lowercase().ends_with(".csv")
					|| key.is_empty()
				{
					return Err(super::tools::because(DriveReason::CsvKeys));
				}
			}
			let fence = context
				.runtime
				.execution_fence()
				.filter(|fence| fence.task_id == run.task_id)
				.ok_or_else(|| super::tools::because(DriveReason::NoTaskGeneration))?;
			let plan = Plan {
				exchange: None,
				destination: destination.to_owned(),
				fence: Some(fence),
				control_revision: run.control_revision,
				dependencies: dependencies::observations(access.tx.as_mut(), &tenant, run.id)
					.await?,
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
			.await?;
			Ok(Enqueued::Created { estimated_seconds })
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let estimated_seconds = match enqueued {
		Enqueued::Existing(value) => return Ok(value),
		Enqueued::Created { estimated_seconds } => estimated_seconds,
	};
	if estimated_seconds <= 60 {
		// The job exists now, so a refusal from here on leaves its outcome unread.
		return match inline_result(outside, store, run, &tenant, operation, estimated_seconds).await
		{
			Err(error) if super::tools::refusal_of(&error).is_some() => {
				Ok(super::tools::unread(operation, &error))
			}
			result => result,
		};
	}
	Ok(serde_json::to_value(
		aidash_domain::tool::receipts::PublishJobReceipt::Pending {
			job_id: operation,
			estimated_seconds,
		},
	)?)
}

/// Publish a small job within the call that created it.
async fn inline_result(
	outside: &mut OutsideTx,
	store: &Store,
	run: &Run,
	tenant: &str,
	operation: Uuid,
	estimated_seconds: u64,
) -> Result<Value> {
	if let Some(result) = process(outside, store, tenant, operation).await? {
		return Ok(result);
	}
	// A competing publisher may have committed while the inline call
	// was staging. Disclose only its saved result under current access.
	let mut value = crate::apps::identity::services::execution::with_run_access(
		outside,
		store,
		&run.metadata(),
		false,
		async |access| {
			let job = load(access.tx.as_mut(), tenant, operation)
				.await?
				.ok_or_else(|| super::tools::raise(DriveRefusal::NotFound))?;
			authorize(access, run, &job).await?;
			status_value(access, &job).await
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	if value["status"] == "pending" {
		value["estimated_seconds"] = json!(estimated_seconds);
	}
	Ok(value)
}

/// Whether a publication job of this operation is stored.
async fn recorded(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	operation: Uuid,
) -> Result<bool> {
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			Ok(load(tx.as_mut(), tenant, operation).await?.is_some())
		})
		.await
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
			return Err(super::tools::because(DriveReason::DuplicateBasePath));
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
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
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
			return Err(super::tools::raise(DriveRefusal::ByproductMissing {
				detail: format!("Task {task} requires {name} in Node Drive."),
			}));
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
	let Some(subnode) = crate::apps::execution::repositories::subnodes::of_thread(
		access.tx.as_mut(),
		run.thread_id,
	)
	.await?
	else {
		return Ok(run.node.clone());
	};
	let query = db::select("subnodes", &tenant)
		.and_where(db::col("id").eq(Expr::value(subnode)))
		.to_owned();
	let Some(row) = crate::database::lock_order::queries::query_optional_model::<Subnode>(
		access.tx.as_mut(),
		crate::database::lock_order::LockResource::Subnodes,
		vec![crate::database::lock_order::LockKey::Uuid(subnode)],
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
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	if row.state != "active" || creator.root_subject != access.identity.subject {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let node = NodeAddress::parse(&row.node)?;
	if node.deployment.as_str() != access.node_id || node.node != run.node {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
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
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::DriveAccessDenied,
			));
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
				return Err(super::tools::raise(DriveRefusal::ExchangeNotArchived {
					job: id,
					detail: format!(
						"No retained copy of {}; the job state is {state}.",
						change.path(),
					),
				}));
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
		let text = TeamNotice::DriveArchiveNeedsAttention { job: job.id }
			.notice()
			.render();
		RunInput::admit(tx, deployment, run, "system", &text, &key, usize::MAX).await?;
	}
	Ok(())
}

/// The caller holds the publishing Run already.
async fn publish_exchange(
	access: &mut Access,
	run: &Run,
	job: &Job,
	owner: Option<&Claim<'_>>,
	exchange: &Exchange,
	node: &NodeName,
) -> Result<db::Publication> {
	if exchange.thread != run.thread_id || exchange.attachments.len() != job.plan.changes.len() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	review::require_owner(access.tx.as_mut(), job, owner).await?;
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

async fn pod(
	store: &Store,
	access: &mut Access,
	run: &RunMetadata,
	placed: Option<&pods::OutsideDone>,
) -> Result<PodContext> {
	pods::tool_context(store, access, run, placed)
		.await?
		.ok_or_else(|| super::tools::because(DriveReason::NoExecutionPod))
}

async fn manifest(
	outside: &mut OutsideTx,
	context: &PodContext,
	selector: &FileSelector,
) -> Result<BTreeMap<String, ManifestFile>> {
	if selector.paths.is_empty() {
		return Err(super::tools::because(DriveReason::SelectorPaths));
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
			let result = pod_files::manifest_page(outside, context, &request).await?;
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
		.ok_or_else(|| super::tools::raise(DriveRefusal::NotFound))?;
	if job.task_id != run.task_id || job.author != access.identity.subject {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let (drive, _) = db::drive(access, &NodeName::parse(&job.plan.node)?, false).await?;
	if drive.id != job.drive_id {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	status_value(access, &job).await
}

async fn status_value(access: &mut Access, job: &Job) -> Result<Value> {
	if job.state == review::HELD {
		return Ok(review::receipt(job));
	}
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
	let store = store.clone();
	crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move { tick_with(outside, &store).await })
	})
	.await
	.map_err(|error| {
		Error::Unavailable(format!("Drive publication supervisor draining: {error}"))
	})?
}

async fn tick_with(outside: &mut OutsideTx, store: &Store) -> Result<()> {
	if let Err(error) = reconcile::reap_expired_staging(outside, store).await {
		tracing::warn!(%error, "expired Drive staging sweep failed");
		outside.continue_after(error)?;
	}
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
		.atomic_with(outside, &MAINTENANCE, async |tx| {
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
		if let Err(error) = process(outside, store, &job.tenant, job.id).await {
			tracing::warn!(job = %job.id, %error, "Drive publication will retry");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}

/// A control change while a transactional publication was staging invalidates
/// its original Run authority.
async fn check_run_fence(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	check_run_fence_fields(
		tx,
		&job.tenant,
		job.run_id,
		job.task_id,
		job.plan.control_revision,
	)
	.await
}

/// [`check_run_fence`] for the transaction that publishes. Recording the outputs
/// reads the attempt of this Run under a `NoKeyUpdate` lock after the Drive is
/// held, and a lock cannot be strengthened then (ADR 0256), so the fence takes
/// that mode at once and keeps it until the manifest commits.
async fn hold_publishing_run(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	lock_run_fence(
		tx,
		crate::database::lock_order::LockMode::NoKeyUpdate,
		&job.tenant,
		job.run_id,
		job.task_id,
		job.plan.control_revision,
	)
	.await
}

async fn check_run_fence_fields(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	run_id: Uuid,
	task_id: Uuid,
	control_revision: i64,
) -> Result<()> {
	lock_run_fence(
		tx,
		crate::database::lock_order::LockMode::Share,
		tenant,
		run_id,
		task_id,
		control_revision,
	)
	.await
}

async fn lock_run_fence(
	tx: &mut dyn TransactionExecutor,
	mode: crate::database::lock_order::LockMode,
	tenant: &str,
	run_id: Uuid,
	task_id: Uuid,
	control_revision: i64,
) -> Result<()> {
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(db::col("tenant").eq(Expr::value(tenant)))
		.and_where(db::col("id").eq(Expr::value(run_id)))
		.and_where(db::col("task_id").eq(Expr::value(task_id)))
		.and_where(db::col("control").eq(Expr::value("ACTIVE")))
		.and_where(db::col("control_revision").eq(Expr::value(control_revision)))
		.and_where(db::col("phase").is_not_in(["FAILED", "CANCELLED"]))
		.to_owned();
	if crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run_id)],
		mode,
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
	crate::apps::execution::repositories::node_cancellations::require_run_open(tx, run_id).await
}

fn source_fence_opt(
	fence: Option<aidash_domain::scratch::execution_pod::ExecutionFence>,
	task_id: Uuid,
) -> Result<aidash_domain::scratch::execution_pod::ExecutionFence> {
	fence
		.filter(|fence| fence.task_id == task_id)
		.ok_or_else(|| Error::Conflict("Drive job has no Task generation".into()))
}

fn source_fence(job: &Job) -> Result<aidash_domain::scratch::execution_pod::ExecutionFence> {
	source_fence_opt(job.plan.fence, job.task_id)
}

async fn lock_source_fields(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	fence: aidash_domain::scratch::execution_pod::ExecutionFence,
) -> Result<()> {
	crate::apps::execution::repositories::task_pods::lock_generation(tx, tenant, fence).await
}

async fn lock_source(tx: &mut dyn TransactionExecutor, job: &Job) -> Result<()> {
	lock_source_fields(tx, &job.tenant, source_fence(job)?).await
}

fn process<'a>(
	outside: &'a mut OutsideTx,
	store: &'a Store,
	tenant: &'a str,
	id: Uuid,
) -> futures_util::future::BoxFuture<'a, Result<Option<Value>>> {
	Box::pin(async move {
		let result = sweep::attempt("drive-publication", id, async {
			let Some((job, owner_token, until)) =
				ownership::claim(outside, store, tenant, id).await?
			else {
				return Ok(None);
			};
			let mut owner = Claim::new(&job, owner_token, until);
			match execute(outside, store, &mut owner).await {
				Ok(result) => Ok(Some(result)),
				Err(error) => owner.settle_error(outside, store, error).await,
			}
		})
		.await;
		match result {
			Err(error) if sweep::busy(&error) => Ok(None),
			other => other,
		}
	})
}

async fn execute(outside: &mut OutsideTx, store: &Store, owner: &mut Claim<'_>) -> Result<Value> {
	let job = owner.job;
	let scope = TenancyScope::tenant(&job.tenant)?;
	let run = store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			let run = RunInput::read_run(tx, job.run_id).await?;
			check_run_fence(tx, job).await?;
			Ok(run)
		})
		.await?;
	let metadata = run.metadata();
	#[allow(clippy::large_enum_variant)]
	enum Admission {
		Exchange(Value),
		Stage {
			admitted: staging::Admitted,
			context: PodContext,
		},
	}
	// Placing the Task Pod runs between two of these transactions, so each one
	// admits the job again (ADR 0255 §4).
	let mut rounds = pods::Rounds::default();
	let admission = loop {
		let attempt = crate::apps::identity::services::execution::with_run_access(
			outside,
			store,
			&metadata,
			false,
			async |access| {
				// This transaction publishes an exchange, so it holds the Run
				// before the Subnode that authorization locks.
				if job.plan.exchange.is_some() {
					hold_publishing_run(access.tx.as_mut(), job).await?;
				}
				let node = authorize(access, &run, job).await?;
				if let Some(exchange) = &job.plan.exchange {
					if review::enabled(access, &run).await? {
						owner.require(access.tx.as_mut()).await?;
						return review::hold(access, store, owner, None)
							.await
							.map(Admission::Exchange);
					}
					let publication =
						publish_exchange(access, &run, job, Some(owner), exchange, &node).await?;
					if matches!(publication, db::Publication::Conflict { .. }) {
						report_exchange_issue(store.deployment.as_str(), access.tx.as_mut(), job)
							.await?;
					}
					let value = owner
						.published(access.tx.native_mut(), store, publication)
						.await?;
					return Ok(Admission::Exchange(value));
				}
				let context = pod(store, access, &metadata, rounds.placed()).await?;
				let admitted = Staging::capture(&run, access).await?;
				Ok(Admission::Stage { admitted, context })
			},
		)
		.await;
		if let ControlFlow::Break(admission) = rounds.settle(outside, store, attempt).await {
			break admission?.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
		}
	};
	let (staging, context) = match admission {
		Admission::Exchange(value) => return Ok(value),
		Admission::Stage { admitted, context } => {
			(Staging::from_admitted(store, &run, admitted), context)
		}
	};
	if context.runtime.execution_fence() != Some(source_fence(job)?) {
		return Err(Error::Conflict(
			"Drive source Task generation changed".into(),
		));
	}
	reconcile::recover_staging(outside, &staging, owner).await?;
	let mut digests = BTreeSet::new();
	let files: Vec<_> = job
		.plan
		.files
		.iter()
		.filter(|&file| digests.insert(file.sha256.as_str()))
		.collect();
	for batch in files.chunks(100) {
		stage_batch(outside, &staging, owner, &context, batch).await?;
	}
	let mut prepared = reconcile::prepare(outside, &staging, owner).await?;
	crate::apps::identity::services::execution::with_run_access(
		outside,
		store,
		&metadata,
		false,
		async |access| publish_prepared(access, store, &run, owner, &mut prepared).await,
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))
}

async fn authorize(access: &mut Access, run: &Run, job: &Job) -> Result<NodeName> {
	let node = publishing_node(access, &run.metadata()).await?;
	if job.run_id != run.id
		|| job.task_id != run.task_id
		|| job.tenant != access.identity.tenant
		|| node.as_str() != job.plan.node
		|| access.identity.subject != job.author
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	Ok(node)
}

async fn publish_prepared(
	access: &mut Access,
	store: &Store,
	run: &Run,
	owner: &Claim<'_>,
	prepared: &mut reconcile::Prepared,
) -> Result<Value> {
	let job = owner.job;
	if review::enabled(access, run).await? {
		hold_publishing_run(access.tx.as_mut(), job).await?;
		authorize(access, run, job).await?;
		lock_source(access.tx.as_mut(), job).await?;
		owner.require(access.tx.as_mut()).await?;
		return review::hold(access, store, owner, Some(prepared)).await;
	}
	let result = publish_changes(access, run, job, Some(owner), prepared).await?;
	owner.published(access.tx.native_mut(), store, result).await
}

async fn publish_changes(
	access: &mut Access,
	run: &Run,
	job: &Job,
	owner: Option<&Claim<'_>>,
	prepared: &mut reconcile::Prepared,
) -> Result<db::Publication> {
	// The Task, the Run and the Subnode of the publishing Node, in lock order.
	prepared.recheck_goal(access, run).await?;
	hold_publishing_run(access.tx.as_mut(), job).await?;
	let current_node = publishing_node(access, &run.metadata()).await?;
	if current_node.as_str() != job.plan.node {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	// Held proposals were already fenced and adopted into drive_job_blobs.
	// Their original Task Pod may have stopped during the review.
	if owner.is_some() {
		lock_source(access.tx.as_mut(), job).await?;
	}
	let (drive, grant, mut evidence) =
		dependencies::lock_and_validate(access, &current_node, &job.plan.dependencies).await?;
	if drive.id != job.drive_id || grant.person != job.author || !grant.may_request_work {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	review::require_owner(access.tx.as_mut(), job, owner).await?;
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
	Ok(result)
}

async fn stage_batch(
	outside: &mut OutsideTx,
	staging: &Staging<'_>,
	owner: &mut Claim<'_>,
	context: &PodContext,
	files: &[&ManifestFile],
) -> Result<()> {
	let job = owner.job;
	let store = staging.store;
	let scope = TenancyScope::tenant(&job.tenant)?;
	let owner_token = owner.owner_token();
	let (staged, existing, recovered) = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let query = db::select("drive_job_blobs", &job.tenant)
				.and_where(db::col("job_id").eq(Expr::value(job.id)))
				.and_where(db::col("digest").is_in(files.iter().map(|file| file.sha256.as_str())))
				.to_owned();
			let staged: BTreeSet<_> = db::rows::<Digest>(tx.as_mut(), &query)
				.await?
				.into_iter()
				.map(|row| row.digest)
				.collect();
			let remaining: Vec<_> = files
				.iter()
				.copied()
				.filter(|file| !staged.contains(&file.sha256))
				.collect();
			if remaining.is_empty() {
				return Ok((staged, BTreeSet::new(), BTreeMap::new()));
			}
			let query = db::select("core_blobs", &job.tenant)
				.and_where(
					db::col("digest").is_in(remaining.iter().map(|file| file.sha256.as_str())),
				)
				.to_owned();
			let existing: BTreeSet<_> = db::rows::<Digest>(tx.as_mut(), &query)
				.await?
				.into_iter()
				.map(|row| row.digest)
				.collect();
			let query = db::select("drive_job_staging", &job.tenant)
				.and_where(db::col("job_id").eq(Expr::value(job.id)))
				.and_where(db::col("owner_token").eq(Expr::value(owner_token)))
				.and_where(
					db::col("digest").is_in(remaining.iter().map(|file| file.sha256.as_str())),
				)
				.and_where(db::col("state").eq("uploaded"))
				.and_where(db::col("lease_until").gt(ownership::clock()))
				.to_owned();
			let recovered: BTreeMap<_, _> = db::rows::<staging::StagingRow>(tx.as_mut(), &query)
				.await?
				.into_iter()
				.map(|row| (row.digest.clone(), row))
				.collect();
			Ok((staged, existing, recovered))
		})
		.await?;
	let mut pending_files = Vec::new();
	let mut reservations = Vec::new();
	let mut adopt_digests = BTreeSet::new();
	for file in files {
		if staged.contains(&file.sha256) {
			continue;
		}
		if existing.contains(&file.sha256) || recovered.contains_key(&file.sha256) {
			adopt_digests.insert(file.sha256.as_str());
			if let Some(row) = recovered.get(&file.sha256) {
				reservations.push(staging::Reservation {
					id: row.id,
					tenant: row.tenant.clone(),
					job_id: row.job_id,
					owner_token: row.owner_token,
					digest: row.digest.clone(),
					size: row.size,
					grandfather_existing: true,
				});
			}
		} else {
			pending_files.push(*file);
		}
	}
	if adopt_digests.is_empty() && pending_files.is_empty() {
		return Ok(());
	}
	let mut slot = None;
	if !pending_files.is_empty() {
		slot = Some(owner.transfer_slot(outside, store).await?);
		let to_reserve: Vec<_> = pending_files
			.iter()
			.map(|file| (file.sha256.as_str(), file.size))
			.collect();
		let reserved = staging.reserve(outside, owner, &to_reserve, true).await?;
		let pairs: Vec<_> = pending_files
			.iter()
			.copied()
			.cloned()
			.zip(reserved.iter().cloned())
			.collect();
		let child_store = store.clone();
		let child_context = context.clone();
		let job_key = owner.lease_key();
		owner
			.during_root(outside, store, move |during_outside| {
				Box::pin(upload_batch_isolated(
					during_outside,
					child_store,
					child_context,
					job_key,
					pairs,
				))
			})
			.await?;
		for file in &pending_files {
			adopt_digests.insert(file.sha256.as_str());
		}
		reservations.extend(reserved);
	}
	let digests: Vec<&str> = adopt_digests.into_iter().collect();
	let adopted = staging.adopt(outside, owner, &digests, &reservations).await;
	drop(slot);
	adopted
}

async fn upload_batch_isolated(
	outside: &mut OutsideTx,
	store: Store,
	context: PodContext,
	job_key: ownership::LeaseKey,
	pairs: Vec<(ManifestFile, staging::Reservation)>,
) -> Result<()> {
	match current_drain_supervisor() {
		Some(supervisor) => {
			run_upload_group(outside, store, context, job_key, pairs, supervisor).await
		}
		None => {
			crate::database::provider_io::with_local_drain(async |supervisor| {
				run_upload_group(outside, store, context, job_key, pairs, supervisor).await
			})
			.await
		}
	}
}

async fn run_upload_group(
	outside: &mut OutsideTx,
	store: Store,
	context: PodContext,
	job_key: ownership::LeaseKey,
	pairs: Vec<(ManifestFile, staging::Reservation)>,
	supervisor: DrainSupervisor,
) -> Result<()> {
	let semaphore = Arc::new(tokio::sync::Semaphore::new(STAGE_CONCURRENCY));
	let mut group = TaskGroup::<Result<()>>::new();
	for (file, reservation) in pairs {
		let store = store.clone();
		let context = context.clone();
		let job_key = job_key.clone();
		let semaphore = Arc::clone(&semaphore);
		let scope = crate::database::task_scope::CapturedTaskScope::capture();
		let context_guard = ownership::correlated(&supervisor);
		if let Err(error) =
			group.try_spawn_root_with_context(outside, context_guard, move |child_outside| {
				Box::pin(scope.scope(async move {
					let _permit = semaphore
						.acquire_owned()
						.await
						.map_err(|error| Error::Internal(error.to_string()))?;
					upload_reserved(
						child_outside,
						&store,
						&context,
						&job_key,
						&file,
						&reservation,
					)
					.await
				}))
			}) {
			group.abort_and_join().await;
			return Err(Error::Unavailable(format!(
				"Drive staging upload draining: {error}"
			)));
		}
	}
	match group.join_fail_fast().await {
		Ok(uploads) => {
			if uploads.iter().any(|upload| upload.visibility_stale) {
				crate::database::visibility::adopt_stale_child();
			}
			Ok(())
		}
		Err(TaskGroupError::Failed(failure)) => {
			failure.apply_refusal_note();
			if failure.visibility_stale {
				crate::database::visibility::adopt_stale_child();
			}
			Err(failure.into_error())
		}
		Err(TaskGroupError::Cancelled { detail }) => Err(Error::Unavailable(format!(
			"Drive staging upload cancelled: {detail}"
		))),
	}
}

async fn upload_reserved(
	outside: &mut OutsideTx,
	store: &Store,
	context: &PodContext,
	job_key: &ownership::LeaseKey,
	file: &ManifestFile,
	reservation: &staging::Reservation,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("drive staging upload");
	let mut spool = store.capabilities.upload_spool().await?;
	let mut hasher = Sha256::new();
	let mut offset = 0_u64;
	while offset < file.size {
		let bytes = pod_files::read_part(outside, context, file, offset).await?;
		if bytes.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let next = offset
			.checked_add(bytes.len() as u64)
			.ok_or(Error::Internal("the upload offset overflowed".into()))?;
		if next > file.size {
			return Err(Error::Conflict("OBJECT_SIZE_CHANGED".into()));
		}
		spool.write_all(&bytes).await?;
		hasher.update(&bytes);
		offset = next;
	}
	let hash = format!("{:x}", hasher.finalize());
	if offset != file.size || hash != file.sha256 {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	spool.flush().await?;
	spool.rewind().await?;
	let target = Staging::verify_live_before_put(outside, store, job_key, reservation).await?;
	let put = store.capabilities.uncatalogued_put(
		&store.pool,
		&reservation.tenant,
		reservation.id,
		&reservation.digest,
		target,
	);
	let staged = store
		.capabilities
		.store_drive_staging_blob(
			outside,
			&store.pool,
			&reservation.tenant,
			reservation.id,
			&reservation.digest,
			file.size,
			target,
			Box::pin(spool),
		)
		.await?;
	Staging::mark_uploaded(outside, store, job_key, reservation, staged).await?;
	put.catalogued();
	Ok(())
}

async fn upload_bytes_reserved(
	outside: &mut OutsideTx,
	store: &Store,
	job_key: &ownership::LeaseKey,
	reservation: &staging::Reservation,
	bytes: Vec<u8>,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("drive staging merged upload");
	let size = bytes.len() as u64;
	let hash = crate::apps::execution::repositories::capability_objects::digest(&bytes);
	if i64::try_from(size).ok() != Some(reservation.size) || hash != reservation.digest {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	let target = Staging::verify_live_before_put(outside, store, job_key, reservation).await?;
	let put = store.capabilities.uncatalogued_put(
		&store.pool,
		&reservation.tenant,
		reservation.id,
		&reservation.digest,
		target,
	);
	let staged = store
		.capabilities
		.store_drive_staging_blob(
			outside,
			&store.pool,
			&reservation.tenant,
			reservation.id,
			&reservation.digest,
			size,
			target,
			Box::pin(std::io::Cursor::new(bytes)),
		)
		.await?;
	Staging::mark_uploaded(outside, store, job_key, reservation, staged).await?;
	put.catalogued();
	Ok(())
}

fn permanent_failure(error: &Error) -> bool {
	// A digest under collection can be published once its marker clears.
	!crate::apps::execution::repositories::blob_fencing::is_deleting(error)
		&& matches!(
			error,
			Error::ForbiddenBecause(_)
				| Error::Conflict(_)
				| Error::Invalid(_)
				| Error::NotFound(_)
				| Error::ToolRefused(_)
		)
}

fn failed_publication(id: Uuid, error: &Error) -> Value {
	let code = match error {
		Error::ForbiddenBecause(_) => "forbidden",
		Error::Conflict(_) => "conflict",
		Error::NotFound(_) => "not_found",
		Error::Invalid(_) => "invalid",
		// A Scratch Space read the job made answered with a typed fault. Every other
		// typed refusal of a job is a state that does not allow the publication.
		Error::ToolRefused(refusal) => match refusal.pod_fault().map(|fault| fault.kind()) {
			Some(FaultKind::Conflict) => "conflict",
			Some(FaultKind::NotFound) => "not_found",
			Some(FaultKind::Invalid) => "invalid",
			Some(FaultKind::Forbidden) => "forbidden",
			None => "conflict",
		},
		_ => "drive_publish_failed",
	};
	json!(aidash_domain::tool::receipts::PublishJobReceipt::Failed {
		job_id: id,
		error: error.to_string(),
		error_code: code.into()
	})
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
