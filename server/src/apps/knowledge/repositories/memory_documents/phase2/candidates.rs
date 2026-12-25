//! Single-Cell multi-Node Tenant Dreaming orchestration, Registry/Catalog
//! Approval candidate drafting, and Erasure suspension of approved definitions
//! (ADR 0205 and ADR 0242).
use super::*;
use crate::apps::{
	identity::repositories::{catalog_mutation::NativeMutation, catalog_requests, nodes},
	knowledge::models::memory_documents::{
		MemoryDistilledCandidate as CandidateRow, MemoryDistilledCandidateSource as CandidateSource,
	},
	registry::{
		models::{Definition, transaction_records},
		serializers::contracts::Entry,
	},
};
#[cfg(test)]
use aidash_application::memory::tacit::TenantDreamingOutcome;
use aidash_application::memory::tacit::{CandidateDraftDecision, plan_candidate_draft};
use aidash_application::ports::catalog::CatalogMutation;
use aidash_domain::{
	identity::{
		catalog::RestrictionChange,
		catalog_request::{CatalogApprovalRequest, NewCatalogApprovalRequest},
	},
	memory::{
		documents::KnowledgeMaturity,
		tacit::{
			CANDIDATE_REQUESTER, CANDIDATE_SUSPENSION_ACTOR, TacitAssessment, candidate_key,
			is_tenant_shareable_source, redact_erased_entry,
		},
	},
	registry::EntityRef,
};
use chrono::DateTime;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DraftStatus {
	Skipped,
	Reused,
	Drafted,
}

/// Whether opt-in Tenant Dreaming is enabled for this Tenant.
pub(super) async fn tenant_dreaming_enabled(tx: &mut Tx, tenant: &str) -> Result<bool> {
	Ok(native::query_scalar::<bool>(
		&Query::select()
			.column("enabled")
			.from("memory_dreaming_routes")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("owner").eq("tenant"))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.unwrap_or(false))
}

/// Return live (non-deleted) Node names for this Tenant within the current Cell.
pub(super) async fn live_node_names(tx: &mut Tx, tenant: &str) -> Result<BTreeSet<String>> {
	Ok(nodes::list_live(&mut **tx, tenant)
		.await?
		.into_iter()
		.map(|n| n.name.as_str().to_owned())
		.collect())
}

fn value_restricted(meta: &Value) -> bool {
	meta["third_party_restricted"] == true || meta["origin"]["third_party_restricted"] == true
}

/// Strict fail-closed non-escalation check for any document entering Tenant
/// Dreaming. Rejects Personal unshared sources, Node-only sharing grants,
/// third-party restricted sources, empty provenance, and revoked/fenced refs.
pub(super) async fn tenant_shareable(
	tx: &mut Tx,
	tenant: &str,
	doc: &Document,
	refs: &Sources,
) -> Result<Admission> {
	if doc.revoked
		|| !matches!(doc.scope_kind.as_str(), "node" | "tenant")
		|| value_restricted(&doc.metadata.0)
	{
		return Ok(Admission::Refused);
	}
	sources_shareable(tx, tenant, refs).await
}

