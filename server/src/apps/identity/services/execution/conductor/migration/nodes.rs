//! Server-side durable multi-Node Topology Migration readiness, commit/abort
//! and re-read protocol (ADR 0213).
//!
//! All peer requests require an authenticated Node (`Acting::Node` on `Admitted`
//! from `InboundCall`). Admissions, delegation grants, human confirmation, cost
//! boundaries and settled/stopped execution state are always read from local
//! host database state, never from caller JSON.

use super::super::{Access, journal};
use crate::apps::execution::models::subnode_journal::{Append, batch};
use crate::apps::identity::repositories::{budgets, node_registrations as registrations};
use crate::apps::identity::services::execution::required_access_for_run;
use crate::apps::identity::services::peer;
use crate::authorization::Authorization;
use crate::database::native;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::federation::inbound::{Acting, Admitted};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::Run;
use aidash_domain::budgets::Gate;
use aidash_domain::coordination::migration::MigrationRefusal;
use aidash_domain::federation::{execution::node_handoff::NodeHandoff, route::Sender};
use aidash_domain::nodes::{DeploymentId, NodeAddress, NodeName};
use aidash_domain::topology::{
	self, Participant, Topology, journal as domain_journal,
	migration::{Plan, nodes as domain},
};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Federation paths (relative to `/federation/v0.1`).
pub(crate) const PREPARE_PATH: &str = "/scoped/execution/topology-migrations/prepare";
pub(crate) const APPLY_PATH: &str = "/scoped/execution/topology-migrations/apply";
pub(crate) const REREAD_PATH: &str = "/scoped/execution/topology-migrations/outcome";

const COORD_KEY_PREFIX: &str = "node-mig-start:";
const PART_KEY_PREFIX: &str = "node-mig-part-prep:";

async fn load_journal_state(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
) -> Result<(
	crate::apps::execution::models::subnode_journal::Stream,
	domain_journal::State,
)> {
	let stream = journal::stream(tx, subnode).await?;
	let rows = stream.rows(tx).await?;
	let events = stream.decode(rows)?;
	let state = domain_journal::fold(&events)
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why}")))?;
	Ok((stream, state))
}

/// Append a host-authored `Change::NodeMigration` event (`sender_task` is always
/// `None`; worker-attributed migration events are rejected by the journal).
async fn append_event(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	dedup_key: String,
	event: domain::Event,
) -> Result<domain_journal::State> {
	let (stream, mut state) = load_journal_state(tx, subnode).await?;
	let seq = state.sequence;
	let command = domain_journal::Command {
		expected_sequence: seq,
		sender_task: None,
		cause: (seq > 0).then_some(seq),
		dedup_key,
		trace_id: stream.card,
		at: Utc::now(),
		change: domain_journal::Change::NodeMigration(Box::new(event)),
	};
	// The Journal persists refusals too. A durable receipt alone cannot
	// authorize a Node commitment, even on an idempotent retry.
	let receipt = stream.append(tx, command, None).await?;
	let (Append::Written(recorded, _, _) | Append::Replay(recorded)) = &receipt;
	if recorded.sender_task.is_some()
		|| !matches!(recorded.change, domain_journal::Change::NodeMigration(_))
	{
		return Err(Error::Conflict(
			"The Journal did not accept the Node migration.".into(),
		));
	}
	if let Append::Written(written, _, _) = receipt {
		state.apply(&written).map_err(|why| {
			Error::Internal(format!("Invalid committed Node migration event: {why}"))
		})?;
	}
	Ok(state)
}

async fn peer_registration_allows(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	tenant: &str,
	local_node: &str,
	remote: &NodeAddress,
) -> Result<bool> {
	if let Some(reg) = registrations::get(tx, tenant, local_node, remote).await? {
		return Ok(reg.enabled && reg.atomic_transactions);
	}
	Ok(&remote.deployment == deployment
		&& registrations::name_tenant(tx, remote.node.as_str())
			.await?
			.as_deref()
			== Some(tenant))
}

async fn resolve_migration_subnode(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	key_prefix: &str,
	migration_id: &str,
) -> Result<Uuid> {
	let dedup_key = format!("{key_prefix}{migration_id}");
	let rows: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column((Alias::new("e"), Alias::new("subnode")))
			.from_as(Alias::new("subnode_journal_events"), Alias::new("e"))
			.inner_join(
				Alias::new("threads"),
				Expr::col((Alias::new("threads"), Alias::new("id")))
					.equals((Alias::new("e"), Alias::new("subnode"))),
			)
			.and_where(
				Expr::col((Alias::new("threads"), Alias::new("tenant"))).eq(Expr::value(tenant)),
			)
			.and_where(
				Expr::col((Alias::new("threads"), Alias::new("node")))
					.eq(Expr::value(receiver_node)),
			)
			.and_where(Expr::col((Alias::new("threads"), Alias::new("deleted_at"))).is_null())
			.and_where(
				Expr::col((Alias::new("e"), Alias::new("dedup_key"))).eq(Expr::value(dedup_key)),
			)
			.distinct()
			.limit(2)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	match rows.as_slice() {
		[subnode] => Ok(*subnode),
		[] => Err(Error::NotFound("Multi-Node migration".into())),
		_ => Err(Error::Conflict(
			"Ambiguous multi-Node migration id on this Node.".into(),
		)),
	}
}

async fn ensure_unique_migration_subnode(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	subnode: Uuid,
	key_prefix: &str,
	migration_id: &str,
) -> Result<()> {
	match resolve_migration_subnode(tx, tenant, node, key_prefix, migration_id).await {
		Ok(existing) if existing == subnode => Ok(()),
		Ok(_) => Err(Error::Conflict(
			"Migration id already belongs to another Subnode on this Node.".into(),
		)),
		Err(Error::NotFound(_)) => Ok(()),
		Err(other) => Err(other),
	}
}

struct AdmittedSubnode {
	subnode: Uuid,
	admission_id: Uuid,
	admission_cancelled: bool,
}

fn admits_conductor_handoff(
	description: &Value,
	sender: &NodeAddress,
	receiver: &NodeAddress,
) -> bool {
	let Some(route) = description
		.get("node_handoff")
		.and_then(|route| serde_json::from_value::<NodeHandoff>(route.clone()).ok())
	else {
		return false;
	};
	route.agent.is_none() && route.validate(sender, receiver, Some(&route.goal)).is_ok()
}

/// Fail closed unless the inbound host presents `Acting::Node` paired with an
/// existing `authorization_remote_admissions` row (locked `FOR SHARE`), a
/// Conductor Sub-Card handoff (no pinned `agent`), an exact singleton
/// `stop_tasks == {home_task_id}`, and a matching local `threads` row.
async fn resolve_admitted_subnode(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	sender: &NodeAddress,
	req: &domain::PrepareRequest,
) -> Result<AdmittedSubnode> {
	let (Some(grant_id), Some(task_id)) = (req.grant_id, req.task_id) else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	};
	if req.share.stop_tasks.len() != 1 || !req.share.stop_tasks.contains(&task_id) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let admission: Option<(Uuid, bool, Value)> =
		crate::database::lock_order::queries::query_optional_columns(
			&mut *tx,
			crate::database::lock_order::LockResource::AuthorizationRemoteAdmissions,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.columns(["id", "cancelled", "description"].map(Alias::new))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("node").eq(Expr::value(receiver_node)))
				.and_where(Expr::col("source_node").eq(Expr::value(sender.to_string())))
				.and_where(Expr::col("grant_id").eq(Expr::value(grant_id)))
				.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
				.order_by(Alias::new("created_at"), Order::Desc)
				.limit(1)
				.to_owned(),
			&["id", "cancelled", "description"],
		)
		.await?;
	let Some((admission_id, admission_cancelled, description)) = admission else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	};
	if !admits_conductor_handoff(&description, sender, &req.participant) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let local_thread: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("node").eq(Expr::value(receiver_node)))
			.and_where(Expr::col("incoming_admission").eq(Expr::value(admission_id)))
			.and_where(Expr::col("deleted_at").is_null())
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let subnode = local_thread.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if req.subnode.is_some_and(|explicit| explicit != subnode) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(AdmittedSubnode {
		subnode,
		admission_id,
		admission_cancelled,
	})
}

#[derive(Clone, Debug)]
struct ExecutionRow {
	id: Uuid,
	phase: String,
	control: String,
	control_source: String,
	lease_owner: Option<Uuid>,
}

async fn locked_participant_executions(
	tx: &mut dyn TransactionExecutor,
	local_thread: Uuid,
	admission_id: Uuid,
) -> Result<Vec<ExecutionRow>> {
	let raw_rows = crate::database::lock_order::query_all(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Share,
		None,
		Query::select()
			.columns(["id", "phase", "control", "control_source", "lease_owner"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col("thread_id")
					.eq(Expr::value(local_thread))
					.or(Expr::col("thread_id").in_subquery(
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("threads"))
							.and_where(Expr::col("card_thread_id").eq(Expr::value(local_thread)))
							.to_owned(),
					))
					.or(Expr::col("id").eq(Expr::value(admission_id))),
			)
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		None,
		Some("id"),
	)
	.await?;
	let rows: Vec<(Uuid, String, String, String, Option<Uuid>)> = raw_rows
		.iter()
		.map(|row| {
			Ok((
				row.try_get("id")?,
				row.try_get("phase")?,
				row.try_get("control")?,
				row.try_get("control_source")?,
				row.try_get("lease_owner")?,
			))
		})
		.collect::<Result<_>>()?;
	Ok(rows
		.into_iter()
		.map(
			|(id, phase, control, control_source, lease_owner)| ExecutionRow {
				id,
				phase,
				control,
				control_source,
				lease_owner,
			},
		)
		.collect())
}

