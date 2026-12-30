//! How the Runs of a Workspace are doing and have been doing (ADR 0293). It reads Aidash's own
//! records, so it needs no telemetry backend.
use super::*;
use crate::models::{RunActivities, RunPhaseTransitions};
use aidash_domain::{
	HarnessKind, RunActivityKind, RunAlert, RunCondition, RunPhase,
	budgets::{Reservation, ReservationState},
};
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{AtomicTransaction as Tx, Model, execution::convert_values},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

mod series;
use series::{
	Call, Condition, LatencyBucket, RunLink, Sample, StateBucket, ToolFailure, Turn, UsageBucket,
	Window,
};

const DEFAULT_MINUTES: i64 = 360;

/// The wait for a provider begins in the transaction that also records the turn it belongs to, but
/// the two times can be rounded apart.
const ROUNDING: chrono::Duration = chrono::Duration::seconds(1);

#[derive(Serialize)]
struct Monitoring {
	generated_at: DateTime<Utc>,
	window_minutes: i64,
	bucket_minutes: i64,
	transitions_recorded_from: Option<DateTime<Utc>>,
	alerts: Vec<RunAlert>,
	state_series: Vec<StateBucket>,
	reply_latency_series: Vec<LatencyBucket>,
	tool_failures: Vec<ToolFailure>,
	usage_series: Vec<UsageBucket>,
}

/// What the state of the Workspace itself tells.
struct Now {
	at: DateTime<Utc>,
	alerts: Vec<RunAlert>,
	runs: BTreeMap<RunId, RunLink>,
	/// The Runs that went on at any time in the window.
	alive: Vec<RunId>,
	/// Active `Running` Runs that crossed the stall threshold without a Worker writing a row yet.
	stalled: Vec<(RunId, DateTime<Utc>)>,
	/// The model calls that ended or lost their reply in the window, and the tokens of each.
	settled: Vec<(Reservation, u64, u64)>,
	/// The Runs with a call since the window began, whether or not it was answered.
	calls: BTreeMap<RunId, BTreeSet<Uuid>>,
}

impl Now {
	fn of(
		state: &WorkspaceState,
		person: IdentityId,
		minutes: i64,
		at: DateTime<Utc>,
	) -> Result<Self> {
		// This also checks that the person may look at all.
		let alerts = state.run_alerts(person, at)?;
		let window = Window::of(minutes, at);
		let (mut runs, mut alive, mut stalled) = (BTreeMap::new(), Vec::new(), Vec::new());
		for task in state.tasks.values() {
			for run in task.runs.values() {
				let link = RunLink {
					task_id: task.task.id,
					task_title: task.task.title.clone(),
					run_id: run.id,
					agent_id: run.agent_id.clone(),
				};
				runs.insert(run.id, link);
				let changed = task.run_phase_changed_at.get(&run.id);
				if !run.phase.has_ended() || changed.is_some_and(|at| *at >= window.start) {
					alive.push(run.id);
				}
				if run.phase == RunPhase::Running {
					let stall_at =
						run.last_progress_at + aidash_domain::task::run::STALL_WARNING_AFTER;
					if stall_at <= at {
						stalled.push((run.id, stall_at));
					}
				}
			}
		}
		let (mut settled, mut calls) = (Vec::new(), BTreeMap::<_, BTreeSet<_>>::new());
		for call in state.reservations.values() {
			if call.created_at >= window.start {
				let ids = calls.entry(call.run_id).or_default();
				ids.insert(call.attempt_id.get());
			}
			let ended_at = call.settled_at.unwrap_or(call.created_at);
			if call.state != ReservationState::Dispatched && ended_at >= window.start {
				let usage = state.inference_usage.get(&call.attempt_id);
				let input = usage.and_then(|usage| usage.input_tokens);
				let output = usage.and_then(|usage| usage.output_tokens);
				settled.push((
					call.clone(),
					input.unwrap_or_default(),
					output.unwrap_or_default(),
				));
			}
		}
		Ok(Self {
			at,
			alerts,
			runs,
			alive,
			stalled,
			settled,
			calls,
		})
	}
}

fn minutes(req: &Request) -> Result<i64> {
	let Some(asked) = req.query.get("window_minutes") else {
		return Ok(DEFAULT_MINUTES);
	};
	asked
		.parse()
		.map_err(|_| Error::Invalid("Expected a number of minutes".into()))
}

