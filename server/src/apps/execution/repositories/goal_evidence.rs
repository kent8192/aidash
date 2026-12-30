//! Read durable Goal evidence under the executing Run's or judging caller's authority.

use crate::{
	Error, Result,
	apps::drives,
	authorization::{
		access::Access,
		execution::{WorkerAuthority, required_access_for_run},
	},
	database::native::Decode,
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	Run, RunMetadata,
	deliverable::OutsideVersion,
	drive::Authority as DriveAuthority,
	goal::evidence::{
		self, Attachment, AttachmentDigest, ByteRange, CommandResult, DriveTextCoverage, Evidence,
		PublishAttempt, PublishFailure, PublishedFile, VerifiedPublicationDigest,
	},
	identity::tenant_administration::{NODE_ADMINISTER, NODE_USE},
	nodes::NodeName,
};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Condition, Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr, types::PgBinOper,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

use super::operations::Operation;

async fn publication_evidence(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	run: &Run,
	goal: Option<&str>,
) -> Result<Evidence> {
	let mut evidence = Evidence {
		publishes: run.context.publish_failures.clone(),
		..Default::default()
	};
	if run.is_local(store.deployment.as_str()) {
		let tenant = scope
			.tenant_name()
			.ok_or(Error::Internal("a local Run has no Tenant scope".into()))?;
		let (publishes, (files, verified_publications)) = store
			.pool
			.scoped_with(outside, scope, async |tx| {
				let publishes =
					drives::jobs::publication_attempts(&mut **tx, tenant.as_str(), run.task_id)
						.await?;
				let files = if goal.is_some() {
					drives::repository::published_files(&mut **tx, tenant.as_str(), run.task_id)
						.await?
				} else {
					(Vec::new(), Vec::new())
				};
				Ok((publishes, files))
			})
			.await?;
		evidence.publishes.extend(publishes);
		if goal.is_some() {
			evidence.files = files;
			evidence.verified_publications = verified_publications;
		}
	}
	Ok(evidence)
}

/// Read the evidence that needs its own transactions while the step lease is
/// released. The caller collects Pod attachments only after rejoining the lease.
pub(super) async fn collect_without_attachments(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	run: &Run,
	remote: Option<&WorkerAuthority>,
	goal: Option<&str>,
) -> aidash_application::Result<Evidence> {
	let mut evidence = publication_evidence(outside, store, scope, run, goal).await?;
	evidence
		.publishes
		.sort_by_key(|attempt| std::cmp::Reverse(attempt.at));
	let Some(goal) = goal else {
		return Ok(evidence);
	};
	evidence.outside_versions = store.outside_versions(outside, scope, run).await?;
	evidence.outside_versions.reverse();
	let named = evidence::named_commands(goal);
	let tenant = scope.tenant_name().map(|t| t.as_str().to_owned());
	// A Run executing for another Home has no grant of this Node's own; it reads
	// under the authority its admission gave the step (ADR 0139).
	let layer_diff_plan = if let Some(remote) = remote {
		let mut call = remote.call(outside).await?;
		let read = match call.access_mut() {
			Ok(access) => read_under_access(store, access, run, named, None, &mut evidence).await,
			Err(error) => Err(error),
		};
		call.end(read).await?
	} else {
		let mut access = required_access_for_run(outside, store, &run.metadata(), false).await?;
		let read = read_under_access(
			store,
			&mut access,
			run,
			named,
			tenant.as_deref(),
			&mut evidence,
		)
		.await;
		access.finish(read).await?
	};
	match layer_diff_plan {
		Some(crate::apps::execution::repositories::task_pods::view::PlannedLayerDiff::Diff(
			plan,
		)) => {
			let diff = crate::apps::execution::repositories::task_pods::view::compute_layer_diff(
				outside, store, plan,
			)
			.await?;
			evidence.changed_paths = diff.paths;
			evidence.omitted_changed_paths = diff.omitted;
			evidence.changed_path_digests = diff.digests;
		}
		Some(crate::apps::execution::repositories::task_pods::view::PlannedLayerDiff::Request(
			request,
		)) => {
			request.ask(outside, store).await?;
		}
		None => {}
	}
	Ok(evidence)
}

/// The part of the evidence that only the Run's own authority may read. `tenant`
/// is that of a local Run.
async fn read_under_access(
	store: &Store,
	access: &mut Access,
	run: &Run,
	named: Vec<String>,
	tenant: Option<&str>,
	evidence: &mut Evidence,
) -> Result<Option<crate::apps::execution::repositories::task_pods::view::PlannedLayerDiff>> {
	if run.is_local(store.deployment.as_str())
		&& let Some(tenant) = tenant
	{
		evidence.drive_text_coverage = collect_run_drive_text_coverage(access, tenant, run).await?;
	}
	if !named.is_empty() {
		let evidence_runs = command_runs(store, access, run).await?;
		for (index, span) in named.into_iter().enumerate() {
			let result = shell_result(store, access, run, &evidence_runs, &span, index < 8).await?;
			evidence.commands.push((span, result));
		}
	}
	plan_run_layer_diff(store, access, run).await
}

async fn plan_run_layer_diff(
	store: &Store,
	access: &mut Access,
	run: &Run,
) -> Result<Option<crate::apps::execution::repositories::task_pods::view::PlannedLayerDiff>> {
	use crate::apps::workspaces::repositories::scratch;
	let Ok((space_id, starter)) = scratch::run_binding(access, &run.metadata()).await else {
		return Ok(None);
	};
	let tenant = &access.identity.tenant;
	let Some(space) = scratch::hold_for_use(&mut **access.tx, tenant, space_id).await? else {
		return Ok(None);
	};
	if space.node != run.node || !space.may_use(&starter) {
		return Ok(None);
	}
	crate::apps::execution::repositories::task_pods::view::plan_layer_diff(
		access.tx.native_mut(),
		store,
		tenant,
		space_id,
		run.task_id,
	)
	.await
}

