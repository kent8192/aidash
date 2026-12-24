//! Independent asynchronous Dreaming Memory Reconciliation worker and
//! Audit / Fact-level Undo / Verified counter-evidence HTTP services (ADR 0262).
use super::memory_learning::dreaming::{self, ReconciliationRoute};
use crate::{
	Error, Result,
	apps::{
		identity::repositories::{approval_preferences::is_person, nodes},
		knowledge::{
			models::memory_documents::{
				MemoryDocument, MemoryFactSupersession, MemoryFactUndoPin,
				MemoryVerifiedCounterEvidence,
			},
			repositories::{
				engine_jobs,
				memory_documents::phase2::{self, reconciliation_store},
			},
		},
	},
	authorization::{
		access::Access,
		identity::{Actor, SubjectIdentity},
	},
	database::native,
	store::Store,
};
use aidash_application::{
	OutsideTx,
	memory::reconciliation::{
		CanonicalFreshnessPort, FreshnessStatus, ReconciliationJudge, ReconciliationOutcome,
		execute_reconciliation,
	},
	tenancy::TenancyScope,
};
use aidash_domain::{
	drive::FileEvidence,
	forbidden::ForbiddenReason,
	identity::tenant_administration::{NODE_ADMINISTER, configurator_administrator},
	memory::{
		documents::MemoryScope,
		reconciliation::{
			EpisodeFactRecord, JudgeBatchOutput, ReconciliationMode, VerifiedAmendmentRef,
		},
	},
	nodes::NodeName,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::Model,
	query::{Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

mod judgment;

/// Scopes compared in one sweep. The engine waits for them.
const MAX_SWEEP_SCOPES: usize = 2;

/// The person and the Node in whose name one scope is compared.
#[derive(Clone)]
pub(crate) struct Principal {
	store: Store,
	identity: SubjectIdentity,
	node: NodeName,
}

/// Production Stage 1 LLM Judge backed by the authorized Dreaming model route.
struct StoreReconciliationJudge(Principal);

#[async_trait]
impl ReconciliationJudge for StoreReconciliationJudge {
	async fn judge_stage1(
		&self,
		outside: &mut OutsideTx,
		scope: &MemoryScope,
		facts: &[EpisodeFactRecord],
		amendments: &[VerifiedAmendmentRef],
	) -> aidash_application::Result<JudgeBatchOutput> {
		let context = json!({
			"scope": scope,
			"facts": facts.iter().map(|f| json!({
				"fact_id": f.fact_id,
				"topic": f.topic,
				"text": f.text,
				"learning": f.learning,
				"occurred": f.occurred,
				"effective_at": f.effective_at,
				"source_kind": f.source_kind,
				"canonical_source_key": f.canonical_source_key,
				"origin_node": f.origin_node,
			})).collect::<Vec<_>>(),
			"verified_amendments": amendments.iter().map(|a| json!({
				"amendment_id": a.amendment_id,
				"topic": a.topic,
				"wording": a.wording,
				"applicability": a.applicability,
			})).collect::<Vec<_>>(),
			"schema": JudgeBatchOutput::response_format()["json_schema"]["schema"],
		});
		let Principal {
			store,
			identity,
			node,
		} = &self.0;
		// The authority is read directly before the call, so a withdrawn role or
		// route stops it.
		let (duty, allowances) = Access::scoped(outside, store, identity, async |access| {
			access.worker();
			dreaming::authorize_reconciliation(store, access, node, scope).await
		})
		.await
		.map_err(aidash_application::Error::from)?;
		let answer = judgment::ask(outside, &self.0, duty, &allowances, context)
			.await
			.map_err(aidash_application::Error::from)?;
		serde_json::from_str(answer.trim()).map_err(|e| {
			aidash_application::Error::Invalid(format!("invalid reconciliation output: {e}"))
		})
	}
}

/// Production Stage 2 freshness adapter. It checks whether a canonical source
/// (currently Drive file series `drive:<drive_id>:<path>`) has a newer
/// published version not yet extracted into a `Memory Episode`, and queues that
/// extraction.
pub(crate) struct StoreCanonicalFreshness(Principal);

impl StoreCanonicalFreshness {
	/// The newest published file at this path with its Node, unless Phase 1 has
	/// already read it for somebody whose memory `scope` can use.
	async fn unread(
		&self,
		outside: &mut OutsideTx,
		scope: &MemoryScope,
		key: &str,
	) -> Result<Option<(NodeName, FileEvidence)>> {
		let Some((drive_id, path)) = key
			.strip_prefix("drive:")
			.and_then(|rest| rest.split_once(':'))
			.and_then(|(drive, path)| Some((drive.parse::<Uuid>().ok()?, path)))
		else {
			return Ok(None);
		};
		let tenant = self.0.identity.tenant.as_str();
		let mut readers = Expr::col("scope_kind").is_in(["node", "tenant"]);
		if matches!(scope, MemoryScope::Personal(_)) {
			readers = readers.or(Expr::cust_with_values(
				"metadata @> ?",
				[Expr::value(json!({"origin": {"scope": scope}}))],
			));
		}
		self.0
			.store
			.pool
			.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				let Some(newest) = native::query(
					&Query::select()
						.columns([
							("drive_entries", "id"),
							("drive_entries", "added_in_version"),
							("drive_entries", "digest"),
							("drives", "node"),
						])
						.from("drive_entries")
						.inner_join(
							"drives",
							Expr::col(("drives", "id")).equals(("drive_entries", "drive_id")),
						)
						.and_where(Expr::col(("drive_entries", "tenant")).eq(tenant))
						.and_where(
							Expr::col(("drive_entries", "drive_id")).eq(Expr::value(drive_id)),
						)
						.and_where(Expr::col(("drive_entries", "path")).eq(path))
						.and_where(Expr::col(("drive_entries", "removed_in_version")).is_null())
						.order_by(("drive_entries", "added_in_version"), Order::Desc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await?
				else {
					return Ok(None);
				};
				let version: i64 = newest.try_get("added_in_version")?;
				let read = native::query(
					// orm-query-exception: JSONB containment in an OR condition.
					&Query::select()
						.column("id")
						.from("memory_sources")
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("canonical_source_key").eq(key))
						.and_where(Expr::col("source_revision").eq(version))
						.and_where(Expr::col("status").is_in(["complete", "complete_empty"]))
						.and_where(readers)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await?;
				if read.is_some() {
					return Ok(None);
				}
				Ok(Some((
					NodeName::parse(&newest.try_get::<String>("node")?)?,
					FileEvidence {
						drive_id,
						version,
						entry_id: newest.try_get("id")?,
						digest: newest.try_get("digest")?,
					},
				)))
			})
			.await
	}
}

#[async_trait]
impl CanonicalFreshnessPort for StoreCanonicalFreshness {
	async fn ensure_latest(
		&self,
		outside: &mut OutsideTx,
		scope: &MemoryScope,
		canonical_source_key: &str,
	) -> aidash_application::Result<FreshnessStatus> {
		let Some((node, file)) = (self.unread(outside, scope, canonical_source_key).await)
			.map_err(aidash_application::Error::from)?
		else {
			return Ok(FreshnessStatus::UpToDate);
		};
		let latest_revision = file.version;
		let canonical_source_key = canonical_source_key.to_owned();
		let queued = engine_jobs::queue_drive_revision(
			outside,
			&self.0.store,
			&self.0.identity,
			&node,
			file,
		)
		.await;
		let queued = match queued {
			Ok(queued) => queued,
			Err(error) if !outside.is_usable() => return Err(error.into()),
			// The person cannot have it extracted now. Discovery may still do it
			// for somebody else.
			Err(
				Error::Forbidden
				| Error::ForbiddenBecause(_)
				| Error::CredentialForbidden(_)
				| Error::Conflict(_)
				| Error::BudgetExhausted { .. },
			) => false,
			Err(error) => return Err(error.into()),
		};
		Ok(if queued {
			FreshnessStatus::NewerVersionQueued {
				canonical_source_key,
				latest_revision,
			}
		} else {
			FreshnessStatus::NewerVersionNotExtracted {
				canonical_source_key,
				latest_revision,
			}
		})
	}
}

/// Run the full ADR 0224 Read → Call → Write reconciliation cycle for one scope
/// using injectable Judge and Freshness ports (shared by production worker and tests).
pub(crate) async fn run_reconciliation_cycle(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	scope: &MemoryScope,
	shadow: bool,
	judge: &dyn ReconciliationJudge,
	freshness: &dyn CanonicalFreshnessPort,
) -> Result<(ReconciliationOutcome, reconciliation_store::PersistedCounts)> {
	let tenancy = TenancyScope::tenant(tenant)?;
	let input = store
		.pool
		.scoped_with(outside, &tenancy, async |tx| {
			reconciliation_store::gather_batch(tx, tenant, scope, shadow).await
		})
		.await?;
	let outcome = execute_reconciliation(outside, &input, judge, freshness).await?;
	if outcome == ReconciliationOutcome::default() {
		return Ok((outcome, Default::default()));
	}
	let counts = store
		.pool
		.scoped_with(outside, &tenancy, async |tx| {
			reconciliation_store::persist_outcome(tx, tenant, scope, shadow, &outcome).await
		})
		.await?;
	if !shadow && (counts.supersessions > 0 || counts.counter_evidence > 0) {
		phase2::sweep_tenant(outside, &store.pool, tenant).await?;
	}
	Ok((outcome, counts))
}

/// Independent asynchronous Memory Reconciliation sweep called from `engine_jobs::sweep`
/// (strictly separated from deterministic `phase2::sweep` / `sweep_tenant`).
pub(crate) async fn sweep(outside: &mut OutsideTx, store: &Store) -> Result<usize> {
	let routes = dreaming::claim_reconciliations(outside, store, MAX_SWEEP_SCOPES as u64).await?;
	// Each scope waits for its provider, so each one runs on a capability root of
	// its own (ADR 0234).
	let outcomes =
		crate::database::provider_io::map_isolated_roots(routes, MAX_SWEEP_SCOPES, |route| {
			let store = store.clone();
			move |outside| {
				Box::pin(async move {
					let outcome = reconcile(outside, &store, &route).await;
					(route.tenant, outcome)
				})
			}
		})
		.await;
	let mut reconciled = 0;
	for outcome in outcomes {
		let (tenant, outcome) = outcome.map_err(|error| Error::Internal(error.to_string()))?;
		match outcome {
			Ok(count) => reconciled += count,
			// The scope waits for its next turn.
			Err(
				Error::Forbidden
				| Error::ForbiddenBecause(_)
				| Error::Conflict(_)
				| Error::BudgetExhausted { .. }
				| Error::CredentialForbidden(_),
			) => {}
			Err(error) => {
				tracing::warn!(%error, %tenant, "memory reconciliation sweep deferred");
			}
		}
	}
	Ok(reconciled)
}

async fn reconcile(
	outside: &mut OutsideTx,
	store: &Store,
	route: &ReconciliationRoute,
) -> Result<usize> {
	let ReconciliationRoute {
		tenant,
		scope,
		principal,
		node,
		mode,
	} = route;
	let (node, credential_id) = store
		.pool
		.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			let node = match node {
				Some(node) => node.clone(),
				None => nodes::default_of(&mut **tx, tenant).await?.name,
			};
			let credential = engine_jobs::credential(tx, tenant, node.as_str(), principal).await?;
			Ok((node, credential.ok_or(DENIED)?))
		})
		.await?;
	let principal = Principal {
		store: store.clone(),
		identity: SubjectIdentity {
			http_session: None,
			tenant: tenant.clone(),
			subject: principal.clone(),
			credential_id,
		},
		node,
	};
	let (_, counts) = run_reconciliation_cycle(
		outside,
		store,
		tenant,
		scope,
		matches!(mode, ReconciliationMode::Shadow),
		&StoreReconciliationJudge(principal.clone()),
		&StoreCanonicalFreshness(principal),
	)
	.await?;
	Ok(counts.supersessions + counts.counter_evidence)
}

