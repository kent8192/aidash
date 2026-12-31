//! Project scheduler fields only. No Messages, model history or file contents enter the queue.
use super::*;
use crate::database::native::Row;
use aidash_domain::{
	RunKind, RunPhase,
	scaling::RunDemand,
	task::run::{RECLAIM_AFTER_WARNING, STALL_WARNING_AFTER},
};
use reinhardt::query::{ExprTrait, Order, SelectStatement, TableRef};

const LIVE: &str = "r.phase IN ('ready','running','waiting_for_operation','waiting_for_human')";
const ACCESS: &str = "tm.identity_id IS NOT NULL AND
 ((tenant.kind = 'personal' AND tenant.owner_identity_id = t.requester_identity_id) OR
 (tenant.kind = 'shared' AND (w.access_mode = 'open' OR wm.history_disclosure_accepted IS TRUE)))";

fn related(table: &str, condition: &str) -> SelectStatement {
	// orm-query-exception: correlated EXISTS in the indexed Task projection.
	Query::select()
		.expr(Expr::cust("1"))
		.from_as(Alias::new(table), Alias::new("item"))
		.and_where(Expr::cust(
			"item.workspace_id = t.workspace_id AND item.task_id = t.id",
		))
		.and_where(Expr::cust(format!("({condition})")))
		.to_owned()
}

fn stale() -> Expr {
	let mut attempts = related("inference_attempts", "item.outcome = 'dispatched'");
	attempts
		.inner_join(
			TableRef::table_alias(Alias::new("task_runs"), Alias::new("owner_run")),
			Expr::cust("owner_run.id = item.run_id AND owner_run.workspace_id = item.workspace_id"),
		)
		.and_where(Expr::cust(
			"(owner_run.phase <> 'running' OR owner_run.lease_expires_at IS NULL
            OR owner_run.lease_expires_at <= statement_timestamp()
            OR owner_run.execution_generation <> item.execution_generation)",
		));
	Expr::exists(attempts)
}

fn page(query: &mut SelectStatement, key: &str, after: Option<Uuid>, bounded: bool) {
	if let Some(after) = after {
		query.and_where(Expr::cust(key).gt(Expr::value(after)));
	}
	if bounded {
		query
			.order_by_expr(Expr::cust(key), Order::Asc)
			.limit_literal(PAGE);
	}
}

fn scheduled_runs(scan: Scan) -> Expr {
	// Periodic Worker discovery skips healthy leases. The scaler counts every
	// active lease, including those on Tasks with no other actionable work.
	let running = if scan.bounded {
		format!(
			"item.phase = 'running' AND (
            item.lease_expires_at IS NULL OR item.lease_expires_at <= statement_timestamp()
            OR COALESCE(item.stall_warned_at + interval '{} seconds',
                       item.last_progress_at + interval '{} seconds') <= statement_timestamp())",
			RECLAIM_AFTER_WARNING.num_seconds(),
			STALL_WARNING_AFTER.num_seconds()
		)
	} else {
		"item.phase = 'running'".into()
	};
	// Separate branches expose the ready, lease, retry and peer partial indexes.
	// A targeted wake already has the Task key, so use its Run index directly.
	let branches = [
		"item.phase = 'ready'",
		&running,
		"item.retry_wait_at <= statement_timestamp()",
		"item.peer_wait_deadline_at <= statement_timestamp()",
	];
	if scan.hint.is_some() {
		return Expr::exists(related("task_runs", &branches.join(" OR ")));
	}
	let by_deadline = |condition: &str| {
		// orm-query-exception: UNION ALL of scheduling indexes for a semi-join on the Task primary key.
		let mut ids = Query::select();
		ids.column(Alias::new("task_id"))
			.from_as(Alias::new("task_runs"), Alias::new("item"))
			.and_where(Expr::cust(condition));
		if let Some(id) = scan.cursor.tasks {
			ids.and_where(Expr::col(Alias::new("task_id")).gt(Expr::value(id)));
		}
		ids
	};
	let mut ids = by_deadline(branches[0]);
	for predicate in &branches[1..] {
		ids.union_all(by_deadline(predicate));
	}
	Expr::cust("t.id").in_subquery(ids)
}

