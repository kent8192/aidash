//! Server-side durable multi-Node Topology Migration readiness, commit/abort
//! and re-read protocol (ADR 0213).
//!
//! All peer requests require an authenticated host (`Admitted` from
//! `InboundCall`). Authorization, human confirmation, cost boundaries and local
//! stops are always read from verified server state, never from caller JSON.

use super::super::{Access, journal, plan::node_stops};
use crate::apps::execution::models::{RunInput, subnode_journal::Append};
use crate::apps::identity::repositories::{budgets, node_registrations as registrations};
use crate::apps::identity::services::peer;
use crate::authorization::Authorization;
use crate::database::native;
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_application::federation::inbound::{Acting, Admitted};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::budgets::Gate;
use aidash_domain::nodes::{NodeAddress, NodeName};
use aidash_domain::topology::{journal as domain_journal, migration::nodes as domain};
use aidash_domain::{Run, RunControl};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use uuid::Uuid;

/// Federation path (relative to `/federation/v0.1`) for participant re-read.
pub(crate) const REREAD_PATH: &str = "/scoped/execution/topology-migrations/outcome";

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
		.map_err(|why| Error::Internal(format!("Corrupt Subnode Journal: {why:?}")))?;
	Ok((stream, state))
}

async fn append_event(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	sender_task: Option<Uuid>,
	dedup_key: String,
	event: domain::Event,
) -> Result<domain_journal::State> {
	let (stream, mut state) = load_journal_state(tx, subnode).await?;
	let seq = state.sequence;
	let command = domain_journal::Command {
		expected_sequence: seq,
		sender_task,
		cause: (seq > 0).then_some(seq),
		dedup_key,
		trace_id: stream.card,
		at: Utc::now(),
		change: domain_journal::Change::NodeMigration(Box::new(event)),
	};
	match stream.append(tx, command, None).await? {
		Append::Written(written, _) => {
			state.apply(&written).map_err(|why| {
				Error::Internal(format!("Invalid committed Node migration event: {why:?}"))
			})?;
		}
		Append::Replay(_) => {}
	}
	Ok(state)
}