/// Whether a Tenant may use text that rests on exactly these sources.
pub(super) async fn sources_shareable(
	tx: &mut Tx,
	tenant: &str,
	refs: &Sources,
) -> Result<Admission> {
	if refs.is_empty() {
		return Ok(Admission::Refused);
	}
	let admission = fences::decide(tx, tenant, refs, None, false).await?;
	if admission == Admission::Refused {
		return Ok(admission);
	}
	for r in refs {
		let Some(src) = Source::objects()
			.filter(Source::field_tenant().eq(tenant))
			.filter(Source::field_id().eq(r.source_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
		else {
			return Ok(Admission::Refused);
		};
		let grant_scope = if let Some(gid) = r.grant_id {
			let Some(grant) = Grant::objects()
				.filter(Grant::field_tenant().eq(tenant))
				.filter(Grant::field_id().eq(gid))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
			else {
				return Ok(Admission::Refused);
			};
			if grant.revoked_at.is_some()
				|| grant.source_id != r.source_id
				|| grant.source_revision != r.source_revision
			{
				return Ok(Admission::Refused);
			}
			Some(grant.scope_kind)
		} else {
			None
		};
		if !is_tenant_shareable_source(
			&src.scope_kind,
			value_restricted(&src.metadata.0),
			grant_scope.as_deref(),
		) {
			return Ok(Admission::Refused);
		}
	}
	Ok(admission)
}

/// Automatically draft an unapproved `Skill` or Open-Seat `Playbook` candidate
/// into the Tenant Registry and submit open `CatalogApprovalRequest` rows for
/// human review. Never enables `authorization_catalog`.
pub(super) async fn maybe_draft(
	tx: &mut Tx,
	tenant: &str,
	doc: &Document,
	refs: &Sources,
	assessment: &TacitAssessment,
) -> Result<DraftStatus> {
	let Some(kind) = assessment.candidate_kind else {
		return Ok(DraftStatus::Skipped);
	};
	if assessment.maturity != KnowledgeMaturity::Candidate
		|| assessment.contradicted
		|| assessment.verification.is_host_only()
	{
		return Ok(DraftStatus::Skipped);
	}
	let topic_path = doc.metadata.0["topic"]
		.as_str()
		.unwrap_or(&doc.virtual_path);
	let key = candidate_key(kind, topic_path);
	let existing = CandidateRow::objects()
		.filter(CandidateRow::field_tenant().eq(tenant))
		.filter(CandidateRow::field_candidate_key().eq(&key))
		.order_by(&["created_at", "entry_version"])
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	let existing_versions: Vec<String> = existing.iter().map(|r| r.entry_version.clone()).collect();
	let active_pair = existing
		.iter()
		.rev()
		.find(|r| r.state == "drafted")
		.map(|r| (r.entry_version.as_str(), r.content_digest.as_str()));

	match plan_candidate_draft(
		topic_path,
		&doc.title,
		&doc.body,
		assessment,
		&existing_versions,
		active_pair,
	)? {
		CandidateDraftDecision::Skip => Ok(DraftStatus::Skipped),
		CandidateDraftDecision::Reuse { .. } => Ok(DraftStatus::Reused),
		CandidateDraftDecision::Draft {
			kind,
			version,
			entry,
			closure_digest,
			content_digest,
		} => {
			if !admit(tx, tenant, refs, None, true).await? {
				return Ok(DraftStatus::Skipped);
			}
			transaction_records::insert_definition(&mut **tx, &entry).await?;
			let now = Utc::now();
			let candidate_id = Uuid::new_v4();
			let verification_str = serde_json::to_value(assessment.verification)?
				.as_str()
				.ok_or_else(|| Error::Internal("memory verification did not serialize".into()))?
				.to_owned();
			let nodes_vec: Vec<String> = assessment.contributing_nodes.iter().cloned().collect();
			let row = CandidateRow {
				id: candidate_id,
				tenant: tenant.to_owned(),
				candidate_key: key,
				entry_kind: kind.as_str().to_owned(),
				entry_id: entry.id.clone(),
				entry_version: version.clone(),
				document: ForeignKeyField::new(),
				document_id: doc.id,
				document_revision: doc.revision,
				maturity: "candidate".to_owned(),
				verification: verification_str,
				state: "drafted".to_owned(),
				revocation_kind: None,
				suspended_reason: None,
				admin_notice_required: false,
				notice: None,
				contributing_nodes: json!(nodes_vec).into(),
				content_digest,
				created_at: now,
				updated_at: now,
			};
			CandidateRow::objects()
				.insert_with_executor(&mut **tx, &row)
				.await
				.map_err(FrameworkError::from)?;
			for r in refs {
				CandidateSource::objects()
					.insert_with_executor(
						&mut **tx,
						&CandidateSource {
							id: Uuid::new_v4(),
							tenant: tenant.to_owned(),
							candidate: ForeignKeyField::new(),
							candidate_id,
							source: ForeignKeyField::new(),
							source_id: r.source_id,
							source_revision: r.source_revision,
							grant_id: r.grant_id,
						},
					)
					.await
					.map_err(FrameworkError::from)?;
			}
			let live_nodes = nodes::list_live(&mut **tx, tenant).await?;
			if !live_nodes.is_empty() {
				catalog_requests::lock(tx, tenant).await?;
				let root = EntityRef {
					id: entry.id.clone(),
					version,
				};
				let reason = format!(
					"Distilled {} candidate from Tenant tacit knowledge ({} independent evidence across {} node(s)).",
					kind.as_str(),
					assessment.independent_evidence,
					assessment.contributing_nodes.len()
				);
				for node in live_nodes {
					let request = CatalogApprovalRequest::new(NewCatalogApprovalRequest {
						id: Uuid::new_v4(),
						tenant: tenant.to_owned(),
						node: node.name,
						root: root.clone(),
						requester: CANDIDATE_REQUESTER.to_owned(),
						reason: reason.clone(),
						closure_digest: closure_digest.clone(),
						now,
					})?;
					catalog_requests::insert(tx, &request).await?;
				}
			}
			Ok(DraftStatus::Drafted)
		}
	}
}

/// Withdraw unapproved candidates or suspend approved definitions in the exact
/// same transaction as `fences::withdraw`.
///
/// Per ADR 0242:
/// - `AccessLoss` hides reads only for the losing subject and does not revoke
///   Tenant candidates globally.
/// - `Erasure` disables approved `authorization_catalog` rows, withdraws open
///   approval requests, marks the candidate `suspended` (or `withdrawn` if
///   unapproved), and scrubs carried text from `registry.metadata`.
/// - `Deletion` and matching `Unshare` immediately withdraw unapproved
///   candidates and their open approval requests; for already-approved
///   definitions, they emit an administrator notice and withdraw remaining open
///   requests on unapproved Nodes.
pub(super) async fn revoke_for_source(
	tx: &mut Tx,
	tenant: &str,
	source_id: Uuid,
	action: &Kind,
	now: DateTime<Utc>,
) -> Result<()> {
	if matches!(action, Kind::AccessLoss { .. }) {
		return Ok(());
	}
	let mut q = Query::select();
	q.column("candidate_id")
		.distinct()
		.from("memory_distilled_candidate_sources")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("source_id").eq(Expr::value(source_id)));
	if let Kind::Unshare { grant_id } = action {
		q.and_where(Expr::col("grant_id").eq(Expr::value(*grant_id)));
	}
	let candidate_ids = native::query_scalar::<Uuid>(
		&q.order_by("candidate_id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	if candidate_ids.is_empty() {
		return Ok(());
	}
	let erase = matches!(action, Kind::Erasure);
	let rev_kind = match action {
		Kind::Erasure => "erasure",
		Kind::Deletion => "deletion",
		Kind::Unshare { .. } => "unshare",
		Kind::AccessLoss { .. } => unreachable!(),
	};
	for candidate_id in candidate_ids {
		lock_order::late::query_optional(
			&mut **tx,
			LockResource::MemoryDistilledCandidates,
			vec![LockKey::Uuid(candidate_id)],
			LockMode::Update,
			Query::select()
				.column("id")
				.from("memory_distilled_candidates")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("id").eq(Expr::value(candidate_id)))
				.to_owned(),
		)
		.await?;
		let Some(mut candidate) = CandidateRow::objects()
			.filter(CandidateRow::field_tenant().eq(tenant))
			.filter(CandidateRow::field_id().eq(candidate_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
		else {
			continue;
		};
		let approved_rows = lock_order::late::query_all(
			&mut **tx,
			lock_order::LockResource::AuthorizationCatalog,
			vec![lock_order::LockKey::All],
			lock_order::LockMode::Update,
			Query::select()
				.columns(["node", "revision"])
				.from("authorization_catalog")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("entry_id").eq(candidate.entry_id.as_str()))
				.and_where(Expr::col("entry_version").eq(candidate.entry_version.as_str()))
				.and_where(Expr::col("enabled").eq(true))
				.order_by("node", Order::Asc)
				.to_owned(),
			None,
		)
		.await?;
		let mut approved_nodes = BTreeSet::new();
		let mut approved_bindings = Vec::with_capacity(approved_rows.len());
		for row in approved_rows {
			let node_name: String = row.try_get("node")?;
			let revision: i64 = row.try_get("revision")?;
			approved_nodes.insert(node_name.clone());
			approved_bindings.push((node_name, revision));
		}

		if erase {
			if !approved_bindings.is_empty() {
				let reference = EntityRef {
					id: candidate.entry_id.clone(),
					version: candidate.entry_version.clone(),
				};
				for (node_name, expected_revision) in &approved_bindings {
					let node = NodeName::parse(node_name)?;
					let mut mutation = NativeMutation(&mut *tx);
					let updated = mutation
						.compare_and_set(
							tenant,
							&node,
							&reference,
							*expected_revision,
							false,
							RestrictionChange::Preserve,
						)
						.await?
						.ok_or_else(|| Error::Conflict("catalog revision changed".into()))?;
					mutation
						.history(&updated, CANDIDATE_SUSPENSION_ACTOR, None)
						.await?;
				}
				candidate.state = "suspended".to_owned();
				candidate.revocation_kind = Some("erasure".to_owned());
				candidate.suspended_reason = Some("erased_source_material".to_owned());
				candidate.admin_notice_required = true;
				candidate.notice = Some(
					"Approved definition suspended because a contributing source was erased; distill and approve a clean version without the erased material."
						.to_owned(),
				);
				tracing::warn!(
					tenant,
					entry_id = %candidate.entry_id,
					entry_version = %candidate.entry_version,
					source_id = %source_id,
					"suspended approved distilled definition due to source erasure"
				);
			} else {
				if candidate.state != "suspended" {
					candidate.state = "withdrawn".to_owned();
				}
				candidate.revocation_kind = Some("erasure".to_owned());
				candidate.suspended_reason = Some("erased_source_material".to_owned());
				candidate.notice = Some(
					"Unapproved candidate withdrawn because a contributing source was erased."
						.to_owned(),
				);
			}
			candidate.updated_at = now;
			CandidateRow::objects()
				.save_with_executor(&mut **tx, &candidate)
				.await
				.map_err(FrameworkError::from)?;
			withdraw_open_requests(
				tx,
				tenant,
				&candidate.entry_id,
				&candidate.entry_version,
				None,
				CANDIDATE_SUSPENSION_ACTOR,
				now,
			)
			.await?;
			scrub_registry_definition(tx, tenant, &candidate.entry_id, &candidate.entry_version)
				.await?;
		} else {
			if !approved_bindings.is_empty() {
				candidate.admin_notice_required = true;
				if candidate.revocation_kind.as_deref() != Some("erasure") {
					candidate.revocation_kind = Some(rev_kind.to_owned());
				}
				if candidate.state == "drafted" {
					candidate.notice = Some(
						"Contributing source was revoked (non-erasure); administrator review recommended."
							.to_owned(),
					);
				}
				candidate.updated_at = now;
				tracing::warn!(
					tenant,
					entry_id = %candidate.entry_id,
					entry_version = %candidate.entry_version,
					source_id = %source_id,
					revocation_kind = rev_kind,
					"administrator notice: approved distilled definition references revoked source"
				);
				CandidateRow::objects()
					.save_with_executor(&mut **tx, &candidate)
					.await
					.map_err(FrameworkError::from)?;
				withdraw_open_requests(
					tx,
					tenant,
					&candidate.entry_id,
					&candidate.entry_version,
					Some(&approved_nodes),
					CANDIDATE_SUSPENSION_ACTOR,
					now,
				)
				.await?;
			} else {
				if candidate.state == "drafted" {
					candidate.state = "withdrawn".to_owned();
				}
				if candidate.revocation_kind.as_deref() != Some("erasure") {
					candidate.revocation_kind = Some(rev_kind.to_owned());
				}
				candidate.notice = Some(
					"Unapproved candidate withdrawn because a contributing source was revoked."
						.to_owned(),
				);
				candidate.updated_at = now;
				CandidateRow::objects()
					.save_with_executor(&mut **tx, &candidate)
					.await
					.map_err(FrameworkError::from)?;
				withdraw_open_requests(
					tx,
					tenant,
					&candidate.entry_id,
					&candidate.entry_version,
					None,
					CANDIDATE_SUSPENSION_ACTOR,
					now,
				)
				.await?;
			}
		}
	}
	Ok(())
}

async fn withdraw_open_requests(
	tx: &mut Tx,
	tenant: &str,
	entry_id: &str,
	entry_version: &str,
	keep_nodes: Option<&BTreeSet<String>>,
	actor: &str,
	now: DateTime<Utc>,
) -> Result<()> {
	let rows = lock_order::late::query_all(
		&mut **tx,
		lock_order::LockResource::CatalogApprovalRequests,
		vec![lock_order::LockKey::All],
		lock_order::LockMode::Update,
		Query::select()
			.columns([
				"id",
				"tenant",
				"node",
				"root_id",
				"root_version",
				"requester",
				"reason",
				"closure_digest",
				"state",
				"decline_reason",
				"decided_by",
				"created_at",
				"updated_at",
				"revision",
			])
			.from("catalog_approval_requests")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("root_id").eq(entry_id))
			.and_where(Expr::col("root_version").eq(entry_version))
			.and_where(Expr::col("state").eq("open"))
			.to_owned(),
		None,
	)
	.await?;
	for row in rows {
		let node_name: String = row.try_get("node")?;
		if keep_nodes.is_some_and(|nodes| nodes.contains(&node_name)) {
			continue;
		}
		let mut request = CatalogApprovalRequest {
			id: row.try_get("id")?,
			tenant: row.try_get("tenant")?,
			node: NodeName::parse(&node_name)?,
			root: EntityRef {
				id: row.try_get("root_id")?,
				version: row.try_get("root_version")?,
			},
			requester: row.try_get("requester")?,
			reason: row.try_get("reason")?,
			closure_digest: row.try_get("closure_digest")?,
			state: aidash_domain::identity::catalog_request::CatalogApprovalRequestState::parse(
				&row.try_get::<String>("state")?,
			)?,
			decline_reason: row.try_get("decline_reason")?,
			decided_by: row.try_get("decided_by")?,
			created_at: row.try_get("created_at")?,
			updated_at: row.try_get("updated_at")?,
			revision: row.try_get("revision")?,
		};
		request.withdraw(actor, now)?;
		catalog_requests::save(tx, &request).await?;
	}
	Ok(())
}

async fn scrub_registry_definition(
	tx: &mut Tx,
	tenant: &str,
	entry_id: &str,
	entry_version: &str,
) -> Result<()> {
	let mut entry: Entry =
		match Definition::read_of(&mut **tx, tenant, entry_id, entry_version).await {
			Ok(entry) => entry,
			Err(Error::NotFound(_)) => return Ok(()),
			Err(error) => return Err(error),
		};
	redact_erased_entry(&mut entry);
	native::query(
		&Query::update()
			.table("registry")
			.value("metadata", serde_json::to_value(&entry)?)
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(entry_id))
			.and_where(Expr::col("version").eq(entry_version))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// Execute a complete single-Cell multi-Node Tenant Dreaming pass for `tenant`.
///
/// Discovers all topic paths across live Nodes' shareable documents and
/// Tenant-scope episodes/topics, synthesizes them in parallel under optimistic
/// locks, updates `INDEX.md`, and drafts eligible unapproved `Skill`/`Playbook`
/// candidates into the Registry + Catalog Approval Request queue.
///
/// Only tests run a whole Tenant at once; the worker takes the due jobs.
#[cfg(test)]
pub(crate) async fn distill_tenant(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
) -> Result<TenantDreamingOutcome> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = pool.begin_with(outside, &scope).await?;
	if !tenant_dreaming_enabled(&mut tx, tenant).await? {
		tx.commit().await?;
		return Ok(TenantDreamingOutcome {
			skipped_disabled: true,
			..Default::default()
		});
	}
	let live_nodes = live_node_names(&mut tx, tenant).await?;
	let ids = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("memory_documents")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("revoked").eq(false))
			.and_where(Expr::col("scope_kind").is_in(["node", "tenant"]))
			.and_where(Expr::col("doc_kind").is_in(["episode", "topic"]))
			.order_by("updated_at", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	let mut paths = BTreeSet::new();
	for doc in documents(&mut tx, tenant, ids).await? {
		if doc.scope_kind == "node" && !doc.node.as_deref().is_some_and(|n| live_nodes.contains(n))
		{
			continue;
		}
		let refs = sources(&mut tx, &doc).await?;
		if tenant_shareable(&mut tx, tenant, &doc, &refs).await? == Admission::Granted {
			let path = root(&doc);
			if !path.is_empty() {
				paths.insert(path);
			}
		}
	}
	tx.commit().await?;

	let drafted = std::sync::Arc::new(AtomicUsize::new(0));
	let reused = std::sync::Arc::new(AtomicUsize::new(0));
	let drafted_for_jobs = std::sync::Arc::clone(&drafted);
	let reused_for_jobs = std::sync::Arc::clone(&reused);
	let pool_for_jobs = pool.clone();
	let jobs: Vec<Job> = paths
		.into_iter()
		.map(|path| Job {
			tenant: tenant.to_owned(),
			scope: MemoryScope::Tenant,
			path,
		})
		.collect();
	let distilled_topics = parallel(jobs, move |job| {
		let pool = pool_for_jobs.clone();
		let drafted = std::sync::Arc::clone(&drafted_for_jobs);
		let reused = std::sync::Arc::clone(&reused_for_jobs);
		Box::pin(async move {
			let (attempt, status) =
				crate::database::provider_io::try_isolated_root(move |outside| {
					Box::pin(async move { run_job(outside, &pool, job).await })
				})
				.await
				.map_err(|error| Error::Conflict(error.to_string()))??;
			if matches!(attempt, Attempt::Published) {
				match status {
					DraftStatus::Drafted => {
						drafted.fetch_add(1, Relaxed);
					}
					DraftStatus::Reused => {
						reused.fetch_add(1, Relaxed);
					}
					DraftStatus::Skipped => {}
				}
			}
			Ok::<_, Error>(attempt)
		})
	})
	.await?;

	Ok(TenantDreamingOutcome {
		skipped_disabled: false,
		distilled_topics,
		drafted_candidates: drafted.load(Relaxed),
		reused_candidates: reused.load(Relaxed),
	})
}