fn tasks(scan: Scan) -> SelectStatement {
	let active = scheduled_runs(scan);
	let help = Expr::exists(related(
		"task_help_requests",
		"item.status = 'waiting' AND item.goal_revision = t.current_goal_revision",
	));
	let judge = related(
		"judgment_attempts",
		"item.finished_at IS NULL AND NOT item.discarded",
	);
	let candidate = related(
		"completion_candidates",
		"item.goal_revision = t.current_goal_revision AND item.status = 'pending_judgment'",
	);
	let participant = related(
		"task_runs",
		"item.role_kind = 'participant' AND item.phase IN ('ready','running','waiting_for_operation','waiting_for_human')",
	);
	let deferred = Expr::cust("t.status = 'active'")
		.and(Expr::not_exists(judge))
		.and(Expr::exists(candidate).or(Expr::not_exists(participant)));
	let dreaming =
		Expr::cust("w.dreaming_enabled AND t.ended_at IS NOT NULL").and(Expr::exists(related(
			"task_runs",
			"item.context_state #>> '{participation,dreaming_pending}' = 'true'",
		)));
	let exceptional = deferred.or(dreaming).or(stale()).or(Expr::exists(related(
		"task_runs",
		"item.phase = 'waiting_for_operation' AND item.wait_key = 'model_unbound:' || item.id::text",
	)));
	// orm-query-exception: project just the live Run scheduling fields and preserve Run-ID tie order.
	let runs = Query::select()
		.expr(Expr::cust(
			"COALESCE(jsonb_agg(jsonb_build_array(
            r.phase,r.role_kind,r.last_progress_at,r.lease_expires_at,
            r.wait_reason,r.retry_wait_at,r.peer_wait_deadline_at
        ) ORDER BY r.id),'[]'::jsonb)",
		))
		.from_as(Alias::new("task_runs"), Alias::new("r"))
		.and_where(Expr::cust(
			"r.workspace_id = t.workspace_id AND r.task_id = t.id",
		))
		.and_where(Expr::cust(LIVE))
		.to_owned();
	// orm-query-exception: waiting Help is capped independently before the Task Slot limit.
	let waiting = Query::select()
		.expr(Expr::cust(
			"COALESCE(jsonb_agg(h.created_at ORDER BY h.created_at,h.id),'[]'::jsonb)",
		))
		.from_as(Alias::new("task_help_requests"), Alias::new("h"))
		.and_where(Expr::cust(
			"h.workspace_id = t.workspace_id AND h.task_id = t.id
            AND h.status = 'waiting' AND h.goal_revision = t.current_goal_revision",
		))
		.to_owned();
	let table = |name, alias| TableRef::table_alias(Alias::new(name), Alias::new(alias));
	let mut q = Query::select();
	q.from_as(Alias::new("tasks"), Alias::new("t"))
		.inner_join(
			table("workspaces", "w"),
			Expr::cust("w.id = t.workspace_id"),
		)
		.inner_join(
			table("tenants", "tenant"),
			Expr::cust("tenant.id = w.tenant_id"),
		)
		.left_join(
			table("tenant_members", "tm"),
			Expr::cust("tm.tenant_id = w.tenant_id AND tm.identity_id = t.requester_identity_id"),
		)
		.left_join(
			table("workspace_members", "wm"),
			Expr::cust("wm.workspace_id = w.id AND wm.identity_id = t.requester_identity_id"),
		)
		.column((Alias::new("w"), Alias::new("tenant_id")))
		.column((Alias::new("w"), Alias::new("dreaming_enabled")))
		.columns(
			[
				"id",
				"workspace_id",
				"max_concurrency",
				"status",
				"updated_at",
			]
			.map(|c| (Alias::new("t"), Alias::new(c))),
		)
		.expr_as(Expr::cust(ACCESS), Alias::new("allowed"))
		.expr_as(
			Expr::cust("t.ended_at IS NOT NULL AND t.outcome_delivered_at IS NULL"),
			Alias::new("outcome"),
		)
		.expr_as(Expr::subquery(runs), Alias::new("runs"))
		.expr_as(Expr::subquery(waiting), Alias::new("requests"))
		.expr_as(exceptional.clone(), Alias::new("exceptional"))
		.and_where(active.or(help).or(exceptional).or(Expr::cust(
			"t.ended_at IS NOT NULL AND t.outcome_delivered_at IS NULL",
		)));
	if let Some((ws, task)) = scan.hint {
		q.and_where(Expr::cust("t.workspace_id").eq(Expr::value(ws.get())))
			.and_where(Expr::cust("t.id").eq(Expr::value(task.get())));
	}
	page(&mut q, "t.id", scan.cursor.tasks, scan.bounded);
	q
}