pub(super) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
	req: &Request,
) -> crate::Result<Reply> {
	require_person(actor)?;
	let minutes = Window::clamp(minutes(req).map_err(semantic)?);
	let person = actor.person;
	let now = store
		.read_workspace(outside, ws, move |state, at| {
			Now::of(state, person, minutes, at)
		})
		.await
		.map_err(semantic)?;
	let window = Window::of(minutes, now.at);
	let asked_since = now
		.settled
		.iter()
		.map(|(call, ..)| call.created_at)
		.min()
		.map_or(window.start, |first| first.min(window.start))
		- ROUNDING;
	let alive = &now.alive;
	let (recorded_from, mut conditions, calls, turns) = store
		.workspace_tx(outside, ws, async |tx| {
			let from = recorded_from(tx, ws).await?;
			let conditions = conditions(tx, ws, alive, window.start).await?;
			let calls = calls(tx, ws, window.start).await?;
			Ok((from, conditions, calls, turns(tx, ws, asked_since).await?))
		})
		.await?;
	series::add_derived_stalls(&mut conditions, &now.stalled);
	let whole_turns: BTreeSet<Uuid> = turns.iter().filter_map(|turn| turn.operation).collect();
	// The gateway already measures each request of a harness that goes through it.
	let metered: BTreeSet<RunId> = now
		.calls
		.iter()
		.filter(|(_, ids)| !ids.is_subset(&whole_turns))
		.map(|(run, _)| *run)
		.collect();
	let mut replies = series::replies_between_calls(&calls, &turns);
	replies.retain(|reply| !metered.contains(&reply.run));
	replies.extend(now.settled.iter().filter_map(|(call, ..)| {
		let is_reply = call.state == ReservationState::Completed
			&& !whole_turns.contains(&call.attempt_id.get());
		let at = call.settled_at.filter(|_| is_reply)?;
		Some(Sample {
			run: call.run_id,
			at,
			took: at - call.created_at,
		})
	}));
	Reply::json(Monitoring {
		generated_at: now.at,
		window_minutes: minutes,
		bucket_minutes: window.bucket_minutes(),
		transitions_recorded_from: recorded_from,
		state_series: window.states(&conditions, &now.runs, now.at),
		reply_latency_series: window.latencies(&replies, &now.runs),
		tool_failures: series::tool_failures(&calls, &now.runs),
		usage_series: window.usage(&now.settled, &now.runs),
		alerts: now.alerts,
	})
}

async fn recorded_from(tx: &mut Tx, ws: WorkspaceId) -> crate::Result<Option<DateTime<Utc>>> {
	Ok(RunPhaseTransitions::objects()
		.filter(RunPhaseTransitions::field_workspace_id().eq(ws.get()))
		.order_by(&["recorded_at"])
		.limit(1)
		.all_with_executor(tx)
		.await?
		.pop()
		.map(|row| row.recorded_at))
}

