//! Person-facing Drive browsing, lifecycle and upload publication endpoints.
use super::{index, repository as db, transfer};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
	http::json::Json,
};
use aidash_application::drive::Change;
use aidash_domain::{
	drive::{self, BaseVersion, File, PublishBase, Version},
	nodes::NodeName,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use reinhardt::query::{Alias, Expr, ExprTrait, Order};
use reinhardt::{Path, Query, Request, Response, get, http::ViewResult, post};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DriveBrowseQuery")]
pub struct BrowseQuery {
	pub prefix: Option<String>,
	pub after: Option<String>,
	pub version: Option<i64>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "DriveTrash")]
pub struct Trash {
	pub id: Uuid,
	pub path: String,
	pub expires_at: DateTime<Utc>,
	#[serde(skip_serializing)]
	pub entry_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DriveBrowse")]
pub struct Browse {
	pub drive: db::Drive,
	pub files: Vec<File>,
	pub next_after: Option<String>,
	pub versions: Vec<Version>,
	pub trash: Vec<Trash>,
	pub can_write: bool,
	pub can_administer: bool,
	pub drive_bytes: u64,
	pub scratch_capacity_bytes: Option<u64>,
	pub scratch_bytes: Option<u64>,
	pub index_confirmations: Vec<index::Request>,
	pub index_retries: Vec<index::consent::Prompt>,
	pub index_progress: Vec<index::Progress>,
	/// Why listed files are or are not indexed, such as waiting for a Runner.
	pub index_states: Vec<index::FileIndexState>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DriveDownload")]
pub struct Download {
	pub path: String,
	pub version: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "DriveMutation")]
pub enum Mutation {
	Close {
		closed: bool,
	},
	Trash {
		path: String,
		base_version: BaseVersion,
	},
	Restore {
		id: Uuid,
		base_version: BaseVersion,
	},
	Move {
		destination: String,
		confirm: bool,
	},
	ConfirmIndex {
		id: Uuid,
	},
	DecideIndexRetry {
		id: Uuid,
		retry: crate::apps::knowledge::repositories::paid::Answer,
	},
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(rename = "DriveMutationResult")]
pub enum MutationResult {
	Publication(db::Publication),
	Updated {
		updated: bool,
	},
	Moved {
		drive_id: Uuid,
		warning: &'static str,
	},
}

async fn with_subject<T>(
	f: &Federation,
	outside: &mut aidash_application::OutsideTx,
	actor: Actor,
	work: impl for<'a> AsyncFnOnce(&'a mut Access) -> Result<T>,
) -> Result<T> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	Access::scoped(outside, &f.store, &identity, work).await
}

#[get("/api/nodes/{node}/drive", name = "drive-browse", auth = "protected")]
pub async fn browse(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Query(input): Query<BrowseQuery>,
) -> ViewResult<Response> {
	crate::http::json(browse_inner(&f, actor, node, input).await)
}