#[derive(serde::Deserialize)]
struct Run(
	RunPhase,
	RunKind,
	Time,
	Option<Time>,
	Option<String>,
	Option<Time>,
	Option<Time>,
);

struct Task {
	active: bool,
	ended: bool,
	dreaming: bool,
	slots: usize,
	runs: Vec<Run>,
	help: Vec<Time>,
}

impl Task {
	fn count(self, now: Time, units: &mut ActionableUnits) {
		let mut queue = Vec::new();
		let mut executing = 0;
		for Run(phase, kind, since, lease, reason, retry, peer) in self.runs {
			executing += usize::from(phase.is_executing());
			if phase == RunPhase::Running && lease.is_some_and(|end| end > now) {
				units.add(RunDemand::Active);
				continue;
			}
			let eligible = match kind {
				RunKind::Dreaming => self.ended && self.dreaming,
				RunKind::Participant | RunKind::GoalJudge => self.active,
			};
			if !eligible {
				continue;
			}
			match phase {
				RunPhase::Ready if reason.is_some() => queue.push((since, RunDemand::ReleasedWait)),
				RunPhase::Ready => queue.push((since, RunDemand::Ready)),
				RunPhase::Running => queue.push((since, RunDemand::ExpiredLease)),
				RunPhase::WaitingForOperation => {
					if let Some(at) = peer.or(retry).filter(|at| *at <= now) {
						queue.push((at, RunDemand::ReleasedWait));
					}
				}
				_ => {}
			}
		}
		if self.active {
			queue.extend(
				self.help
					.into_iter()
					.take(self.slots.saturating_sub(executing))
					.map(|at| (at, RunDemand::Ready)),
			);
		}
		queue.sort_by_key(|row| row.0);
		for (since, kind) in queue
			.into_iter()
			.take(self.slots.saturating_sub(units.active_runs as usize))
		{
			units.add(kind);
			units.oldest_wait = units.oldest_wait.max(now - since);
		}
	}
}

async fn scoped(tx: &mut Tx, ws: WorkspaceId, id: TaskId) -> Result<WorkspaceState> {
	for attempt in 1..=UNLOCKED_READS {
		match Box::pin(load_scope(tx, ws, Some(id))).await {
			Ok((state, _)) => return Ok(state),
			Err(error) if attempt == UNLOCKED_READS => return Err(error),
			Err(error) => {
				let error = app::Error::from(error);
				if !is_torn(&error) {
					return Err(error.into());
				}
			}
		}
	}
	unreachable!()
}

pub(super) async fn read(tx: &mut Tx, scan: Scan) -> Result<Page> {
	let mut found = Page::default();
	let (sql, args) = tasks(scan).build(PostgresQueryBuilder);
	let rows = TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await?;
	let now = clock(tx).await?;
	let full = scan.bounded && rows.len() == PAGE as usize;
	for row in rows {
		let row = Row::from_backend(row);
		let ws = WorkspaceId::from(row.try_get::<Uuid>("workspace_id")?);
		let id = row.try_get::<Uuid>("id")?;
		if full {
			found.next.tasks = Some(id);
		}
		let task = TaskId::from(id);
		let mut units = ActionableUnits::NONE;
		// Complex decisions depend on the Registry, judgment state or original billing receipt.
		// Only those Tasks need the domain's full decision, never their siblings.
		if row.try_get::<bool>("exceptional")? {
			units = scoped(tx, ws, task).await?.actionable_units(now)?;
		} else {
			if row.try_get::<bool>("outcome")? {
				units.undelivered_outcomes = 1;
				units.oldest_wait =
					(now - row.try_get::<Time>("updated_at")?).max(chrono::Duration::zero());
			}
			if row.try_get::<bool>("allowed")? {
				let status = row.try_get::<String>("status")?;
				Task {
					active: status == "active",
					ended: status != "active" && status != "waiting_for_human",
					dreaming: row.try_get("dreaming_enabled")?,
					slots: row.try_get::<i32>("max_concurrency")? as usize,
					runs: row.try_get("runs")?,
					help: row.try_get("requests")?,
				}
				.count(now, &mut units);
			}
		}
		found.add(
			row.try_get::<Uuid>("tenant_id")?.into(),
			ws,
			CandidateTarget::Task(task),
			units,
			now,
		);
	}
	if scan.hint.is_none() {
		housekeeping(tx, scan, &mut found, now).await?;
	}
	Ok(found)
}