/// What `runs` were doing since `start`: the condition that each was in at that time, and all
/// later ones.
async fn conditions(
	tx: &mut Tx,
	ws: WorkspaceId,
	runs: &[RunId],
	start: DateTime<Utc>,
) -> crate::Result<Vec<Condition>> {
	if runs.is_empty() {
		return Ok(Vec::new());
	}
	let condition = |run: Uuid, at, phase: &str, is_stalled| -> crate::Result<Condition> {
		let phase: RunPhase = phase.parse()?;
		Ok(Condition {
			run: run.into(),
			since: at,
			is: RunCondition::of(phase, is_stalled),
		})
	};
	let column = |name| Expr::col(Alias::new(name));
	// orm-query-exception: DISTINCT ON takes the last row of each Run without reading its past.
	let (sql, args) = Query::select()
		.distinct_on([Alias::new("run_id")])
		.columns(["run_id", "phase", "stalled", "recorded_at"].map(Alias::new))
		.from(Alias::new("run_phase_transitions"))
		.and_where(column("workspace_id").eq(Expr::value(ws.get())))
		.and_where(column("run_id").is_in(runs.iter().map(|run| Expr::value(run.get()))))
		.and_where(column("recorded_at").lt(Expr::value(start)))
		.order_by(Alias::new("run_id"), Order::Asc)
		.order_by(Alias::new("recorded_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.build(PostgresQueryBuilder);
	let mut found = Vec::new();
	for row in TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await? {
		found.push(condition(
			row.get("run_id")?,
			row.get("recorded_at")?,
			&row.get::<String>("phase")?,
			row.get("stalled")?,
		)?);
	}
	let later = RunPhaseTransitions::objects()
		.filter(RunPhaseTransitions::field_workspace_id().eq(ws.get()))
		.filter(RunPhaseTransitions::field_recorded_at().gte(start))
		.order_by(&["recorded_at", "id"])
		.all_with_executor(tx)
		.await?;
	for row in later {
		found.push(condition(
			row.run_id,
			row.recorded_at,
			&row.phase,
			row.stalled,
		)?);
	}
	Ok(found)
}

/// One row for each tool call since `start`, whatever number of records its harness told it in.
async fn calls(tx: &mut Tx, ws: WorkspaceId, start: DateTime<Utc>) -> crate::Result<Vec<Call>> {
	const OVER: &str = "status IN ('done', 'completed', 'failed', 'rejected')";
	let column = |name| Expr::col(Alias::new(name));
	let kinds = [
		RunActivityKind::ToolCall,
		RunActivityKind::ToolUpdate,
		RunActivityKind::CoordinationCall,
		RunActivityKind::SourceRead,
	];
	let mut query = Query::select();
	// orm-query-exception: GROUP BY an expression over JSON, with filtered aggregates.
	query
		.column(Alias::new("run_id"))
		.from(Alias::new("run_activities"))
		.and_where(column("workspace_id").eq(Expr::value(ws.get())))
		.and_where(column("started_at").gte(Expr::value(start)))
		.and_where(
			column("activity_kind").is_in(kinds.map(|kind| Expr::value(kind.as_str().to_owned()))),
		)
		// The others are copies that an External Agent took along, and no calls.
		.and_where(Expr::cust(
			"(activity_kind <> 'source_read' OR payload->>'tool_call_id' IS NOT NULL)",
		))
		.group_by_col(Alias::new("run_id"))
		// Only a harness tells about one call in several rows.
		.group_by_expr(Expr::cust("COALESCE(payload->>'toolCallId', id::text)").into());
	for (name, value) in [
		(
			"tool",
			// The title of a call that a harness made can be anything.
			"COALESCE(MAX(payload->>'tool_name'), MAX(payload->>'kind'), \
			 MAX(label) FILTER (WHERE activity_kind NOT IN ('tool_call', 'tool_update') \
			 OR harness_kind = 'internal_model'), 'other')"
				.to_owned(),
		),
		("harness", "MAX(harness_kind)".to_owned()),
		("is_over", format!("COALESCE(BOOL_OR({OVER}), false)")),
		(
			"has_failed",
			"COALESCE(BOOL_OR(status IN ('failed', 'rejected')), false)".to_owned(),
		),
		("opened_at", "MIN(started_at)".to_owned()),
		(
			"closed_at",
			format!(
				"COALESCE(MIN(COALESCE(finished_at, started_at)) FILTER (WHERE {OVER}), \
				 MAX(started_at))"
			),
		),
	] {
		query.expr_as(Expr::cust(value), Alias::new(name));
	}
	let (sql, args) = query.build(PostgresQueryBuilder);
	let mut found = Vec::new();
	for row in TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await? {
		let harness: HarnessKind = row.get::<String>("harness")?.parse()?;
		let is_over: bool = row.get("is_over")?;
		let closed_at: DateTime<Utc> = row.get("closed_at")?;
		found.push(Call {
			run: row.get::<Uuid>("run_id")?.into(),
			tool: row.get("tool")?,
			is_external: harness.is_external(),
			has_failed: row.get("has_failed")?,
			opened_at: row.get("opened_at")?,
			closed_at: is_over.then_some(closed_at),
		});
	}
	Ok(found)
}

/// The turns that External Agents have begun since `start`.
async fn turns(tx: &mut Tx, ws: WorkspaceId, start: DateTime<Utc>) -> crate::Result<Vec<Turn>> {
	let kind = RunActivityKind::AcpTurnStarted.as_str().to_owned();
	let rows = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws.get()))
		.filter(RunActivities::field_activity_kind().eq(kind))
		.filter(RunActivities::field_started_at().gte(start))
		.all_with_executor(tx)
		.await?;
	Ok(rows
		.into_iter()
		.map(|row| Turn {
			run: row.run_id.into(),
			operation: row.payload["operation_id"]
				.as_str()
				.and_then(|id| id.parse().ok()),
			since: row.started_at,
		})
		.collect())
}