async fn require_thread_on_node(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	tenant: &str,
	node: &str,
) -> Result<()> {
	let found: Option<(String, String)> = native::query_as(
		&Query::select()
			.columns(["tenant", "node"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(subnode)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "node"])
	.fetch_optional(&mut *tx)
	.await?;
	match found {
		Some((row_tenant, row_node)) if row_tenant == tenant && row_node == node => Ok(()),
		_ => Err(Error::Forbidden),
	}
}

async fn peer_registration_allows_prepare(
	tx: &mut dyn TransactionExecutor,
	f: &Federation,
	admitted: &Admitted,
) -> Result<bool> {
	if let Some(reg) = registrations::get(
		tx,
		admitted.tenant.as_str(),
		admitted.receiver.node.as_str(),
		&admitted.sender,
	)
	.await?
	{
		return Ok(reg.enabled && reg.atomic_transactions);
	}
	Ok(admitted.sender.deployment == f.config.deployment
		&& registrations::name_tenant(tx, admitted.sender.node.as_str())
			.await?
			.as_deref()
			== Some(admitted.tenant.as_str()))
}

async fn resolve_admitted_subnode(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	sender: &NodeAddress,
	req: &domain::PrepareRequest,
	require_bound_admission: bool,
) -> Result<Uuid> {
	if let (Some(grant_id), Some(task_id)) = (req.grant_id, req.task_id) {
		let admission: Option<(bool,)> = native::query_as(
			&Query::select()
				.column(Alias::new("cancelled"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("node").eq(Expr::value(receiver_node)))
				.and_where(Expr::col("source_node").eq(Expr::value(sender.to_string())))
				.and_where(Expr::col("grant_id").eq(Expr::value(grant_id)))
				.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["cancelled"])
		.fetch_optional(&mut *tx)
		.await?;
		if admission.is_none() {
			return Err(Error::Forbidden);
		}
		let task_thread: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("thread_id"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let task_thread = task_thread.ok_or(Error::Forbidden)?;
		if req.subnode.is_some_and(|explicit| explicit != task_thread) {
			return Err(Error::Forbidden);
		}
		require_thread_on_node(tx, task_thread, tenant, receiver_node).await?;
		return Ok(task_thread);
	}
	if require_bound_admission || req.grant_id.is_some() || req.task_id.is_some() {
		return Err(Error::Forbidden);
	}
	let subnode = req.subnode.ok_or(Error::Forbidden)?;
	require_thread_on_node(tx, subnode, tenant, receiver_node).await?;
	Ok(subnode)
}

async fn task_latest_run(tx: &mut dyn TransactionExecutor, task_id: Uuid) -> Result<Option<Uuid>> {
	let run: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	Ok(run)
}

async fn check_local_stop_or_revocation(
	tx: &mut dyn TransactionExecutor,
	state: &domain_journal::State,
	grant_id: Option<Uuid>,
	task_id: Option<Uuid>,
) -> Result<bool> {
	if state.stopped.is_some() {
		return Ok(true);
	}
	if let Some(grant) = grant_id {
		let cancelled: Option<bool> = native::query_scalar(
			&Query::select()
				.column(Alias::new("cancelled"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if cancelled != Some(false) {
			return Ok(true);
		}
	}
	if let Some(task) = task_id {
		if node_stops::requested(tx, task).await? {
			return Ok(true);
		}
		let status: Option<String> = native::query_scalar(
			&Query::select()
				.column(Alias::new("status"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if matches!(
			status.as_deref(),
			None | Some("CANCELLED") | Some("ABANDONED")
		) {
			return Ok(true);
		}
		if let Some(run_id) = task_latest_run(tx, task).await? {
			let run = RunInput::locked_run(tx, run_id).await?;
			if run.control != RunControl::Active {
				return Ok(true);
			}
		}
	}
	Ok(false)
}

async fn check_work_settled(
	tx: &mut dyn TransactionExecutor,
	req: &domain::PrepareRequest,
) -> Result<bool> {
	if let Some(task) = req.task_id
		&& let Some(run_id) = task_latest_run(tx, task).await?
	{
		let run = RunInput::locked_run(tx, run_id).await?;
		if run.lease_owner.is_some() {
			return Ok(false);
		}
	}
	if !req.share.stop_tasks.is_empty() {
		if node_stops::pending(tx, req.share.stop_tasks.iter().copied()).await? {
			return Ok(false);
		}
		let active_lease: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(
					Expr::col("task_id")
						.is_in(req.share.stop_tasks.iter().copied().map(Expr::value)),
				)
				.and_where(Expr::col("lease_owner").is_not_null())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if active_lease.is_some() {
			return Ok(false);
		}
	}
	Ok(true)
}

async fn check_local_confirmation(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	migration_id: &str,
	plan_digest: &str,
) -> Result<bool> {
	let confirmed: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("events"))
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
	task_id: Option<Uuid>,
) -> Result<bool> {
	let now = Utc::now();
	if let Some(task) = task_id
		&& let Some(run_id) = task_latest_run(tx, task).await?
	{
		let (gate, _) = budgets::gate(tx, run_id, now).await?;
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

/// Record human confirmation on a Thread for a specific `(migration_id, plan_digest)`.
pub(crate) async fn confirm_local_migration(
	access: &mut Access,
	f: &Federation,
	subnode: Uuid,
	migration_id: &str,
	plan_digest: &str,
) -> Result<()> {
	let resource = access.thread(subnode).await?;
	access.require(&resource, "thread.update").await?;
	confirm_local_migration_in(
		&f.store,
		&mut access.tx,
		subnode,
		&access.identity.subject,
		migration_id,
		plan_digest,
	)
	.await
}

pub(crate) async fn confirm_local_migration_in(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	subnode: Uuid,
	subject: &str,
	migration_id: &str,
	plan_digest: &str,
) -> Result<()> {
	store
		.event(
			tx,
			Some(subnode),
			"topology.migration_confirmed",
			json!({
				"migration_id": migration_id,
				"plan_digest": plan_digest,
				"subject": subject,
			}),
		)
		.await?;
	Ok(())
}

/// Open durable multi-Node coordination on the requesting Node.
pub(crate) async fn start_coordination(
	access: &mut Access,
	f: &Federation,
	subnode: Uuid,
	run: &Run,
	start: domain::CoordinationStart,
) -> Result<domain::CoordinatorRecord> {
	if run.thread_id != subnode {
		return Err(Error::Forbidden);
	}
	access.use_node(run.node.clone()).await?;
	let expected_coord = f.config.deployment.node(run.node.clone());
	if start.coordinator != expected_coord {
		return Err(Error::Forbidden);
	}
	for remote in start.shares.keys() {
		let dest = remote.to_string();
		let resource = access.resource("node", &dest, json!({"remote_node": dest}));
		access.require(&resource, "federation.execute").await?;
		let allowed = if let Some(reg) = registrations::get(
			access.tx.as_mut(),
			&access.identity.tenant,
			run.node.as_str(),
			remote,
		)
		.await?
		{
			reg.enabled && reg.atomic_transactions
		} else {
			remote.deployment == f.config.deployment
				&& registrations::name_tenant(access.tx.as_mut(), remote.node.as_str())
					.await?
					.as_deref() == Some(access.identity.tenant.as_str())
		};
		if !allowed {
			return Err(Error::Forbidden);
		}
	}
	start_coordination_in(&mut **access.tx, subnode, Some(run.task_id), start).await
}

pub(crate) async fn start_coordination_in(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	sender_task: Option<Uuid>,
	start: domain::CoordinationStart,
) -> Result<domain::CoordinatorRecord> {
	let record = domain::CoordinatorRecord::new(start, Utc::now()).map_err(Error::Refused)?;
	let key = format!("node-mig-start:{}", record.migration_id);
	let state = append_event(
		tx,
		subnode,
		sender_task,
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

/// Durably record readiness for an explicit `migration_id`.
pub(crate) async fn record_migration_readiness_in(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	sender_task: Option<Uuid>,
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
		sender_task,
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
pub(crate) async fn finalize_coordination(
	access: &mut Access,
	subnode: Uuid,
	run: &Run,
	migration_id: &str,
	final_checks_passed: bool,
	abort_reason: Option<&str>,
) -> Result<domain::CoordinatorRecord> {
	if run.thread_id != subnode {
		return Err(Error::Forbidden);
	}
	let (gate, _) = budgets::gate(&mut **access.tx, run.id, Utc::now()).await?;
	let budget_ok = matches!(gate, Gate::Open);
	finalize_coordination_in(
		&mut **access.tx,
		subnode,
		Some(run.task_id),
		migration_id,
		final_checks_passed && budget_ok,
		abort_reason,
	)
	.await
}

pub(crate) async fn finalize_coordination_in(
	tx: &mut dyn TransactionExecutor,
	subnode: Uuid,
	sender_task: Option<Uuid>,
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
		.flat_map(|s| s.stop_tasks.iter().copied())
		.collect();
	let stops_pending = node_stops::pending(tx, stop_tasks.into_iter()).await?;
	let effective_checks = final_checks_passed && state.stopped.is_none() && !stops_pending;
	let now = Utc::now();
	let result = if let Some(reason) = abort_reason {
		record.abort(reason, now)
	} else {
		record.commit(effective_checks, now)
	};
	// If commit failed due to failed final checks, persist the recorded Abort decision first.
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
		let next = append_event(tx, subnode, sender_task, dedup_key, event).await?;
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

/// Authenticated participant re-read against the coordinator Node.
pub(crate) async fn handle_reread(
	f: &Federation,
	admitted: Admitted,
	subnode: Uuid,
	req: domain::RereadRequest,
) -> Result<domain::RereadResponse> {
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	let mut tx = f.store.pool.begin(&scope).await?;
	Authorization::load_with_mode(&mut tx, admitted.tenant.as_str(), true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	let response = reread_outcome_in(
		&mut *tx,
		admitted.tenant.as_str(),
		admitted.receiver.node.as_str(),
		&admitted.sender,
		subnode,
		&req,
	)
	.await?;
	tx.commit().await?;
	Ok(response)
}

pub(crate) async fn reread_outcome_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	authenticated_sender: &NodeAddress,
	subnode: Uuid,
	req: &domain::RereadRequest,
) -> Result<domain::RereadResponse> {
	require_thread_on_node(tx, subnode, tenant, receiver_node).await?;
	let (_, state) = load_journal_state(tx, subnode).await?;
	let record = state
		.node_migrations
		.coordinator
		.get(&req.migration_id)
		.ok_or_else(|| Error::NotFound("Multi-Node migration".into()))?;
	let outcome = record
		.reread(authenticated_sender, &req.plan_digest)
		.map_err(|_| Error::Forbidden)?;
	Ok(domain::RereadResponse {
		migration_id: req.migration_id.clone(),
		plan_digest: req.plan_digest.clone(),
		outcome,
	})
}

/// Authenticated coordinator prepare call into a participating Node.
pub(crate) async fn handle_prepare(
	f: &Federation,
	admitted: Admitted,
	req: domain::PrepareRequest,
) -> Result<domain::PrepareResponse> {
	if admitted.receiver != req.participant || admitted.sender != req.coordinator {
		return Err(Error::Forbidden);
	}
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	let mut tx = f.store.pool.begin(&scope).await?;
	Authorization::load_with_mode(&mut tx, admitted.tenant.as_str(), true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	if !peer_registration_allows_prepare(&mut *tx, f, &admitted).await? {
		return Err(Error::Forbidden);
	}
	tx.commit().await?;

	let require_bound_admission = match &admitted.acting {
		Acting::SameTenant { .. } | Acting::Mapped { .. } => {
			let mut access = peer::access(f, &admitted).await?;
			let node_name = admitted.receiver.node.as_str().to_owned();
			let resource = access.resource("node", &node_name, json!({"remote_node": node_name}));
			let auth = access.require(&resource, "federation.execute").await;
			access.finish(auth).await?;
			false
		}
		Acting::Node => true,
	};

	let mut tx = f.store.pool.begin(&scope).await?;
	Authorization::load_with_mode(&mut tx, admitted.tenant.as_str(), true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	let response = prepare_participant_in(
		&mut *tx,
		admitted.tenant.as_str(),
		admitted.receiver.node.as_str(),
		&admitted.sender,
		&req,
		require_bound_admission,
		true,
	)
	.await?;
	tx.commit().await?;
	Ok(response)
}

pub(crate) async fn prepare_participant_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	authenticated_sender: &NodeAddress,
	req: &domain::PrepareRequest,
	require_bound_admission: bool,
	authorized: bool,
) -> Result<domain::PrepareResponse> {
	let subnode = resolve_admitted_subnode(
		tx,
		tenant,
		receiver_node,
		authenticated_sender,
		req,
		require_bound_admission,
	)
	.await?;
	let (_, state) = load_journal_state(tx, subnode).await?;
	let existing = state.node_migrations.participant.get(&req.migration_id);

	let locally_stopped_or_revoked =
		check_local_stop_or_revocation(tx, &state, req.grant_id, req.task_id).await?;
	let confirmed = if req.share.requires_confirmation {
		check_local_confirmation(tx, subnode, &req.migration_id, &req.plan_digest).await?
	} else {
		true
	};
	let within_cost_boundary = check_cost_boundary(tx, &state, req.task_id).await?;
	let work_settled = check_work_settled(tx, req).await?;

	let governance = domain::LocalGovernance {
		authorized,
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
		let dedup_key = format!("node-mig-part-prep:{}", req.migration_id);
		append_event(
			tx,
			subnode,
			req.task_id,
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
	f: &Federation,
	admitted: Admitted,
	subnode: Uuid,
	req: domain::ApplyDecisionRequest,
) -> Result<domain::ParticipantRecord> {
	let scope = TenancyScope::Tenant(admitted.tenant.clone());
	let mut tx = f.store.pool.begin(&scope).await?;
	Authorization::load_with_mode(&mut tx, admitted.tenant.as_str(), true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	let record = apply_participant_decision_in(
		&mut *tx,
		admitted.tenant.as_str(),
		admitted.receiver.node.as_str(),
		&admitted.sender,
		subnode,
		&req,
	)
	.await?;
	tx.commit().await?;
	Ok(record)
}

pub(crate) async fn apply_participant_decision_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	receiver_node: &str,
	authenticated_sender: &NodeAddress,
	subnode: Uuid,
	req: &domain::ApplyDecisionRequest,
) -> Result<domain::ParticipantRecord> {
	require_thread_on_node(tx, subnode, tenant, receiver_node).await?;
	let (_, state) = load_journal_state(tx, subnode).await?;
	let mut record = state
		.node_migrations
		.participant
		.get(&req.migration_id)
		.cloned()
		.ok_or_else(|| Error::NotFound("Participant migration preparation".into()))?;
	if record.participant.node.as_str() != receiver_node {
		return Err(Error::Forbidden);
	}
	if record.plan_digest != req.plan_digest {
		return Err(Error::Conflict(
			"Plan digest mismatch on participant decision.".into(),
		));
	}
	let local_stopped =
		check_local_stop_or_revocation(tx, &state, record.grant_id, record.task_id).await?;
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
			None,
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

/// Participant recovery helper: re-read the durable decision from the
/// authenticated coordinator Node over Federation and apply it locally.
pub(crate) async fn reread_from_coordinator(
	f: &Federation,
	tenant: &str,
	local_node: &NodeName,
	subnode: Uuid,
	migration_id: &str,
) -> Result<domain::ParticipantRecord> {
	let scope = TenancyScope::tenant(tenant)?;
	let (coordinator, plan_digest) = {
		let mut tx = f.store.pool.begin(&scope).await?;
		Authorization::load_with_mode(&mut tx, tenant, true).await?;
		crate::transactions::gate::read_in(&mut tx).await?;
		let (_, state) = load_journal_state(&mut *tx, subnode).await?;
		let record = state
			.node_migrations
			.participant
			.get(migration_id)
			.ok_or_else(|| Error::NotFound("Participant migration preparation".into()))?;
		tx.commit().await?;
		(record.coordinator.clone(), record.plan_digest.clone())
	};

	let sender = aidash_domain::federation::route::Sender {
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

	let mut tx = f.store.pool.begin(&scope).await?;
	Authorization::load_with_mode(&mut tx, tenant, true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	let record = apply_participant_decision_in(
		&mut *tx,
		tenant,
		local_node.as_str(),
		&coordinator,
		subnode,
		&domain::ApplyDecisionRequest {
			migration_id: reply.migration_id,
			plan_digest: reply.plan_digest,
			outcome: reply.outcome,
		},
	)
	.await?;
	tx.commit().await?;
	Ok(record)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use aidash_domain::{NewTask, TaskStatus};
	use std::collections::{BTreeMap, BTreeSet};

	fn addr(name: &str) -> NodeAddress {
		NodeAddress::derived("aidash://journal", name)
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn durable_coordinator_and_participant_protocol_survives_reload(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let store = crate::store::Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let coord_thread = store.create_thread(&scope, "alice", "Coord").await.unwrap();
		let part_thread = store.create_thread(&scope, "alice", "Part").await.unwrap();
		let local_node = aidash_domain::nodes::NodeName::derived("acme");
		let coord_addr = addr(local_node.as_str());
		let part_addr = addr(local_node.as_str());
		let remote_addr = addr("remote-peer");

		// Coordinator opens a 2-node migration.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let start = domain::CoordinationStart {
			migration_id: "mig-db-1".into(),
			coordinator: coord_addr.clone(),
			from_revision: 1,
			plan_digest: "digest-db-1".into(),
			shares: BTreeMap::from([
				(
					remote_addr.clone(),
					domain::NodeShare {
						pieces: BTreeSet::from(["piece-1".into()]),
						stop_tasks: BTreeSet::new(),
						requires_confirmation: true,
						estimated_cost_nanocredits: 10,
					},
				),
				(
					addr("remote-peer-2"),
					domain::NodeShare {
						pieces: BTreeSet::from(["piece-2".into()]),
						stop_tasks: BTreeSet::new(),
						requires_confirmation: false,
						estimated_cost_nanocredits: 10,
					},
				),
			]),
		};
		let started = start_coordination_in(&mut *tx, coord_thread.id, None, start)
			.await
			.unwrap();
		assert_eq!(started.decision, domain::CoordinatorDecision::Undecided);
		tx.commit().await.unwrap();

		// Participant prepares without confirmation -> refused locally without caller JSON override.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let prep_req = domain::PrepareRequest {
			migration_id: "mig-db-1".into(),
			coordinator: remote_addr.clone(),
			participant: part_addr.clone(),
			plan_digest: "digest-db-1".into(),
			subnode: Some(part_thread.id),
			grant_id: None,
			task_id: None,
			share: domain::NodeShare {
				pieces: BTreeSet::from(["piece-1".into()]),
				stop_tasks: BTreeSet::new(),
				requires_confirmation: true,
				estimated_cost_nanocredits: 10,
			},
		};
		let denied = prepare_participant_in(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&remote_addr,
			&prep_req,
			false,
			true,
		)
		.await
		.unwrap();
		assert!(matches!(
			denied.readiness,
			domain::NodeReadiness::Refused { .. }
		));
		tx.commit().await.unwrap();

		// A fresh confirmed migration succeeds on participant, stays paused, and learns commit via re-read.
		let part_thread_2 = store.create_thread(&scope, "alice", "Part2").await.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		confirm_local_migration_in(
			&store,
			&mut tx,
			part_thread_2.id,
			"alice",
			"mig-db-2",
			"digest-db-2",
		)
		.await
		.unwrap();
		let prep_ok_req = domain::PrepareRequest {
			migration_id: "mig-db-2".into(),
			coordinator: remote_addr.clone(),
			participant: part_addr.clone(),
			plan_digest: "digest-db-2".into(),
			subnode: Some(part_thread_2.id),
			grant_id: None,
			task_id: None,
			share: domain::NodeShare {
				pieces: BTreeSet::from(["piece-2".into()]),
				stop_tasks: BTreeSet::new(),
				requires_confirmation: true,
				estimated_cost_nanocredits: 10,
			},
		};
		let ready = prepare_participant_in(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&remote_addr,
			&prep_ok_req,
			false,
			true,
		)
		.await
		.unwrap();
		assert!(matches!(
			ready.readiness,
			domain::NodeReadiness::Ready { .. }
		));
		tx.commit().await.unwrap();

		// Reload from subnode_journal_events: prepared pause is durable across reload.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let (_, reloaded) = load_journal_state(&mut *tx, part_thread_2.id)
			.await
			.unwrap();
		let part_record = reloaded
			.node_migrations
			.participant
			.get("mig-db-2")
			.unwrap();
		assert!(part_record.is_piece_paused("piece-2"));
		assert!(!part_record.can_resume_unilaterally());

		// Wrong host cannot deliver a decision; authenticated coordinator commit releases preparation.
		assert!(
			apply_participant_decision_in(
				&mut *tx,
				"acme",
				local_node.as_str(),
				&addr("impostor"),
				part_thread_2.id,
				&domain::ApplyDecisionRequest {
					migration_id: "mig-db-2".into(),
					plan_digest: "digest-db-2".into(),
					outcome: domain::Outcome::Committed {
						decided_at: Utc::now()
					},
				},
			)
			.await
			.is_err()
		);
		let committed = apply_participant_decision_in(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&remote_addr,
			part_thread_2.id,
			&domain::ApplyDecisionRequest {
				migration_id: "mig-db-2".into(),
				plan_digest: "digest-db-2".into(),
				outcome: domain::Outcome::Committed {
					decided_at: Utc::now(),
				},
			},
		)
		.await
		.unwrap();
		assert!(committed.can_execute_committed_work(false));
		tx.commit().await.unwrap();

		// Coordinator also forbids majority-only commit and returns Pending on re-read until all ready.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		let part1 = record_migration_readiness_in(
			&mut *tx,
			coord_thread.id,
			None,
			"mig-db-1",
			&remote_addr,
			"digest-db-1",
			domain::NodeReadiness::Ready {
				prepared_digest: "digest-db-1".into(),
				prepared_at: Utc::now(),
			},
		)
		.await
		.unwrap();
		assert_eq!(part1.decision, domain::CoordinatorDecision::Undecided);
		assert!(
			finalize_coordination_in(&mut *tx, coord_thread.id, None, "mig-db-1", true, None)
				.await
				.is_err()
		);
		let reread = reread_outcome_in(
			&mut *tx,
			"acme",
			local_node.as_str(),
			&remote_addr,
			coord_thread.id,
			&domain::RereadRequest {
				migration_id: "mig-db-1".into(),
				plan_digest: "digest-db-1".into(),
			},
		)
		.await
		.unwrap();
		assert_eq!(reread.outcome, domain::Outcome::Pending);
		tx.commit().await.unwrap();

		// Local task stop prevents execution even if coordinator commits.
		let stop_thread = store
			.create_thread(&scope, "alice", "StopThread")
			.await
			.unwrap();
		let stop_task = store
			.create_task(
				&scope,
				stop_thread.id,
				&NewTask {
					task_model: None,
					title: "Stopped task".into(),
					description: "desc".into(),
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
		let mut tx = store.pool.begin(&scope).await.unwrap();
		Authorization::load_with_mode(&mut tx, "acme", true)
			.await
			.unwrap();
		crate::transactions::gate::read_in(&mut tx).await.unwrap();
		store
			.transition_in(
				&mut tx,
				stop_task.id,
				stop_task.revision,
				"alice",
				TaskStatus::Cancelled,
			)
			.await
			.unwrap();
		let state_stopped = domain_journal::State::default();
		assert!(
			check_local_stop_or_revocation(&mut *tx, &state_stopped, None, Some(stop_task.id))
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();
	}
}
