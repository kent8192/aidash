//! Persistence and fail-closed non-escalation inspection for opt-in Episode
//! Promotion and deterministic Unshare (ADR 0242).
use super::{
	external_memory,
	memory_documents::{
		Address, Audit,
		phase2::{self, fences},
		version,
	},
	memory_edit,
};
use crate::{
	Error, Result,
	apps::{
		drives::models::{DriveEntriesRow, DriveRunReadsRow, DriveVersionsRow},
		identity::models::{AuthorizationExecution, AuthorizationRunOutput, AuthorizationRunRead},
		knowledge::models::memory_documents::{
			MemoryDocument, MemoryDocumentVersion, MemoryRevocationFence, MemorySharingGrant,
			MemorySource,
		},
	},
	database::{
		lock_order,
		native::{self, Transaction as Tx},
	},
};
use aidash_domain::{
	Run,
	drive::private_owner,
	memory::{
		documents::{
			DocumentKind, DocumentPath, MemoryScope, PersonalOwner, ProvenanceRef,
			SourceRevocationKind,
		},
		promotion::{
			PromotionBlockReason, PromotionSource, evaluate_memory_read, render_episode_candidate,
		},
		synthesis::Sources,
	},
	nodes::NodeName,
	run_state::RunState,
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::{associations::ForeignKeyField, orm::Model},
	query::{
		Alias, BinOper, ColumnRef, Expr, ExprTrait, IntoIden, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SimpleExpr, types::PgBinOper,
	},
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use uuid::Uuid;

pub(crate) const MAX_RUN_WALK: usize = 256;

fn json_text(column: &'static str, key: &'static str) -> reinhardt::query::SimpleExpr {
	Expr::col(column).binary(
		BinOper::PgOperator(PgBinOper::JsonGetAsText),
		Expr::value(key),
	)
}

pub(crate) struct SourceContext {
	pub thread_id: Uuid,
	pub node: NodeName,
	pub case_id: Uuid,
	pub run: Run,
	pub source_kind: &'static str,
	pub source_key_uuid: Uuid,
	pub source_revision: i64,
	pub canonical_source_id: Uuid,
	pub existing_source: Option<MemorySource>,
	pub existing_episode: Option<MemoryDocument>,
	pub candidate_title: String,
	pub candidate_markdown: String,
	pub topic_domain: String,
	pub thread_blocks: BTreeSet<PromotionBlockReason>,
	pub other_people_blocked: bool,
	pub thread_resource_id: Uuid,
}

pub(crate) struct DependencyReport {
	pub blocked_reasons: BTreeSet<PromotionBlockReason>,
	pub inherited_provenance: Sources,
}

pub(crate) struct EnrichedGrant {
	pub grant: MemorySharingGrant,
	pub source_kind: Option<String>,
	pub origin_run_id: Option<Uuid>,
	pub thread_id: Option<Uuid>,
	pub document_id: Option<Uuid>,
	pub title: Option<String>,
}

pub(crate) struct PromotionWrite<'a> {
	pub tenant: &'a str,
	pub actor_subject: &'a str,
	pub ctx: &'a SourceContext,
	pub target_scope: &'a MemoryScope,
	pub title: &'a str,
	pub markdown: &'a str,
	pub topic_domain: &'a str,
	pub inherited_provenance: &'a Sources,
	pub idempotency_key: Option<&'a str>,
	pub expected_source_revision: Option<i64>,
}

pub(crate) struct PromotionWriteOutcome {
	pub grant: MemorySharingGrant,
	pub document_id: Option<Uuid>,
	pub virtual_path: String,
	pub topic: String,
	pub reused: bool,
}

pub(crate) async fn load_run(tx: &mut Tx, tenant: &str, run_id: Uuid) -> Result<Option<Run>> {
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(Expr::value(run_id)))
		.to_string(PostgresQueryBuilder);
	crate::database::query_as(&sql)
		.fetch_optional(&mut **tx)
		.await
}

fn extract_deliverable_preview(
	content: &str,
	completion: Option<&Value>,
) -> (String, Vec<String>, Vec<String>) {
	let mut drive_paths = Vec::new();
	let mut outside_refs = Vec::new();
	if let Some(comp) = completion {
		if let Some(versions) = comp["deliverable"]["drive_versions"].as_array() {
			for version in versions {
				if let Some(paths) = version["paths"].as_array() {
					for path in paths.iter().filter_map(Value::as_str) {
						drive_paths.push(path.to_owned());
					}
				}
			}
		}
		if let Some(versions) = comp["deliverable"]["outside_versions"].as_array() {
			for version in versions {
				let system = version["system"].as_str().unwrap_or("external");
				let item = version["item"].as_str().unwrap_or("");
				let rev = version["version"].as_str().unwrap_or("");
				if !item.is_empty() || !rev.is_empty() {
					outside_refs.push(format!("{system}: {item} ({rev})"));
				}
			}
		}
	}
	(content.to_owned(), drive_paths, outside_refs)
}