async fn browse_inner(
	f: &Federation,
	actor: Actor,
	node: String,
	input: BrowseQuery,
) -> Result<Browse> {
	let (mut browse, spaces, retained_bytes) = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async |outside| {
			with_subject(f, outside, actor, async |access| {
				let (drive, grant) = db::drive(access, &NodeName::parse(&node)?, false).await?;
				let mut query =
					db::snapshot(&drive, &grant.tenant, input.version.unwrap_or(drive.head))?;
				db::readable(&mut query, &grant);
				let mut meter = db::select("drive_entries", &grant.tenant);
				meter.and_where(db::col("drive_id").eq(Expr::value(drive.id)));
				db::readable(&mut meter, &grant);
				let mut visible = BTreeMap::new();
				let mut digests = BTreeSet::new();
				let mut drive_bytes = 0_u64;
				for entry in db::rows::<db::Entry>(access.tx.as_mut(), &meter).await? {
					let version = entry.file.added_in_version;
					if let std::collections::btree_map::Entry::Vacant(slot) = visible.entry(version)
					{
						slot.insert(
							db::producer_readable(access, &grant.tenant, drive.id, version).await?,
						);
					}
					if visible[&version] && digests.insert(entry.file.digest) {
						drive_bytes = drive_bytes.saturating_add(entry.file.size as u64);
					}
				}
				if let Some(prefix) = input.prefix {
					let prefix = prefix.trim_matches('/');
					if !prefix.is_empty() {
						aidash_domain::registry::rules::validate_path(prefix)?;
						query.and_where(
							db::col("path").like(format!("{}/%", db::escape_like(prefix))),
						);
					}
				}
				if let Some(after) = input.after {
					query.and_where(db::col("path").gt(Expr::value(after)));
				}
				const PAGE: usize = 200;
				query
					.order_by(Alias::new("path"), Order::Asc)
					.limit((PAGE + 1) as u64);
				let mut files: Vec<_> = db::rows::<db::Entry>(access.tx.as_mut(), &query)
					.await?
					.into_iter()
					.map(|entry| entry.file)
					.collect();
				let next_after = if files.len() > PAGE {
					files.pop();
					files.last().map(|file| file.path.clone())
				} else {
					None
				};
				files.retain(|file| visible.get(&file.added_in_version) == Some(&true));
				let mut versions = db::versions(access.tx.as_mut(), &drive, &grant, 100).await?;
				let mut permitted_versions = Vec::with_capacity(versions.len());
				for version in versions.drain(..) {
					if db::producer_readable(access, &grant.tenant, drive.id, version.version)
						.await?
					{
						permitted_versions.push(version);
					}
				}
				let mut trash = db::select("drive_trash", &grant.tenant);
				trash
					.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
					.and_where(db::col("expires_at").gt(Expr::value(Utc::now())))
					.order_by(Alias::new("expires_at"), Order::Asc)
					.limit(200);
				db::readable(&mut trash, &grant);
				let mut visible_trash = Vec::new();
				for entry in db::rows::<Trash>(access.tx.as_mut(), &trash).await? {
					if db::source_visible(access, entry.entry_id).await? {
						visible_trash.push(entry);
					}
				}
				let index_confirmations =
					index::confirmations(access.tx.as_mut(), drive.id, &grant).await?;
				let (index_retries, index_progress) =
					index::consent::status(access, drive.id, &grant).await?;
				let index_states =
					index::file_states(access.tx.as_mut(), &grant.tenant, drive.id, &files).await?;
				let (scratch_capacity_bytes, scratch_spaces) =
					scratch_capacity(access, &drive, &grant).await?;
				let mut retained_bytes = 0u64;
				if !scratch_spaces.is_empty() {
					let query = reinhardt::query::Query::select()
						.column("retained_bytes")
						.from("execution_task_layers")
						.and_where(db::col("tenant").eq(Expr::value(grant.tenant.as_str())))
						.and_where(
							db::col("scratch_space_id")
								.is_in(scratch_spaces.iter().copied().map(Expr::value)),
						)
						.and_where(db::col("retained_bytes").is_not_null())
						.to_owned();
					#[derive(Deserialize)]
					struct Retained {
						retained_bytes: u64,
					}
					for layer in db::rows::<Retained>(access.tx.as_mut(), &query).await? {
						retained_bytes = retained_bytes.saturating_add(layer.retained_bytes);
					}
				}

				Ok((
					Browse {
						drive,
						files,
						next_after,
						versions: permitted_versions,
						trash: visible_trash,
						drive_bytes,
						scratch_capacity_bytes,
						scratch_bytes: None,
						can_write: grant.may_request_work,
						can_administer: grant.administrator,
						index_confirmations,
						index_retries,
						index_progress,
						index_states,
					},
					scratch_spaces,
					retained_bytes,
				))
			})
			.await
		}),
	)
	.await?;
	// Ask the Runner after releasing the authority transaction. Missing or
	// stopped Pods leave the live measurement unavailable.
	if !spaces.is_empty()
		&& let Ok(runner) = crate::bootstrap::operation_runner(&f.store)
	{
		let runner = std::sync::Arc::new(runner);
		// Limit the total measurement, including all batches of Spaces, with
		// one isolated OutsideTx root per Space.
		let usage = async move {
			let outcomes = crate::database::provider_io::map_isolated_roots(spaces, 4, |space| {
				let runner = std::sync::Arc::clone(&runner);
				move |outside| Box::pin(async move { runner.scratch_bytes(outside, space).await })
			})
			.await;
			outcomes
				.into_iter()
				.try_fold(retained_bytes, |sum, outcome| {
					let bytes = outcome.map_err(|error| Error::Conflict(error.to_string()))??;
					Ok::<u64, Error>(sum.saturating_add(bytes))
				})
		};
		browse.scratch_bytes = tokio::time::timeout(std::time::Duration::from_secs(2), usage)
			.await
			.ok()
			.and_then(std::result::Result::ok);
	}
	Ok(browse)
}