async fn housekeeping(tx: &mut Tx, scan: Scan, found: &mut Page, now: Time) -> Result<()> {
	let mut uploads = Query::select();
	uploads
		.from_as(Alias::new("uploads"), Alias::new("u"))
		.inner_join(
			Alias::new("workspaces"),
			Expr::cust("workspaces.id = u.workspace_id"),
		)
		.column((Alias::new("workspaces"), Alias::new("tenant_id")))
		.columns(
			["id", "workspace_id", "expires_at", "completed_at"]
				.map(|c| (Alias::new("u"), Alias::new(c))),
		)
		.and_where(Expr::cust(
			"((u.completed_at IS NULL AND u.expires_at <= statement_timestamp())
            OR (u.completed_at IS NOT NULL AND u.parts <> '[]'::jsonb))",
		));
	page(&mut uploads, "u.id", scan.cursor.uploads, scan.bounded);
	let (sql, args) = uploads.build(PostgresQueryBuilder);
	let rows = TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await?;
	let full = scan.bounded && rows.len() == PAGE as usize;
	for row in rows {
		let row = Row::from_backend(row);
		if full {
			found.next.uploads = Some(row.try_get("id")?);
		}
		let mut units = ActionableUnits::NONE;
		units.expired_leases = 1;
		if row.try_get::<Option<Time>>("completed_at")?.is_none() {
			units.oldest_wait =
				(now - row.try_get::<Time>("expires_at")?).max(chrono::Duration::zero());
		}
		found.add(
			row.try_get::<Uuid>("tenant_id")?.into(),
			row.try_get::<Uuid>("workspace_id")?.into(),
			CandidateTarget::Upload(row.try_get("id")?),
			units,
			now,
		);
	}

	// Pending events can wake a matching Task even when its Duty is busy.
	let busy = Query::select()
		.expr(Expr::cust("1"))
		.from_as(Alias::new("duty_events"), Alias::new("e"))
		.inner_join(
			Alias::new("tasks"),
			Expr::cust("tasks.duty_event_id = e.id AND tasks.workspace_id = e.workspace_id"),
		)
		.and_where(Expr::cust(
			"e.duty_id = d.id AND e.workspace_id = d.workspace_id AND tasks.ended_at IS NULL",
		))
		.to_owned();
	let waits = Query::select()
		.expr(Expr::cust("1"))
		.from_as(Alias::new("task_runs"), Alias::new("r"))
		.inner_join(
			Alias::new("tasks"),
			Expr::cust("tasks.id = r.task_id AND tasks.workspace_id = r.workspace_id"),
		)
		.and_where(Expr::cust(
			"tasks.ended_at IS NULL AND r.workspace_id = e.workspace_id
            AND r.phase = 'waiting_for_operation'
            AND r.wait_key = 'duty:' || e.duty_id::text || ':' || e.external_event_key",
		))
		.to_owned();
	let pending = || {
		// orm-query-exception: correlate pending Duty events to the outer scheduler row.
		Query::select()
			.from_as(Alias::new("duty_events"), Alias::new("e"))
			.and_where(Expr::cust(
				"e.duty_id = d.id AND e.workspace_id = d.workspace_id AND e.outcome = 'pending'",
			))
			.to_owned()
	};
	let events = pending()
		.expr(Expr::cust(
			"jsonb_agg(jsonb_build_array(e.coalesce_key,e.next_attempt_at) ORDER BY e.received_at,e.id)",
		))
		.to_owned();
	let matching = pending()
		.column((Alias::new("e"), Alias::new("next_attempt_at")))
		.and_where(Expr::exists(waits))
		.order_by_expr(Expr::cust("e.received_at"), Order::Asc)
		.order_by_expr(Expr::cust("e.id"), Order::Asc)
		.limit_literal(1)
		.to_owned();
	// orm-query-exception: one row per enabled Duty with its first match and coalescing keys.
	let mut duties = Query::select();
	duties
		.from_as(Alias::new("duties"), Alias::new("d"))
		.columns(
			[
				"id",
				"workspace_id",
				"tenant_id",
				"next_due_at",
				"coalesce_by_key",
			]
			.map(Alias::new),
		)
		.expr_as(Expr::exists(busy), Alias::new("busy"))
		.expr_as(Expr::subquery(matching), Alias::new("matching"))
		.expr_as(Expr::subquery(events), Alias::new("events"))
		.and_where(Expr::cust(
			"d.status = 'enabled' AND d.requester_identity_id IS NOT NULL",
		))
		.and_where(
			Expr::cust("d.next_due_at <= statement_timestamp()")
				.or(Expr::exists(pending().expr(Expr::cust("1")).to_owned())),
		);
	page(&mut duties, "d.id", scan.cursor.duties, scan.bounded);
	let (sql, args) = duties.build(PostgresQueryBuilder);
	let rows = TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await?;
	let full = scan.bounded && rows.len() == PAGE as usize;
	for row in rows {
		let row = Row::from_backend(row);
		let id = row.try_get("id")?;
		if full {
			found.next.duties = Some(id);
		}
		let mut event = row.try_get::<Option<Time>>("matching")?;
		if event.is_none()
			&& !row.try_get::<bool>("busy")?
			&& let Some(events) = row.try_get::<Option<Vec<(Option<String>, Time)>>>("events")?
		{
			let mut keys = BTreeSet::new();
			let coalesce = row.try_get::<bool>("coalesce_by_key")?;
			for (key, at) in events.into_iter().rev() {
				if !coalesce || key.is_none_or(|k| keys.insert(k)) {
					event = Some(at);
				}
			}
		}
		if let Some(due) = row
			.try_get::<Option<Time>>("next_due_at")?
			.into_iter()
			.chain(event)
			.min()
			.filter(|due| *due <= now)
		{
			let mut units = ActionableUnits::NONE;
			units.due_duties = 1;
			found.add(
				row.try_get::<Uuid>("tenant_id")?.into(),
				row.try_get::<Uuid>("workspace_id")?.into(),
				CandidateTarget::Duty(id),
				units,
				due,
			);
		}
	}
	Ok(())
}