/// Restrict coordination to verified, already-stopped delegated work.
///
/// `ParticipantRecord::is_piece_paused` has no runtime worker fence, so live
/// or uncancelled executions must fail readiness until leases drain and either
/// runs are terminal or the admission and its runs are cancelled.
async fn check_participant_work_settled(
	tx: &mut dyn TransactionExecutor,
	local_thread: Uuid,
	admission_id: Uuid,
	admission_cancelled: bool,
	executions: &[ExecutionRow],
) -> Result<bool> {
	let pending_stop = super::super::journal::read(tx, local_thread)
		.await?
		.is_some_and(|saved| {
			saved
				.state
				.ends_unconfirmed
				.iter()
				.any(|end| end.kind == domain_journal::EndKind::Node)
		});
	if pending_stop {
		return Ok(false);
	}
	if executions.iter().any(|row| row.lease_owner.is_some()) {
		return Ok(false);
	}
	let root = executions.iter().find(|row| row.id == admission_id);
	let root_terminal_or_cancelled = match root {
		Some(row) => {
			matches!(row.phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
				|| (row.control == "CANCELLED" && admission_cancelled)
		}
		None => admission_cancelled,
	};
	if !root_terminal_or_cancelled {
		return Ok(false);
	}
	Ok(executions.iter().all(|row| {
		matches!(row.phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
			|| row.control == "CANCELLED"
	}))
}

async fn check_participant_local_stop(
	tx: &mut dyn TransactionExecutor,
	state: &domain_journal::State,
	local_thread: Uuid,
	executions: &[ExecutionRow],
) -> Result<bool> {
	if state.stopped.is_some() {
		return Ok(true);
	}
	// The Thread's `archived_at` and `deleted_at`.
	type ThreadFlags = (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>);
	let thread_flags: Option<ThreadFlags> = native::query_as(
		&Query::select()
			.columns(["archived_at", "deleted_at"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(local_thread)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["archived_at", "deleted_at"])
	.fetch_optional(&mut *tx)
	.await?;
	if !matches!(thread_flags, Some((None, None))) {
		return Ok(true);
	}
	Ok(executions
		.iter()
		.any(|row| row.control == "PAUSED" || row.control_source == "deployment_administrator"))
}

async fn check_local_confirmation(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	migration_id: &str,
	plan_digest: &str,
) -> Result<bool> {
	let confirmed: Option<Uuid> = native::query_scalar(
		&crate::apps::execution::models::event_records::readable(tx)
			.await?
			.column(Alias::new("id"))
			.and_where(Expr::col("thread_id").eq(Expr::value(subnode)))
			.and_where(Expr::col("kind").eq("topology.migration_confirmed"))
			.and_where(Expr::cust("data ->> 'migration_id'").eq(migration_id))
			.and_where(Expr::cust("data ->> 'plan_digest'").eq(plan_digest))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(confirmed.is_some())
}

async fn check_cost_boundary(
	tx: &mut dyn TransactionExecutor,
	state: &domain_journal::State,
	executions: &[ExecutionRow],
) -> Result<bool> {
	let now = Utc::now();
	for row in executions {
		let (gate, _) = budgets::gate(tx, row.id, now).await?;
		if !matches!(gate, Gate::Open) {
			return Ok(false);
		}
	}
	if let Some(applied) = &state.topology {
		let (gate, _) = budgets::gate(tx, applied.conductor, now).await?;
		if !matches!(gate, Gate::Open) {
			return Ok(false);
		}
	}
	Ok(true)
}

/// Open durable multi-Node coordination on the requesting Node.
pub(crate) async fn start_coordination_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	local_node: &str,
	subnode: Uuid,
	start: domain::CoordinationStart,
) -> Result<domain::CoordinatorRecord> {
	ensure_unique_migration_subnode(
		tx,
		tenant,
		local_node,
		subnode,
		COORD_KEY_PREFIX,
		&start.migration_id,
	)
	.await?;
	let record = domain::CoordinatorRecord::new(start, Utc::now())
		.map_err(|words| Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused()))?;
	let key = format!("{COORD_KEY_PREFIX}{}", record.migration_id);
	let state = append_event(
		tx,
		subnode,
		key,
		domain::Event::CoordinationStarted(record.clone()),
	)
	.await?;
	state
		.node_migrations
		.coordinator
		.get(&record.migration_id)
		.cloned()
		.ok_or_else(|| Error::Internal("Missing persisted coordinator migration record.".into()))
}

/// Durably record readiness reported by an affected Node.
pub(crate) async fn record_migration_readiness_in(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	migration_id: &str,
	participant: &NodeAddress,
	plan_digest: &str,
	readiness: domain::NodeReadiness,
) -> Result<domain::CoordinatorRecord> {
	let (_, state) = load_journal_state(tx, subnode).await?;
	let mut record = state
		.node_migrations
		.coordinator
		.get(migration_id)
		.cloned()
		.ok_or_else(|| Error::NotFound("Multi-Node migration".into()))?;
	record
		.record_readiness(participant, plan_digest, readiness.clone())
		.map_err(Error::Conflict)?;
	let dedup_key = format!("node-mig-ready:{migration_id}:{participant}");
	let next = append_event(
		tx,
		subnode,
		dedup_key,
		domain::Event::NodeReadinessRecorded {
			migration_id: migration_id.to_owned(),
			node: participant.clone(),
			readiness,
		},
	)
	.await?;
	next.node_migrations
		.coordinator
		.get(migration_id)
		.cloned()
		.ok_or_else(|| Error::Internal("Missing updated coordinator migration record.".into()))
}

/// Durably record the single commit or abort decision on the requesting Node.
pub(crate) async fn finalize_coordination_in(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	migration_id: &str,
	final_checks_passed: bool,
	abort_reason: Option<&str>,
) -> Result<domain::CoordinatorRecord> {
	let (_, state) = load_journal_state(tx, subnode).await?;
	let mut record = state
		.node_migrations
		.coordinator
		.get(migration_id)
		.cloned()
		.ok_or_else(|| Error::NotFound("Multi-Node migration".into()))?;
	let stop_tasks: Vec<Uuid> = record
		.shares
		.values()
		.flat_map(|share| share.stop_tasks.iter().copied())
		.collect();
	let stops_pending = stop_tasks
		.iter()
		.any(|task| state.has_unconfirmed_node_stop(*task));
	let effective_checks = final_checks_passed && state.stopped.is_none() && !stops_pending;
	let now = Utc::now();
	let result = if let Some(reason) = abort_reason {
		record.abort(reason, now)
	} else {
		record.commit(effective_checks, now)
	};
	let dedup_key = format!("node-mig-decision:{migration_id}");
	let event = domain::Event::DecisionRecorded {
		migration_id: migration_id.to_owned(),
		decision: record.decision.clone(),
		final_checks_passed: record.final_checks_passed,
	};
	if matches!(
		record.decision,
		domain::CoordinatorDecision::Committed { .. } | domain::CoordinatorDecision::Aborted { .. }
	) {
		let next = append_event(tx, subnode, dedup_key, event).await?;
		let persisted = next
			.node_migrations
			.coordinator
			.get(migration_id)
			.cloned()
			.ok_or_else(|| Error::Internal("Missing finalized migration record.".into()))?;
		result.map_err(Error::Conflict)?;
		return Ok(persisted);
	}
	result.map_err(Error::Conflict)?;
	Ok(record)
}

/// Authenticated coordinator prepare endpoint into a participating Node.
pub(crate) async fn handle_prepare(
	f: Federation,
	admitted: Admitted,
	req: domain::PrepareRequest,
) -> Result<domain::PrepareResponse> {
	if !matches!(admitted.acting, Acting::Node)
		|| admitted.receiver != req.participant
		|| admitted.sender != req.coordinator
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
				Authorization::load_with_mode(&mut *tx, admitted.tenant.as_str(), true).await?;
				crate::transactions::gate::read_in(&mut *tx).await?;
				if !peer_registration_allows(
					&mut **tx,
					&f.config.deployment,
					admitted.tenant.as_str(),
					admitted.receiver.node.as_str(),
					&admitted.sender,
				)
				.await?
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				prepare_participant_in(
					&mut **tx,
					admitted.tenant.as_str(),
					admitted.receiver.node.as_str(),
					&admitted.sender,
					&req,
				)
				.await
			})
			.await
		},
	))
	.await
}