async fn scratch_capacity(
	access: &mut Access,
	drive: &db::Drive,
	grant: &db::Grant,
) -> Result<(Option<u64>, Vec<Uuid>)> {
	if !grant.may_request_work && !grant.administrator {
		return Ok((None, vec![]));
	}
	#[derive(Deserialize)]
	struct Space {
		id: Uuid,
	}
	#[derive(Deserialize)]
	struct Settings {
		settings: aidash_domain::scratch::ScratchSettings,
	}
	let query = db::select("scratch_spaces", &grant.tenant)
		.and_where(db::col("node").eq(Expr::value(&drive.node)))
		.and_where(db::col("state").eq(Expr::value("active")))
		.to_owned();
	let spaces = db::rows::<Space>(access.tx.as_mut(), &query).await?;
	if spaces.is_empty() {
		return Ok((Some(0), vec![]));
	}
	let spaces: Vec<_> = spaces.into_iter().map(|space| space.id).collect();
	let query = db::select("scratch_space_settings", &grant.tenant)
		.and_where(db::col("space_id").is_in(spaces.iter().copied().map(Expr::value)))
		.to_owned();
	let space = db::rows::<Settings>(access.tx.as_mut(), &query).await?;
	Ok((
		Some(space.into_iter().fold(0_u64, |bytes, row| {
			bytes.saturating_add(row.settings.capacity_bytes)
		})),
		spaces,
	))
}

#[get(
	"/api/nodes/{node}/drive/file",
	name = "drive-download",
	auth = "protected"
)]
pub async fn download(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Query(input): Query<Download>,
	request: Request,
) -> ViewResult<Response> {
	let result = async {
		let opened = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				let opened = with_subject(&f, &mut *outside, actor, async |access| {
					let (drive, grant) = db::drive(access, &NodeName::parse(&node)?, false).await?;
					let entry =
						db::file(access, &drive, &grant, &input.path, input.version).await?;
					let size = entry.file.size as u64;
					let range = request.headers.get("range").map(|header| {
						header
							.to_str()
							.ok()
							.and_then(|value| transfer::byte_range(value, size))
					});
					if range == Some(None) {
						return Ok(Err(size));
					}
					Ok(Ok((entry, grant.tenant, range.flatten())))
				})
				.await?;
				let (entry, tenant, range) = match opened {
					Ok(value) => value,
					Err(size) => return Ok::<_, Error>(Err(size)),
				};
				let reader =
					transfer::open(&f.store, outside, &tenant, &entry, range.clone()).await?;
				Ok(Ok((entry, reader, range)))
			}),
		)
		.await?;
		let (entry, reader, range) = match opened {
			Ok(value) => value,
			Err(size) => {
				return Ok(Response::new(::http::StatusCode::RANGE_NOT_SATISFIABLE)
					.with_header("Content-Range", &format!("bytes */{size}"))
					.with_header("Cache-Control", "private, no-store"));
			}
		};
		let stream = futures_util::stream::try_unfold(reader, |mut reader| async move {
			let mut data = vec![0; 128 * 1024];
			let count = reader
				.read(&mut data)
				.await
				.map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
			data.truncate(count);
			Ok((count > 0).then(|| (Bytes::from(data), reader)))
		});
		let filename = entry.file.path.rsplit('/').next().unwrap_or("file");
		let filename: String = filename
			.bytes()
			.map(|byte| format!("%{byte:02X}"))
			.collect();
		let mut response = Response::ok();
		let (length, content_range) = if let Some(range) = range {
			response = Response::new(::http::StatusCode::PARTIAL_CONTENT);
			(
				range.end - range.start,
				Some(format!(
					"bytes {}-{}/{}",
					range.start,
					range.end - 1,
					entry.file.size
				)),
			)
		} else {
			(entry.file.size as u64, None)
		};
		response = response
			.with_stream(stream)
			.with_header("Content-Type", "application/octet-stream")
			.with_header(
				"Content-Disposition",
				&format!("attachment; filename*=UTF-8''{filename}"),
			)
			.with_header("Content-Length", &length.to_string())
			.with_header("Accept-Ranges", "bytes")
			.with_header("Cache-Control", "private, no-store")
			.with_header("X-Content-Type-Options", "nosniff");
		if let Some(value) = content_range {
			response = response.with_header("Content-Range", &value);
		}
		Ok(response)
	}
	.await;
	crate::http::response(result)
}

