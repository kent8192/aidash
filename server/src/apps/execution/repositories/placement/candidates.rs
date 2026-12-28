//! The two existing owners share a Space order, not a new work queue.
//! Project only scheduling fields. Never read a command or a Run's context.
use super::{PlacementWait, REASON};
use crate::{
	Result,
	apps::execution::activation::repositories::scheduling::requirements_covered,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::ReadOnlyTx,
	},
};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::run_state::PersistedCapability;
use aidash_domain::topology::work_queue::{QueueItemStatus, WorkQueueSummary};
use chrono::{DateTime, Utc};
use reinhardt::{
	db::{backends::TransactionExecutor, orm::execution::convert_values},
	query::{
		Alias, Condition, Expr, ExprTrait, IntoIden, JoinType, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SelectStatement, SimpleExpr, TableRef,
	},
};
use std::collections::HashSet;
use uuid::Uuid;

const PLACEMENT_PROBE_SAVEPOINT: &str = "placement_probe";

pub(super) struct Candidate {
	pub id: Uuid,
	pub tenant: String,
	pub generation: Option<i64>,
	pub wait: PlacementWait,
}

fn selection(command: bool, idle: bool) -> SelectStatement {
	let mut select = Query::select();
	select
		.from_as("task_executions", "r")
		.column(("r", "tenant"))
		.and_where(Expr::col(("r", "control")).eq("ACTIVE"))
		.and_where(Expr::col(("r", "phase")).is_not_in(["COMPLETED", "FAILED", "CANCELLED"]));
	if command {
		select
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("core_operations"), Alias::new("o")),
				Condition::all()
					.add(Expr::col(("o", "tenant")).equals(("r", "tenant")))
					.add(Expr::col(("o", "run_id")).equals(("r", "id"))),
			)
			.column(("o", "id"))
			.column(("o", "generation"))
			.and_where(Expr::cust("o.input->>'runtime' = 'pod'"))
			.expr_as(
				Expr::cust("o.result->'placement_wait'"),
				Alias::new("placement"),
			)
			.and_where(Expr::col(("o", "state")).eq(OperationState::Prepared.as_str()))
			.and_where(Expr::cust("o.result->'placement_wait' IS NOT NULL"));
	} else {
		select
			.column(("r", "id"))
			.expr_as(
				Expr::cust("r.pending #> '{recovery,placement}'"),
				Alias::new("placement"),
			)
			.and_where(Expr::cust(
				"r.pending #> '{recovery,placement}' IS NOT NULL",
			));
		if idle {
			let retry = Expr::cust("(r.pending #>> '{recovery,retry,at}')::timestamptz");
			select
				.and_where(crate::apps::execution::models::RunLease::open("r"))
				.and_where(Expr::col(("r", "phase")).is_in(["READY", "THINKING", "TOOL_CALL"]))
				.cond_where(requirements_covered(PersistedCapability::supported()))
				.cond_where(
					Condition::any()
						.add(retry.clone().is_null())
						.add(retry.lte(Expr::current_timestamp())),
				);
		}
	}
	select
}

fn eligible_query(command: bool, space: Option<Uuid>) -> SelectStatement {
	let mut select = selection(command, true);
	if let Some(space) = space {
		let path = if command {
			"o.result #>> '{placement_wait,space}' = ?"
		} else {
			"r.pending #>> '{recovery,placement,space}' = ?"
		};
		select.and_where(Expr::cust_with_values(path, [space.to_string()]));
	}
	select
}

fn decode_wait(row: &crate::database::native::Row) -> Option<PlacementWait> {
	// A corrupt marker must not hold up recovery for every Space.
	row.try_get("placement")
		.inspect_err(|_| metrics::counter!("aidash_placement_invalid_waits_total").increment(1))
		.ok()
}