pub(crate) async fn prepare_participant_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	authenticated_sender: &NodeAddress,
	req: &domain::PrepareRequest,
) -> Result<domain::PrepareResponse> {
	let bound =
		resolve_admitted_subnode(tx, tenant, receiver_node, authenticated_sender, req).await?;
	ensure_unique_migration_subnode(
		tx,
		tenant,
		receiver_node,
		bound.subnode,
		PART_KEY_PREFIX,
		&req.migration_id,
	)
	.await?;
	let (_, state) = load_journal_state(tx, bound.subnode).await?;
	let existing = state.node_migrations.participant.get(&req.migration_id);
	let executions = locked_participant_executions(tx, bound.subnode, bound.admission_id).await?;
	let locally_stopped_or_revoked =
		check_participant_local_stop(tx, &state, bound.subnode, &executions).await?;
	let work_settled = check_participant_work_settled(
		tx,
		bound.subnode,
		bound.admission_id,
		bound.admission_cancelled,
		&executions,
	)
	.await?;
	let confirmed = if req.share.requires_confirmation {
		check_local_confirmation(tx, bound.subnode, &req.migration_id, &req.plan_digest).await?
	} else {
		true
	};
	let within_cost_boundary = check_cost_boundary(tx, &state, &executions).await?;

	let governance = domain::LocalGovernance {
		authorized: true,
		confirmed,
		within_cost_boundary,
		locally_stopped_or_revoked,
		work_settled,
		premise_valid: true,
	};
	let (record, readiness) = domain::ParticipantRecord::prepare(
		existing,
		authenticated_sender,
		req,
		governance,
		Utc::now(),
	)
	.map_err(Error::Conflict)?;

	if existing.is_none() {
		let dedup_key = format!("{PART_KEY_PREFIX}{}", req.migration_id);
		append_event(
			tx,
			bound.subnode,
			dedup_key,
			domain::Event::ParticipantRecorded(record),
		)
		.await?;
	}
	Ok(domain::PrepareResponse {
		migration_id: req.migration_id.clone(),
		participant: req.participant.clone(),
		plan_digest: req.plan_digest.clone(),
		readiness,
	})
}

/// Authenticated coordinator decision delivery onto a prepared participant Node.
pub(crate) async fn handle_apply_decision(
	f: Federation,
	admitted: Admitted,
	req: domain::ApplyDecisionRequest,
) -> Result<domain::ParticipantRecord> {
	if !matches!(admitted.acting, Acting::Node) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
				Authorization::load_with_mode(&mut *tx, admitted.tenant.as_str(), true).await?;
				crate::transactions::gate::read_in(&mut *tx).await?;
				if !peer_registration_allows(
					&mut **tx,
					&f.config.deployment,
					admitted.tenant.as_str(),
					admitted.receiver.node.as_str(),
					&admitted.sender,
				)
				.await?
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				let subnode = resolve_migration_subnode(
					&mut **tx,
					admitted.tenant.as_str(),
					admitted.receiver.node.as_str(),
					PART_KEY_PREFIX,
					&req.migration_id,
				)
				.await?;
				apply_participant_decision_in(
					&mut **tx,
					admitted.receiver.node.as_str(),
					&admitted.sender,
					subnode,
					&req,
				)
				.await
			})
			.await
		},
	))
	.await
}

pub(crate) async fn apply_participant_decision_in(
	tx: &mut dyn TransactionExecutor,
	receiver_node: &str,
	authenticated_sender: &NodeAddress,
	subnode: Uuid,
	req: &domain::ApplyDecisionRequest,
) -> Result<domain::ParticipantRecord> {
	let (_, state) = load_journal_state(tx, subnode).await?;
	let mut record = state
		.node_migrations
		.participant
		.get(&req.migration_id)
		.cloned()
		.ok_or_else(|| Error::NotFound("Participant migration preparation".into()))?;
	if record.participant.node.as_str() != receiver_node {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	if record.plan_digest != req.plan_digest {
		return Err(Error::Conflict(
			"Plan digest mismatch on participant decision.".into(),
		));
	}
	let admission_id: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("incoming_admission"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(subnode)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let executions = if let Some(admission) = admission_id {
		locked_participant_executions(tx, subnode, admission).await?
	} else {
		Vec::new()
	};
	let local_stopped = check_participant_local_stop(tx, &state, subnode, &executions).await?;
	let changed = record
		.apply_outcome(
			authenticated_sender,
			&req.outcome,
			local_stopped,
			Utc::now(),
		)
		.map_err(Error::Conflict)?;
	if changed {
		let dedup_key = format!("node-mig-part-outcome:{}", req.migration_id);
		append_event(
			tx,
			subnode,
			dedup_key,
			domain::Event::ParticipantOutcomeApplied {
				migration_id: req.migration_id.clone(),
				phase: record.phase.clone(),
			},
		)
		.await?;
	}
	Ok(record)
}

/// Authenticated participant re-read against the coordinator Node.
pub(crate) async fn handle_reread(
	f: Federation,
	admitted: Admitted,
	req: domain::RereadRequest,
) -> Result<domain::RereadResponse> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		handle_reread_with(outside, f, admitted, req).await
	}))
	.await
}

async fn handle_reread_with(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	req: domain::RereadRequest,
) -> Result<domain::RereadResponse> {
	if !matches!(admitted.acting, Acting::Node) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	f.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			Authorization::load_with_mode(&mut *tx, admitted.tenant.as_str(), true).await?;
			crate::transactions::gate::read_in(&mut *tx).await?;
			if !peer_registration_allows(
				&mut **tx,
				&f.config.deployment,
				admitted.tenant.as_str(),
				admitted.receiver.node.as_str(),
				&admitted.sender,
			)
			.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let subnode = resolve_migration_subnode(
				&mut **tx,
				admitted.tenant.as_str(),
				admitted.receiver.node.as_str(),
				COORD_KEY_PREFIX,
				&req.migration_id,
			)
			.await?;
			let (_, state) = load_journal_state(&mut **tx, subnode).await?;
			let record = state
				.node_migrations
				.coordinator
				.get(&req.migration_id)
				.ok_or_else(|| Error::NotFound("Multi-Node migration".into()))?;
			let outcome = record
				.reread(&admitted.sender, &req.plan_digest)
				.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope))?;
			Ok(domain::RereadResponse {
				migration_id: req.migration_id,
				plan_digest: req.plan_digest,
				outcome,
			})
		})
		.await
}

/// A prepared participant may miss the post-commit delivery. Read only
/// unresolved preparations, including on a restarted server. A pending
/// decision or a transport failure leaves the preparation unchanged.
pub(in super::super) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
) -> Result<()> {
	use reinhardt::query::{IntoIden, SimpleExpr};
	let field = |path: &[&str]| {
		let mut args = vec![Expr::col(("prep", "event")).into()];
		args.extend(
			["change", "node_migration"]
				.into_iter()
				.chain(path.iter().copied())
				.map(|part| SimpleExpr::from(Expr::value(part.to_owned()))),
		);
		SimpleExpr::FunctionCall("jsonb_extract_path_text".into_iden(), args)
	};
	let outcome = SimpleExpr::FunctionCall(
		"concat".into_iden(),
		vec![
			Expr::value("node-mig-part-outcome:").into(),
			field(&["migration_id"]),
		],
	);
	let settled = Query::select()
		.expr(Expr::value(1))
		.from_as(Alias::new("subnode_journal_events"), Alias::new("done"))
		.and_where(Expr::col(("done", "subnode")).equals(("prep", "subnode")))
		.and_where(Expr::col(("done", "dedup_key")).eq(outcome))
		.to_owned();
	let rows: Vec<(Uuid, String, String, String)> = native::query_as(
			&Query::select()
				.column(("prep","subnode")).column(("prep","tenant")).column(("prep","node"))
				.expr_as(field(&["migration_id"]),Alias::new("migration_id"))
				.from_as(Alias::new("subnode_journal_events"), Alias::new("prep"))
	            .inner_join(Alias::new("threads"),Expr::col(("threads","id")).equals(("prep","subnode")))
	            .and_where(Expr::col(("threads","deleted_at")).is_null())
	            .and_where(Expr::col(("threads","archived_at")).is_null())
				.and_where(Expr::col(("prep","dedup_key")).like(format!("{PART_KEY_PREFIX}%")))
				.and_where(field(&["phase","phase"]).eq("prepared"))
				.and_where(Expr::exists(settled).not())
				// Rotate a bounded set so an unreachable coordinator cannot starve others.
				.order_by_expr(SimpleExpr::FunctionCall("random".into_iden(),vec![]),Order::Asc)
				.limit(4)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["subnode", "tenant", "node", "migration_id"])
		.fetch_all(f.store.pool.in_scope_with(outside, scope))
		.await?;
	for (subnode, tenant, node, id) in rows {
		let Ok(local) = NodeName::parse(&node) else {
			tracing::warn!(%subnode,"Invalid Node in pending migration");
			continue;
		};
		if let Err(error) = reread_from_coordinator(outside, f, &tenant, &local, subnode, &id).await
		{
			tracing::warn!(%subnode, %error, "Node migration decision remains pending");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}

/// Participant recovery helper: re-read the durable decision from the
/// authenticated coordinator Node over Federation and apply it locally.
/// Never holds a database transaction open across the network call.
pub(crate) async fn reread_from_coordinator(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	local_node: &NodeName,
	subnode: Uuid,
	migration_id: &str,
) -> Result<domain::ParticipantRecord> {
	let scope = TenancyScope::tenant(tenant)?;
	let (coordinator, plan_digest) = f
		.store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			Authorization::load_with_mode(&mut *tx, tenant, true).await?;
			crate::transactions::gate::read_in(&mut *tx).await?;
			let (_, state) = load_journal_state(&mut **tx, subnode).await?;
			let record = state
				.node_migrations
				.participant
				.get(migration_id)
				.ok_or_else(|| Error::NotFound("Participant migration preparation".into()))?;
			if record.participant != f.config.deployment.node(local_node.clone())
				|| !peer_registration_allows(
					&mut **tx,
					&f.config.deployment,
					tenant,
					local_node.as_str(),
					&record.coordinator,
				)
				.await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			Ok((record.coordinator.clone(), record.plan_digest.clone()))
		})
		.await?;

	let sender = Sender {
		node: Some(local_node.clone()),
		subject: None,
		..peer::node_sender(tenant)?
	};
	let reply: domain::RereadResponse = peer::authority_request(
		f,
		&sender,
		&coordinator.to_string(),
		REREAD_PATH,
		&serde_json::to_value(domain::RereadRequest {
			migration_id: migration_id.to_owned(),
			plan_digest: plan_digest.clone(),
		})?,
	)
	.await?;
	if reply.migration_id != migration_id || reply.plan_digest != plan_digest {
		return Err(Error::Conflict(
			"Coordinator re-read returned mismatched migration.".into(),
		));
	}

	batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
		Authorization::load_with_mode(&mut *tx, tenant, true).await?;
		crate::transactions::gate::read_in(&mut *tx).await?;
		apply_participant_decision_in(
			&mut **tx,
			local_node.as_str(),
			&coordinator,
			subnode,
			&domain::ApplyDecisionRequest {
				migration_id: reply.migration_id.clone(),
				plan_digest: reply.plan_digest.clone(),
				outcome: reply.outcome.clone(),
			},
		)
		.await
	})
	.await
}