#[post("/api/nodes/{node}/drive", name = "drive-update", auth = "protected")]
pub async fn mutation(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Json(input): Json<Mutation>,
) -> ViewResult<Response> {
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			with_subject(&f, outside, actor, async |access| {
				mutate(access, &NodeName::parse(&node)?, input).await
			})
			.await
		},
	))
	.await;
	crate::http::json(result)
}

async fn mutate(access: &mut Access, node: &NodeName, input: Mutation) -> Result<MutationResult> {
	if let Mutation::Move {
		destination,
		confirm,
	} = input
	{
		return move_drive(access, node, &NodeName::parse(&destination)?, confirm).await;
	}
	// Consent checks producer dependencies before taking business locks.
	let lock = !matches!(&input, Mutation::DecideIndexRetry { .. });
	let (drive, grant) = db::drive(access, node, lock).await?;
	let (path, base_version, change, restored, producer) = match input {
		Mutation::Close { closed } => {
			if !grant.administrator {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			db::update(
				access.tx.as_mut(),
				"drives",
				&grant.tenant,
				drive.id,
				[("closed", Expr::value(closed).into())],
			)
			.await?;
			return Ok(MutationResult::Updated { updated: true });
		}
		Mutation::DecideIndexRetry { id, retry } => {
			index::consent::decide(access, &drive, &grant, id, &retry).await?;
			return Ok(MutationResult::Updated { updated: true });
		}
		Mutation::ConfirmIndex { id } => {
			index::confirm(access.tx.as_mut(), drive.id, &grant, id).await?;
			return Ok(MutationResult::Updated { updated: true });
		}
		Mutation::Trash { path, base_version } => {
			let path = drive::path(&path)?.to_owned();
			db::file(access, &drive, &grant, &path, None).await?;
			(
				path.clone(),
				base_version,
				Change::Trash { path },
				None,
				None,
			)
		}
		Mutation::Restore { id, base_version } => {
			let mut query = db::select("drive_trash", &grant.tenant);
			query
				.and_where(db::col("drive_id").eq(Expr::value(drive.id)))
				.and_where(db::col("id").eq(Expr::value(id)))
				.and_where(db::col("expires_at").gt(Expr::value(Utc::now())));
			db::readable(&mut query, &grant);
			let trash = db::rows::<Trash>(access.tx.as_mut(), &query)
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("trash entry not found".into()))?;
			let query = db::select("drive_entries", &grant.tenant)
				.and_where(db::col("id").eq(Expr::value(trash.entry_id)))
				.to_owned();
			let entry = db::rows::<db::Entry>(access.tx.as_mut(), &query)
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("trash entry not found".into()))?;
			if !db::source_visible(access, entry.id).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			let producer = db::producer_run(
				access.tx.as_mut(),
				&grant.tenant,
				drive.id,
				entry.file.added_in_version,
			)
			.await?;
			let File {
				path,
				digest,
				size,
				media_type,
				..
			} = entry.file;
			(
				path.clone(),
				base_version,
				Change::Put {
					path,
					digest,
					size,
					media_type,
					index: entry.indexed,
				},
				Some(id),
				producer,
			)
		}
		Mutation::Move { .. } => unreachable!(),
	};
	let provenance = db::Provenance {
		author: &grant.person,
		requester: &grant.person,
		task_id: None,
		run_id: producer,
		operation_id: None,
		sources: None,
	};
	let result = db::publish(
		access.tx.native_mut(),
		&drive,
		&grant,
		&PublishBase::Paths(BTreeMap::from([(path, base_version)])),
		vec![change],
		provenance,
	)
	.await?;
	if let db::Publication::Published { .. } = &result
		&& let Some(id) = restored
	{
		db::delete(
			access.tx.as_mut(),
			"drive_trash",
			&grant.tenant,
			db::col("id").eq(Expr::value(id)),
		)
		.await?;
	}
	Ok(MutationResult::Publication(result))
}