pub(super) async fn deadline(tx: &mut Tx) -> Result<Option<Time>> {
	// Each scalar subquery takes one entry from its partial index. All share the same clock.
	let sources = [
		(
			"task_runs",
			"peer_wait_deadline_at",
			"peer_wait_deadline_at IS NOT NULL",
		),
		("task_runs", "retry_wait_at", "retry_wait_at IS NOT NULL"),
		("task_runs", "lease_expires_at", "phase = 'running'"),
		(
			"work_claims",
			"expires_at",
			"released_at IS NULL AND cardinality(waiting_run_ids) > 0",
		),
		(
			"duties",
			"next_due_at",
			"status = 'enabled' AND requester_identity_id IS NOT NULL",
		),
		("uploads", "expires_at", "completed_at IS NULL"),
		("duty_events", "next_attempt_at", "outcome = 'pending'"),
	];
	let mut deadlines = Query::select();
	for (i, (table, column, predicate)) in sources.iter().enumerate() {
		// orm-query-exception: ordered scalar subquery over a partial deadline index.
		let next = Query::select()
			.column(Alias::new(*column))
			.from(Alias::new(*table))
			.and_where(Expr::cust(*predicate))
			.and_where(Expr::col(Alias::new(*column)).gt(Expr::cust("statement_timestamp()")))
			.order_by(Alias::new(*column), Order::Asc)
			.limit_literal(1)
			.to_owned();
		deadlines.expr_as(Expr::subquery(next), Alias::new(format!("due{i}")));
	}
	let (sql, args) = deadlines.build(PostgresQueryBuilder);
	let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(args)).await?;
	let row = Row::from_backend(row);
	let mut next = None;
	for i in 0..sources.len() {
		if let Some(at) = row.try_get::<Option<Time>>(&format!("due{i}"))? {
			next = Some(next.map_or(at, |t: Time| t.min(at)));
		}
	}
	Ok(next)
}