struct NodeSeatTarget {
	node: NodeAddress,
	task_id: Uuid,
	grant_id: Uuid,
	pieces: BTreeSet<String>,
}

/// Retain only host-derived identifiers while the tool transaction runs.
pub(in super::super) struct Coordination {
	tenant: String,
	migration_id: String,
}

#[allow(
	clippy::too_many_arguments,
	reason = "the transaction, scope, journal state and Topology are independent inputs"
)]
async fn resolve_affected_node_targets(
	tx: &mut dyn TransactionExecutor,
	deployment: Option<&DeploymentId>,
	tenant: &str,
	local_node: &str,
	state: &domain_journal::State,
	doc: &Topology,
	input: &Value,
) -> Result<(Vec<NodeSeatTarget>, Vec<Uuid>)> {
	let Some(applied) = &state.topology else {
		return Ok((Vec::new(), Vec::new()));
	};
	let pieces = state.work.pieces();
	let mut affected = BTreeSet::new();
	if !input["migration"].is_null() {
		let plan: Plan = serde_json::from_value(input["migration"].clone()).map_err(|err| {
			Error::ToolRefused(
				MigrationRefusal::Unreadable {
					words: err.to_string(),
				}
				.refused(),
			)
		})?;
		let resolved = plan.resolve(&pieces).map_err(|words| {
			Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
		})?;
		for src in resolved.selected(&pieces) {
			affected.insert(src.holder);
		}
	}
	for seat in &applied.document.participants {
		let Participant::Node {
			id,
			node,
			agent,
			why,
			..
		} = seat
		else {
			continue;
		};
		let retained = doc.participants.iter().any(|next| {
			matches!(
				next,
				Participant::Node {
					id: n_id,
					node: n_node,
					agent: n_agent,
					why: n_why,
					..
				} if n_id == id && n_node == node && n_agent == agent && n_why == why
			)
		});
		let fresh_unfinished = input["from"] == "fresh" && state.work.unfinished(id);
		if !retained || fresh_unfinished {
			affected.insert(id.clone());
		}
	}

	let mut targets = Vec::new();
	let mut stop_tasks = Vec::new();
	for seat in &applied.document.participants {
		let Participant::Node {
			id, node, agent, ..
		} = seat
		else {
			continue;
		};
		if !affected.contains(id) {
			continue;
		}
		if agent.is_some() {
			return Err(Error::ToolRefused(
				MigrationRefusal::PinnedAgent { words: id.clone() }.refused(),
			));
		}
		// Node seats bind delegated Tasks through NodeBound. They do
		// not own an Agent member Run in the coordinator's journal.
		let addr = NodeAddress::parse(node)?;
		for task in state.migration_tasks(id) {
			let grant: Option<(Uuid, bool)> = native::query_as(
				&Query::select()
					.columns(["id", "revoked"].map(Alias::new))
					.from(Alias::new("authorization_remote_grants"))
					.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
					.and_where(Expr::col("node").eq(Expr::value(local_node)))
					.and_where(Expr::col("node_id").eq(Expr::value(addr.to_string())))
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.order_by(Alias::new("expires_at"), Order::Desc)
					.order_by(Alias::new("id"), Order::Desc)
					.limit(1)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["id", "revoked"])
			.fetch_optional(&mut *tx)
			.await?;
			let Some((grant_id, revoked)) = grant else {
				return Err(Error::ToolRefused(
					MigrationRefusal::GrantPending { words: id.clone() }.refused(),
				));
			};

			if state.has_unconfirmed_node_stop(task) {
				return Err(Error::ToolRefused(
					MigrationRefusal::NodeStopPending { words: id.clone() }.refused(),
				));
			}
			let task_status: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("status"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("id").eq(Expr::value(task)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			let task_terminal = matches!(
				task_status.as_deref(),
				Some("COMPLETED" | "CANCELLED" | "ABANDONED" | "FAILED")
			);
			let stop_confirmed = !state.node_tasks.contains_key(&task);
			if !stop_confirmed && !task_terminal && !revoked {
				stop_tasks.push(task);
			}
			if let Some(dep) = deployment
				&& !peer_registration_allows(tx, dep, tenant, local_node, &addr).await?
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let seat_pieces: BTreeSet<String> = pieces
				.iter()
				.filter(|piece| piece.holder == *id)
				.map(|piece| piece.id.clone())
				.collect();
			targets.push(NodeSeatTarget {
				node: addr.clone(),
				task_id: task,
				grant_id,
				pieces: seat_pieces,
			});
		}
	}
	Ok((targets, stop_tasks))
}

fn outcome_from_decision(decision: &domain::CoordinatorDecision) -> Option<domain::Outcome> {
	match decision {
		domain::CoordinatorDecision::Undecided => None,
		domain::CoordinatorDecision::Committed { decided_at } => Some(domain::Outcome::Committed {
			decided_at: *decided_at,
		}),
		domain::CoordinatorDecision::Aborted { reason, decided_at } => {
			Some(domain::Outcome::Aborted {
				reason: reason.clone(),
				decided_at: *decided_at,
			})
		}
	}
}

fn coordination_metadata(
	subnode: Uuid,
	revision: u64,
	doc: &Topology,
	input: &Value,
	targets: &[NodeSeatTarget],
) -> (String, String, bool) {
	let digest = crate::registry::digest(&json!({
		"from_revision": revision,
		"doc": doc,
		"migration": input["migration"],
	}));
	let base_id = input["migration"]["id"]
		.as_str()
		.map(str::to_owned)
		.unwrap_or_else(|| {
			format!(
				"host-{}",
				crate::registry::digest(&json!([subnode, revision, &digest]))
			)
		});
	let mut seen_nodes = BTreeSet::new();
	let has_duplicate = targets.iter().any(|t| !seen_nodes.insert(t.node.clone()));
	(digest, base_id, has_duplicate)
}

/// Collect readiness without holding the transaction that applies the
/// Topology. Only that transaction may commit the coordination decision.
pub(in super::super) fn coordinate_for_topology<'a>(
	outside: &'a mut aidash_application::OutsideTx,
	f: &'a Federation,
	run: &'a Run,
	op: &'a str,
	input: &'a Value,
) -> futures_util::future::BoxFuture<'a, Result<Option<Coordination>>> {
	Box::pin(coordinate_for_topology_inner(outside, f, run, op, input))
}