type CommandPositions = Vec<Option<(DateTime<Utc>, Uuid)>>;

/// What one Participant Run left behind, as far as its reader may see it.
pub(crate) struct ItemRecord {
	pub(crate) evidence: Evidence,
	/// Where each command stands among the results of the item.
	pub(crate) positions: CommandPositions,
	/// How many observations the reader may not see.
	pub(crate) omitted: usize,
}

/// Collect system Deliverable, publication, attachment, outside-version, and
/// exact command records strictly for one Participant `run` under `access`.
///
/// An observation the reader may not see is counted and left out, and never
/// hides the others (ADR 0274). The Run in `access` sees only a Message it
/// received or wrote (ADR 0221). A Message of an item reaches the item alone,
/// so the creator's Run seldom sees the files attached to it.
pub(crate) async fn item_record(
	store: &Store,
	scope: &TenancyScope,
	access: &mut Access,
	run: &Run,
	commands: &[Option<&str>],
) -> Result<ItemRecord> {
	let tenant = scope.tenant_name().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::WrongScope,
	))?;
	if tenant.as_str() != access.identity.tenant {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}

	let mut omitted = 0;
	let mut evidence = Evidence {
		publishes: run.context.publish_failures.clone(),
		..Default::default()
	};
	if run.is_local(store.deployment.as_str()) {
		collect_run_publishes(
			access,
			tenant.as_str(),
			run,
			&mut evidence.publishes,
			&mut omitted,
		)
		.await?;
		let (files, verified_publications) =
			collect_run_published_files(access, tenant.as_str(), run, &mut omitted).await?;
		evidence.files = files;
		evidence.verified_publications = verified_publications;
		evidence.drive_text_coverage =
			collect_run_drive_text_coverage(access, tenant.as_str(), run).await?;
	}
	evidence
		.publishes
		.sort_by_key(|attempt| std::cmp::Reverse(attempt.at));
	evidence.outside_versions = collect_run_outside_versions(access, tenant.as_str(), run).await?;
	let (attachments, digests) =
		collect_run_attachments(store, access, tenant.as_str(), run, &mut omitted).await?;
	evidence.attachments = attachments;
	evidence.attachment_digests = digests;

	let mut positions = Vec::with_capacity(commands.len());
	if !crate::apps::execution::capabilities::services::sessions::run_area_readable(access, run.id)
		.await?
	{
		// The Working Area holds every shell result of the Run.
		omitted += 1;
		positions.resize(commands.len(), None);
	} else if commands.iter().any(Option::is_some) {
		let runs = BTreeMap::from([(run.id, run.thread_id)]);
		let mut operations = BTreeMap::new();
		let mut latest = Vec::new();
		// Read each exact command once, even when a named and an unqualified
		// requirement overlap. Keep indices aligned across all Participants.
		for &span in commands.iter().flatten() {
			if operations.contains_key(span) {
				continue;
			}
			let found = latest_shell_operation(access, &runs, span).await?;
			if let Some((op, at)) = &found {
				latest.push((*at, op.id));
			}
			operations.insert(span, found);
		}
		// A Run's ninth newest result cannot be one of the item's eight
		// newest. Keep its exit status without fetching the output object.
		latest.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
		let outputs: BTreeSet<_> = latest.into_iter().take(8).map(|(_, id)| id).collect();
		for span in commands {
			let command = span.unwrap_or_default();
			let result =
				if let Some((operation, at)) = operations.get(command).and_then(Option::as_ref) {
					positions.push(Some((*at, operation.id)));
					Some(
						shell_observation(
							store,
							access,
							run,
							operation,
							outputs.contains(&operation.id),
							true,
						)
						.await?,
					)
				} else {
					positions.push(None);
					None
				};
			evidence.commands.push((command.to_owned(), result));
		}
	} else {
		// After retiring mandatory Command requirements (ADR 0274), still collect
		// up to eight bounded advisory shell observations per Run so the Judge
		// can verify execution-based criteria from recorded host facts.
		let recent = recent_shell_operations(access, run.id, 8).await?;
		positions.reserve(recent.len());
		for (operation, at) in recent {
			match shell_observation(store, access, run, &operation, true, true).await {
				Ok(result) => {
					let command = result.command.clone();
					positions.push(Some((at, operation.id)));
					evidence.commands.push((command, Some(result)));
				}
				Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => omitted += 1,
				Err(err) => return Err(err),
			}
		}
	}
	Ok(ItemRecord {
		evidence,
		positions,
		omitted,
	})
}

