//! How the Runs of a Workspace are doing and have been doing (ADR 0293). It reads Aidash's own
//! records, so it needs no telemetry backend.
use super::*;
use crate::{
	models::{ExecutionPods, RunActivities, RunPhaseTransitions},
	telemetry::runs::{deferred, presentation_latency},
};
use aidash_domain::{
	CheckpointPolicy, EnvironmentPodState, HarnessKind, ImageIdentity, RunActivityKind, RunAlert,
	RunCondition, RunEnvironment, RunPhase, WaitReason,
	budgets::{Reservation, ReservationState},
	run_environment::{
		CheckpointView, PodEnvironmentView, RecoveryStatus, RecoveryView, SaveState, SaveView,
		StorageUse,
	},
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
struct NoticeDelivery {
	p50_ms: Option<i64>,
	p95_ms: Option<i64>,
	interruptions: u64,
	downgraded: u64,
	deferred: u64,
	peer_waiting_runs: u64,
}

#[derive(Serialize)]
struct RunEnvironmentStatus {
	run: RunLink,
	#[serde(flatten)]
	environment: RunEnvironment,
}

#[derive(Serialize)]
struct Monitoring {
	environments: Vec<RunEnvironmentStatus>,
	notice_delivery: NoticeDelivery,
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
	environments: BTreeMap<RunId, (RunLink, RunEnvironment)>,
	peer_waiting_runs: u64,
	deferred: u64,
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
		quota_bytes: u64,
		at: DateTime<Utc>,
	) -> Result<Self> {
		// This also checks that the person may look at all.
		let alerts = state.run_alerts(person, at)?;
		let window = Window::of(minutes, at);
		let mut environments = BTreeMap::new();
		let mut peer_waiting_runs = 0;
		let mut deferrals = 0;
		let (mut runs, mut alive, mut stalled) = (BTreeMap::new(), Vec::new(), Vec::new());
		for task in state.tasks.values() {
			for run in task.runs.values() {
				if !run.phase.has_ended() {
					peer_waiting_runs += u64::from(run.wait_reason == Some(WaitReason::Peer));
					deferrals += task.contexts.get(&run.id).map_or(0, deferred);
				}
				let link = RunLink {
					task_id: task.task.id,
					task_title: task.task.title.clone(),
					run_id: run.id,
					agent_id: run.agent_id.clone(),
				};
				if !run.phase.has_ended() {
					let mut env = task.environment(run.id)?;
					if let Some(pinned) = task.pinned_image(run.id)? {
						let img = env.base_image.get_or_insert_with(|| {
							ImageIdentity::from_reference(&pinned.reference)
						});
						if let Some(replaced) = &pinned.replaced {
							img.replaced_reason = Some(replaced.reason.clone());
						}
						if let Some(w) = state.registry.withdrawn_digests.get(&pinned.digest) {
							img.standing = Some(w.kind.as_str().to_owned());
							img.grace_until = w.grace_until;
						} else if let Some(img_id) = pinned.image_id
							&& let Some(ti) = state.registry.images.get(&img_id)
							&& let Some(w) = &ti.withdrawal
						{
							img.standing = Some(w.kind.as_str().to_owned());
							img.grace_until = w.grace_until;
						}
					} else if env.base_image.is_none()
						&& let Some(image) = task.kept::<String>(run.id, "execution_image")?
					{
						env.base_image = Some(ImageIdentity::from_reference(&image));
					}
					let ledger = task.scratch_ledger(run.id)?;
					let work = aidash_harness::acp::WorkCheckpoints::load(task, run.id)?;
					let has_ledger = ledger.newest().is_some()
						|| ledger.recovery().is_some()
						|| ledger.failure().is_some()
						|| ledger.retained_bytes() > 0;
					let has_acp_work = work.latest.is_some()
						|| work.fallback.is_some()
						|| work.failed_at.is_some()
						|| work.recovery_gap;
					if has_ledger {
						// M4 & R2-L1: Always derive checkpoint, retained bytes, and Deployment
						// quota authoritatively from the live ledger and current setting.
						env.checkpoint = ledger.newest().map(|copy| CheckpointView {
							saved_at: copy.saved_at,
							bytes: copy.bytes,
							archive_bytes: copy.archive.size,
							purpose: copy.purpose,
						});
						env.storage = StorageUse {
							used_bytes: ledger.retained_bytes(),
							quota_bytes,
						};
					} else if has_acp_work {
						// M6 & R2-L1: Reflect ACP WorkCheckpoints authoritatively, including fallback size.
						env.checkpoint = work.latest.as_ref().map(|latest| CheckpointView {
							saved_at: latest.saved_at,
							bytes: latest.size,
							archive_bytes: latest.size,
							purpose: aidash_domain::CheckpointPurpose::Release,
						});
						env.storage = StorageUse {
							used_bytes: work.retained_bytes(),
							quota_bytes,
						};
					} else {
						env.storage.quota_bytes = quota_bytes;
					}
					if let Some(failure) = ledger.failure() {
						env.save = SaveView::from_failure(Some(failure), env.save.unsaved_since);
					} else if env.save.state == SaveState::Saved
						&& let Some(failed_at) = work.failed_at
					{
						env.save = SaveView {
							state: SaveState::Unsaved,
							since: Some(failed_at),
							reason: Some("storage".into()),
							unsaved_since: env.save.unsaved_since.or(Some(failed_at)),
						};
					}
					if let Some(report) = ledger.recovery() {
						env.recovery = RecoveryView::from_report(Some(report));
					} else if env.recovery.status == RecoveryStatus::None {
						if work.recovery_gap {
							env.recovery = RecoveryView {
								status: if work.latest.is_some() {
									RecoveryStatus::Previous
								} else {
									RecoveryStatus::Lost
								},
								at: None,
								gap: true,
								rebuild_needed: false,
							};
						} else if run.scratch_gap_detected {
							env.recovery = RecoveryView {
								status: RecoveryStatus::Lost,
								at: None,
								gap: true,
								rebuild_needed: false,
							};
						}
					}
					environments.insert(run.id, (link.clone(), env));
				}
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
			environments,
			peer_waiting_runs,
			deferred: deferrals,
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
	let quota_bytes = std::env::var("AIDASH_CHECKPOINT_QUOTA_BYTES")
		.ok()
		.and_then(|v| v.parse::<u64>().ok())
		.filter(|b| *b >= CheckpointPolicy::MIN_QUOTA_BYTES)
		.unwrap_or_else(|| CheckpointPolicy::default().quota_bytes);
	let person = actor.person;
	let mut now = store
		.read_workspace(outside, ws, move |state, at| {
			Now::of(state, person, minutes, quota_bytes, at)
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
	let (recorded_from, mut conditions, calls, turns, notice_delivery, pods) = store
		.workspace_tx(outside, ws, async |tx| {
			let from = recorded_from(tx, ws).await?;
			let conditions = conditions(tx, ws, alive, window.start).await?;
			let calls = calls(tx, ws, window.start).await?;
			let turns = turns(tx, ws, asked_since).await?;
			let notices = deliveries(tx, ws, window.start, &now).await?;
			let pods = execution_pods(tx, ws).await?;
			Ok((from, conditions, calls, turns, notices, pods))
		})
		.await?;
	for (run_id, (pod_view, pod_image)) in pods {
		if let Some((_, env)) = now.environments.get_mut(&run_id) {
			env.pod = pod_view;
			if env.base_image.is_none() && !pod_image.is_empty() {
				env.base_image = Some(ImageIdentity::from_reference(&pod_image));
			}
		}
	}
	let environments: Vec<RunEnvironmentStatus> = now
		.environments
		.into_values()
		.filter(|(_, env)| env.has_data())
		.map(|(run, environment)| RunEnvironmentStatus { run, environment })
		.collect();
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
		environments,
		notice_delivery,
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

async fn execution_pods(
	tx: &mut Tx,
	ws: WorkspaceId,
) -> crate::Result<BTreeMap<RunId, (PodEnvironmentView, String)>> {
	let rows = ExecutionPods::objects()
		.filter(ExecutionPods::field_workspace_id().eq(ws.get()))
		.all_with_executor(tx)
		.await?;
	let mut out = BTreeMap::new();
	for row in rows {
		let state: aidash_domain::RunPodState = row.state.parse()?;
		let reason: aidash_domain::PodReason = row.reason.parse()?;
		let pod_generation = u64::try_from(row.pod_generation).ok();
		let replacements = u32::try_from(row.replacements).unwrap_or(0);
		let env_state: EnvironmentPodState = state.into();
		let view = PodEnvironmentView {
			state: env_state,
			pod_generation,
			node: row.node,
			since: Some(row.updated_at),
			idle_until: row
				.release_at
				.filter(|_| state == aidash_domain::RunPodState::Idle),
			replacements,
			reason: Some(reason),
		};
		out.insert(row.run_id.into(), (view, row.image));
	}
	Ok(out)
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

async fn deliveries(
	tx: &mut Tx,
	ws: WorkspaceId,
	start: DateTime<Utc>,
	now: &Now,
) -> crate::Result<NoticeDelivery> {
	let rows = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws.get()))
		.filter(
			RunActivities::field_activity_kind().eq(RunActivityKind::NoticeDelivered.to_string()),
		)
		.filter(RunActivities::field_started_at().gte(start))
		.filter(RunActivities::field_started_at().lte(now.at))
		.order_by(&["stream_seq"])
		.all_with_executor(tx)
		.await?;
	#[derive(Default)]
	struct Delivery {
		latency_ms: Option<i64>,
		interrupted: bool,
		downgraded: bool,
	}
	let mut notices = BTreeMap::<_, Delivery>::new();
	for row in rows {
		let Some(id) = row.payload["notice_id"].as_str() else {
			continue;
		};
		let delivery = notices.entry((row.run_id, id.to_owned())).or_default();
		delivery.interrupted |= row.payload["interrupted"] == true;
		delivery.downgraded |= row.payload["delivery_state"] == "downgraded";
		if delivery.latency_ms.is_none() {
			delivery.latency_ms = row.payload.as_object().and_then(presentation_latency);
		}
	}
	let mut samples: Vec<_> = notices.values().filter_map(|n| n.latency_ms).collect();
	samples.sort_unstable();
	let percentile = |percent: usize| {
		let rank = (samples.len() * percent).div_ceil(100);
		samples.get(rank.checked_sub(1)?).copied()
	};
	let finished = RunActivities::objects()
		.filter(RunActivities::field_workspace_id().eq(ws.get()))
		.filter(
			RunActivities::field_activity_kind().eq(RunActivityKind::AcpTurnFinished.to_string()),
		)
		.filter(RunActivities::field_finished_at().gte(Some(start)))
		.filter(RunActivities::field_finished_at().lte(Some(now.at)))
		.all_with_executor(tx)
		.await?;
	let closed = finished
		.iter()
		.filter_map(|r| r.payload["deferred_urgent_count"].as_u64())
		.sum::<u64>();
	Ok(NoticeDelivery {
		p50_ms: percentile(50),
		p95_ms: percentile(95),
		interruptions: notices.values().filter(|n| n.interrupted).count() as u64,
		downgraded: notices.values().filter(|n| n.downgraded).count() as u64,
		deferred: now.deferred + closed,
		peer_waiting_runs: now.peer_waiting_runs,
	})
}
