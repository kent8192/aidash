//! The two existing owners share a Space order, not a new work queue.
//! Project only scheduling fields. Never read a command or a Run's context.
use super::{PlacementWait, REASON};
use crate::{
	Result,
	apps::execution::activation::repositories::scheduling::requirements_covered,
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
};
use aidash_domain::run_state::PersistedCapability;
use aidash_domain::topology::work_queue::{QueueItemStatus, WorkQueueSummary};
use chrono::{DateTime, Utc};
use reinhardt::{
	db::backends::TransactionExecutor,
	query::{
		Alias, Condition, Expr, ExprTrait, JoinType, PostgresQueryBuilder, Query,
		QueryStatementBuilder, SelectStatement, TableRef,
	},
};
use std::collections::HashSet;
use uuid::Uuid;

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
			.and_where(Expr::col(("o", "state")).eq("prepared"))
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

pub(super) async fn eligible(
	tx: &mut dyn TransactionExecutor,
	space: Option<Uuid>,
) -> Result<Vec<Candidate>> {
	let mut candidates = Vec::new();
	for command in [false, true] {
		let mut select = selection(command, true);
		if let Some(space) = space {
			let path = if command {
				"o.result #>> '{placement_wait,space}' = ?"
			} else {
				"r.pending #>> '{recovery,placement,space}' = ?"
			};
			select.and_where(Expr::cust_with_values(path, [space.to_string()]));
		}
		for row in crate::database::native::query(&select.to_string(PostgresQueryBuilder))
			.fetch_all(&mut *tx)
			.await?
		{
			// A corrupt marker must not hold up recovery for every Space.
			let Ok(wait) = row.try_get::<PlacementWait>("placement") else {
				metrics::counter!("aidash_placement_invalid_waits_total").increment(1);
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
	}
	candidates.sort_unstable_by_key(|c| (c.wait.since, c.id));
	Ok(candidates)
}

/// The normal Run lease or prepared-to-submitted CAS still owns admission.
/// A signal only makes a candidate due, even if two processes receive it.
pub(crate) async fn turn(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	space: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	let candidates = eligible(tx, Some(space)).await?;
	let Some(target) = candidates
		.iter()
		.find(|c| c.id == id && c.wait.due() <= now)
	else {
		return Ok(false);
	};
	// A locked older owner is not eligible in this pass. Never queue for
	// that row or move its original timestamp back when skipping it.
	for older in candidates
		.iter()
		.take_while(|c| c.id != id)
		.filter(|c| c.tenant == target.tenant && c.wait.due() <= now)
	{
		let (table, resource) = if older.generation.is_some() {
			("core_operations", LockResource::CoreOperations)
		} else {
			("task_executions", LockResource::TaskExecutions)
		};
		let available = lock_order::query_optional(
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
		.await?;
		if available.is_some() {
			metrics::counter!("aidash_placement_order_skips_total").increment(1);
			return Ok(false);
		}
		metrics::counter!("aidash_placement_locked_skips_total").increment(1);
	}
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