async fn move_drive(
	access: &mut Access,
	source: &NodeName,
	destination: &NodeName,
	confirm: bool,
) -> Result<MutationResult> {
	use crate::apps::identity::repositories::{node_deletions, nodes};
	use aidash_domain::identity::tenant_administration::NODE_ADMINISTER;
	if !confirm || source == destination {
		return Err(Error::Invalid("confirm the Drive move to a different Node. Restoring the original Node will not bring the Drive back".into()));
	}
	let tenant = access.identity.tenant.clone();
	let node = nodes::get(access.tx.as_mut(), &tenant, source.as_str()).await?;
	let resource = access.resource(
		"node",
		source.as_str(),
		nodes::policy_attributes(&node.label, node.default),
	);
	access.require(&resource, NODE_ADMINISTER).await?;
	let target = access.node_resource(destination).await?;
	access.require(&target, NODE_ADMINISTER).await?;
	let deletion = node_deletions::current_locked(access.tx.as_mut(), &tenant, source.as_str())
		.await?
		.filter(|row| row.purged_at.is_none())
		.ok_or_else(|| Error::Conflict("Drive move requires an open Node deletion".into()))?;
	if deletion.purge_step.is_some() || deletion.purge_after <= Utc::now() {
		return Err(Error::Conflict(
			"the Node deletion grace period has ended".into(),
		));
	}
	let (drive_id, other_id) = {
		let source_drive = db::by_node(access.tx.as_mut(), &tenant, source, false).await?;
		let dest_drive = db::by_node(access.tx.as_mut(), &tenant, destination, false).await?;
		(source_drive.id, dest_drive.id)
	};
	let expected_ids = BTreeSet::from([drive_id, other_id]);
	if expected_ids.len() != 2 {
		return Err(Error::Conflict(
			"Drive changed concurrently; retry the Drive move".into(),
		));
	}
	let locked_ids: BTreeSet<Uuid> = {
		let (_, proofs) = access
			.tx
			.lock_scope()
			.lock::<crate::database::lock_order::Drives, crate::database::lock_order::Update>(
				crate::database::lock_order::SortedIds::new(expected_ids.iter().copied()),
			)
			.await?;
		proofs
			.iter()
			.map(crate::database::lock_order::LockProof::id)
			.collect()
	};
	if locked_ids != expected_ids {
		return Err(Error::Conflict(
			"Drive changed concurrently; retry the Drive move".into(),
		));
	}
	let incoming = db::by_node(access.tx.as_mut(), &tenant, source, false).await?;
	let current = db::by_node(access.tx.as_mut(), &tenant, destination, false).await?;
	if incoming.id != drive_id || current.id != other_id {
		return Err(Error::Conflict(
			"Drive changed concurrently; retry the Drive move".into(),
		));
	}
	if current.head != 0 {
		return Err(Error::Conflict(
			"destination Node Drive already contains work".into(),
		));
	}
	// Uploads belong to people, not Drives; one waits unpublished in neither.
	for table in ["drive_jobs"] {
		let work = db::select(table, &tenant)
			.and_where(db::col("drive_id").eq(Expr::value(current.id)))
			.limit(1)
			.to_owned();
		if !db::rows::<serde_json::Value>(access.tx.as_mut(), &work)
			.await?
			.is_empty()
		{
			return Err(Error::Conflict(
				"destination Node Drive already contains work".into(),
			));
		}
	}
	db::delete(
		access.tx.as_mut(),
		"drives",
		&tenant,
		db::col("id").eq(Expr::value(current.id)),
	)
	.await?;
	db::update(
		access.tx.as_mut(),
		"drives",
		&tenant,
		incoming.id,
		[("node", Expr::value(destination.as_str()).into())],
	)
	.await?;
	db::insert(
		access.tx.as_mut(),
		"drives",
		["id", "tenant", "node", "closed", "head"],
		[
			Uuid::new_v4().into(),
			tenant.into(),
			source.as_str().into(),
			incoming.closed.into(),
			0_i64.into(),
		],
	)
	.await?;
	Ok(MutationResult::Moved {
		drive_id: incoming.id,
		warning: "Restoring the original Node will not bring this Drive back.",
	})
}