async fn coordinate_for_topology_inner(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &Run,
	op: &str,
	input: &Value,
) -> Result<Option<Coordination>> {
	if op != "topology_apply"
		|| input["migration"].is_null()
		|| !run.is_local(f.config.deployment.as_str())
	{
		return Ok(None);
	}
	let Some(id) = input["migration"]["id"].as_str() else {
		return Ok(None);
	};
	let mut access = required_access_for_run(outside, &f.store, &run.metadata(), true).await?;
	let tenant = access.identity.tenant.clone();
	let outcome = async {
		access.use_node(run.node.clone()).await?;
		let Some(mut saved) = super::super::saved(&mut access, run.thread_id).await? else {
			return Ok((None, false));
		};
		let state = &saved.state;
		if state.migrations.contains_key(id) {
			super::replay(&saved, input)?;
			return Ok((None, state.node_migrations.coordinator.contains_key(id)));
		}
		if input["revision"].as_u64() != Some(state.revision)
			|| !saved
				.document
				.participants
				.iter()
				.any(|p| matches!(p, Participant::Node { .. }))
		{
			return Ok((None, false));
		}
		let Ok(mut doc) = topology::decode(input["document"].as_str().unwrap_or("")) else {
			return Ok((None, false));
		};
		let (violations, _) =
			super::super::check(&mut access, &f.store, &mut doc, Some((f, run))).await?;
		if !violations.is_empty() {
			return Ok((None, false));
		}
		if topology::team::stale_reason(&saved.document, &doc).is_some() {
			return Ok((None, false));
		}
		let plan = super::parse(input)?.ok_or_else(|| {
			Error::Internal("a migration that is present parsed as absent".into())
		})?;
		if plan.mappings.iter().any(|m| m.select_holder.is_some()) {
			return Err(Error::ToolRefused(
				MigrationRefusal::NoExplicitWork.refused(),
			));
		}
		let plan = plan.resolve(&state.work.pieces()).map_err(|words| {
			Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
		})?;
		state.work.clone().migrate(&doc, &plan).map_err(|words| {
			Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused())
		})?;
		let (targets, stop_tasks) = resolve_affected_node_targets(
			&mut **access.tx,
			Some(&f.config.deployment),
			&tenant,
			run.node.as_str(),
			state,
			&doc,
			input,
		)
		.await?;
		if targets.is_empty() {
			return Ok((None, false));
		}
		// Enqueued stops roll back too if any check below fails.
		if !super::topology_requests::confirmed(&mut access, &run.metadata(), input).await? {
			return Err(Error::ToolRefused(
				MigrationRefusal::StopNotConfirmed.refused(),
			));
		}
		super::topology_requests::require_proposed_mappings(&mut access, &run.metadata(), input)
			.await?;
		let coordinator = f.config.deployment.node(run.node.clone());
		let (plan_digest, migration_id, duplicate) =
			coordination_metadata(run.thread_id, state.revision, &doc, input, &targets);
		if duplicate {
			return Err(Error::ToolRefused(
				MigrationRefusal::TwoDelegationsOneNode.refused(),
			));
		}
		let mut start = domain::CoordinationStart {
			migration_id: migration_id.clone(),
			coordinator: coordinator.clone(),
			from_revision: state.revision,
			plan_digest: plan_digest.clone(),
			shares: BTreeMap::new(),
		};
		let mut requests = BTreeMap::new();
		for target in targets {
			let dest = target.node.to_string();
			let resource = access.resource("node", &dest, json!({ "remote_node": dest }));
			access.require(&resource, "federation.execute").await?;
			let share = domain::NodeShare {
				pieces: target.pieces,
				stop_tasks: BTreeSet::from([target.task_id]),
				..Default::default()
			};
			start.shares.insert(target.node.clone(), share.clone());
			requests.insert(
				target.node.clone(),
				domain::PrepareRequest {
					migration_id: migration_id.clone(),
					coordinator: coordinator.clone(),
					participant: target.node,
					plan_digest: plan_digest.clone(),
					subnode: None,
					grant_id: Some(target.grant_id),
					task_id: Some(target.task_id),
					share,
				},
			);
		}
		if let Some(old) = state.node_migrations.coordinator.get(id)
			&& (old.plan_digest != plan_digest || old.shares != start.shares)
		{
			return Err(Error::Conflict(
				"Migration id already used with different work.".into(),
			));
		}
		let stops_enqueued = !stop_tasks.is_empty();
		for task in stop_tasks {
			saved
				.change_in(
					&f.store,
					&mut **access.tx,
					domain_journal::Change::NodeStopRequested { task },
					format!("node-stop-req:{task}"),
				)
				.await?;
		}
		Ok((Some((start, requests)), stops_enqueued))
	}
	.await;
	let (plan, pending) = access.finish(outcome).await?;
	let coordination = Coordination {
		tenant,
		migration_id: id.to_string(),
	};
	let Some((start, requests)) = plan else {
		return Ok(pending.then_some(coordination));
	};
	if pending {
		return Err(Error::ToolRefused(
			MigrationRefusal::NodeStopsUnsettled.refused(),
		));
	}
	let record = coordinate_migration(
		outside,
		f,
		&coordination.tenant,
		&run.node,
		run.id,
		run.thread_id,
		start,
		&requests,
	)
	.await?;
	if let domain::CoordinatorDecision::Aborted { reason, .. } = &record.decision {
		deliver_outcome(f, &coordination.tenant, &run.node, &record).await?;
		return Err(Error::ToolRefused(
			MigrationRefusal::CoordinationAborted {
				words: reason.clone(),
			}
			.refused(),
		));
	}
	Ok(Some(coordination))
}

/// Execute the idempotent two-phase coordinator state machine for a prepared
/// `CoordinationStart`. Holds no database transaction across Federation calls.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn coordinate_migration(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	local_node: &NodeName,
	run_id: Uuid,
	subnode: Uuid,
	start: domain::CoordinationStart,
	prepare_requests: &BTreeMap<NodeAddress, domain::PrepareRequest>,
) -> Result<domain::CoordinatorRecord> {
	let migration_id = start.migration_id.clone();
	let plan_digest = start.plan_digest.clone();
	let scope = TenancyScope::tenant(tenant)?;
	let initial = batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
		Authorization::load_with_mode(&mut *tx, tenant, true).await?;
		crate::transactions::gate::read_in(&mut *tx).await?;
		start_coordination_in(
			&mut **tx,
			tenant,
			local_node.as_str(),
			subnode,
			start.clone(),
		)
		.await
	})
	.await?;

	let sender = Sender {
		node: Some(local_node.clone()),
		subject: None,
		..peer::node_sender(tenant)?
	};

	let record = if initial.decision == domain::CoordinatorDecision::Undecided {
		let mut responses = Vec::new();
		let mut transport_abort: Option<String> = None;
		for (node, readiness) in &initial.readiness {
			if !matches!(readiness, domain::NodeReadiness::Pending) {
				continue;
			}
			let Some(req) = prepare_requests.get(node) else {
				transport_abort = Some(format!("Missing prepare payload for {node}."));
				break;
			};
			match peer::authority_request::<domain::PrepareResponse>(
				f,
				&sender,
				&node.to_string(),
				PREPARE_PATH,
				&serde_json::to_value(req)?,
			)
			.await
			{
				Ok(reply) => {
					if reply.migration_id != migration_id
						|| reply.participant != *node
						|| reply.plan_digest != plan_digest
					{
						transport_abort = Some(format!(
							"Participant {node} returned mismatched prepare reply."
						));
						break;
					}
					responses.push((node.clone(), reply.readiness));
				}
				Err(err) => {
					transport_abort = Some(err.to_string());
					break;
				}
			}
		}

		batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
			Authorization::load_with_mode(&mut *tx, tenant, true).await?;
			crate::transactions::gate::read_in(&mut *tx).await?;
			let mut latest = initial.clone();
			for (node, readiness) in &responses {
				latest = record_migration_readiness_in(
					&mut **tx,
					subnode,
					&migration_id,
					node,
					&plan_digest,
					readiness.clone(),
				)
				.await?;
			}
			if latest.decision != domain::CoordinatorDecision::Undecided {
				return Ok(latest);
			}
			let mut reason = transport_abort.clone();
			if reason.is_none() {
				let (gate, _) = budgets::gate(&mut **tx, run_id, Utc::now()).await?;
				if !matches!(gate, Gate::Open) {
					reason = Some("The Conductor budget is closed.".into());
				}
			}
			match reason {
				Some(reason) => {
					finalize_coordination_in(
						&mut **tx,
						subnode,
						&migration_id,
						false,
						Some(&reason),
					)
					.await
				}
				None => Ok(latest),
			}
		})
		.await?
	} else {
		initial
	};

	Ok(record)
}

async fn deliver_outcome(
	f: &Federation,
	tenant: &str,
	local_node: &NodeName,
	record: &domain::CoordinatorRecord,
) -> Result<()> {
	let sender = Sender {
		node: Some(local_node.clone()),
		subject: None,
		..peer::node_sender(tenant)?
	};
	if let Some(outcome) = outcome_from_decision(&record.decision) {
		let apply_req = serde_json::to_value(domain::ApplyDecisionRequest {
			migration_id: record.migration_id.clone(),
			plan_digest: record.plan_digest.clone(),
			outcome: outcome.clone(),
		})?;
		for (node, readiness) in &record.readiness {
			if matches!(
				(&outcome, readiness),
				(
					domain::Outcome::Committed { .. },
					domain::NodeReadiness::Ready { .. }
				) | (
					domain::Outcome::Aborted { .. },
					domain::NodeReadiness::Ready { .. }
				)
			) {
				let delivery: Result<domain::ParticipantRecord> =
					peer::authority_request(f, &sender, &node.to_string(), APPLY_PATH, &apply_req)
						.await;
				if let Err(error) = delivery {
					tracing::warn!(migration_id=%record.migration_id, participant=%node, %error,
                        "Participant will re-read the durable migration outcome");
				}
			}
		}
	}
	Ok(())
}

/// A failed local transaction leaves no commit. Check the durable result
/// before aborting, including after an ambiguous connection error.
pub(in super::super) fn finish<'a>(
	outside: &'a mut aidash_application::OutsideTx,
	f: &'a Federation,
	run: &'a Run,
	coordination: Coordination,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(finish_inner(outside, f, run, coordination))
}