fn decode_candidates(
	rows: Vec<crate::database::native::Row>,
	command: bool,
	candidates: &mut Vec<Candidate>,
) -> Result<()> {
	for row in rows {
		let Some(wait) = decode_wait(&row) else {
			continue;
		};
		let id = row.try_get::<Uuid>("id")?;
		let generation = command
			.then(|| row.try_get::<i64>("generation"))
			.transpose()?;
		if generation.is_some_and(|g| wait.operation != format!("{id}:{g}")) {
			continue;
		}
		candidates.push(Candidate {
			id,
			tenant: row.try_get("tenant")?,
			generation,
			wait,
		});
	}
	Ok(())
}

pub(super) async fn eligible(
	tx: &mut dyn TransactionExecutor,
	space: Option<Uuid>,
) -> Result<Vec<Candidate>> {
	let mut candidates = Vec::new();
	for command in [false, true] {
		let select = eligible_query(command, space);
		let rows = crate::database::native::query(&select.to_string(PostgresQueryBuilder))
			.fetch_all(&mut *tx)
			.await?;
		decode_candidates(rows, command, &mut candidates)?;
	}
	candidates.sort_unstable_by_key(|c| (c.wait.since, c.id));
	Ok(candidates)
}

pub(super) async fn eligible_read_only(
	tx: &mut ReadOnlyTx,
	space: Option<Uuid>,
) -> Result<Vec<Candidate>> {
	let mut candidates = Vec::new();
	for command in [false, true] {
		let (sql, values) = eligible_query(command, space).build(PostgresQueryBuilder);
		let rows = tx
			.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(crate::database::native::Row::from_backend)
			.collect();
		decode_candidates(rows, command, &mut candidates)?;
	}
	candidates.sort_unstable_by_key(|c| (c.wait.since, c.id));
	Ok(candidates)
}

/// Phase 1 unlocked placement eligibility check (ADR 0257): runs inside a
/// `READ ONLY` transaction with zero row locks and zero advisory locks.
/// Returns `true` whenever `id` itself is due so a contended older owner never
/// hides `id` from Phase 2's admission boundary.
pub(crate) async fn unlocked_turn(
	tx: &mut ReadOnlyTx,
	id: Uuid,
	space: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let (sql, values) = eligible_query(false, Some(space))
		.and_where(Expr::col(("r", "id")).eq(Expr::value(id)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Ok(false);
	};
	Ok(
		decode_wait(&crate::database::native::Row::from_backend(row))
			.is_some_and(|wait| wait.due() <= now),
	)
}

fn record_eligible_metrics(target: &Candidate, now: DateTime<Utc>) {
	let wake = if target.wait.released_at.is_some() {
		"release"
	} else if target.wait.parked() {
		"rediscovery"
	} else {
		"short"
	};
	metrics::counter!("aidash_placement_eligible_total", "wake" => wake).increment(1);
	metrics::histogram!("aidash_placement_wake_delay_seconds", "wake" => wake)
		.record((now - target.wait.due()).num_milliseconds().max(0) as f64 / 1000.0);
}

/// Phase 2 shared Tenant + Scratch Space placement admission boundary (ADR 0257).
/// Serializes Runs and prepared `core_operations` commands under
/// `AdvisoryPlacementAdmission` (rank 2130), checks committed older eligible work,
/// probes whether an older owner is contended inside an immediately rolled-back
/// savepoint (holding zero unrelated candidate row locks and preserving `since`),
/// and lets the caller commit its single lease/claim immediately.
pub(crate) async fn admit(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	is_command: bool,
	space: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let target_table = if is_command {
		"core_operations"
	} else {
		"task_executions"
	};
	let Some(tenant) = crate::database::native::query_scalar::<String>(
		&Query::select()
			.column("tenant")
			.from(target_table)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Ok(false);
	};
	let key = format!("aidash:placement:{tenant}:{space}");
	if !lock_order::try_advisory_xact(
		&mut *tx,
		LockResource::AdvisoryPlacementAdmission,
		LockKey::Text(key.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(key).into(), Expr::value(0_i64).into()],
		)],
	)
	.await?
	{
		return Ok(false);
	}
	let candidates = eligible(tx, Some(space)).await?;
	let Some(target) = candidates.iter().find(|c| {
		c.id == id
			&& c.generation.is_some() == is_command
			&& c.tenant == tenant
			&& c.wait.due() <= now
	}) else {
		return Ok(false);
	};
	// A locked older owner is not eligible in this pass. Probe inside an
	// immediately rolled-back savepoint so we never queue for it, never leave
	// unrelated candidate rows locked, and never move its original `since` back.
	for older in candidates
		.iter()
		.take_while(|c| !(c.id == id && c.generation.is_some() == is_command))
		.filter(|c| c.tenant == tenant && c.wait.due() <= now)
	{
		let (table, resource) = if older.generation.is_some() {
			("core_operations", LockResource::CoreOperations)
		} else {
			("task_executions", LockResource::TaskExecutions)
		};
		tx.savepoint(PLACEMENT_PROBE_SAVEPOINT).await?;
		let probe = lock_order::query_optional(
			&mut *tx,
			resource,
			vec![LockKey::Uuid(older.id)],
			LockMode::NoKeyUpdate,
			Some(NonBlocking::SkipLocked),
			Query::select()
				.column("id")
				.from(table)
				.and_where(Expr::col("id").eq(Expr::value(older.id)))
				.and_where(Expr::col("tenant").eq(older.tenant.clone()))
				.to_owned(),
			None,
		)
		.await;
		tx.rollback_to_savepoint(PLACEMENT_PROBE_SAVEPOINT).await?;
		tx.release_savepoint(PLACEMENT_PROBE_SAVEPOINT).await?;
		if probe?.is_some() {
			metrics::counter!("aidash_placement_order_skips_total").increment(1);
			return Ok(false);
		}
		metrics::counter!("aidash_placement_locked_skips_total").increment(1);
	}
	record_eligible_metrics(target, now);
	Ok(true)
}