// ============================================================================
// Protected HTTP API services: Audit, Fact-level Undo, Pins, Counter-evidence
// ============================================================================

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListSupersessionsQuery {
	#[serde(default)]
	pub include_undone: bool,
	#[serde(default)]
	pub include_shadow: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SupersessionView {
	pub id: Uuid,
	pub scope_kind: String,
	pub node: Option<String>,
	pub winner_fact_id: Uuid,
	pub winner_document_id: Uuid,
	pub winner_topic: String,
	pub loser_fact_id: Uuid,
	pub loser_document_id: Uuid,
	pub loser_topic: String,
	pub verdict_kind: String,
	pub reason_code: String,
	pub stage: i32,
	pub confidence_millionths: i32,
	pub shadow: bool,
	pub undone_at: Option<DateTime<Utc>>,
	pub undone_by: Option<String>,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SupersessionListResponse {
	pub supersessions: Vec<SupersessionView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct UndoSupersessionResponse {
	pub supersession_id: Uuid,
	pub pin_id: Uuid,
	pub pinned_fact_id: Uuid,
	pub undone_at: DateTime<Utc>,
	pub rebuilt_topics: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ClearPinResponse {
	pub pin_id: Uuid,
	pub fact_id: Uuid,
	pub cleared_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListCounterEvidenceQuery {
	#[serde(default)]
	pub include_acknowledged: bool,
	#[serde(default)]
	pub include_shadow: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct CounterEvidenceView {
	pub id: Uuid,
	pub amendment_id: Uuid,
	pub document_id: Uuid,
	pub fact_id: Uuid,
	pub fact_document_id: Uuid,
	pub reason_code: String,
	pub stage: i32,
	pub confidence_millionths: i32,
	pub shadow: bool,
	pub acknowledged_at: Option<DateTime<Utc>>,
	pub acknowledged_by: Option<String>,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct CounterEvidenceListResponse {
	pub counter_evidence: Vec<CounterEvidenceView>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AcknowledgeCounterEvidenceResponse {
	pub id: Uuid,
	pub acknowledged_at: DateTime<Utc>,
	pub rebuilt_topics: usize,
}

const DENIED: Error = Error::ForbiddenBecause(ForbiddenReason::PolicyDenied);

fn require_person(access: &Access) -> Result<()> {
	if is_person(&access.snapshot.bundle, &access.identity.subject) {
		Ok(())
	} else {
		Err(DENIED)
	}
}

fn require_person_actor(actor: Actor) -> Result<SubjectIdentity> {
	match actor {
		Actor::Subject(person) => Ok(person),
		_ => Err(DENIED),
	}
}

/// Asks once for each scope, because a list repeats them.
struct ScopeGate<'a> {
	store: &'a Store,
	write: bool,
	nodes: BTreeMap<String, bool>,
}

impl<'a> ScopeGate<'a> {
	fn new(store: &'a Store, write: bool) -> Self {
		Self {
			store,
			write,
			nodes: BTreeMap::new(),
		}
	}

	async fn allows(
		&mut self,
		access: &mut Access,
		scope_kind: &str,
		node: Option<&str>,
		owner_kind: Option<&str>,
		owner_id: Option<&str>,
	) -> Result<bool> {
		match (scope_kind, node) {
			("personal", _) => {
				Ok(owner_kind == Some("subject")
					&& owner_id == Some(access.identity.subject.as_str()))
			}
			("node", Some(node)) => {
				if let Some(known) = self.nodes.get(node) {
					return Ok(*known);
				}
				let allowed = match node_access(access, &NodeName::parse(node)?, self.write).await {
					Ok(()) => true,
					Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::NotFound(_)) => {
						false
					}
					Err(error) => return Err(error),
				};
				self.nodes.insert(node.to_owned(), allowed);
				Ok(allowed)
			}
			("tenant", _) => Ok(!self.write
				|| configurator_administrator(
					&access.snapshot.bundle,
					&access.identity.subject,
					self.store.deployment.as_str(),
				)),
			_ => Ok(false),
		}
	}
}

async fn node_access(access: &mut Access, node: &NodeName, write: bool) -> Result<()> {
	access.use_node(node.clone()).await?;
	if write {
		let resource = access.node_resource(node).await?;
		access.require(&resource, NODE_ADMINISTER).await?;
	}
	Ok(())
}

/// What a decision changed shows at once. If that fails, the next sweep does it.
async fn rebuild_topics(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
) -> usize {
	phase2::sweep_tenant(outside, &store.pool, tenant)
		.await
		.unwrap_or_else(|error| {
			tracing::warn!(%error, %tenant, "deferred topic rebuild after a reconciliation decision");
			0
		})
}

pub(crate) async fn list_supersessions(
	outside: &mut OutsideTx,
	store: &Store,
	actor: Actor,
	query: ListSupersessionsQuery,
) -> Result<SupersessionListResponse> {
	let person = require_person_actor(actor)?;
	Access::scoped(outside, store, &person, async |access| {
		require_person(access)?;
		let tenant = access.identity.tenant.clone();
		let rows = {
			let tx = access.tx.native_mut();
			MemoryFactSupersession::objects()
				.filter(MemoryFactSupersession::field_tenant().eq(&tenant))
				.order_by(&["created_at", "id"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
		};
		let mut gate = ScopeGate::new(store, false);
		let mut out = Vec::new();
		for row in rows {
			if (!query.include_undone && row.undone_at.is_some())
				|| (!query.include_shadow && row.shadow)
			{
				continue;
			}
			if !gate
				.allows(
					access,
					&row.scope_kind,
					row.node.as_deref(),
					row.owner_kind.as_deref(),
					row.owner_id.as_deref(),
				)
				.await?
			{
				continue;
			}
			out.push(SupersessionView {
				id: row.id,
				scope_kind: row.scope_kind,
				node: row.node,
				winner_fact_id: row.winner_fact_id,
				winner_document_id: row.winner_document_id,
				winner_topic: row.winner_topic,
				loser_fact_id: row.loser_fact_id,
				loser_document_id: row.loser_document_id,
				loser_topic: row.loser_topic,
				verdict_kind: row.verdict_kind,
				reason_code: row.reason_code,
				stage: row.stage,
				confidence_millionths: row.confidence_millionths,
				shadow: row.shadow,
				undone_at: row.undone_at,
				undone_by: row.undone_by,
				created_at: row.created_at,
			});
		}
		Ok(SupersessionListResponse { supersessions: out })
	})
	.await
}

pub(crate) async fn undo_supersession(
	outside: &mut OutsideTx,
	store: &Store,
	actor: Actor,
	supersession_id: Uuid,
) -> Result<UndoSupersessionResponse> {
	let person = require_person_actor(actor)?;
	let tenant = person.tenant.clone();
	let (sup, pin) = Access::scoped(outside, store, &person, async |access| {
		require_person(access)?;
		let existing = {
			let tx = access.tx.native_mut();
			MemoryFactSupersession::objects()
				.filter(MemoryFactSupersession::field_tenant().eq(&tenant))
				.filter(MemoryFactSupersession::field_id().eq(supersession_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("memory fact supersession not found".into()))?
		};
		let mut gate = ScopeGate::new(store, true);
		if !gate
			.allows(
				access,
				&existing.scope_kind,
				existing.node.as_deref(),
				existing.owner_kind.as_deref(),
				existing.owner_id.as_deref(),
			)
			.await?
		{
			return Err(DENIED);
		}
		let tx = access.tx.native_mut();
		reconciliation_store::undo_supersession(tx, &tenant, supersession_id, &person.subject).await
	})
	.await?;
	let rebuilt_topics = rebuild_topics(outside, store, &tenant).await;
	Ok(UndoSupersessionResponse {
		supersession_id: sup.id,
		pin_id: pin.id,
		pinned_fact_id: pin.fact_id,
		undone_at: sup.undone_at.unwrap_or_else(Utc::now),
		rebuilt_topics,
	})
}

pub(crate) async fn clear_undo_pin(
	outside: &mut OutsideTx,
	store: &Store,
	actor: Actor,
	pin_id: Uuid,
) -> Result<ClearPinResponse> {
	let person = require_person_actor(actor)?;
	let tenant = person.tenant.clone();
	let pin = Access::scoped(outside, store, &person, async |access| {
		require_person(access)?;
		let existing = {
			let tx = access.tx.native_mut();
			MemoryFactUndoPin::objects()
				.filter(MemoryFactUndoPin::field_tenant().eq(&tenant))
				.filter(MemoryFactUndoPin::field_id().eq(pin_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("memory fact undo pin not found".into()))?
		};
		let mut gate = ScopeGate::new(store, true);
		if !gate
			.allows(
				access,
				&existing.scope_kind,
				existing.node.as_deref(),
				existing.owner_kind.as_deref(),
				existing.owner_id.as_deref(),
			)
			.await?
		{
			return Err(DENIED);
		}
		let tx = access.tx.native_mut();
		reconciliation_store::clear_undo_pin(tx, &tenant, pin_id).await
	})
	.await?;
	Ok(ClearPinResponse {
		pin_id: pin.id,
		fact_id: pin.fact_id,
		cleared_at: pin.cleared_at.unwrap_or_else(Utc::now),
	})
}

pub(crate) async fn list_counter_evidence(
	outside: &mut OutsideTx,
	store: &Store,
	actor: Actor,
	query: ListCounterEvidenceQuery,
) -> Result<CounterEvidenceListResponse> {
	let person = require_person_actor(actor)?;
	Access::scoped(outside, store, &person, async |access| {
		require_person(access)?;
		let tenant = access.identity.tenant.clone();
		let rows = {
			let tx = access.tx.native_mut();
			MemoryVerifiedCounterEvidence::objects()
				.filter(MemoryVerifiedCounterEvidence::field_tenant().eq(&tenant))
				.order_by(&["created_at", "id"])
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
		};
		let mut gate = ScopeGate::new(store, false);
		let mut out = Vec::new();
		for row in rows {
			if (!query.include_acknowledged && row.acknowledged_at.is_some())
				|| (!query.include_shadow && row.shadow)
			{
				continue;
			}
			let doc = {
				let tx = access.tx.native_mut();
				MemoryDocument::objects()
					.filter(MemoryDocument::field_tenant().eq(&tenant))
					.filter(MemoryDocument::field_id().eq(row.document_id))
					.all_with_executor(&mut **tx)
					.await
					.map_err(FrameworkError::from)?
					.pop()
			};
			let Some(doc) = doc else {
				continue;
			};
			if !gate
				.allows(
					access,
					&doc.scope_kind,
					doc.node.as_deref(),
					doc.owner_kind.as_deref(),
					doc.owner_id.as_deref(),
				)
				.await?
			{
				continue;
			}
			out.push(CounterEvidenceView {
				id: row.id,
				amendment_id: row.amendment_id,
				document_id: row.document_id,
				fact_id: row.fact_id,
				fact_document_id: row.fact_document_id,
				reason_code: row.reason_code,
				stage: row.stage,
				confidence_millionths: row.confidence_millionths,
				shadow: row.shadow,
				acknowledged_at: row.acknowledged_at,
				acknowledged_by: row.acknowledged_by,
				created_at: row.created_at,
			});
		}
		Ok(CounterEvidenceListResponse {
			counter_evidence: out,
		})
	})
	.await
}

pub(crate) async fn acknowledge_counter_evidence(
	outside: &mut OutsideTx,
	store: &Store,
	actor: Actor,
	id: Uuid,
) -> Result<AcknowledgeCounterEvidenceResponse> {
	let person = require_person_actor(actor)?;
	let tenant = person.tenant.clone();
	let row = Access::scoped(outside, store, &person, async |access| {
		require_person(access)?;
		let (existing, doc) = {
			let tx = access.tx.native_mut();
			let existing = MemoryVerifiedCounterEvidence::objects()
				.filter(MemoryVerifiedCounterEvidence::field_tenant().eq(&tenant))
				.filter(MemoryVerifiedCounterEvidence::field_id().eq(id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or_else(|| Error::NotFound("verified counter-evidence not found".into()))?;
			let doc = MemoryDocument::objects()
				.filter(MemoryDocument::field_tenant().eq(&tenant))
				.filter(MemoryDocument::field_id().eq(existing.document_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(FrameworkError::from)?
				.pop()
				.ok_or(DENIED)?;
			(existing, doc)
		};
		let mut gate = ScopeGate::new(store, true);
		if !gate
			.allows(
				access,
				&doc.scope_kind,
				doc.node.as_deref(),
				doc.owner_kind.as_deref(),
				doc.owner_id.as_deref(),
			)
			.await?
		{
			return Err(DENIED);
		}
		let tx = access.tx.native_mut();
		reconciliation_store::acknowledge_counter_evidence(
			tx,
			&tenant,
			existing.id,
			&person.subject,
		)
		.await
	})
	.await?;
	let rebuilt_topics = rebuild_topics(outside, store, &tenant).await;
	Ok(AcknowledgeCounterEvidenceResponse {
		id: row.id,
		acknowledged_at: row.acknowledged_at.unwrap_or_else(Utc::now),
		rebuilt_topics,
	})
}

#[cfg(test)]
mod tests;