pub(crate) async fn load_source_context(
	tx: &mut Tx,
	tenant: &str,
	actor_subject: &str,
	thread_id: Uuid,
	source: PromotionSource,
) -> Result<SourceContext> {
	let mut thread_blocks = BTreeSet::new();
	let (source_kind, source_key_uuid, run_id, deliverable_summary) = match source {
		PromotionSource::Run { run_id } => ("run", run_id, run_id, None),
		PromotionSource::Deliverable { message_id } => {
			let msg = native::query(
				&Query::select()
					.columns(["content", "run_id", "completion"])
					.from("messages")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("id").eq(Expr::value(message_id)))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
					.and_where(Expr::col("completion").is_not_null())
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?
			.ok_or_else(|| Error::NotFound("deliverable not found".into()))?;
			let run_id = msg
				.try_get::<Option<Uuid>>("run_id")?
				.ok_or_else(|| Error::NotFound("deliverable has no owning run".into()))?;
			let content: String = msg.try_get("content")?;
			let completion: Option<Value> = msg.try_get("completion")?;
			(
				"deliverable",
				message_id,
				run_id,
				Some(extract_deliverable_preview(&content, completion.as_ref())),
			)
		}
	};
	let run = load_run(tx, tenant, run_id)
		.await?
		.ok_or_else(|| Error::NotFound("run not found".into()))?;
	if run.thread_id != thread_id {
		return Err(Error::NotFound("run does not belong to this thread".into()));
	}
	if !matches!(run.state, RunState::Completed(_)) {
		thread_blocks.insert(PromotionBlockReason::NotCompleted);
	}
	let thread_row = lock_order::late::query_optional(
		&mut **tx,
		lock_order::LockResource::Threads,
		vec![lock_order::LockKey::Uuid(thread_id)],
		lock_order::LockMode::Share,
		Query::select()
			.columns([
				"created_by",
				"node_readable",
				"card_thread_id",
				"incoming_admission",
				"node",
				"title",
			])
			.from("threads")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(thread_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned(),
	)
	.await?
	.ok_or_else(|| Error::NotFound("thread not found".into()))?;
	let node_name: String = thread_row.try_get("node")?;
	let node = NodeName::parse(&node_name)?;
	let created_by: String = thread_row.try_get("created_by")?;
	let node_readable: bool = thread_row.try_get("node_readable")?;
	let card_thread_id: Option<Uuid> = thread_row.try_get("card_thread_id")?;
	let incoming_admission: Option<Uuid> = thread_row.try_get("incoming_admission")?;
	let thread_title: String = thread_row.try_get("title")?;
	let case_id = card_thread_id.unwrap_or(thread_id);

	if incoming_admission.is_some() {
		thread_blocks.insert(PromotionBlockReason::RemoteGrantRun);
	}
	if card_thread_id.is_some() {
		thread_blocks.insert(PromotionBlockReason::DerivedCardThread);
	}
	if node_readable {
		thread_blocks.insert(PromotionBlockReason::SharedOrMultiPartyThread);
	}
	if created_by != actor_subject {
		thread_blocks.insert(PromotionBlockReason::NotPersonalOwner);
	}
	let duty_exists = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("duties")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("thread_id").eq(Expr::value(case_id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.is_some();
	if duty_exists {
		thread_blocks.insert(PromotionBlockReason::DutyThread);
	}

	let personal_scope = MemoryScope::Personal(PersonalOwner::Subject(actor_subject.to_owned()));
	let source_revision = match source {
		PromotionSource::Run { .. } => run.revision.max(1),
		PromotionSource::Deliverable { .. } => 1,
	};
	let canonical_source_id = crate::semantic::native_memory::request_id(
		source_key_uuid,
		&serde_json::to_string(&(tenant, source_kind, source_revision, &personal_scope))?,
	)?;
	let mut existing_source = MemorySource::objects()
		.filter(MemorySource::field_tenant().eq(tenant))
		.filter(MemorySource::field_id().eq(canonical_source_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();
	if existing_source.is_none() {
		let fallback_id: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column("id")
				.from("memory_sources")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("source_kind").eq(source_kind))
				.and_where(Expr::col("scope_kind").eq("personal"))
				.and_where(
					Expr::col("metadata")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetPathAsText),
							Expr::value("{origin,origin_run_id}"),
						)
						.eq(run_id.to_string()),
				)
				.order_by("source_revision", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if let Some(fid) = fallback_id {
			let candidate = MemorySource::objects()
				.filter(MemorySource::field_tenant().eq(tenant))
				.filter(MemorySource::field_id().eq(fid))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop();
			if let Some(src) = candidate {
				let owner_matches = src.metadata.0["origin"]["scope"] == json!(personal_scope);
				let key_matches = source_kind != "deliverable"
					|| src.metadata.0["source"]["id"] == json!(source_key_uuid);
				if owner_matches && key_matches {
					existing_source = Some(src);
				}
			}
		}
	}
	let effective_source_id = existing_source
		.as_ref()
		.map(|s| s.id)
		.unwrap_or(canonical_source_id);
	let effective_source_revision = existing_source
		.as_ref()
		.map(|s| s.source_revision)
		.unwrap_or(source_revision);
	if let Some(src) = &existing_source
		&& (src.do_not_relearn
			|| src.status == "revoked"
			|| src.metadata.0["third_party_restricted"] == true
			|| src.metadata.0["origin"]["third_party_restricted"] == true)
	{
		thread_blocks.insert(PromotionBlockReason::SourceRevokedOrRestricted);
	}

	let existing_episode = MemoryDocument::objects()
		.filter(MemoryDocument::field_tenant().eq(tenant))
		.filter(MemoryDocument::field_scope_kind().eq("personal"))
		.filter(MemoryDocument::field_owner_kind().eq(Some("subject".to_owned())))
		.filter(MemoryDocument::field_owner_id().eq(Some(actor_subject.to_owned())))
		.filter(MemoryDocument::field_doc_kind().eq("episode"))
		.filter(MemoryDocument::field_revoked().eq(false))
		.filter(
			MemoryDocument::field_virtual_path().eq(format!("episodes/{effective_source_id}.md")),
		)
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop();

	let (candidate_title, candidate_markdown, topic_domain) = if let Some(ep) = &existing_episode {
		let domain = ep.metadata.0["domain"][0]
			.as_str()
			.or_else(|| ep.metadata.0["action"].as_str())
			.filter(|s| !s.trim().is_empty())
			.unwrap_or(ep.title.as_str())
			.to_owned();
		(ep.title.clone(), ep.body.clone(), domain)
	} else {
		let (summary, drive_paths, outside_refs) = match deliverable_summary {
			Some(parts) => parts,
			None => {
				let msg = native::query(
					&Query::select()
						.columns(["content", "completion"])
						.from("messages")
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
						.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
						.order_by("created_at", Order::Desc)
						.order_by("id", Order::Desc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await?;
				if let Some(row) = msg {
					let content: String = row.try_get("content")?;
					let completion: Option<Value> = row.try_get("completion")?;
					extract_deliverable_preview(&content, completion.as_ref())
				} else {
					(String::new(), Vec::new(), Vec::new())
				}
			}
		};
		let title = if thread_title.trim().is_empty() {
			format!("Promoted {source_kind}")
		} else {
			thread_title.chars().take(120).collect::<String>()
		};
		let domain = title.clone();
		let md = render_episode_candidate(source_kind, &summary, &drive_paths, &outside_refs);
		(title, md, domain)
	};

	Ok(SourceContext {
		thread_id,
		node,
		case_id,
		run,
		source_kind,
		source_key_uuid,
		source_revision: effective_source_revision,
		canonical_source_id: effective_source_id,
		existing_source,
		existing_episode,
		candidate_title,
		candidate_markdown,
		topic_domain,
		thread_blocks,
		other_people_blocked: !node_readable,
		thread_resource_id: thread_id,
	})
}

async fn check_provenance_source(
	tx: &mut Tx,
	tenant: &str,
	actor_subject: &str,
	target_scope: &MemoryScope,
	prov: &ProvenanceRef,
	lost_sources: &BTreeSet<Uuid>,
) -> Result<(bool, bool, bool)> {
	// Returns (has_restricted, has_unavailable, exceeds_target_scope).
	let row = lock_order::late::query_optional(
		&mut **tx,
		lock_order::LockResource::MemorySources,
		vec![lock_order::LockKey::Uuid(prov.source_id)],
		lock_order::LockMode::Share,
		// orm-query-exception: `lock_order` adds the row lock to this query
		Query::select()
			.columns(["do_not_relearn", "status", "scope_kind", "metadata"])
			.from("memory_sources")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(prov.source_id)))
			.and_where(Expr::col("source_revision").eq(prov.source_revision))
			.to_owned(),
	)
	.await?;
	let Some(row) = row else {
		return Ok((false, true, false));
	};
	let do_not_relearn: bool = row.try_get("do_not_relearn")?;
	let status: String = row.try_get("status")?;
	let scope_kind: String = row.try_get("scope_kind")?;
	let meta: Value = row.try_get("metadata")?;
	let restricted =
		meta["third_party_restricted"] == true || meta["origin"]["third_party_restricted"] == true;
	let mut unavailable =
		do_not_relearn || status == "revoked" || lost_sources.contains(&prov.source_id);
	let mut exceeds = false;
	if let Some(grant_id) = prov.grant_id {
		let grant = lock_order::late::query_optional(
			&mut **tx,
			lock_order::LockResource::MemorySharingGrants,
			vec![lock_order::LockKey::Uuid(grant_id)],
			lock_order::LockMode::Share,
			Query::select()
				.columns(["scope_kind", "node", "revoked_at"])
				.from("memory_sharing_grants")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(grant_id)))
				.and_where(Expr::col("source_id").eq(Expr::value(prov.source_id)))
				.and_where(Expr::col("source_revision").eq(prov.source_revision))
				.to_owned(),
		)
		.await?;
		match grant {
			None => unavailable = true,
			Some(g) => {
				if g.try_get::<Option<DateTime<Utc>>>("revoked_at")?.is_some() {
					unavailable = true;
				}
				let g_scope: String = g.try_get("scope_kind")?;
				let g_node: Option<String> = g.try_get("node")?;
				match target_scope {
					MemoryScope::Tenant if g_scope != "tenant" => exceeds = true,
					MemoryScope::Node(target_node)
						if g_scope == "node" && g_node.as_deref() != Some(target_node.as_str()) =>
					{
						exceeds = true;
					}
					_ => {}
				}
			}
		}
	} else if scope_kind == "personal" {
		// The requester's own publishable memory may be promoted. What someone
		// else wrote, or a Run learned from a restricted input, may not.
		exceeds = !memory_edit::may_travel(tx, tenant, actor_subject, *prov, target_scope).await?;
	} else {
		// Ungranted inherited sources must stay within their own origin scope
		// ceiling: e.g. Node-A memory cannot be promoted into a broader Tenant
		// or different Node-B scope without an explicit grant.
		let origin_node = meta["origin"]["scope"]["node"]
			.as_str()
			.or_else(|| meta["node"].as_str());
		match target_scope {
			MemoryScope::Tenant => {
				if scope_kind != "tenant" {
					exceeds = true;
				}
			}
			MemoryScope::Node(target_node) => match scope_kind.as_str() {
				"tenant" => {}
				"node" if origin_node == Some(target_node.as_str()) => {}
				_ => exceeds = true,
			},
			MemoryScope::Personal(_) => {}
		}
	}
	let fences = MemoryRevocationFence::objects()
		.filter(MemoryRevocationFence::field_tenant().eq(tenant))
		.filter(MemoryRevocationFence::field_source_id().eq(prov.source_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	for fence in fences {
		match fence.revocation_kind.as_str() {
			"deletion" | "erasure" => unavailable = true,
			"unshare" if fence.grant_id == prov.grant_id => unavailable = true,
			"access_loss" if fence.subject.as_deref() == Some(actor_subject) => {
				unavailable = true;
			}
			_ => {}
		}
	}
	Ok((restricted, unavailable, exceeds))
}

async fn table_exists(tx: &mut Tx, table: &str) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column("tablename")
			.from("pg_tables")
			.and_where(Expr::col("schemaname").eq("public"))
			.and_where(Expr::col("tablename").eq(table))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?
	.is_some())
}

/// Collect all `memory_sources` IDs reachable from `root_run_id` without
/// taking row locks, so callers can evaluate live Thread access (rank 1560)
/// before `inspect_run_dependencies` locks `memory_documents` / `memory_sources`
/// (ADR 0256).
pub(crate) async fn collect_run_source_ids(
	tx: &mut Tx,
	tenant: &str,
	root_run_id: Uuid,
	canonical_source_id: Uuid,
) -> Result<BTreeSet<Uuid>> {
	let mut source_ids = BTreeSet::from([canonical_source_id]);
	let mut queue = VecDeque::from([root_run_id]);
	let mut visited = BTreeSet::from([root_run_id]);
	let has_doc_reads = table_exists(tx, "memory_document_reads").await?;
	let has_remote_doc_reads = table_exists(tx, "memory_remote_document_reads").await?;

	while let Some(cur_run_id) = queue.pop_front() {
		let Some(_) = load_run(tx, tenant, cur_run_id).await? else {
			continue;
		};
		// orm-query-exception: JSONB path extraction on metadata.origin.origin_run_id
		let run_sources = native::query(
			&Query::select()
				.column(Alias::new("id"))
				.from("memory_sources")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(
					Expr::col("metadata")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetPathAsText),
							Expr::value("{origin,origin_run_id}"),
						)
						.eq(cur_run_id.to_string()),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for src in run_sources {
			source_ids.insert(src.try_get("id")?);
		}

		let auth_reads = AuthorizationRunRead::for_run(&mut **tx, cur_run_id).await?;
		for (read_thread, resource_kind, resource_id) in auth_reads {
			let mut producers = AuthorizationRunOutput::producers(
				&mut **tx,
				read_thread,
				&resource_kind,
				resource_id,
			)
			.await?;
			match resource_kind.as_str() {
				"run" => producers.push(resource_id),
				"task" => producers.extend(
					AuthorizationExecution::source_run_for_task(&mut **tx, resource_id).await?,
				),
				_ => {}
			}
			for producer in producers {
				if visited.insert(producer) && visited.len() <= MAX_RUN_WALK {
					queue.push_back(producer);
				}
			}
		}

		let drive_reads = DriveRunReadsRow::objects()
			.filter(DriveRunReadsRow::field_tenant().eq(tenant))
			.filter(DriveRunReadsRow::field_run_id().eq(cur_run_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?;
		for row in drive_reads {
			let Some(entry) = DriveEntriesRow::objects()
				.filter(DriveEntriesRow::field_tenant().eq(tenant))
				.filter(DriveEntriesRow::field_id().eq(row.entry_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.into_iter()
				.next()
			else {
				continue;
			};
			let producer_run = DriveVersionsRow::objects()
				.filter(DriveVersionsRow::field_tenant().eq(tenant))
				.filter(DriveVersionsRow::field_drive_id().eq(entry.drive_id))
				.filter(DriveVersionsRow::field_version().eq(entry.added_in_version))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.into_iter()
				.next()
				.and_then(|v| v.run_id);
			if let Some(producer) = producer_run
				&& visited.insert(producer)
				&& visited.len() <= MAX_RUN_WALK
			{
				queue.push_back(producer);
			}
		}

		for (enabled, table, key) in [
			(has_doc_reads, "memory_document_reads", "run_id"),
			(
				has_remote_doc_reads,
				"memory_remote_document_reads",
				"grant_id",
			),
		] {
			if !enabled {
				continue;
			}
			let reads = native::query(
				&Query::select()
					.column(Alias::new("provenance"))
					.from(Alias::new(table))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col(key).eq(Expr::value(cur_run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **tx)
			.await?;
			for row in reads {
				let provs: Vec<ProvenanceRef> =
					serde_json::from_value(row.try_get::<Value>("provenance")?)?;
				source_ids.extend(provs.into_iter().map(|p| p.source_id));
			}
		}
	}
	Ok(source_ids)
}

/// Inspect ALL read dependencies of a Run (and transitively any producer Runs
/// referenced through `authorization_run_reads` or `drive_versions.run_id`).
/// Fail-closed: any restricted, revoked, cross-scope, or unverifiable read
/// blocks direct Episode Promotion with no confirmation bypass.
pub(crate) async fn inspect_run_dependencies(
	tx: &mut Tx,
	tenant: &str,
	actor_subject: &str,
	source_thread_id: Uuid,
	root_run_id: Uuid,
	target_scope: &MemoryScope,
	lost_sources: &BTreeSet<Uuid>,
) -> Result<DependencyReport> {
	let mut blocked = BTreeSet::new();
	let mut inherited = Sources::new();
	let mut queue = VecDeque::from([root_run_id]);
	let mut visited = BTreeSet::from([root_run_id]);
	let has_doc_reads = table_exists(tx, "memory_document_reads").await?;
	let has_remote_doc_reads = table_exists(tx, "memory_remote_document_reads").await?;

	while let Some(cur_run_id) = queue.pop_front() {
		let Some(cur_run) = load_run(tx, tenant, cur_run_id).await? else {
			blocked.insert(PromotionBlockReason::TransitiveRunDependency);
			continue;
		};
		let is_transitive = cur_run_id != root_run_id;

		// 1. Check existing memory_sources tied to this Run.
		// orm-query-exception: JSONB path extraction on metadata.origin.origin_run_id
		let run_sources = native::query(
			&Query::select()
				.columns(["id", "do_not_relearn", "status", "metadata"])
				.from("memory_sources")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(
					Expr::col("metadata")
						.binary(
							BinOper::PgOperator(PgBinOper::JsonGetPathAsText),
							Expr::value("{origin,origin_run_id}"),
						)
						.eq(cur_run_id.to_string()),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for src in run_sources {
			let id: Uuid = src.try_get("id")?;
			let do_not_relearn: bool = src.try_get("do_not_relearn")?;
			let status: String = src.try_get("status")?;
			let meta: Value = src.try_get("metadata")?;
			if do_not_relearn
				|| status == "revoked"
				|| lost_sources.contains(&id)
				|| meta["third_party_restricted"] == true
				|| meta["origin"]["third_party_restricted"] == true
			{
				blocked.insert(PromotionBlockReason::SourceRevokedOrRestricted);
				if is_transitive {
					blocked.insert(PromotionBlockReason::TransitiveRunDependency);
				}
			}
		}

		// 2. authorization_run_reads: cross-Thread reads & transitive producer Runs.
		let auth_reads = native::query(
			&Query::select()
				.columns(["thread_id", "resource_kind", "resource_id"])
				.from("authorization_run_reads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for row in auth_reads {
			let read_thread: Uuid = row.try_get("thread_id")?;
			let resource_kind: String = row.try_get("resource_kind")?;
			let resource_id: Uuid = row.try_get("resource_id")?;
			if read_thread != source_thread_id {
				blocked.insert(PromotionBlockReason::CrossThreadRead);
			}
			// A message or a task carries what the Runs that wrote it had read.
			let mut producers = AuthorizationRunOutput::producers(
				&mut **tx,
				read_thread,
				&resource_kind,
				resource_id,
			)
			.await?;
			match resource_kind.as_str() {
				"run" => producers.push(resource_id),
				"task" => producers.extend(
					AuthorizationExecution::source_run_for_task(&mut **tx, resource_id).await?,
				),
				_ => {}
			}
			for producer in producers {
				if visited.insert(producer) {
					if visited.len() > MAX_RUN_WALK {
						blocked.insert(PromotionBlockReason::TransitiveRunDependency);
					} else {
						queue.push_back(producer);
					}
				}
			}
		}

		// 3. drive_run_reads & drive_read_dependencies.
		let drive_reads = native::query(
			&Query::select()
				.column("entry_id")
				.from("drive_run_reads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **tx)
		.await?;
		for row in drive_reads {
			let entry_id: Uuid = row.try_get("entry_id")?;
			let entry = native::query(
				&Query::select()
					.columns(["drive_id", "path", "added_in_version", "owner_departed_at"])
					.from("drive_entries")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("id").eq(Expr::value(entry_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?;
			let Some(entry) = entry else {
				blocked.insert(PromotionBlockReason::DriveReadDependency);
				continue;
			};
			let drive_id: Uuid = entry.try_get("drive_id")?;
			let path: String = entry.try_get("path")?;
			let added_in_version: i64 = entry.try_get("added_in_version")?;
			let departed: Option<DateTime<Utc>> = entry.try_get("owner_departed_at")?;
			let drive = native::query(
				&Query::select()
					.columns(["node", "closed"])
					.from("drives")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("id").eq(Expr::value(drive_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **tx)
			.await?;
			let Some(drive) = drive else {
				blocked.insert(PromotionBlockReason::DriveReadDependency);
				continue;
			};
			let drive_node: String = drive.try_get("node")?;
			let closed: bool = drive.try_get("closed")?;
			let priv_owner = private_owner(&path);
			let allowed = !closed
				&& departed.is_none()
				&& match priv_owner {
					Some(owner) => owner == actor_subject,
					None => match target_scope {
						MemoryScope::Node(target_node) => drive_node == target_node.as_str(),
						MemoryScope::Tenant | MemoryScope::Personal(_) => false,
					},
				};
			if !allowed {
				blocked.insert(PromotionBlockReason::DriveReadDependency);
			}
			let producer_run = native::query_scalar::<Option<Uuid>>(
				&Query::select()
					.column("run_id")
					.from("drive_versions")
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("drive_id").eq(Expr::value(drive_id)))
					.and_where(Expr::col("version").eq(added_in_version))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?
			.flatten();
			if let Some(producer) = producer_run
				&& visited.insert(producer)
			{
				if visited.len() > MAX_RUN_WALK {
					blocked.insert(PromotionBlockReason::TransitiveRunDependency);
				} else {
					queue.push_back(producer);
				}
			}
		}

		let has_prefix_dep = native::query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("drive_read_dependencies")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.is_some();
		if has_prefix_dep {
			blocked.insert(PromotionBlockReason::DriveReadDependency);
		}

		// 4. L0 / explicit Lookup reads: memory_document_reads & memory_remote_document_reads.
		for (enabled, table, key) in [
			(has_doc_reads, "memory_document_reads", "run_id"),
			(
				has_remote_doc_reads,
				"memory_remote_document_reads",
				"grant_id",
			),
		] {
			if !enabled {
				continue;
			}
			let reads = native::query(
				&Query::select()
					.columns(["document_id", "scope", "provenance"])
					.from(Alias::new(table))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col(key).eq(Expr::value(cur_run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **tx)
			.await?;
			for row in reads {
				let doc_id: Uuid = row.try_get("document_id")?;
				let read_scope: MemoryScope =
					serde_json::from_value(row.try_get::<Value>("scope")?)?;
				let provs: Vec<ProvenanceRef> =
					serde_json::from_value(row.try_get::<Value>("provenance")?)?;
				let doc_row = lock_order::late::query_optional(
					&mut **tx,
					lock_order::LockResource::MemoryDocuments,
					vec![lock_order::LockKey::Uuid(doc_id)],
					lock_order::LockMode::Share,
					Query::select()
						.columns(["revoked", "metadata"])
						.from("memory_documents")
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("id").eq(Expr::value(doc_id)))
						.to_owned(),
				)
				.await?;
				let (mut has_restricted, mut has_unavailable) = match doc_row {
					None => (false, true),
					Some(d) => {
						let meta: Value = d.try_get("metadata")?;
						let restricted = meta["third_party_restricted"] == true
							|| meta["origin"]["third_party_restricted"] == true;
						let unavailable = d.try_get::<bool>("revoked")?;
						(restricted, unavailable)
					}
				};
				let mut exceeds_grant = false;
				for prov in &provs {
					let (r, u, e) = check_provenance_source(
						tx,
						tenant,
						actor_subject,
						target_scope,
						prov,
						lost_sources,
					)
					.await?;
					has_restricted |= r;
					has_unavailable |= u;
					exceeds_grant |= e;
				}
				if exceeds_grant {
					blocked.insert(PromotionBlockReason::MemoryDocumentScopeExceedsTarget);
				}
				match evaluate_memory_read(
					actor_subject,
					target_scope,
					&read_scope,
					has_restricted,
					has_unavailable,
				) {
					Ok(()) => inherited.extend(provs),
					Err(reason) => {
						blocked.insert(reason);
					}
				}
			}
		}

		// 5. Semantic index reads.
		let has_semantic = native::query_scalar::<Uuid>(
			&Query::select()
				.column("entry_id")
				.from("semantic_run_reads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.is_some();
		if has_semantic {
			blocked.insert(PromotionBlockReason::SemanticRead);
		}

		// 7. Cross-Tenant remote reads.
		let has_remote = native::query_scalar::<String>(
			&Query::select()
				.column("entry_id")
				.from("authorization_run_remote_reads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.and_where(Expr::col("same_tenant").eq(false))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.is_some();
		if has_remote {
			blocked.insert(PromotionBlockReason::RemoteReadDependency);
		}

		// 8. External OAuth / outbound invocations.
		if external_memory::RunSources::load_with_tx(&mut **tx, &cur_run)
			.await?
			.has_external_invocation
		{
			blocked.insert(PromotionBlockReason::ExternalCallDependency);
		}

		// 9. App API Aidash data reads (fail-closed across personal -> Node/Tenant promotion).
		let has_app_read = native::query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("app_run_reads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("run_id").eq(Expr::value(cur_run_id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.is_some();
		if has_app_read {
			blocked.insert(PromotionBlockReason::AppDataRead);
		}
	}

	Ok(DependencyReport {
		blocked_reasons: blocked,
		inherited_provenance: inherited,
	})
}

pub(crate) async fn write_promotion(
	tx: &mut Tx,
	input: PromotionWrite<'_>,
) -> Result<PromotionWriteOutcome> {
	let target_scope_kind = match input.target_scope {
		MemoryScope::Node(_) => "node",
		MemoryScope::Tenant => "tenant",
		MemoryScope::Personal(_) => {
			return Err(Error::Invalid(
				"episode promotion target must be node or tenant".into(),
			));
		}
	};
	let target_node = match input.target_scope {
		MemoryScope::Node(n) => Some(n.as_str().to_owned()),
		_ => None,
	};

	let personal_scope =
		MemoryScope::Personal(PersonalOwner::Subject(input.actor_subject.to_owned()));
	let source_id = input.ctx.canonical_source_id;
	let source_revision = if let Some(existing) = &input.ctx.existing_source {
		if existing.do_not_relearn
			|| existing.status == "revoked"
			|| existing.metadata.0["third_party_restricted"] == true
			|| existing.metadata.0["origin"]["third_party_restricted"] == true
		{
			return Err(Error::Invalid(
				aidash_domain::memory::promotion::format_blocked_error(&BTreeSet::from([
					PromotionBlockReason::SourceRevokedOrRestricted,
				])),
			));
		}
		existing.source_revision
	} else {
		let origin = json!({
			"origin_case_id": input.ctx.case_id,
			"origin_run_id": input.ctx.run.id,
			"third_party_restricted": false,
			"scope": personal_scope,
		});
		native::query(
			&Query::insert()
				.into_table("memory_sources")
				.columns([
					"id",
					"tenant",
					"source_kind",
					"source_key",
					"source_revision",
					"scope_kind",
					"status",
					"do_not_relearn",
					"fence_epoch",
					"metadata",
				])
				.from_subquery(
					Query::select()
						.expr(Expr::value(source_id))
						.expr(Expr::value(input.tenant))
						.expr(Expr::value(input.ctx.source_kind))
						.expr(Expr::value(source_id.to_string()))
						.expr(Expr::value(input.ctx.source_revision))
						.expr(Expr::value("personal"))
						.expr(Expr::value("complete"))
						.expr(Expr::value(false))
						.expr(Expr::value(0i64))
						.expr(Expr::value(json!({
							"origin": origin,
							"third_party_restricted": false,
							"thread_id": input.ctx.thread_id,
							"promoted": true,
							"source": if input.ctx.source_kind == "deliverable" {
								json!({"kind": "deliverable", "id": input.ctx.source_key_uuid})
							} else {
								Value::Null
							},
						})))
						.to_owned(),
				)
				.on_conflict(
					reinhardt::query::OnConflict::column("id")
						.do_nothing()
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		let persisted = MemorySource::objects()
			.filter(MemorySource::field_tenant().eq(input.tenant))
			.filter(MemorySource::field_id().eq(source_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or(Error::Conflict("memory source unavailable".into()))?;
		if persisted.do_not_relearn
			|| persisted.status == "revoked"
			|| persisted.metadata.0["third_party_restricted"] == true
			|| persisted.metadata.0["origin"]["third_party_restricted"] == true
		{
			return Err(Error::Invalid(
				aidash_domain::memory::promotion::format_blocked_error(&BTreeSet::from([
					PromotionBlockReason::SourceRevokedOrRestricted,
				])),
			));
		}
		persisted.source_revision
	};

	if let Some(expected) = input.expected_source_revision
		&& expected != source_revision
	{
		return Err(Error::Conflict("memory source revision changed".into()));
	}

	// Hold the sources before looking up grants, including on replay. Unshare
	// takes the source exclusively before it withdraws any of its grants.
	let mut personal_refs = input.inherited_provenance.clone();
	personal_refs.insert(ProvenanceRef {
		source_id,
		source_revision,
		grant_id: None,
	});
	if !phase2::admit(
		tx,
		input.tenant,
		&personal_refs,
		Some(input.actor_subject),
		true,
	)
	.await?
	{
		return Err(Error::Invalid(
			aidash_domain::memory::promotion::format_blocked_error(&BTreeSet::from([
				PromotionBlockReason::SourceRevokedOrRestricted,
			])),
		));
	}

	// Two promotions can both have observed a missing original or grant.
	// Serialize by the common source ID, including across target scopes,
	// and read the winner's committed rows after acquiring the lock.
	lock_order::advisory_xact(
		&mut **tx,
		lock_order::LockResource::AdvisoryMemoryPromotion,
		lock_order::LockKey::Uuid(source_id),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(format!("memory-promotion:{source_id}")).into(),
				Expr::value(0_i64).into(),
			],
		)],
	)
	.await?;
	let personal_path = DocumentPath::parse(&format!("episodes/{source_id}.md"))?;
	let personal = Address {
		tenant: input.tenant,
		scope: &personal_scope,
		path: &personal_path,
	};
	if input.ctx.existing_episode.is_none() && personal.load(&mut **tx).await?.is_none() {
		let mut personal_doc = personal.row(
			DocumentKind::Episode,
			input.title,
			&input.ctx.candidate_markdown,
		);
		let mut meta = json!({
			"origin_case_id": input.ctx.case_id,
			"origin_run_id": input.ctx.run.id,
			"third_party_restricted": false,
			"domain": [input.topic_domain],
			"action": input.ctx.source_kind,
		});
		meta["topic"] = json!(phase2::topic(&meta));
		personal_doc.metadata = meta.into();
		MemoryDocument::objects()
			.insert_with_executor(&mut **tx, &personal_doc)
			.await
			.map_err(FrameworkError::from)?;
		let snap = version(
			&personal_doc,
			Audit {
				editor_kind: "promotion",
				reason: "Personal Episode origin",
				idempotency_key: &format!("origin:{source_id}"),
			},
		);
		MemoryDocumentVersion::objects()
			.insert_with_executor(&mut **tx, &snap)
			.await
			.map_err(FrameworkError::from)?;
		phase2::record(tx, &personal_doc, None, &personal_refs).await?;
	}

	let grant_id = match input.idempotency_key.filter(|k| !k.trim().is_empty()) {
		Some(key) => {
			let target_key = target_node.as_deref().unwrap_or("tenant");
			let id = crate::semantic::native_memory::request_id(
				source_id,
				&format!("promotion:{target_scope_kind}:{target_key}:{key}"),
			)?;
			if let Some(existing) = MemorySharingGrant::objects()
				.filter(MemorySharingGrant::field_tenant().eq(input.tenant))
				.filter(MemorySharingGrant::field_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
			{
				if existing.source_id != source_id
					|| existing.source_revision != source_revision
					|| existing.granted_by != input.actor_subject
					|| existing.scope_kind != target_scope_kind
					|| existing.node != target_node
				{
					return Err(Error::Conflict("promotion idempotency key conflict".into()));
				}
				if existing.revoked_at.is_some() {
					return Err(Error::Conflict(
						"promotion grant was already revoked; use a new idempotency key".into(),
					));
				}
				let virtual_path = format!("episodes/promoted-{}.md", existing.id);
				let path = DocumentPath::parse(&virtual_path)?;
				let doc = Address {
					tenant: input.tenant,
					scope: input.target_scope,
					path: &path,
				}
				.load(&mut **tx)
				.await?
				.ok_or_else(|| Error::Conflict("promoted episode unavailable".into()))?;
				// Phase 2 marks an Episode processed and assigns its topic path.
				// Compare the reviewed domain, not that derived path.
				let meta = &doc.metadata.0;
				if doc.doc_kind != "episode"
					|| meta["promoted_grant_id"] != json!(existing.id)
					|| meta["promotion_source_kind"] != input.ctx.source_kind
					|| meta["promotion_source_id"] != json!(input.ctx.source_key_uuid)
					|| meta["promotion_idempotency_key"] != key
					|| doc.title != input.title
					|| doc.body != input.markdown
					|| meta["domain"][0] != input.topic_domain
				{
					return Err(Error::Conflict("promotion idempotency key conflict".into()));
				}
				let topic = meta["topic"]
					.as_str()
					.map(str::to_owned)
					.unwrap_or_else(|| phase2::topic(meta));
				return Ok(PromotionWriteOutcome {
					grant: existing,
					document_id: Some(doc.id),
					virtual_path,
					topic,
					reused: true,
				});
			}
			id
		}
		None => Uuid::new_v4(),
	};

	let grant = MemorySharingGrant {
		id: grant_id,
		tenant: input.tenant.to_owned(),
		source: ForeignKeyField::new(),
		source_id,
		source_revision,
		scope_kind: target_scope_kind.to_owned(),
		node: target_node,
		granted_by: input.actor_subject.to_owned(),
		granted_at: Utc::now(),
		revoked_at: None,
	};
	MemorySharingGrant::objects()
		.insert_with_executor(&mut **tx, &grant)
		.await
		.map_err(FrameworkError::from)?;

	// Flattened provenance: keep verified non-restricted upstream refs plus the
	// newly minted independent grant tuple `(source_id, source_revision, grant_id)`.
	let mut refs = input.inherited_provenance.clone();
	refs.insert(ProvenanceRef {
		source_id,
		source_revision,
		grant_id: Some(grant_id),
	});
	// All sources in these refs are already held by the original's admission.
	// Recheck the new grant without reacquiring sources after the promotion lock.
	if !phase2::admit(tx, input.tenant, &refs, Some(input.actor_subject), false).await? {
		return Err(Error::Invalid(
			aidash_domain::memory::promotion::format_blocked_error(&BTreeSet::from([
				PromotionBlockReason::MemoryDocumentSourceUnavailable,
			])),
		));
	}

	let virtual_path = format!("episodes/promoted-{grant_id}.md");
	let path = DocumentPath::parse(&virtual_path)?;
	let mut promoted = Address {
		tenant: input.tenant,
		scope: input.target_scope,
		path: &path,
	}
	.row(DocumentKind::Episode, input.title, input.markdown);
	let mut meta = json!({
		"origin_case_id": input.ctx.case_id,
		"origin_run_id": input.ctx.run.id,
		"third_party_restricted": false,
		"domain": [input.topic_domain],
		"action": input.ctx.source_kind,
		"promoted_grant_id": grant_id,
		"promoted_by": input.actor_subject,
		"promotion_source_kind": input.ctx.source_kind,
		"promotion_source_id": input.ctx.source_key_uuid,
		"promotion_idempotency_key": input.idempotency_key,
	});
	let topic = phase2::topic(&meta);
	meta["topic"] = json!(topic);
	// Leave `metadata.processed` absent so Phase 2 synthesizes target Topic + Index.
	promoted.metadata = meta.into();
	MemoryDocument::objects()
		.insert_with_executor(&mut **tx, &promoted)
		.await
		.map_err(FrameworkError::from)?;
	let snap = version(
		&promoted,
		Audit {
			editor_kind: "promotion",
			reason: "Episode Promotion",
			idempotency_key: &format!("promotion:{grant_id}"),
		},
	);
	MemoryDocumentVersion::objects()
		.insert_with_executor(&mut **tx, &snap)
		.await
		.map_err(FrameworkError::from)?;
	phase2::record(tx, &promoted, None, &refs).await?;

	Ok(PromotionWriteOutcome {
		grant,
		document_id: Some(promoted.id),
		virtual_path,
		topic,
		reused: false,
	})
}

pub(crate) async fn list_grants(
	tx: &mut Tx,
	tenant: &str,
	thread_id: Option<Uuid>,
	run_id: Option<Uuid>,
	include_revoked: bool,
) -> Result<Vec<EnrichedGrant>> {
	let mut query = Query::select();
	query
		.columns([
			"id",
			"tenant",
			"source_id",
			"source_revision",
			"scope_kind",
			"node",
			"granted_by",
			"granted_at",
			"revoked_at",
		])
		.from("memory_sharing_grants")
		.and_where(Expr::col("tenant").eq(tenant));
	if !include_revoked {
		query.and_where(Expr::col("revoked_at").is_null());
	}
	let rows = native::query(
		&query
			.order_by("granted_at", Order::Desc)
			.order_by("id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
	.await?;
	let grants = rows
		.into_iter()
		.map(|row| {
			Ok::<_, Error>(MemorySharingGrant {
				id: row.try_get("id")?,
				tenant: row.try_get("tenant")?,
				source: ForeignKeyField::new(),
				source_id: row.try_get("source_id")?,
				source_revision: row.try_get("source_revision")?,
				scope_kind: row.try_get("scope_kind")?,
				node: row.try_get("node")?,
				granted_by: row.try_get("granted_by")?,
				granted_at: row.try_get("granted_at")?,
				revoked_at: row.try_get("revoked_at")?,
			})
		})
		.collect::<Result<Vec<_>>>()?;
	let mut out = Vec::new();
	for grant in grants {
		let src = MemorySource::objects()
			.filter(MemorySource::field_tenant().eq(tenant))
			.filter(MemorySource::field_id().eq(grant.source_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop();
		let origin_run_id = src
			.as_ref()
			.and_then(|s| s.metadata.0["origin"]["origin_run_id"].as_str())
			.and_then(|s| s.parse().ok());
		let src_thread_id = src
			.as_ref()
			.and_then(|s| s.metadata.0["thread_id"].as_str())
			.and_then(|s| s.parse().ok());
		if thread_id.is_some_and(|t| src_thread_id != Some(t)) {
			continue;
		}
		if run_id.is_some_and(|r| origin_run_id != Some(r)) {
			continue;
		}
		let doc = native::query(
			&Query::select()
				.columns(["id", "title"])
				.from("memory_documents")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(json_text("metadata", "promoted_grant_id").eq(grant.id.to_string()))
				.order_by("revision", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?;
		let (document_id, title) = match doc {
			Some(row) => (Some(row.try_get("id")?), Some(row.try_get("title")?)),
			None => (None, None),
		};
		out.push(EnrichedGrant {
			grant,
			source_kind: src.map(|s| s.source_kind),
			origin_run_id,
			thread_id: src_thread_id,
			document_id,
			title,
		});
	}
	Ok(out)
}

pub(crate) async fn load_grant_for_update(
	tx: &mut Tx,
	tenant: &str,
	grant_id: Uuid,
) -> Result<MemorySharingGrant> {
	// Readers of shared text and withdrawals lock the source before its grants.
	// Take the source first here too, or an Unshare and a read of the same
	// document can wait for each other. A grant never moves to another source.
	lock_order::late::query_all(
		&mut **tx,
		lock_order::LockResource::MemorySources,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::NoKeyUpdate,
		Query::select()
			.column("id")
			.from("memory_sources")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column("source_id")
						.from("memory_sharing_grants")
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("id").eq(Expr::value(grant_id)))
						.to_owned(),
				),
			)
			.to_owned(),
		Some("id"),
	)
	.await?;
	fences::hold_exclusively(tx, tenant, "memory_sharing_grants", grant_id).await?;
	MemorySharingGrant::objects()
		.filter(MemorySharingGrant::field_tenant().eq(tenant))
		.filter(MemorySharingGrant::field_id().eq(grant_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("memory sharing grant not found".into()))
}

pub(crate) async fn unshare_in_tx(
	tx: &mut Tx,
	tenant: &str,
	grant: &MemorySharingGrant,
) -> Result<DateTime<Utc>> {
	fences::withdraw(
		tx,
		tenant,
		grant.source_id,
		SourceRevocationKind::Unshare { grant_id: grant.id },
	)
	.await?;
	let revoked_at = native::query_scalar::<Option<DateTime<Utc>>>(
		&Query::select()
			.column("revoked_at")
			.from("memory_sharing_grants")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(grant.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?
	.unwrap_or_else(Utc::now);
	Ok(revoked_at)
}