/// Publish a finished upload (`POST /api/uploads`, tus 1.0) as a Drive file.
#[post(
	"/api/nodes/{node}/drive/uploads",
	name = "drive-upload",
	auth = "protected"
)]
pub async fn upload(
	#[inject] f: Federation,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Json(spec): Json<transfer::UploadSpec>,
) -> ViewResult<Response> {
	let result = async {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::apps::uploads::views::ensure_assembled(
					outside,
					&f,
					actor.clone(),
					spec.upload_id,
				)
				.await?;
				with_subject(&f, outside, actor, async |access| {
					let (drive, grant) = db::drive(access, &NodeName::parse(&node)?, true).await?;
					transfer::publish(access, &drive, &grant, spec).await
				})
				.await
			},
		))
		.await
	}
	.await;
	crate::http::json(result)
}

pub(crate) fn openapi(
	contracts: &mut crate::config::openapi::Contracts,
	document: &mut reinhardt::rest::openapi::OpenApiSchema,
) -> Result<()> {
	let json = "application/json";
	contracts.path(document, browse, &["String"])?;
	contracts.query::<_, BrowseQuery>(document, browse)?;
	contracts.response::<_, Browse>(document, browse, 200, json)?;
	contracts.path(document, download, &["String"])?;
	contracts.query::<_, Download>(document, download)?;
	contracts.binary_response(document, download, 200, "application/octet-stream")?;
	contracts.request_header::<_, String>(document, download, "Range")?;
	contracts.binary_response(document, download, 206, "application/octet-stream")?;
	contracts.response_header::<_, String>(
		document,
		download,
		206,
		"Content-Range",
		"Inclusive returned byte interval and file size",
	)?;
	contracts.empty(document, download, 416)?;
	contracts.response_header::<_, String>(
		document,
		download,
		416,
		"Content-Range",
		"File size when the requested range is unavailable",
	)?;

	contracts.path(document, mutation, &["String"])?;
	contracts.request::<_, Mutation>(document, mutation)?;
	contracts.response::<_, MutationResult>(document, mutation, 200, json)?;
	contracts.path(document, upload, &["String"])?;
	contracts.request::<_, transfer::UploadSpec>(document, upload)?;
	contracts.response::<_, db::Publication>(document, upload, 200, json)?;
	Ok(())
}