async fn finish_inner(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &Run,
	coordination: Coordination,
) -> Result<()> {
	let tenant = &coordination.tenant;
	let id = &coordination.migration_id;
	let scope = TenancyScope::tenant(tenant)?;
	let record = batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
		Authorization::load_with_mode(&mut *tx, tenant, true).await?;
		crate::transactions::gate::read_in(&mut *tx).await?;
		let (_, state) = load_journal_state(&mut **tx, run.thread_id).await?;
		let record = state.node_migrations.coordinator.get(id).ok_or_else(|| {
			Error::Internal("the coordinator record of a finishing migration is missing".into())
		})?;
		if record.decision != domain::CoordinatorDecision::Undecided {
			return Ok(record.clone());
		}
		finalize_coordination_in(
			&mut **tx,
			run.thread_id,
			id,
			false,
			Some("Local migration did not commit."),
		)
		.await
	})
	.await?;
	deliver_outcome(f, tenant, &run.node, &record).await
}

/// Keep the local mapping, revision and single coordinator decision atomic.
pub(super) async fn ensure_coordinated_in(
	access: &mut Access,
	run: &Run,
	saved: &mut super::Saved,
	doc: &Topology,
	input: &Value,
) -> Result<()> {
	let state = &saved.state;
	let tx = &mut **access.tx;
	let (targets, _) = resolve_affected_node_targets(
		tx,
		None,
		&access.identity.tenant,
		run.node.as_str(),
		state,
		doc,
		input,
	)
	.await?;
	if targets.is_empty() {
		return Ok(());
	}
	let (digest, id, duplicate) =
		coordination_metadata(run.thread_id, state.revision, doc, input, &targets);
	let mut record = state
		.node_migrations
		.coordinator
		.get(&id)
		.cloned()
		.ok_or_else(|| Error::ToolRefused(MigrationRefusal::ExplicitMigrationRequired.refused()))?;
	if duplicate
		|| record.plan_digest != digest
		|| record.from_revision != state.revision
		|| targets.len() != record.shares.len()
		|| !targets.iter().all(|t| {
			record.shares.get(&t.node).is_some_and(|share| {
				share.stop_tasks == BTreeSet::from([t.task_id]) && share.pieces == t.pieces
			})
		}) {
		return Err(Error::Conflict(
			"The affected Node delegations changed.".into(),
		));
	}
	let (gate, _) = budgets::gate(tx, run.id, Utc::now()).await?;
	if state.stopped.is_some()
		|| !matches!(gate, Gate::Open)
		|| targets
			.iter()
			.any(|t| state.has_unconfirmed_node_stop(t.task_id))
	{
		return Err(Error::ToolRefused(
			MigrationRefusal::LocalStopOrBudget.refused(),
		));
	}
	record
		.commit(true, Utc::now())
		.map_err(|words| Error::ToolRefused(MigrationRefusal::PlanRejected { words }.refused()))?;
	saved
		.change(
			tx,
			domain_journal::Change::NodeMigration(Box::new(domain::Event::DecisionRecorded {
				migration_id: id.clone(),
				decision: record.decision,
				final_checks_passed: true,
			})),
			format!("node-mig-decision:{id}"),
		)
		.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::PoolFixture as _;
	use aidash_domain::nodes::DeploymentId;
	use aidash_domain::tenancy::TenantName;
	use aidash_domain::topology::journal::{Change, Command};

	fn addr(name: &str) -> NodeAddress {
		NodeAddress::derived("aidash://journal", name)
	}

	fn handoff_description(sender: &NodeAddress, receiver: &NodeAddress) -> Value {
		let route = NodeHandoff::to_node(
			None,
			sender.clone(),
			receiver.clone(),
			Uuid::new_v4(),
			"Process the assigned pages.",
		)
		.unwrap();
		json!({"node_handoff": route})
	}

	#[test]
	fn only_a_complete_unpinned_route_can_prepare_a_subcard_migration() {
		let source = addr("source");
		let receiver = addr("receiver");
		let mut description = handoff_description(&source, &receiver);
		assert!(admits_conductor_handoff(&description, &source, &receiver));
		assert!(!admits_conductor_handoff(&description, &receiver, &source));
		assert!(!admits_conductor_handoff(&json!({}), &source, &receiver));
		assert!(!admits_conductor_handoff(
			&json!({"node_handoff": {}}),
			&source,
			&receiver
		));
		description["node_handoff"]["agent"] = json!({"id":"worker","version":"1.0.0"});
		assert!(!admits_conductor_handoff(&description, &source, &receiver));
	}

	#[allow(
		clippy::too_many_arguments,
		reason = "test fixture writing one row column by column"
	)]
	async fn insert_admission(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		receiver_node: &str,
		sender: &NodeAddress,
		admission_id: Uuid,
		grant_id: Uuid,
		home_task_id: Uuid,
		subnode: Uuid,
		description: Value,
		cancelled: bool,
	) {
		let cred_id = Uuid::new_v4();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("authorization_remote_admissions"))
			.columns(
				[
					"id",
					"node",
					"source_node",
					"grant_id",
					"task_id",
					"tenant",
					"credential_id",
					"subject_chain",
					"description",
					"cancelled",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(admission_id))
					.expr(Expr::value(receiver_node))
					.expr(Expr::value(sender.to_string()))
					.expr(Expr::value(grant_id))
					.expr(Expr::value(home_task_id))
					.expr(Expr::value(tenant))
					.expr(Expr::value(cred_id))
					.expr(crate::database::text_array(vec!["alice".to_owned()]))
					.expr(Expr::value(description))
					.expr(Expr::value(cancelled))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await
			.unwrap();

		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(subnode)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("incoming_admission"), Expr::value(admission_id))
					.and_where(Expr::col("id").eq(Expr::value(subnode)));
			},
		)
		.await
		.unwrap();
	}

	#[allow(
		clippy::too_many_arguments,
		reason = "test fixture writing one row column by column"
	)]
	async fn insert_execution_row(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		run_id: Uuid,
		task_id: Uuid,
		thread_id: Uuid,
		node: &str,
		home_node: &str,
		phase: &str,
		control: &str,
		control_source: &str,
		lease_owner: Option<Uuid>,
	) {
		crate::database::lock_order::execute_fresh_row(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(run_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"task_id",
							"thread_id",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
							"phase",
							"control",
							"control_source",
							"context",
							"pending",
							"created_at",
							"lease_owner",
						]
						.map(Alias::new),
					)
					.values_panic([
						Expr::value(run_id),
						Expr::value(tenant),
						Expr::value(task_id),
						Expr::value(thread_id),
						Expr::value(node),
						Expr::value(home_node),
						Expr::value("conductor"),
						Expr::value("2.0.0"),
						Expr::value(phase),
						Expr::value(control),
						Expr::value(control_source),
						Expr::value(json!({})),
						Expr::value(json!({})),
						Expr::value(Utc::now()),
						Expr::value(lease_owner),
					]);
			},
		)
		.await
		.unwrap();
		if let Some(owner) = lease_owner {
			assert!(
				crate::apps::execution::models::RunLease::take(tx, run_id, owner, 60)
					.await
					.unwrap()
			);
		}
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn migration_retry_keeps_the_confirmed_delegation_until_commit(
		#[future] database: DatabaseFixture,
	) {
		use domain_journal::{AppliedTopology, Route};
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let card = store
			.create_thread(&scope, "alice", "Coordinator")
			.await
			.unwrap();
		let local = card.node.as_str();
		let remote = addr("remote");
		let task = store
			.create_task(
				&scope,
				card.id,
				&aidash_domain::NewTask {
					task_model: None,
					title: "Delegate".into(),
					description: "Review".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"alice",
				None,
			)
			.await
			.unwrap();
		let grant = Uuid::new_v4();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let (sql, values) = Query::insert()
			.into_table("authorization_remote_grants")
			.columns([
				"id",
				"task_id",
				"task_revision",
				"thread_id",
				"node",
				"node_id",
				"tenant",
				"credential_id",
				"root_subject",
				"subject_chain",
				"inspection",
				"expires_at",
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(grant))
					.expr(Expr::value(task.id))
					.expr(Expr::value(task.revision))
					.expr(Expr::value(card.id))
					.expr(Expr::value(local))
					.expr(Expr::value(remote.to_string()))
					.expr(Expr::value("acme"))
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value("alice"))
					.expr(crate::database::text_array(vec!["alice".to_owned()]))
					.expr(Expr::value(json!({})))
					.expr(Expr::value(Utc::now() + chrono::Duration::hours(1)))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await
			.unwrap();
		let doc = topology::decode(
			&json!({
				"participants":[{"id":"peer","node":remote,"why":"review"}],
				"threads":[], "entry_points":["peer"], "exit_points":["peer"], "why_entry_exit":"review"
			})
			.to_string(),
		)
		.unwrap();
		let stream = journal::stream(&mut *tx, card.id).await.unwrap();
		for (index, change) in [
			Change::TopologyApplied(Box::new(AppliedTopology {
				document: doc.clone(),
				conductor: Uuid::new_v4(),
				links: BTreeMap::new(),
				limits: BTreeMap::new(),
				bindings: BTreeMap::new(),
				confirmed_inputs: Default::default(),
			})),
			Change::Routed(Route::HandedOff {
				text: "Review".into(),
			}),
			Change::Routed(Route::NodeBound {
				participant: "peer".into(),
				task: task.id,
				queue_key: None,
			}),
		]
		.into_iter()
		.enumerate()
		{
			let command = Command {
				expected_sequence: index as u64,
				sender_task: None,
				cause: None,
				trace_id: stream.card,
				dedup_key: format!("setup-{index}"),
				at: Utc::now(),
				change,
			};
			let receipt = stream.append(&mut *tx, command, None).await.unwrap();
			assert!(
				matches!(receipt, Append::Written(event, _, _) if !matches!(event.change, Change::Refused(_)))
			);
		}
		let input = json!({
			"from":"fresh",
			"migration":{"id":"retry","reason":"refresh","evidence":"changed"}
		});
		let mut saved = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
		let (initial, stops) = resolve_affected_node_targets(
			&mut *tx,
			None,
			"acme",
			local,
			&saved.state,
			&doc,
			&input,
		)
		.await
		.unwrap();
		assert_eq!(stops, [task.id]);
		saved
			.change_in(
				&store,
				&mut *tx,
				Change::NodeStopRequested { task: task.id },
				format!("node-stop-req:{}", task.id),
			)
			.await
			.unwrap();
		assert!(matches!(
			resolve_affected_node_targets(
				&mut *tx,
				None,
				"acme",
				local,
				&saved.state,
				&doc,
				&input
			)
			.await,
			Err(Error::ToolRefused(_))
		));
		saved
			.change(
				&mut *tx,
				Change::NodeStopConfirmed { task: task.id },
				format!("node-stop-confirmed:{}", task.id),
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();

		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let (_, retry) = load_journal_state(&mut *tx, card.id).await.unwrap();
		assert!(retry.node_tasks.is_empty());
		let (targets, stops) =
			resolve_affected_node_targets(&mut *tx, None, "acme", local, &retry, &doc, &input)
				.await
				.unwrap();
		assert!(stops.is_empty());
		assert_eq!(targets.len(), 1);
		let target = &targets[0];
		assert_eq!(target.node, remote);
		assert_eq!((target.task_id, target.grant_id), (task.id, grant));
		assert_eq!(target.pieces, initial[0].pieces);
		let (digest, id, _) =
			coordination_metadata(card.id, retry.revision, &doc, &input, &targets);
		start_coordination_in(
			&mut *tx,
			"acme",
			local,
			card.id,
			domain::CoordinationStart {
				migration_id: id.clone(),
				coordinator: store.deployment.node(card.node.clone()),
				from_revision: retry.revision,
				plan_digest: digest.clone(),
				shares: BTreeMap::from([(
					target.node.clone(),
					domain::NodeShare {
						stop_tasks: BTreeSet::from([target.task_id]),
						pieces: target.pieces.clone(),
						..Default::default()
					},
				)]),
			},
		)
		.await
		.unwrap();
		record_migration_readiness_in(
			&mut *tx,
			card.id,
			&id,
			&remote,
			&digest,
			domain::NodeReadiness::Ready {
				prepared_digest: digest.clone(),
				prepared_at: Utc::now(),
			},
		)
		.await
		.unwrap();
		finalize_coordination_in(&mut *tx, card.id, &id, true, None)
			.await
			.unwrap();
		let (_, committed) = load_journal_state(&mut *tx, card.id).await.unwrap();
		assert!(committed.migration_tasks("peer").is_empty());
		tx.commit().await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn fail_closed_admission_fenced_stop_and_host_authored_protocol(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap();
		let fed = database.federation(store.clone());
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let coord_thread = store.create_thread(&scope, "alice", "Coord").await.unwrap();
		let part_thread = store.create_thread(&scope, "alice", "Part").await.unwrap();
		let local_node = part_thread.node.clone();
		let coord_addr = addr("coord-peer");
		let part_addr = NodeAddress {
			deployment: fed.config.deployment.clone(),
			node: local_node.clone(),
		};

		// Register the exact names carried in the two admitted addresses.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		for name in [local_node.as_str(), coord_addr.node.as_str()] {
			let (sql, values) = Query::insert()
				.into_table(Alias::new("node_names"))
				.columns(["name", "tenant", "created_at"].map(Alias::new))
				.values_panic([
					Expr::value(name),
					Expr::value("acme"),
					Expr::value(Utc::now()),
				])
				.on_conflict(
					reinhardt::query::OnConflict::column(Alias::new("name"))
						.do_nothing()
						.to_owned(),
				)
				.build(PostgresQueryBuilder);
			tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();

		// 1. Journal rejects worker-authored NodeMigration events (sender_task must be None).
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let stream = journal::stream(&mut *tx, coord_thread.id).await.unwrap();
		let forged = domain::Event::DecisionRecorded {
			migration_id: "forged".into(),
			decision: domain::CoordinatorDecision::Committed {
				decided_at: Utc::now(),
			},
			final_checks_passed: true,
		};
		let worker_cmd = Command {
			expected_sequence: 0,
			sender_task: Some(Uuid::new_v4()),
			cause: None,
			dedup_key: "worker-forged".into(),
			trace_id: stream.card,
			at: Utc::now(),
			change: Change::NodeMigration(Box::new(forged.clone())),
		};
		assert!(matches!(
			stream.append(&mut *tx, worker_cmd, None).await.unwrap(),
			Append::Written(event, notices, _)
				if matches!(event.change, Change::Refused(domain_journal::Refusal::StaleHolder))
					&& notices.is_empty()
		));
		assert!(matches!(
			append_event(&mut *tx, coord_thread.id, "worker-forged".into(), forged).await,
			Err(Error::Conflict(_))
		));
		tx.rollback().await.unwrap();

		// 2. Non-Node actor and missing/agent-pinned admissions fail closed in handle_prepare.
		let home_task_id = Uuid::new_v4();
		let grant_id = Uuid::new_v4();
		let admission_id = Uuid::new_v4();
		let bad_req = domain::PrepareRequest {
			migration_id: "mig-auth-1".into(),
			coordinator: coord_addr.clone(),
			participant: part_addr.clone(),
			plan_digest: "digest-auth-1".into(),
			subnode: Some(part_thread.id),
			grant_id: Some(grant_id),
			task_id: Some(home_task_id),
			share: domain::NodeShare {
				pieces: BTreeSet::from(["piece-1".into()]),
				stop_tasks: BTreeSet::from([home_task_id]),
				requires_confirmation: false,
				estimated_cost_nanocredits: 10,
			},
		};
		let subject_admitted = Admitted {
			tenant: TenantName::new("acme").unwrap(),
			receiver: part_addr.clone(),
			sender: coord_addr.clone(),
			acting: Acting::SameTenant {
				subject: "alice".into(),
			},
		};
		assert!(matches!(
			handle_prepare(fed.clone(), subject_admitted, bad_req.clone()).await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed
			))
		));
		let node_admitted = Admitted {
			tenant: TenantName::new("acme").unwrap(),
			receiver: part_addr.clone(),
			sender: coord_addr.clone(),
			acting: Acting::Node,
		};
		assert!(matches!(
			handle_prepare(fed.clone(), node_admitted.clone(), bad_req.clone()).await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible
			))
		));

		// Bind genuine Sub-Card admission + active leased execution -> preparation is Refused (not Ready).
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		insert_admission(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&coord_addr,
			admission_id,
			grant_id,
			home_task_id,
			part_thread.id,
			handoff_description(&coord_addr, &part_addr),
			false,
		)
		.await;
		insert_execution_row(
			&mut *tx,
			"acme",
			admission_id,
			home_task_id,
			part_thread.id,
			local_node.as_str(),
			&coord_addr.to_string(),
			"THINKING",
			"ACTIVE",
			"tenant",
			Some(Uuid::new_v4()),
		)
		.await;
		tx.commit().await.unwrap();

		let active_refusal = handle_prepare(fed.clone(), node_admitted.clone(), bad_req.clone())
			.await
			.unwrap();
		assert!(matches!(
			active_refusal.readiness,
			domain::NodeReadiness::Refused { .. }
		));

		// 3. Settled & cancelled delegated work under a new migration id succeeds -> Ready,
		// persists across journal reload, and accepts coordinator Commit/apply without {subnode}.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let (sql, values) = Query::update()
			.table(Alias::new("authorization_remote_admissions"))
			.value(Alias::new("cancelled"), Expr::value(true))
			.and_where(Expr::col("id").eq(Expr::value(admission_id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(admission_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("phase"), Expr::value("CANCELLED"))
					.value(Alias::new("control"), Expr::value("CANCELLED"))
					.value_expr(
						Alias::new("control_source"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						Alias::new("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.value(Alias::new("lease_owner"), Expr::value(Option::<Uuid>::None))
					.and_where(Expr::col("id").eq(Expr::value(admission_id)));
			},
		)
		.await
		.unwrap();
		crate::apps::execution::models::RunLease::clear(&mut *tx, admission_id)
			.await
			.unwrap();
		tx.commit().await.unwrap();

		let mut ok_req = bad_req.clone();
		ok_req.migration_id = "mig-auth-2".into();
		ok_req.subnode = None;
		let ready = handle_prepare(fed.clone(), node_admitted.clone(), ok_req)
			.await
			.unwrap();
		assert!(matches!(
			ready.readiness,
			domain::NodeReadiness::Ready { .. }
		));

		// Impostor cannot apply decision; real coordinator commits and releases preparation.
		let impostor = Admitted {
			tenant: TenantName::new("acme").unwrap(),
			receiver: part_addr.clone(),
			sender: addr("impostor"),
			acting: Acting::Node,
		};
		let apply_req = domain::ApplyDecisionRequest {
			migration_id: "mig-auth-2".into(),
			plan_digest: "digest-auth-1".into(),
			outcome: domain::Outcome::Committed {
				decided_at: Utc::now(),
			},
		};
		assert!(
			handle_apply_decision(fed.clone(), impostor, apply_req.clone())
				.await
				.is_err()
		);

		let committed = handle_apply_decision(fed.clone(), node_admitted.clone(), apply_req)
			.await
			.unwrap();
		assert!(committed.can_execute_committed_work(false));

		// Coordinator start & re-read round-trip via handle_reread (no {subnode} on wire).
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		start_coordination_in(
			&mut *tx,
			"acme",
			local_node.as_str(),
			coord_thread.id,
			domain::CoordinationStart {
				migration_id: "mig-coord-1".into(),
				coordinator: part_addr.clone(),
				from_revision: 1,
				plan_digest: "digest-coord-1".into(),
				shares: BTreeMap::from([(
					coord_addr.clone(),
					domain::NodeShare {
						pieces: BTreeSet::from(["piece-1".into()]),
						stop_tasks: BTreeSet::from([home_task_id]),
						requires_confirmation: false,
						estimated_cost_nanocredits: 0,
					},
				)]),
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();

		let pending = handle_reread(
			fed.clone(),
			node_admitted.clone(),
			domain::RereadRequest {
				migration_id: "mig-coord-1".into(),
				plan_digest: "digest-coord-1".into(),
			},
		)
		.await
		.unwrap();
		assert_eq!(pending.outcome, domain::Outcome::Pending);

		// Local deployment-administrator stop is preserved on participant apply.
		let stopped_thread = store
			.create_thread(&scope, "alice", "StoppedPart")
			.await
			.unwrap();
		let stop_home_task = Uuid::new_v4();
		let stop_grant = Uuid::new_v4();
		let stop_adm = Uuid::new_v4();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		insert_admission(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&coord_addr,
			stop_adm,
			stop_grant,
			stop_home_task,
			stopped_thread.id,
			handoff_description(&coord_addr, &part_addr),
			true,
		)
		.await;
		insert_execution_row(
			&mut *tx,
			"acme",
			stop_adm,
			stop_home_task,
			stopped_thread.id,
			local_node.as_str(),
			&coord_addr.to_string(),
			"CANCELLED",
			"CANCELLED",
			"deployment_administrator",
			None,
		)
		.await;
		tx.commit().await.unwrap();

		let stop_refused = handle_prepare(
			fed.clone(),
			node_admitted.clone(),
			domain::PrepareRequest {
				migration_id: "mig-admin-stop".into(),
				coordinator: coord_addr.clone(),
				participant: part_addr.clone(),
				plan_digest: "digest-admin-stop".into(),
				subnode: None,
				grant_id: Some(stop_grant),
				task_id: Some(stop_home_task),
				share: domain::NodeShare {
					pieces: BTreeSet::from(["piece-s".into()]),
					stop_tasks: BTreeSet::from([stop_home_task]),
					requires_confirmation: false,
					estimated_cost_nanocredits: 0,
				},
			},
		)
		.await
		.unwrap();
		assert!(matches!(
			stop_refused.readiness,
			domain::NodeReadiness::Refused { .. }
		));

		// Confirmation required -> refuses until `topology.migration_confirmed` event is present.
		let conf_req = domain::PrepareRequest {
			migration_id: "mig-confirm-1".into(),
			coordinator: coord_addr.clone(),
			participant: part_addr.clone(),
			plan_digest: "digest-confirm-1".into(),
			subnode: None,
			grant_id: Some(grant_id),
			task_id: Some(home_task_id),
			share: domain::NodeShare {
				pieces: BTreeSet::from(["piece-1".into()]),
				stop_tasks: BTreeSet::from([home_task_id]),
				requires_confirmation: true,
				estimated_cost_nanocredits: 0,
			},
		};
		let unconfirmed = handle_prepare(fed.clone(), node_admitted.clone(), conf_req.clone())
			.await
			.unwrap();
		assert!(matches!(
			unconfirmed.readiness,
			domain::NodeReadiness::Refused { .. }
		));

		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		store
			.event(
				&mut tx,
				Some(part_thread.id),
				"topology.migration_confirmed",
				json!({
					"migration_id": "mig-confirm-2",
					"plan_digest": "digest-confirm-2",
					"subject": "alice",
				}),
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let mut conf_ok_req = conf_req;
		conf_ok_req.migration_id = "mig-confirm-2".into();
		conf_ok_req.plan_digest = "digest-confirm-2".into();
		let confirmed = handle_prepare(fed, node_admitted, conf_ok_req)
			.await
			.unwrap();
		assert!(matches!(
			confirmed.readiness,
			domain::NodeReadiness::Ready { .. }
		));
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn reconcile_rereads_same_deployment_coordinator_over_local_wire_without_nested_root(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store =
			crate::store::Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
				.await
				.unwrap();
		let fed = database.federation(store.clone()).bind_in_process();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let coord_thread = store.create_thread(&scope, "alice", "Coord").await.unwrap();
		let part_thread = store.create_thread(&scope, "alice", "Part").await.unwrap();
		let part_node = part_thread.node.clone();
		let coord_node_record = store
			.pool
			.atomic(&scope, async |tx| {
				crate::apps::identity::repositories::nodes::create(
					tx,
					"acme",
					"Coordinator",
					false,
					crate::apps::identity::repositories::tenants::Creator::HostAccess,
				)
				.await
			})
			.await
			.unwrap();
		let coord_node = coord_node_record.name;
		let coord_addr = NodeAddress {
			deployment: fed.config.deployment.clone(),
			node: coord_node.clone(),
		};
		let part_addr = NodeAddress {
			deployment: fed.config.deployment.clone(),
			node: part_node.clone(),
		};
		let home_task_id = Uuid::new_v4();
		let grant_id = Uuid::new_v4();
		let admission_id = Uuid::new_v4();
		let migration_id = "mig-local-wire-1";
		let plan_digest = "digest-local-wire-1";

		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(coord_thread.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("node"), Expr::value(coord_node.as_str()))
					.and_where(Expr::col("id").eq(Expr::value(coord_thread.id)));
			},
		)
		.await
		.unwrap();
		insert_admission(
			&mut *tx,
			"acme",
			part_node.as_str(),
			&coord_addr,
			admission_id,
			grant_id,
			home_task_id,
			part_thread.id,
			handoff_description(&coord_addr, &part_addr),
			true,
		)
		.await;
		let share = domain::NodeShare {
			pieces: BTreeSet::from(["piece-1".into()]),
			stop_tasks: BTreeSet::from([home_task_id]),
			requires_confirmation: false,
			estimated_cost_nanocredits: 0,
		};
		let prep = prepare_participant_in(
			&mut *tx,
			"acme",
			part_node.as_str(),
			&coord_addr,
			&domain::PrepareRequest {
				migration_id: migration_id.into(),
				coordinator: coord_addr.clone(),
				participant: part_addr.clone(),
				plan_digest: plan_digest.into(),
				subnode: Some(part_thread.id),
				grant_id: Some(grant_id),
				task_id: Some(home_task_id),
				share: share.clone(),
			},
		)
		.await
		.unwrap();
		assert!(matches!(
			prep.readiness,
			domain::NodeReadiness::Ready { .. }
		));
		start_coordination_in(
			&mut *tx,
			"acme",
			coord_node.as_str(),
			coord_thread.id,
			domain::CoordinationStart {
				migration_id: migration_id.into(),
				coordinator: coord_addr.clone(),
				from_revision: 1,
				plan_digest: plan_digest.into(),
				shares: BTreeMap::from([(part_addr.clone(), share)]),
			},
		)
		.await
		.unwrap();
		record_migration_readiness_in(
			&mut *tx,
			coord_thread.id,
			migration_id,
			&part_addr,
			plan_digest,
			prep.readiness,
		)
		.await
		.unwrap();
		finalize_coordination_in(&mut *tx, coord_thread.id, migration_id, true, None)
			.await
			.unwrap();
		tx.commit().await.unwrap();

		// Exercises reconcile (OutsideTx root) -> reread_from_coordinator -> Wire::local
		// -> local::call -> try_isolated_task -> local::dispatch -> handle_reread.
		crate::database::test_root(async |outside| reconcile(outside, &fed, &scope).await)
			.await
			.unwrap();

		let mut tx = store.pool.begin(&scope).await.unwrap();
		let (_, state) = load_journal_state(&mut *tx, part_thread.id).await.unwrap();
		tx.rollback().await.unwrap();
		let record = state
			.node_migrations
			.participant
			.get(migration_id)
			.expect("participant migration record must remain persisted");
		assert!(
			record.can_execute_committed_work(false),
			"expected participant to apply committed outcome via Wire::local, got {record:?}"
		);
	}
}