async fn drive_destination_readable(
	access: &mut Access,
	tenant: &str,
	drive_id: Uuid,
	destination: &str,
	cache: &mut BTreeMap<Uuid, (bool, bool, bool)>,
) -> Result<()> {
	let (closed, administrator, may_request_work) = if let Some(&cached) = cache.get(&drive_id) {
		cached
	} else {
		let row = crate::database::native::query(
			&Query::select()
				.columns(["node", "closed"].map(Alias::new))
				.from(Alias::new("drives"))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(drive_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		let node: String = row.try_get("node")?;
		let closed: bool = row.try_get("closed")?;
		let node = NodeName::parse(&node)?;
		let resource = match access.node_resource(&node).await {
			Ok(resource) => resource,
			Err(Error::NotFound(_)) => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			Err(error) => return Err(error),
		};
		let administrator = access.decide(&resource, NODE_ADMINISTER).await?;
		let may_request_work = access.decide(&resource, NODE_USE).await?;
		let entry = (closed, administrator, may_request_work);
		cache.insert(drive_id, entry);
		entry
	};
	let authority = DriveAuthority {
		person: &access.identity.subject,
		administrator,
		may_request_work,
	};
	let check_path = if destination == "private" {
		"private/"
	} else {
		destination
	};
	if !authority.reads(closed, check_path) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	Ok(())
}

async fn collect_run_publishes(
	access: &mut Access,
	tenant: &str,
	run: &Run,
	publishes: &mut Vec<PublishAttempt>,
	omitted: &mut usize,
) -> Result<()> {
	let mut query = Query::select();
	query
		.expr_as(
			Expr::col("plan").binary(
				BinOper::PgOperator(PgBinOper::JsonGetAsText),
				Expr::value("destination"),
			),
			Alias::new("destination"),
		)
		.columns(["drive_id", "state", "result", "created_at"].map(Alias::new))
		.from(Alias::new("drive_jobs"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("state").is_in(["failed", "finished"]))
		.order_by(Alias::new("created_at"), Order::Desc);
	let rows = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	let mut drive_cache = BTreeMap::new();
	for row in rows {
		let drive_id: Uuid = row.try_get("drive_id")?;
		let destination: Option<String> = row.try_get("destination")?;
		let state: String = row.try_get("state")?;
		let raw_result: Option<String> = row.try_get("result")?;
		let at: DateTime<Utc> = row.try_get("created_at")?;
		let destination_str = destination.as_deref().unwrap_or_default();
		match drive_destination_readable(
			access,
			tenant,
			drive_id,
			destination_str,
			&mut drive_cache,
		)
		.await
		{
			Ok(()) => {}
			Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
				*omitted += 1;
				continue;
			}
			Err(error) => return Err(error),
		}
		let result: Value = raw_result
			.as_deref()
			.map(serde_json::from_str)
			.transpose()?
			.unwrap_or_default();
		publishes.push(PublishAttempt {
			destination: destination.unwrap_or_default(),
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
				_ if state == "failed" => Some(PublishFailure {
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
		});
	}
	Ok(())
}

async fn collect_run_published_files(
	access: &mut Access,
	tenant: &str,
	run: &Run,
	omitted: &mut usize,
) -> Result<(Vec<PublishedFile>, Vec<VerifiedPublicationDigest>)> {
	let entries = Alias::new("drive_entries");
	let versions = Alias::new("drive_versions");
	let mut query = Query::select();
	query
		.column((entries.clone(), Alias::new("id")))
		.columns(
			["path", "size", "digest", "added_in_version"]
				.map(|name| (entries.clone(), Alias::new(name))),
		)
		.from(entries.clone())
		.inner_join(
			versions.clone(),
			Condition::all()
				.add(
					Expr::col((entries.clone(), Alias::new("tenant")))
						.equals((versions.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("drive_id")))
						.equals((versions.clone(), Alias::new("drive_id"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("added_in_version")))
						.equals((versions.clone(), Alias::new("version"))),
				),
		)
		.and_where(Expr::col((versions.clone(), Alias::new("tenant"))).eq(tenant))
		.and_where(
			Expr::col((versions.clone(), Alias::new("task_id"))).eq(Expr::value(run.task_id)),
		)
		.and_where(Expr::col((versions.clone(), Alias::new("run_id"))).eq(Expr::value(run.id)))
		.order_by((versions.clone(), Alias::new("created_at")), Order::Desc)
		.order_by((versions, Alias::new("version")), Order::Desc)
		.order_by((entries, Alias::new("path")), Order::Asc);
	let rows = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	let mut files = Vec::with_capacity(rows.len());
	let mut publications = Vec::with_capacity(rows.len());
	for row in rows {
		let entry_id: Uuid = row.try_get("id")?;
		if !drives::repository::source_visible(access, entry_id).await? {
			*omitted += 1;
			continue;
		}
		let path: String = row.try_get("path")?;
		let size: i64 = row.try_get("size")?;
		let digest: String = row.try_get("digest")?;
		let added_in_version: i64 = row.try_get("added_in_version")?;
		let bytes = u64::try_from(size)
			.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
		publications.push(VerifiedPublicationDigest {
			destination: path.clone(),
			content_digest: digest.clone(),
		});
		files.push(PublishedFile {
			path,
			bytes,
			version: added_in_version,
			digest: digest.chars().take(12).collect(),
		});
	}
	Ok((files, publications))
}

async fn collect_run_drive_text_coverage(
	access: &mut Access,
	tenant: &str,
	run: &Run,
) -> Result<Vec<DriveTextCoverage>> {
	let Some(reads) = run.context.drive_text_reads.as_deref() else {
		return Ok(Vec::new());
	};
	if reads.is_empty() {
		return Ok(Vec::new());
	}
	let drr = Alias::new("drive_run_reads");
	let entries = Alias::new("drive_entries");
	let drives = Alias::new("drives");
	let mut query = Query::select();
	query
		.column((entries.clone(), Alias::new("id")))
		.column((drives.clone(), Alias::new("node")))
		.columns(
			["path", "digest", "size", "added_in_version"]
				.map(|name| (entries.clone(), Alias::new(name))),
		)
		.from(drr.clone())
		.inner_join(
			entries.clone(),
			Condition::all()
				.add(
					Expr::col((drr.clone(), Alias::new("tenant")))
						.equals((entries.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((drr.clone(), Alias::new("entry_id")))
						.equals((entries.clone(), Alias::new("id"))),
				),
		)
		.inner_join(
			drives.clone(),
			Condition::all()
				.add(
					Expr::col((entries.clone(), Alias::new("tenant")))
						.equals((drives.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("drive_id")))
						.equals((drives.clone(), Alias::new("id"))),
				),
		)
		.and_where(Expr::col((drr.clone(), Alias::new("tenant"))).eq(tenant))
		.and_where(Expr::col((drr, Alias::new("run_id"))).eq(Expr::value(run.id)))
		.order_by((drives, Alias::new("node")), Order::Asc)
		.order_by((entries.clone(), Alias::new("path")), Order::Asc)
		.order_by((entries, Alias::new("added_in_version")), Order::Desc);
	let rows = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	let mut grouped: BTreeMap<(String, String, i64, u64), Vec<ByteRange>> = BTreeMap::new();
	for row in rows {
		let entry_id: Uuid = row.try_get("id")?;
		let node: String = row.try_get("node")?;
		let path: String = row.try_get("path")?;
		let digest: String = row.try_get("digest")?;
		let size: i64 = row.try_get("size")?;
		let version: i64 = row.try_get("added_in_version")?;
		let Ok(bytes) = u64::try_from(size) else {
			continue;
		};
		let matching: Vec<ByteRange> = reads
			.iter()
			.filter(|r| {
				r.node == node
					&& r.path.trim_matches('/') == path.trim_matches('/')
					&& r.version == version
					&& r.digest == digest
					&& r.bytes == bytes
			})
			.flat_map(|r| r.ranges.iter().copied())
			.collect();
		if matching.is_empty() {
			continue;
		}
		if !drives::repository::source_visible(access, entry_id).await? {
			continue;
		}
		grouped
			.entry((node, path, version, bytes))
			.or_default()
			.extend(matching);
	}
	let mut coverage = Vec::with_capacity(grouped.len());
	for ((node, path, version, bytes), ranges) in grouped {
		if let Some(item) = DriveTextCoverage::from_reads(node, path, version, bytes, ranges) {
			coverage.push(item);
		}
	}
	Ok(coverage)
}

async fn collect_run_outside_versions(
	access: &mut Access,
	tenant: &str,
	run: &Run,
) -> Result<Vec<OutsideVersion>> {
	let row = crate::database::native::query(
		&Query::select()
			.column(Alias::new("outside_versions"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.and_where(Expr::col("home_node").eq(Expr::value(run.home_node.clone())))
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(row) = row else {
		return Ok(Vec::new());
	};
	let mut versions = super::deliverables::ordered_versions(&row)?;
	versions.reverse();
	Ok(versions)
}

struct AttachmentRow {
	id: Uuid,
	filename: String,
	size_bytes: i64,
	sha256: String,
	object_id: Option<Uuid>,
	message_id: Option<Uuid>,
	planned_completion: Option<Uuid>,
	has_content: bool,
}

impl AttachmentRow {
	fn from_row(row: &crate::database::native::Row) -> Result<Self> {
		Ok(Self {
			id: row.try_get("id")?,
			filename: row.try_get("filename")?,
			size_bytes: row.try_get("size_bytes")?,
			sha256: row.try_get("sha256")?,
			object_id: row.try_get("object_id")?,
			message_id: row.try_get("message_id")?,
			planned_completion: row.try_get("planned_completion")?,
			has_content: row.try_get("has_content")?,
		})
	}
}

/// Whether the reader in `access` may see `message`, checked without recording a read.
async fn message_readable(access: &mut Access, thread: Uuid, message: Uuid) -> Result<bool> {
	Ok(
		aidash_application::authorization::records::messages_readable(
			&mut crate::bootstrap::run_visibility_scope(access),
			thread,
			[message],
		)
		.await?,
	)
}

async fn collect_run_attachments(
	store: &Store,
	access: &mut Access,
	tenant: &str,
	run: &Run,
	omitted: &mut usize,
) -> Result<(Vec<Attachment>, Vec<AttachmentDigest>)> {
	let ca = Alias::new("channel_attachments");
	let m = Alias::new("messages");
	let mut query = Query::select();
	query
		.columns(
			[
				"id",
				"filename",
				"size_bytes",
				"sha256",
				"object_id",
				"message_id",
				"planned_completion",
			]
			.map(|name| (ca.clone(), Alias::new(name))),
		)
		.expr_as(
			Expr::col((ca.clone(), Alias::new("content"))).is_not_null(),
			Alias::new("has_content"),
		)
		.from(ca.clone())
		.inner_join(
			m.clone(),
			Condition::all()
				.add(
					Expr::col((ca.clone(), Alias::new("tenant")))
						.equals((m.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((ca.clone(), Alias::new("thread_id")))
						.equals((m.clone(), Alias::new("thread_id"))),
				)
				.add(
					Expr::col((ca.clone(), Alias::new("message_id")))
						.equals((m.clone(), Alias::new("id"))),
				),
		)
		.and_where(Expr::col((m.clone(), Alias::new("tenant"))).eq(tenant))
		.and_where(Expr::col((m.clone(), Alias::new("thread_id"))).eq(Expr::value(run.thread_id)))
		.and_where(Expr::col((m.clone(), Alias::new("run_id"))).eq(Expr::value(run.id)))
		.order_by((m.clone(), Alias::new("created_at")), Order::Desc)
		.order_by((m, Alias::new("id")), Order::Desc)
		.order_by((ca.clone(), Alias::new("position")), Order::Asc)
		.order_by((ca, Alias::new("id")), Order::Asc);
	let rows = crate::database::native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **access.tx)
		.await?;
	let mut collected = Vec::with_capacity(rows.len());
	let mut seen = BTreeSet::new();
	let mut message_ids = BTreeSet::new();
	for row in rows {
		let entry = AttachmentRow::from_row(&row)?;
		if let Some(msg_id) = entry.message_id {
			message_ids.insert(msg_id);
		}
		seen.insert(entry.id);
		collected.push(entry);
	}
	let mut hidden = BTreeSet::new();
	for message in message_ids {
		if !message_readable(access, run.thread_id, message).await? {
			hidden.insert(message);
		}
	}
	*omitted += hidden.len();
	collected.retain(|entry| entry.message_id.is_none_or(|id| !hidden.contains(&id)));

	if let Some(completion) = run.context.final_completion.as_deref() {
		let uploader = run.executor_subject(store.deployment.as_str());
		for &attachment_id in &completion.attachments {
			if seen.contains(&attachment_id) {
				continue;
			}
			let ca = Alias::new("channel_attachments");
			let row = crate::database::native::query(
				&Query::select()
					.columns(
						[
							"id",
							"filename",
							"size_bytes",
							"sha256",
							"object_id",
							"message_id",
							"planned_completion",
						]
						.map(Alias::new),
					)
					.expr_as(
						Expr::col((ca.clone(), Alias::new("content"))).is_not_null(),
						Alias::new("has_content"),
					)
					.from(ca)
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("id").eq(Expr::value(attachment_id)))
					.and_where(Expr::col("uploaded_by").eq(uploader.as_str()))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **access.tx)
			.await?;
			let Some(row) = row else {
				*omitted += 1;
				continue;
			};
			let entry = AttachmentRow::from_row(&row)?;
			let readable = match entry.message_id {
				Some(message) => {
					message == completion.message_id
						&& message_readable(access, run.thread_id, message).await?
				}
				None => {
					let thread = access.thread(run.thread_id).await?;
					entry.planned_completion == Some(completion.message_id)
						&& access.decide(&thread, "thread.read").await?
				}
			};
			if !readable {
				*omitted += 1;
				continue;
			}
			seen.insert(entry.id);
			collected.push(entry);
		}
	}

	let mut attachments = Vec::with_capacity(collected.len());
	let mut digests = Vec::with_capacity(collected.len());
	for entry in collected {
		let bytes = u64::try_from(entry.size_bytes)
			.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible))?;
		let intact = if let Some(object_id) = entry.object_id {
			let verified: Option<(String, i64)> = crate::database::native::query_as(
				&Query::select()
					.columns(["digest", "size"].map(Alias::new))
					.from(Alias::new("core_objects"))
					.and_where(Expr::col("id").eq(Expr::value(object_id)))
					.and_where(Expr::col("tenant").eq(tenant))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["digest", "size"])
			.fetch_optional(&mut **access.tx)
			.await?;
			verified
				.as_ref()
				.map(|(digest, size)| (digest.as_str(), *size))
				== Some((entry.sha256.as_str(), entry.size_bytes))
		} else {
			entry.has_content
		};
		if !intact {
			*omitted += 1;
			continue;
		}
		attachments.push(Attachment {
			name: entry.filename.clone(),
			bytes,
		});
		digests.push(AttachmentDigest {
			name: entry.filename,
			bytes,
			content_digest: entry.sha256,
		});
	}
	Ok((attachments, digests))
}

async fn ensure_operation_output_object(
	access: &mut Access,
	file_id: Uuid,
	area_id: Uuid,
) -> Result<()> {
	let stored_area: Option<Option<Uuid>> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("area_id"))
			.from(Alias::new("core_objects"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("id").eq(Expr::value(file_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	match stored_area {
		Some(None) => Ok(()),
		Some(Some(found)) if found == area_id => Ok(()),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		)),
	}
}

async fn command_runs(
	store: &Store,
	access: &mut Access,
	run: &Run,
) -> Result<BTreeMap<Uuid, Uuid>> {
	let mut runs = BTreeMap::from([(run.id, run.thread_id)]);
	if run.agent_id != aidash_domain::tool::conductor::ID
		|| !run.is_local(store.deployment.as_str())
	{
		return Ok(runs);
	}

	// Subnode Tasks live on their own Threads. The durable Task origin ties
	// them to the specific Conductor Run that delegated the work.
	let tasks = Query::select()
		.column("task_id")
		.from("authorization_task_origins")
		.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
		.and_where(Expr::col("source_run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("federated").eq(false))
		.to_owned();
	let delegated: Vec<RunMetadata> = crate::database::query_as(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from("task_executions")
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("task_id").in_subquery(tasks))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for child in delegated {
		if child.is_local(store.deployment.as_str()) && access.run_visible(&child).await? {
			runs.insert(child.id, child.thread_id);
		}
	}
	Ok(runs)
}

async fn shell_result(
	store: &Store,
	access: &mut Access,
	run: &Run,
	evidence_runs: &BTreeMap<Uuid, Uuid>,
	span: &str,
	include_output: bool,
) -> Result<Option<CommandResult>> {
	let Some((operation, _)) = latest_shell_operation(access, evidence_runs, span).await? else {
		return Ok(None);
	};
	if operation.run_id != run.id {
		crate::apps::identity::services::run_inputs::record_run_read(
			&mut **access.tx,
			run.id,
			evidence_runs[&operation.run_id],
			operation.run_id,
		)
		.await?;
	}
	Ok(Some(
		shell_observation(store, access, run, &operation, include_output, false).await?,
	))
}

pub(crate) async fn command_exit(
	access: &mut Access,
	runs: &BTreeMap<Uuid, Uuid>,
	command: &str,
) -> Result<Option<i64>> {
	Ok(latest_shell_operation(access, runs, command)
		.await?
		.and_then(|(operation, _)| operation.result["exit_code"].as_i64()))
}

async fn recent_shell_operations(
	access: &mut Access,
	run_id: Uuid,
	limit: u64,
) -> Result<Vec<(Operation, DateTime<Utc>)>> {
	// orm-query-exception: selects Operation rows via `Operation::decode` with JSON/limit
	let rows = crate::database::native::query(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.and_where(Expr::col("kind").eq(aidash_application::capabilities::pod::SHELL))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut results = Vec::with_capacity(rows.len());
	for row in rows {
		let operation = Operation::decode(&row, &[])?;
		let created_at: DateTime<Utc> = row.try_get("created_at")?;
		results.push((operation, created_at));
	}
	Ok(results)
}

async fn latest_shell_operation(
	access: &mut Access,
	evidence_runs: &BTreeMap<Uuid, Uuid>,
	span: &str,
) -> Result<Option<(Operation, DateTime<Utc>)>> {
	let command_text = Expr::col("input").binary(
		BinOper::PgOperator(PgBinOper::JsonGetAsText),
		Expr::value("command"),
	);
	// A shell call stores one exit status for its entire command string.
	// Only use that status for a Goal that names the whole command.
	let matches_command = SimpleExpr::FunctionCall(
		"btrim".into_iden(),
		vec![command_text, Expr::value(" \t\r\n").into()],
	)
	.eq(span.trim_matches([' ', '\t', '\r', '\n']));
	let row = crate::database::native::query(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("run_id").is_in(evidence_runs.keys().copied().map(Expr::value)))
			.and_where(Expr::col("kind").eq(aidash_application::capabilities::pod::SHELL))
			.and_where(matches_command)
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let operation = Operation::decode(&row, &[])?;
	let created_at: DateTime<Utc> = row.try_get("created_at")?;
	Ok(Some((operation, created_at)))
}

async fn shell_observation(
	store: &Store,
	access: &mut Access,
	run: &Run,
	operation: &Operation,
	include_output: bool,
	verify_output_area: bool,
) -> Result<CommandResult> {
	let command = operation.input["command"]
		.as_str()
		.unwrap_or_default()
		.to_owned();
	let exit_code = operation.result["exit_code"].as_i64();
	if !include_output {
		return Ok(CommandResult::new(command, exit_code, ""));
	}
	if let Some(output_file) = operation
		.result
		.get("output_file")
		.filter(|value| !value.is_null())
	{
		use crate::apps::execution::capabilities::serializers::contracts::FileEntry;
		let file: FileEntry = serde_json::from_value(output_file.clone())?;
		if verify_output_area {
			ensure_operation_output_object(access, file.file_id, operation.area_id).await?;
		}
		let edge = evidence::OUTPUT_EDGE_BYTES as u64;
		if file.size > 2 * edge {
			let head = store
				.capabilities
				.read_range(access, &file, 0, edge + 3)
				.await?;
			let tail = store
				.capabilities
				.read_range(access, &file, file.size - edge - 3, edge + 3)
				.await?;
			let mut result = CommandResult::with_cut(
				command,
				exit_code,
				&String::from_utf8_lossy(&head),
				&String::from_utf8_lossy(&tail),
			);
			result.runner_output_incomplete = operation.result["truncated"] == true;
			return Ok(result);
		}
	}
	let mut scope = super::files::Scope {
		draw: None,
		drawn: None,
		outside: None,
		stored: None,
		store: Some(store),
		access,
		run: Some(run),
	};
	let (bytes, offset) =
		aidash_application::capabilities::projection::output_bytes(&mut scope, &operation.view())
			.await?;
	let output = String::from_utf8_lossy(&bytes);
	let mut result = CommandResult::new(command, exit_code, &output);
	result.runner_output_incomplete = offset != 0 || operation.result["truncated"] == true;
	Ok(result)
}

#[cfg(test)]
mod tests;

use aidash_application::ports::execution::investigation::File as JudgeFile;

/// A source lookup must match both an observed input version and a real
/// Drive entry in this Run's Read set. Neither a guessed digest nor a sibling
/// Participant's observation authorizes another version.
async fn input_target(
	access: &mut Access,
	store: &Store,
	run: &Run,
	file: &JudgeFile,
	node: &str,
	digest: &str,
) -> Result<Option<(Uuid, String, u64)>> {
	let Ok(node) = store.deployment.parse_tool_node(node) else {
		return Ok(None);
	};
	let (drive, grant) = drives::repository::drive(access, &node, false).await?;
	let path = file.path.trim_matches('/');
	if file.version > drive.head || !grant.authority().reads(drive.closed, path) {
		return Ok(None);
	}
	let entry = |column: &str| (Alias::new("drive_entries"), Alias::new(column));
	let read = |column: &str| (Alias::new("drive_run_reads"), Alias::new(column));
	let pin = |column: &str| (Alias::new("drive_read_dependencies"), Alias::new(column));
	let sql = Query::select()
		.columns([entry("id"), entry("size")])
		.from("drive_entries")
		.inner_join(
			"drive_run_reads",
			Condition::all()
				.add(Expr::col(read("entry_id")).equals(entry("id")))
				.add(Expr::col(read("tenant")).equals(entry("tenant"))),
		)
		.inner_join(
			"drive_read_dependencies",
			Condition::all()
				.add(Expr::col(pin("tenant")).equals(entry("tenant")))
				.add(Expr::col(pin("drive_id")).equals(entry("drive_id")))
				.add(Expr::col(pin("run_id")).equals(read("run_id")))
				.add(Expr::col(pin("path")).equals(entry("path"))),
		)
		.and_where(Expr::col(entry("tenant")).eq(grant.tenant))
		.and_where(Expr::col(entry("drive_id")).eq(Expr::value(drive.id)))
		.and_where(Expr::col(entry("path")).eq(path.to_owned()))
		.and_where(Expr::col(entry("digest")).eq(digest.to_owned()))
		.and_where(Expr::col(read("run_id")).eq(Expr::value(run.id)))
		.and_where(Expr::col(pin("version")).eq(file.version))
		.and_where(Expr::col(pin("prefix")).eq(false))
		.and_where(Expr::col(entry("added_in_version")).lte(file.version))
		.cond_where(
			Condition::any()
				.add(Expr::col(entry("removed_in_version")).is_null())
				.add(Expr::col(entry("removed_in_version")).gt(file.version)),
		)
		.limit(2)
		.to_string(PostgresQueryBuilder);
	let entries = crate::database::native::query(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	let [row] = entries.as_slice() else {
		return Ok(None);
	};
	Ok(Some((
		row.try_get("id")?,
		digest.to_owned(),
		u64::try_from(row.try_get::<i64>("size")?).map_err(|_| Error::ContextOverflow)?,
	)))
}

/// Resolve an exact publication under the judge and producing Run separately.
/// Never invoke the worker tool: it would record a read by the submitter.
async fn judge_target(
	access: &mut Access,
	store: &Store,
	run: &Run,
	file: &JudgeFile,
) -> Result<Option<(Uuid, String, u64)>> {
	if run.id != file.run
		|| !run.is_local(store.deployment.as_str())
		|| !access.run_visible(run.metadata()).await?
	{
		return Ok(None);
	}
	let Some(snapshot) = run.context.binding_snapshot.as_deref() else {
		return Ok(None);
	};
	if !snapshot
		.bindings
		.iter()
		.any(aidash_application::ports::execution::investigation::is_drive_reader)
	{
		return Ok(None);
	}
	crate::authorization::execution::invoke_run_tool(access, run, "file_read").await?;
	crate::authorization::execution::recheck_run_tool(access, store, run, "file_read").await?;
	if let (Some(node), Some(digest)) = (&file.node, &file.expected_digest) {
		let target = input_target(access, store, run, file, node, digest).await?;
		if let Some((entry, _, _)) = &target {
			verify_judge_target(access, store, run, *entry).await?;
		}
		return Ok(target);
	}
	let entries = Alias::new("drive_entries");
	let versions = Alias::new("drive_versions");
	let sql = Query::select()
		.columns(["id", "digest", "size"].map(|n| (entries.clone(), Alias::new(n))))
		.from(entries.clone())
		.inner_join(
			versions.clone(),
			Condition::all()
				.add(
					Expr::col((entries.clone(), Alias::new("tenant")))
						.equals((versions.clone(), Alias::new("tenant"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("drive_id")))
						.equals((versions.clone(), Alias::new("drive_id"))),
				)
				.add(
					Expr::col((entries.clone(), Alias::new("added_in_version")))
						.equals((versions.clone(), Alias::new("version"))),
				),
		)
		.and_where(
			Expr::col((entries.clone(), Alias::new("tenant"))).eq(access.identity.tenant.clone()),
		)
		.and_where(
			Expr::col((entries.clone(), Alias::new("path")))
				.eq(file.path.trim_matches('/').to_owned()),
		)
		.and_where(Expr::col((versions.clone(), Alias::new("version"))).eq(file.version))
		.and_where(
			Expr::col((versions.clone(), Alias::new("task_id"))).eq(Expr::value(run.task_id)),
		)
		.and_where(Expr::col((versions, Alias::new("run_id"))).eq(Expr::value(run.id)))
		.limit(2)
		.to_string(PostgresQueryBuilder);
	let rows = crate::database::native::query(&sql)
		.fetch_all(&mut **access.tx)
		.await?;
	let [row] = rows.as_slice() else {
		return Ok(None);
	};
	let id = row.try_get("id")?;
	verify_judge_target(access, store, run, id).await?;
	Ok(Some((
		id,
		row.try_get("digest")?,
		u64::try_from(row.try_get::<i64>("size")?).map_err(|_| Error::ContextOverflow)?,
	)))
}

/// A summary may cover messages that are no longer present in native history.
/// Revalidate the accumulated dependencies as well as the transitive Run reads.
pub(crate) async fn recheck_conversation(access: &mut Access, run: &Run) -> Result<()> {
	let current = access.recheck_run_reads(run.id).await?;
	let mut messages = BTreeSet::new();
	for context in [&current.context, &run.context] {
		if context.revoked_summary_dependencies.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ReadRecheckFailed,
			));
		}
		if let Some(summary) = &context.execution_summary {
			messages.extend(summary.dependencies.message_ids.iter().copied());
		}
		messages.extend(context.message_inference_coverage.keys().copied());
	}
	if !messages.is_empty()
		&& (!run.is_local(&access.node_id)
			|| !aidash_application::authorization::records::messages_readable(
				&mut crate::bootstrap::run_visibility_scope(access),
				run.thread_id,
				messages,
			)
			.await?)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		));
	}
	Ok(())
}

async fn recheck_judgment_under_access(
	access: &mut Access,
	store: &Store,
	run: &Run,
	model: &aidash_domain::registry::EntityRef,
) -> Result<()> {
	recheck_conversation(access, run).await?;
	crate::authorization::catalog::entry(access, model, "model.infer").await?;
	if let Some(state) = run.context.investigation.as_ref() {
		for o in &state.observations {
			if o.source_run.is_some_and(|id| id != run.id) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			recheck_observation(access, store, run, o).await?;
		}
	}
	Ok(())
}

pub(crate) async fn recheck_judgment(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	remote: Option<&WorkerAuthority>,
	model: &aidash_domain::registry::EntityRef,
) -> Result<()> {
	if let Some(remote) = remote {
		let mut call = remote.call(outside).await?;
		let checked = match call.access_mut() {
			Ok(access) => recheck_judgment_under_access(access, store, run, model).await,
			Err(error) => Err(error),
		};
		return call.end(checked).await;
	}
	let mut access = required_access_for_run(outside, store, &run.metadata(), true).await?;
	let checked = recheck_judgment_under_access(&mut access, store, run, model).await;
	access.finish(checked).await
}

/// Journal retrieval is intrinsic even when no registry descriptor
/// is pinned. Check the actual deployment's journal facility as well as
/// descriptor grants, once per principal, before loading any original data.
async fn authorize_journal(access: &mut Access, store: &Store, run: &Run) -> Result<()> {
	async fn check(access: &mut Access, run: &Run, operation: &str) -> Result<()> {
		recheck_conversation(access, run).await?;
		crate::authorization::execution::invoke_run_tool(access, run, operation).await?;
		if operation != "journal_read" {
			crate::authorization::execution::invoke_run_tool(access, run, "journal_read").await?;
		}
		let resource = access.resource(
			"tool",
			format!("builtin:{operation}"),
			serde_json::json!({}),
		);
		access.require(&resource, "tool.invoke").await?;
		Ok(())
	}
	let operation = if store.capabilities.0.runner.is_some() {
		"journal_query"
	} else {
		"journal_read"
	};
	check(access, run, operation).await?;
	let mut retire = BTreeSet::new();
	let mut reader = crate::authorization::execution::conductor::work_queues::borrow_run(
		access,
		&mut retire,
		store,
		run,
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::ReadRecheckFailed,
	))?;
	let checked = check(&mut reader, run, operation).await;
	reader.finish_borrow().await?;
	checked
}

pub(crate) async fn judge_journal(
	access: &mut Access,
	store: &Store,
	run: &Run,
	query: &aidash_application::ports::execution::investigation::Journal,
) -> Result<Option<Vec<aidash_domain::context::HistoryEntry>>> {
	if query.run != run.id
		|| query.from == 0
		|| query.through < query.from
		|| query.through - query.from >= 128
		|| query.through > run.context.journal.head
	{
		return Ok(None);
	}
	authorize_journal(access, store, run).await?;
	let entries =
		Store::context_journal_in(&mut **access.tx, run.id, query.from, query.through).await?;
	Ok(Some(entries))
}

pub(crate) async fn recheck_observation(
	access: &mut Access,
	store: &Store,
	run: &Run,
	o: &aidash_domain::goal::investigation::Observation,
) -> Result<()> {
	match o.operation.as_str() {
		"rerun_tests" => super::task_pods::judgment::recheck(access, store, run, &o.result).await,
		"file_read" => {
			// The original publication or observed input must still resolve
			// to this exact entry. Visibility of a different version is insufficient.
			let denied =
				|| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed);
			let file: JudgeFile =
				serde_json::from_value(o.result["lookup"].clone()).map_err(|_| denied())?;
			let (id, digest, size) = judge_target(access, store, run, &file)
				.await?
				.ok_or_else(denied)?;
			if Some(id) != o.target
				|| o.result["version"] != file.version
				|| o.result["digest"] != digest
				|| o.result["size"] != size
			{
				return Err(denied());
			}
			Ok(())
		}
		"journal_read" => authorize_journal(access, store, run).await,
		"refused" => Ok(()),
		_ => Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		)),
	}
}

pub(crate) async fn verify_judge_target(
	access: &mut Access,
	store: &Store,
	run: &Run,
	id: Uuid,
) -> Result<()> {
	let denied = || Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed);
	if !drives::repository::source_visible(access, id).await? {
		return Err(denied());
	}
	let mut retire = BTreeSet::new();
	let mut participant = crate::authorization::execution::conductor::work_queues::borrow_run(
		access,
		&mut retire,
		store,
		run,
	)
	.await?
	.ok_or_else(denied)?;
	let visible = drives::repository::source_visible(&mut participant, id).await;
	participant.finish_borrow().await?;
	if !visible? {
		return Err(denied());
	}
	Ok(())
}

pub(crate) async fn judge_file(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	judge: &Run,
	run: &Run,
	file: &JudgeFile,
) -> Result<Option<(Uuid, Value)>> {
	async fn plan(
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		judge: &Run,
		run: &Run,
		file: &JudgeFile,
	) -> Result<Option<(Uuid, String, u64)>> {
		let metadata = judge.metadata();
		crate::authorization::execution::with_run_access(
			outside,
			store,
			&metadata,
			true,
			async |access| judge_target(access, store, run, file).await,
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		))
	}
	let Some((id, digest, size)) = plan(outside, store, judge, run, file).await? else {
		return Ok(None);
	};
	if file.offset > size {
		return Ok(None);
	}
	let tenant = store.run_tenancy(outside, run.id).await?;
	let tenant = tenant.tenant_name().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::WrongScope,
	))?;
	let mut blob = super::stored_files::StoredBlob::new(tenant.as_str(), &digest, size);
	let start = file.offset.saturating_sub(3);
	let end = file
		.offset
		.saturating_add(u64::from(file.max_bytes) + 3)
		.min(size);
	let Some(bytes) = blob.read(store, outside, start..end).await? else {
		return Ok(None);
	};
	if plan(outside, store, judge, run, file).await? != Some((id, digest.clone(), size)) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		));
	}
	let (offset, text) = if file.offset == size {
		(size, "")
	} else {
		let Ok((adjustment, text)) = drives::tools::drive_text_range(
			&bytes,
			(file.offset - start) as usize,
			file.max_bytes as usize,
			end == size,
		) else {
			return Ok(None);
		};
		(start + adjustment as u64, text)
	};
	let next = offset + text.len() as u64;
	Ok(Some((
		id,
		serde_json::json!({
			"observer":"judge","input":file.node.is_some(),"version":file.version,"lookup":file,
			"digest":digest,"offset":offset,"size":size,"bytes":text.len(),
			"next_offset":(next<size).then_some(next),"content":text
		}),
	)))
}
