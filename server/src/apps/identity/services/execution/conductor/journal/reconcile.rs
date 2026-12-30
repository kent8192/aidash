//! 30-second Subnode Journal reconciler (#1732).
//!
//! Absorbs `task_plan_node_stops` reconciliation and ensures every unconfirmed
//! `EndKind::Node` / `EndKind::Run` or missed terminal `RunEnded` converges.
//! Node stops do not wait for it: the generation loop sends them with
//! [`reconcile_node_stops`] (#2685).
use super::{Saved, read};
use crate::{
	Result,
	apps::execution::models::{RunInput, subnode_journal::batch},
	database::native,
	federation::Federation,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	RunControlAction, RunPhase, Task, TaskStatus,
	topology::journal::{Change, EndKind},
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Func, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use std::{
	collections::{BTreeMap, HashMap},
	sync::{Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const WARN_AFTER_MINUTES: i64 = 10;

static SETTLED: OnceLock<Mutex<HashMap<Uuid, i64>>> = OnceLock::new();
static NODE_WORK: OnceLock<Mutex<HashMap<Uuid, NodeWork>>> = OnceLock::new();
static LAST_REMOTE_STOP: OnceLock<Mutex<HashMap<Uuid, (Instant, bool)>>> = OnceLock::new();

fn settled_cache() -> &'static Mutex<HashMap<Uuid, i64>> {
	SETTLED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A team that handed Tasks to a Node, as the database has it now.
struct NodeTeam {
	subnode: Uuid,
	tenant: String,
	/// The newest Journal event.
	sequence: i64,
	/// Node Tasks that have not ended.
	unfinished: i64,
}

/// What [`reconcile_node_stops`] knew about a [`NodeTeam`] when it last read it.
#[derive(Clone, Debug)]
struct NodeWork {
	sequence: i64,
	unfinished: i64,
	/// Node Tasks whose stop no Node had confirmed.
	stops: Vec<Uuid>,
	/// When those stops were last asked for.
	asked: Instant,
}

impl NodeWork {
	/// Read the Journal again once it moved or a Node Task ended, and when a
	/// Node has left a stop unanswered for a whole interval.
	fn is_due(&self, sequence: i64, unfinished: i64, now: Instant) -> bool {
		self.sequence != sequence || self.unfinished != unfinished || self.is_overdue(now)
	}

	/// Ask for a stop once per interval, however often the Journal moves:
	/// asking takes the Card and the Tenant's exclusive authority lock. Only a
	/// new stop, or a Node Task that ended, does not wait.
	fn must_ask(&self, stops: &[Uuid], unfinished: i64, now: Instant) -> bool {
		stops.iter().any(|stop| !self.stops.contains(stop))
			|| (!stops.is_empty() && (self.unfinished != unfinished || self.is_overdue(now)))
	}

	fn is_overdue(&self, now: Instant) -> bool {
		!self.stops.is_empty() && now.saturating_duration_since(self.asked) >= RECONCILE_INTERVAL
	}
}

fn node_work() -> std::sync::MutexGuard<'static, HashMap<Uuid, NodeWork>> {
	NODE_WORK
		.get_or_init(|| Mutex::new(HashMap::new()))
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn remote_stop_cache() -> &'static Mutex<HashMap<Uuid, (Instant, bool)>> {
	LAST_REMOTE_STOP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn should_send_remote_stop(task: Uuid, is_terminal: bool) -> bool {
	let Ok(mut map) = remote_stop_cache().lock() else {
		return true;
	};
	let now = Instant::now();
	if let Some(&(last, was_terminal)) = map.get(&task)
		&& was_terminal == is_terminal
		&& now.saturating_duration_since(last) < RECONCILE_INTERVAL
	{
		return false;
	}
	map.insert(task, (now, is_terminal));
	true
}

fn clear_remote_stop_cache(task: Uuid) {
	if let Ok(mut map) = remote_stop_cache().lock() {
		map.remove(&task);
	}
}

fn terminal_run_phase(phase: &str) -> Option<RunPhase> {
	match phase {
		"COMPLETED" => Some(RunPhase::Completed),
		"FAILED" => Some(RunPhase::Failed),
		"CANCELLED" => Some(RunPhase::Cancelled),
		_ => None,
	}
}

pub(crate) async fn node_stop_requested(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<bool> {
	let subnode: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff_card_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	.flatten();
	let Some(subnode) = subnode else {
		return Ok(false);
	};
	let Some(saved) = read(tx, subnode).await? else {
		return Ok(false);
	};
	Ok(saved.state.has_unconfirmed_node_stop(task)
		|| saved
			.state
			.seen
			.contains_key(&format!("node-stop-confirmed:{task}")))
}

pub(crate) async fn node_stop_requested_for_grant(
	tx: &mut dyn TransactionExecutor,
	grant: Uuid,
) -> Result<bool> {
	let task: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match task {
		Some(task) => node_stop_requested(tx, task).await,
		None => Ok(false),
	}
}

struct PendingRemoteNodeStop {
	task: Uuid,
	grants: Vec<Uuid>,
	conductor: Option<Uuid>,
	is_terminal: bool,
}

pub(crate) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let streams: Vec<(Uuid, i64)> = native::query_as(
		&Query::select()
			.column(Alias::new("subnode"))
			.expr_as(Func::max(Expr::col("sequence").into()), Alias::new("seq"))
			.from(Alias::new("subnode_journal_events"))
			.group_by_col(Alias::new("subnode"))
			.order_by(Alias::new("subnode"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["subnode", "seq"])
	.fetch_all(f.store.pool.in_scope_with(outside, &scope))
	.await?;

	let candidates: Vec<(Uuid, i64)> = {
		let cache = settled_cache()
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		streams
			.into_iter()
			.filter(|(subnode, seq)| cache.get(subnode) != Some(seq))
			.collect()
	};

	for (subnode, _) in candidates {
		if let Err(error) = reconcile_subnode(outside, f, &scope, subnode).await {
			tracing::warn!(%subnode, %error, "Subnode journal reconcile failed");
		}
	}
	reconcile_cards(outside, f, &scope).await?;
	super::super::migration::nodes::reconcile(outside, f, &scope).await
}

/// The part of the reconciler that cannot wait [`RECONCILE_INTERVAL`]: a stop of
/// a Task that another Node runs, and Node migrations whose decision is pending.
///
/// The generation loop calls this every 500 ms. A team without Node Tasks costs
/// it nothing, a Journal is read only after it moved, and a Card is locked only
/// to ask for a stop. A pass that swept every live team as [`reconcile`] does
/// kept their Cards locked, so their Work Queues started and settled nothing
/// (#2685). Returns how many teams it read.
pub(crate) async fn reconcile_node_stops(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<usize> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let mut visited = 0;
	for team in node_teams(outside, f, &scope).await? {
		let known = node_work().get(&team.subnode).cloned();
		if known
			.as_ref()
			.is_some_and(|work| !work.is_due(team.sequence, team.unfinished, Instant::now()))
		{
			continue;
		}
		visited += 1;
		match ask_nodes(outside, f, &scope, &team, known).await {
			Ok(work) => {
				node_work().insert(team.subnode, work);
			}
			Err(error) => {
				tracing::warn!(subnode = %team.subnode, %error, "Node stop reconcile failed");
				outside.continue_after(error)?;
			}
		}
	}
	super::super::migration::nodes::reconcile(outside, f, &scope).await?;
	Ok(visited)
}

async fn node_teams(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
) -> Result<Vec<NodeTeam>> {
	// orm-query-exception: aggregates Node Tasks per team and status
	let handed: Vec<(Uuid, String, i64)> = native::query_as(
		&Query::select()
			.columns(["node_handoff_card_id", "status"].map(Alias::new))
			.expr_as(Func::count(Expr::col("id").into()), Alias::new("tasks"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("node_handoff_card_id").is_not_null())
			.group_by_col(Alias::new("node_handoff_card_id"))
			.group_by_col(Alias::new("status"))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["node_handoff_card_id", "status", "tasks"])
	.fetch_all(f.store.pool.in_scope_with(outside, scope))
	.await?;
	let mut unfinished: BTreeMap<Uuid, i64> = BTreeMap::new();
	for (subnode, status, tasks) in handed {
		let ended = matches!(
			status.as_str(),
			"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
		);
		*unfinished.entry(subnode).or_default() += if ended { 0 } else { tasks };
	}
	if unfinished.is_empty() {
		return Ok(Vec::new());
	}
	// Every 500 ms, so read the end of each Journal's index and not all of it.
	// orm-query-exception: a subquery on the outer row
	let head = Query::select()
		.column(Alias::new("sequence"))
		.from(Alias::new("subnode_journal_events"))
		.and_where(Expr::col("subnode").equals(("threads", "id")))
		.order_by(Alias::new("sequence"), Order::Desc)
		.limit(1)
		.to_owned();
	let heads: Vec<(Uuid, String, Option<i64>)> = native::query_as(
		&Query::select()
			.columns(["id", "tenant"].map(Alias::new))
			.expr_as(Expr::subquery(head), Alias::new("seq"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").is_in(unfinished.keys().copied().map(Expr::value)))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["id", "tenant", "seq"])
	.fetch_all(f.store.pool.in_scope_with(outside, scope))
	.await?;
	Ok(heads
		.into_iter()
		.filter_map(|(subnode, tenant, sequence)| {
			Some(NodeTeam {
				unfinished: unfinished.get(&subnode).copied().unwrap_or_default(),
				subnode,
				tenant,
				sequence: sequence?,
			})
		})
		.collect())
}

/// Read which Node stops of `team` are open, and ask for them if that is due.
async fn ask_nodes(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	team: &NodeTeam,
	known: Option<NodeWork>,
) -> Result<NodeWork> {
	let stops = unconfirmed_node_stops(outside, f, &team.tenant, team.subnode).await?;
	let ask = known.as_ref().map_or(!stops.is_empty(), |work| {
		work.must_ask(&stops, team.unfinished, Instant::now())
	});
	let mut asked = known.map_or_else(Instant::now, |work| work.asked);
	if ask {
		let result = reconcile_subnode(outside, f, scope, team.subnode).await;
		// A refused attempt waits its turn like an unanswered one. A stop is an
		// Authority Change, and repeating that every 500 ms pauses the Tenant.
		asked = Instant::now();
		if let Err(error) = result {
			tracing::warn!(subnode = %team.subnode, %error, "Node stop remains unconfirmed");
			outside.continue_after(error)?;
		}
	}
	Ok(NodeWork {
		sequence: team.sequence,
		unfinished: team.unfinished,
		stops,
		asked,
	})
}

/// The Node Tasks of a team whose stop no Node has confirmed. A shared read,
/// which locks no Card.
async fn unconfirmed_node_stops(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	tenant: &str,
	subnode: Uuid,
) -> Result<Vec<Uuid>> {
	let scope = TenancyScope::tenant(tenant)?;
	batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
		crate::authorization::Authorization::load_with_mode(&mut *tx, tenant, false).await?;
		Ok(read(&mut **tx, subnode)
			.await?
			.map_or_else(Vec::new, |saved| {
				saved
					.state
					.ends_unconfirmed
					.iter()
					.filter(|end| end.kind == EndKind::Node)
					.map(|end| end.id)
					.collect()
			}))
	})
	.await
}

/// Cards one page of the sweep reads. A pass visits every page.
const CARD_SWEEP_PAGE: u64 = 200;

/// The Card-scoped half of the sweep (ADR 0240 §6): every Card whose
/// Conductor Request ledger has an open request or owes a delivery, Root
/// Task Plan proposals and Graph View requests included, which no Subnode
/// sequence cursor reaches. Owed deliveries and wakes are retried; what stays
/// stuck for a whole interval is logged as an error and counted in
/// `aidash_wait_graph_stall_total`.
async fn reconcile_cards(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	deployment_scope: &TenancyScope,
) -> Result<()> {
	use crate::apps::execution::models::ConductorRequestLedgerRow;
	let mut after = None;
	loop {
		let cards =
			batch::transaction_with!(outside, &f.store.pool, deployment_scope, async |tx| {
				ConductorRequestLedgerRow::outstanding(&mut **tx, after, CARD_SWEEP_PAGE).await
			})
			.await?;
		let Some((last, ..)) = cards.last() else {
			return Ok(());
		};
		after = Some(*last);
		sweep_cards(outside, f, cards).await;
		outside
			.require_disposed("the next pass")
			.map_err(crate::database::limits::refused_after_unconfirmed)?;
	}
}

async fn sweep_cards(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	cards: Vec<(Uuid, String, chrono::DateTime<chrono::Utc>)>,
) {
	for (card, tenant, updated_at) in cards {
		if !outside.is_usable() {
			break;
		}
		let report = chrono::Utc::now() - updated_at
			>= chrono::Duration::from_std(RECONCILE_INTERVAL).unwrap_or_default();
		let result = async {
			let scope = TenancyScope::tenant(&tenant)?;
			batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
				super::super::requests::sweep(&f.store, &mut **tx, card, report).await
			})
			.await
		}
		.await;
		match result {
			Ok(stalls) => {
				for stall in stalls {
					metrics::counter!("aidash_wait_graph_stall_total", "kind" => stall.kind)
						.increment(1);
					tracing::error!(
						%card,
						%tenant,
						kind = stall.kind,
						detail = %stall.detail,
						"Card wait graph stalled"
					);
				}
			}
			Err(error) => tracing::warn!(%card, %error, "Card Conductor Request sweep failed"),
		}
	}
}

pub(crate) async fn reconcile_subnode(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	deployment_scope: &TenancyScope,
	subnode: Uuid,
) -> Result<()> {
	let tenant: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("subnode_journal_events"))
			.and_where(Expr::col("subnode").eq(Expr::value(subnode)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(f.store.pool.in_scope_with(outside, deployment_scope))
	.await?;
	let Some(tenant) = tenant else {
		return Ok(());
	};
	let scope = TenancyScope::tenant(&tenant)?;

	// Only a Node stop changes authority (it cancels Node Tasks and their
	// grants), so only then take the Tenant's exclusive authority lock. Taking
	// it on every pass made each live Subnode an Authority Change every 30 s,
	// which waited on running work, was refused with POLICY_BUSY and paused the
	// Tenant (#1732 E2E). Run-end backfill and warnings need only a shared read.
	let (settled, post_seq, remote_stops) = async {
		let exclusive = !unconfirmed_node_stops(outside, f, &tenant, subnode)
			.await?
			.is_empty();

		batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
			crate::authorization::Authorization::load_with_mode(&mut *tx, &tenant, exclusive)
				.await?;
			crate::transactions::gate::read_in(&mut *tx).await?;
			crate::apps::execution::models::CardHead::lock_ordered(&mut **tx, subnode).await?;
			let Some(mut saved) = read(&mut **tx, subnode).await? else {
				return Ok((true, 0_i64, Vec::new()));
			};

			if !saved.state.deferred_stops.is_empty() {
				use aidash_domain::topology::journal::Stop;
				let scope = if saved.state.parent_cancelled {
					Stop::Parent
				} else {
					saved
						.state
						.orphaned_by
						.map_or(Stop::Subnode, Stop::Orphaned)
				};
				let deferred = super::effects::deferred(&mut **tx, &saved.state, &scope).await?;
				if deferred != saved.state.deferred_stops {
					let reason = saved.state.stopped.clone().unwrap_or_default();
					let key = format!("recheck-stop:{}", saved.state.sequence);
					saved
						.change_in(
							&f.store,
							&mut **tx,
							Change::GuardedStop {
								scope,
								reason: reason.clone(),
								deferred,
							},
							key,
						)
						.await?;
					super::super::work_queues::sync_all_after_stop(&mut saved, &reason);
					saved.persist_in(&mut **tx, subnode).await?;
				}
			}
			// 1. Backfill missing RunEnded events for live Journal runs and unconfirmed
			// Run stops, and re-request Run cancellations that are still running.
			let mut tracked_runs: BTreeMap<Uuid, Uuid> = BTreeMap::new();
			for r in saved.state.member_runs.values().filter(|r| r.is_live()) {
				tracked_runs.insert(r.run, r.task);
			}
			for q in saved.state.queues.values() {
				for a in q.attempts.values().flatten().map(|(_, a)| a) {
					for r in a.runs.values().filter(|r| r.is_live()) {
						tracked_runs.insert(r.run, r.task);
					}
				}
			}
			for end in saved
				.state
				.ends_unconfirmed
				.iter()
				.filter(|end| end.kind == EndKind::Run)
			{
				tracked_runs.entry(end.id).or_insert(end.task);
			}

			if !tracked_runs.is_empty() {
				let run_ids: Vec<Uuid> = tracked_runs.keys().copied().collect();
				let exec_rows: Vec<(Uuid, String, String)> = native::query_as(
					&Query::select()
						.columns(["id", "phase", "control"].map(Alias::new))
						.from(Alias::new("task_executions"))
						.and_where(Expr::col("id").is_in(run_ids.into_iter().map(Expr::value)))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["id", "phase", "control"])
				.fetch_all(&mut **tx)
				.await?;
				for (run, phase_str, control) in exec_rows {
					let Some(&task) = tracked_runs.get(&run) else {
						continue;
					};
					if let Some(phase) = terminal_run_phase(&phase_str) {
						let key = format!("run-ended:{run}");
						if !saved.state.seen.contains_key(&key) {
							saved
								.change(&mut **tx, Change::RunEnded { run, task, phase }, key)
								.await?;
						}
					} else if saved.state.has_unconfirmed_run_end(run) && control != "CANCELLED" {
						let current = RunInput::queue_receiver(&mut **tx, run).await?;
						if current.phase().is_terminal()
							|| current.control == aidash_domain::RunControl::Cancelled
							|| super::effects::reports_ended_task(&mut **tx, &current).await?
							|| crate::apps::execution::repositories::interventions::protected(
								&mut **tx,
								&current,
								saved.state.parent_cancelled,
							)
							.await?
						{
							continue;
						}
						f.store
							.control_in_executor(&mut **tx, run, RunControlAction::Cancel)
							.await?;
					}
				}
			}

			// 2. Emit one durable warning per unconfirmed end after 10 minutes.
			let warn_after = chrono::Duration::minutes(WARN_AFTER_MINUTES);
			let now = chrono::Utc::now();
			let due_warnings: Vec<(EndKind, Uuid, Uuid, chrono::DateTime<chrono::Utc>)> = saved
				.state
				.ends_unconfirmed
				.iter()
				.filter(|end| !end.warned && now - end.requested_at >= warn_after)
				.map(|end| (end.kind, end.id, end.task, end.requested_at))
				.collect();
			for (kind, id, task, requested_at) in due_warnings {
				let kind_label = match kind {
					EndKind::Node => "node",
					EndKind::Run => "run",
				};
				tracing::warn!(
					%subnode,
					kind = kind_label,
					%id,
					%task,
					%requested_at,
					"Unconfirmed Subnode end still pending after 10 minutes"
				);
				saved
					.change(
						&mut **tx,
						Change::EndWarningRecorded { kind, id },
						format!("end-warn:{kind_label}:{id}:{}", requested_at.timestamp()),
					)
					.await?;
			}

			// 3. Reconcile unconfirmed EndKind::Node stops (cancelling unclaimed Open
			// Tasks in-tx, confirming terminal Tasks without grants, and queueing
			// remote stop_planned_grant RPCs outside this tx).
			let node_ends = crate::database::lock_order::SortedIds::new(
				saved
					.state
					.ends_unconfirmed
					.iter()
					.filter(|end| end.kind == EndKind::Node)
					.map(|end| end.id),
			);
			let mut remote_stops = Vec::new();
			let conductor = saved.runtime.conductor;
			for task_id in node_ends.iter().copied() {
				// Earlier journal writes and prior loop iterations' apply_effects
				// may hold ranks above Tasks (1690), so acquire non-blockingly.
				let task: Option<Task> =
					crate::database::lock_order::queries::query_optional_record(
						&mut **tx,
						crate::database::lock_order::LockResource::Tasks,
						vec![crate::database::lock_order::LockKey::Uuid(task_id)],
						crate::database::lock_order::LockMode::Update,
						Some(crate::database::lock_order::NonBlocking::Nowait),
						Query::select()
							.column(ColumnRef::Asterisk)
							.from(Alias::new("tasks"))
							.and_where(Expr::col("id").eq(Expr::value(task_id)))
							.to_owned(),
					)
					.await?;
				let Some(task) = task else {
					confirm_node_stop(&mut **tx, &mut saved, task_id, conductor, "CANCELLED")
						.await?;
					continue;
				};
				let mut current_status = task.status;
				if current_status == TaskStatus::Open {
					super::effects::apply_effects(
						&mut **tx,
						&f.store,
						&[aidash_domain::topology::journal::Effect::RequestNodeStop {
							task: task.id,
						}],
					)
					.await?;
					current_status = TaskStatus::Cancelled;
				}
				let grants: Vec<Uuid> = if current_status == TaskStatus::Completed {
					Vec::new()
				} else {
					native::query_scalar(
						&Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("authorization_remote_grants"))
							.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_all(&mut **tx)
					.await?
				};
				if grants.is_empty() {
					if current_status.is_terminal() {
						confirm_node_stop(
							&mut **tx,
							&mut saved,
							task_id,
							conductor,
							current_status.as_str(),
						)
						.await?;
					}
				} else {
					remote_stops.push(PendingRemoteNodeStop {
						task: task_id,
						grants,
						conductor,
						is_terminal: current_status.is_terminal(),
					});
				}
			}

			// 4. Evaluate non-cyclic wait graph for terminal nodes lacking a resolver (ADR 0227 §5).
			super::super::work_queues::deadlock::detect_unowned_waits_for_saved(
				&mut **tx,
				&saved,
				subnode,
				"reconcile_30s",
			)
			.await?;

			let post_seq = i64::try_from(saved.state.sequence).unwrap_or(0);
			let settled = saved.state.deferred_stops.is_empty()
				&& saved.state.ends_unconfirmed.is_empty()
				&& !saved.state.has_live_runs();
			Ok((settled, post_seq, remote_stops))
		})
		.await
	}
	.await?;

	update_settled_cache(subnode, settled, post_seq);

	for stop in remote_stops {
		if !should_send_remote_stop(stop.task, stop.is_terminal) {
			continue;
		}
		let mut grants_settled = true;
		for grant in stop.grants {
			grants_settled &=
				crate::apps::identity::repositories::home_execution::stop_planned_grant(
					outside, f, &tenant, grant,
				)
				.await?;
		}
		if !grants_settled {
			continue;
		}
		let confirmed_settled = async {
			batch::transaction_with!(outside, &f.store.pool, &scope, async |tx| {
				let status: Option<String> = native::query_scalar(
					&Query::select()
						.column(Alias::new("status"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").eq(Expr::value(stop.task)))
						.and_where(Expr::col("status").is_in([
							"COMPLETED",
							"FAILED",
							"CANCELLED",
							"ABANDONED",
						]))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?;
				let Some(status) = status else {
					return Ok(None);
				};
				let Some(mut saved) = read(&mut **tx, subnode).await? else {
					return Ok(None);
				};
				confirm_node_stop(&mut **tx, &mut saved, stop.task, stop.conductor, &status)
					.await?;
				let seq = i64::try_from(saved.state.sequence).unwrap_or(0);
				let is_settled = saved.state.deferred_stops.is_empty()
					&& saved.state.ends_unconfirmed.is_empty()
					&& !saved.state.has_live_runs();
				Ok(Some((is_settled, seq)))
			})
			.await
		}
		.await?;
		if let Some((is_settled, seq)) = confirmed_settled {
			clear_remote_stop_cache(stop.task);
			update_settled_cache(subnode, is_settled, seq);
			f.notify.notify_waiters();
		}
	}

	Ok(())
}

fn update_settled_cache(subnode: Uuid, settled: bool, sequence: i64) {
	if let Ok(mut cache) = settled_cache().lock() {
		if settled {
			cache.insert(subnode, sequence);
		} else {
			cache.remove(&subnode);
		}
	}
}

async fn confirm_node_stop(
	tx: &mut dyn TransactionExecutor,
	saved: &mut Saved,
	task: Uuid,
	conductor: Option<Uuid>,
	status: &str,
) -> Result<()> {
	if saved.state.has_unconfirmed_node_stop(task) {
		saved
			.change(
				tx,
				Change::NodeStopConfirmed { task },
				format!("node-stop-confirmed:{task}"),
			)
			.await?;
		if let Some(conductor) = conductor {
			RunInput::queue_receiver(tx, conductor).await?;
			RunInput::request_wake(tx, conductor, &format!("thread_task:{task}:{status}")).await?;
		}
	}
	clear_remote_stop_cache(task);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::{
		models::subnode_journal::Stream,
		test_database::{DatabaseFixture, database},
	};
	use crate::database::fixture::PoolFixture as _;
	use aidash_domain::{
		nodes::DeploymentId,
		registry::EntityRef,
		subnodes::Allowance,
		tenancy::TenantName,
		topology::{
			self,
			journal::{AppliedTopology, ParticipantBinding},
		},
	};
	use serde_json::json;
	use std::collections::BTreeMap;

	fn sample_doc() -> aidash_domain::topology::Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "worker@1.0.0", "why": "Leads"},
				{"id": "worker", "agent": "worker@1.0.0", "why": "Works"},
				{"id": "peer", "node": "aidash://peer/brave-otter-k3m9q2xa", "why": "Remote peer"}
			],
			"threads": [
				{
					"id": "main",
					"participants": ["lead", "worker"],
					"writers": ["lead", "worker"],
					"ask": [],
					"pass": [["lead", "worker"], ["worker", "lead"]],
					"back": [{"pair": ["worker", "lead"], "rounds": 1}],
					"why": "Flow"
				},
				{
					"id": "lead-peer",
					"participants": ["lead", "peer"],
					"writers": ["lead", "peer"],
					"ask": [["lead", "peer"]],
					"pass": [],
					"why": "Lead asks the remote peer"
				},
				{
					"id": "worker-peer",
					"participants": ["worker", "peer"],
					"writers": ["worker", "peer"],
					"ask": [["worker", "peer"]],
					"pass": [],
					"why": "Worker asks the remote peer"
				}
			],
			"entry_points": ["lead", "worker"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead and worker start; lead owns the result"
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap()
	}

	use crate::apps::identity::services::execution::conductor::registry_fixtures::test_entry;

	fn new_task(title: &str) -> crate::domain::NewTask {
		crate::domain::NewTask {
			task_model: None,
			title: title.into(),
			description: title.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		}
	}

	/// A team of two Participants and a Node seat. The worker's Run failed in
	/// the database, and the Journal has not heard of it.
	struct Team {
		store: crate::store::Store,
		fed: Federation,
		scope: TenancyScope,
		stream: Stream,
		saved: Saved,
		lead_task: Task,
		worker_task: Task,
		worker_run: Uuid,
		/// More than ten minutes ago: an end asked for then is overdue.
		old_ts: chrono::DateTime<chrono::Utc>,
	}

	impl Team {
		async fn new(database: &DatabaseFixture) -> Self {
			database.tenant("acme").await;
			let pool = database.connection.clone().into_postgres().unwrap();
			let store = crate::store::Store::from_pool(
				pool,
				DeploymentId::parse("aidash://journal").unwrap(),
			)
			.await
			.unwrap()
			.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
			let fed = Federation::fixture(store.clone());
			let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
			let acme = TenantName::new("acme").unwrap();

			crate::database::test_root(async |outside| {
				fed.registry
					.register(
						outside,
						&acme,
						test_entry(
							"model",
							"model",
							json!({
								"provider": "openai_compatible",
								"model_id": "fixture",
								"endpoint": "http://127.0.0.1:9999/v1",
								"context_window": 128000,
								"provider_max_output_tokens": 4096,
								"modalities": ["text"],
								"cost": {}
							}),
						),
					)
					.await
			})
			.await
			.unwrap();
			let agent = crate::database::test_root(async |outside| {
				fed.registry
					.register(
						outside,
						&acme,
						test_entry(
							"agent",
							"worker",
							json!({
								"model": {"id": "model", "version": "1.0.0"},
								"instructions": "Work",
								"bindings": [],
								"remove_default": []
							}),
						),
					)
					.await
			})
			.await
			.unwrap();

			let card = store
				.create_thread(&scope, "alice", "Journal reconcile")
				.await
				.unwrap();
			let lead_task = store
				.create_task(&scope, card.id, &new_task("lead"), "alice", None)
				.await
				.unwrap();
			let worker_task = store
				.create_task(&scope, card.id, &new_task("worker"), "alice", None)
				.await
				.unwrap();
			let lead_run = crate::tenant_roots::local_run(&store, &scope, &lead_task, &agent).await;
			let worker_run =
				crate::tenant_roots::local_run(&store, &scope, &worker_task, &agent).await;

			let doc = sample_doc();
			let stream = Stream {
				tenant: "acme".into(),
				node: card.node.to_string(),
				card: card.id,
				subnode: card.id,
			};
			let mut saved = Saved {
				document: doc.clone(),
				revision: 1,
				subnode: Some(aidash_domain::subnodes::SubnodeId(card.id)),
				stream: Some(stream.clone()),
				state: Default::default(),
				pending_stop_effects: false,
				runtime: super::super::teams::Runtime::default(),
			};
			let binding = ParticipantBinding {
				agent: EntityRef {
					id: "worker".into(),
					version: "1.0.0".into(),
				},
				model: None,
				allowance: Allowance::default(),
				role_prompt: None,
				external_agent: None,
			};

			let old_ts = chrono::Utc::now() - chrono::Duration::minutes(11);
			let mut tx = store.pool.begin(&scope).await.unwrap();
			// Simulate a worker Run whose phase turned terminal in DB without RunEnded.
			crate::database::lock_order::execute_update_for_mode(
				&mut *tx,
				crate::database::lock_order::LockResource::TaskExecutions,
				vec![crate::database::lock_order::LockKey::Uuid(worker_run.id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("phase"), "FAILED")
						.and_where(Expr::col("id").eq(Expr::value(worker_run.id)));
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			let mut tx = store.pool.begin(&scope).await.unwrap();

			saved
				.append_in(
					&store,
					&mut *tx,
					Change::TopologyApplied(Box::new(AppliedTopology {
						document: doc,
						conductor: lead_run.id,
						links: BTreeMap::from([
							("lead".into(), lead_task.id),
							("worker".into(), worker_task.id),
						]),
						limits: BTreeMap::new(),
						bindings: BTreeMap::from([
							("lead".into(), binding.clone()),
							("worker".into(), binding),
						]),
						confirmed_inputs: Default::default(),
					})),
					"topo-1".into(),
					None,
					old_ts,
				)
				.await
				.map(|(event, _)| {
					assert!(
						!matches!(
							event.change,
							aidash_domain::topology::journal::Change::Refused(_)
						),
						"{:?}",
						event.change
					)
				})
				.unwrap();
			for (name, task) in [("lead", lead_task.id), ("worker", worker_task.id)] {
				saved
					.append_in(
						&store,
						&mut *tx,
						Change::ParticipantJoined {
							participant: name.into(),
							task,
						},
						format!("join-{name}"),
						None,
						old_ts,
					)
					.await
					.map(|(event, _)| {
						assert!(
							!matches!(
								event.change,
								aidash_domain::topology::journal::Change::Refused(_)
							),
							"{:?}",
							event.change
						)
					})
					.unwrap();
			}
			saved
				.append_in(
					&store,
					&mut *tx,
					Change::RunBound {
						participant: "worker".into(),
						run: worker_run.id,
					},
					"bind-worker".into(),
					None,
					old_ts,
				)
				.await
				.map(|(event, _)| {
					assert!(
						!matches!(
							event.change,
							aidash_domain::topology::journal::Change::Refused(_)
						),
						"{:?}",
						event.change
					)
				})
				.unwrap();
			tx.commit().await.unwrap();
			Self {
				store,
				fed,
				scope,
				stream,
				saved,
				lead_task,
				worker_task,
				worker_run: worker_run.id,
				old_ts,
			}
		}

		async fn events(&self) -> Vec<aidash_domain::topology::journal::Event> {
			events(&self.store, &self.scope, &self.stream).await
		}
	}

	async fn events(
		store: &crate::store::Store,
		scope: &TenancyScope,
		stream: &Stream,
	) -> Vec<aidash_domain::topology::journal::Event> {
		let mut tx = store.pool.begin(scope).await.unwrap();
		let events = stream.decode(stream.rows(&mut *tx).await.unwrap()).unwrap();
		tx.commit().await.unwrap();
		events
	}

	/// The Node that claimed `task` reports its status.
	async fn node_reports(
		store: &crate::store::Store,
		scope: &TenancyScope,
		task: Uuid,
		status: TaskStatus,
	) {
		let mut tx = store.pool.begin(scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("status"), status.as_str())
					.value(Alias::new("owner"), "alice")
					.and_where(Expr::col("id").eq(Expr::value(task)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// One turn of the generation loop. Returns how many teams it read.
	async fn generation_turn(fed: &Federation) -> usize {
		crate::database::test_root(async |outside| reconcile_node_stops(outside, fed).await)
			.await
			.unwrap()
	}

	/// The generation loop runs every 500 ms. When it reconciled this team too,
	/// it held the Card and the team's Work Queue started nothing (#2685).
	#[rstest::rstest]
	#[tokio::test]
	async fn the_generation_loop_leaves_a_team_without_node_tasks_to_the_30_second_pass(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let team = Team::new(&database).await;
		let written = team.events().await.len();

		crate::database::test_root(async |outside| {
			assert_eq!(reconcile_node_stops(outside, &team.fed).await.unwrap(), 0);
			crate::generation::provision::reconcile(outside, &team.fed).await
		})
		.await
		.unwrap();
		assert_eq!(team.events().await.len(), written);

		crate::database::test_root(async |outside| reconcile(outside, &team.fed).await)
			.await
			.unwrap();
		assert!(team.events().await.iter().any(|event| matches!(
			event.change,
			Change::RunEnded { run, .. } if run == team.worker_run
		)));
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn reconcile_subnode_backfills_run_ended_warns_once_after_10m_and_confirms_open_node_stop(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let Team {
			store,
			fed,
			scope,
			stream,
			mut saved,
			lead_task,
			worker_task,
			worker_run,
			old_ts,
		} = Team::new(&database).await;
		let card = stream.subnode;

		let node_open_task = store
			.create_task(&scope, card, &new_task("node-open"), "alice", None)
			.await
			.unwrap();
		let node_claimed_task = store
			.create_task(&scope, card, &new_task("node-claimed"), "alice", None)
			.await
			.unwrap();

		let mut tx = store.pool.begin(&scope).await.unwrap();
		for nt in
			crate::database::lock_order::SortedIds::new([node_open_task.id, node_claimed_task.id])
				.iter()
				.copied()
		{
			crate::database::lock_order::execute_update_for_mode(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(nt)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("node_handoff_card_id"), card)
						.and_where(Expr::col("id").eq(Expr::value(nt)));
				},
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		node_reports(&store, &scope, node_claimed_task.id, TaskStatus::Running).await;

		// The generation loop reads a team that handed Tasks to a Node once,
		// and then leaves it alone for as long as nothing moves.
		assert_eq!(generation_turn(&fed).await, 1);
		let asked_at = |at: Instant| node_work().get_mut(&card).unwrap().asked = at;
		let an_interval_ago = || Instant::now().checked_sub(RECONCILE_INTERVAL).unwrap();
		asked_at(an_interval_ago());
		assert_eq!(generation_turn(&fed).await, 0, "no stop is open");

		let mut tx = store.pool.begin(&scope).await.unwrap();
		// Both entries receive the Card's work before they ask the Node.
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::Routed(aidash_domain::topology::journal::Route::HandedOff {
					text: "Start".into(),
				}),
				"handoff".into(),
				None,
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(event.change, Change::Refused(_)),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::Routed(aidash_domain::topology::journal::Route::Asked {
					request_id: None,
					from: "lead".into(),
					thread: "lead-peer".into(),
					to: "peer".into(),
					text: "hi open".into(),
				}),
				"ask-node-open".into(),
				Some(lead_task.id),
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::Routed(aidash_domain::topology::journal::Route::NodeBound {
					participant: "peer".into(),
					task: node_open_task.id,
					queue_key: None,
				}),
				"bind-node-open".into(),
				None,
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::Routed(aidash_domain::topology::journal::Route::Asked {
					request_id: None,
					from: "worker".into(),
					thread: "worker-peer".into(),
					to: "peer".into(),
					text: "hi claimed".into(),
				}),
				"ask-node-claimed".into(),
				Some(worker_task.id),
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::Routed(aidash_domain::topology::journal::Route::NodeBound {
					participant: "peer".into(),
					task: node_claimed_task.id,
					queue_key: None,
				}),
				"bind-node-claimed".into(),
				None,
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		let seq = saved.state.sequence;
		let crate::apps::execution::models::subnode_journal::Append::Written(open_stop_ev, _, _) =
			stream
				.append(
					&mut *tx,
					aidash_domain::topology::journal::Command {
						expected_sequence: seq,
						sender_task: None,
						dedup_key: "stop-node-open".into(),
						cause: Some(seq),
						trace_id: stream.card,
						at: old_ts,
						change: Change::NodeStopRequested {
							task: node_open_task.id,
						},
					},
					None,
				)
				.await
				.unwrap()
		else {
			panic!("expected written stop-node-open");
		};
		saved.state.apply(&open_stop_ev).unwrap();
		saved
			.append_in(
				&store,
				&mut *tx,
				Change::NodeStopRequested {
					task: node_claimed_task.id,
				},
				"stop-node-claimed".into(),
				None,
				old_ts,
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(event.change, Change::Refused(_)),
					"{:?}",
					event.change
				)
			})
			.unwrap();

		assert!(
			node_stop_requested(&mut *tx, node_claimed_task.id)
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();

		let deploy_scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
		let confirmed = async |task: Uuid| {
			events(&store, &scope, &stream).await.iter().any(
				|event| matches!(event.change, Change::NodeStopConfirmed { task: of } if of == task),
			)
		};
		// A new stop is asked for at once: the Task that no Node claimed ends.
		assert_eq!(generation_turn(&fed).await, 1);
		assert!(confirmed(node_open_task.id).await);
		// The loop reads the team again after its own events until none is new.
		let mut turns = Vec::new();
		for _ in 0..4 {
			turns.push(generation_turn(&fed).await);
		}
		assert_eq!(turns[3], 0, "{turns:?}");

		// While the Node has time to answer, other events do not repeat the stop.
		let in_time = Instant::now() + RECONCILE_INTERVAL;
		asked_at(in_time);
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let mut team = read(&mut *tx, card).await.unwrap().unwrap();
		team.append_in(
			&store,
			&mut *tx,
			Change::Routed(aidash_domain::topology::journal::Route::HandedOff {
				text: "More".into(),
			}),
			"handoff-again".into(),
			None,
			chrono::Utc::now(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(generation_turn(&fed).await, 1, "the Journal moved");
		assert_eq!(node_work()[&card].asked, in_time);
		// A Node that left the stop unanswered for an interval is asked again.
		asked_at(an_interval_ago());
		let now = Instant::now();
		assert_eq!(generation_turn(&fed).await, 1, "the stop is overdue");
		assert!(node_work()[&card].asked >= now);
		// Another pass must not duplicate EndWarningRecorded or NodeStopConfirmed.
		crate::database::test_root(async |outside| {
			reconcile_subnode(outside, &fed, &deploy_scope, card).await
		})
		.await
		.unwrap();

		let written = events(&store, &scope, &stream).await;
		assert!(written.iter().any(|ev| matches!(
			ev.change,
			Change::RunEnded {
				run,
				task,
				phase: RunPhase::Failed,
			} if run == worker_run && task == worker_task.id
		)));
		let warn_count = written
			.iter()
			.filter(|ev| {
				matches!(
					ev.change,
					Change::EndWarningRecorded {
						kind: EndKind::Node,
						id,
					} if id == node_claimed_task.id
				)
			})
			.count();
		assert_eq!(
			warn_count, 1,
			"must warn once per unconfirmed end after 10 min"
		);

		let open_task_after = crate::database::test_root(async |outside| {
			store.task(outside, &scope, node_open_task.id).await
		})
		.await
		.unwrap();
		assert_eq!(open_task_after.status, TaskStatus::Cancelled);

		// Once the Node ends the claimed Task, its stop waits for no interval.
		asked_at(Instant::now() + RECONCILE_INTERVAL);
		assert!(!confirmed(node_claimed_task.id).await);
		node_reports(&store, &scope, node_claimed_task.id, TaskStatus::Failed).await;
		assert_eq!(generation_turn(&fed).await, 1, "a Node Task ended");
		assert!(confirmed(node_claimed_task.id).await);
	}
}