/// Overlay live, authorized Task IDs only. Historical frames have their own
/// recorded reasons and must never acquire a reason from a later attempt.
pub(crate) async fn annotate(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	queues: &mut [WorkQueueSummary],
) -> Result<()> {
	let ids: HashSet<_> = queues
		.iter()
		.flat_map(|q| &q.items)
		.filter(|item| item.status == QueueItemStatus::Running)
		.flat_map(|item| {
			item.child_task_id
				.into_iter()
				.chain(item.participants.iter().filter_map(|p| p.task_id))
		})
		.collect();
	if ids.is_empty() {
		return Ok(());
	}
	let mut blocked = HashSet::<Uuid>::new();
	for command in [false, true] {
		let mut select = selection(command, false);
		select
			.column(("r", "task_id"))
			.and_where(Expr::col(("r", "tenant")).eq(tenant.to_owned()))
			.and_where(Expr::col(("r", "task_id")).is_in(ids.iter().copied().map(Expr::value)));
		for row in crate::database::native::query(&select.to_string(PostgresQueryBuilder))
			.fetch_all(&mut *tx)
			.await?
		{
			if row.try_get::<PlacementWait>("placement")?.parked() {
				blocked.insert(row.try_get("task_id")?);
			}
		}
	}
	for item in queues
		.iter_mut()
		.flat_map(|q| &mut q.items)
		.filter(|i| i.status == QueueItemStatus::Running)
	{
		let mut waiting = item.child_task_id.is_some_and(|id| blocked.contains(&id));
		for participant in &mut item.participants {
			if participant.task_id.is_some_and(|id| blocked.contains(&id)) {
				participant.wait_reason = Some(REASON.into());
				waiting = true;
			}
		}
		if waiting {
			item.wait_reason = Some(REASON.into());
		}
	}
	Ok(())
}

#[cfg(test)]
#[path = "candidates/tests.rs"]
mod tests;
