//! Viewer-authorized deterministic reporting projections over live Task,
//! Settlement, Deliverable taint, Work Queue, and Kanban Card state.
//!
//! No shared materialized `report_snapshots` table is used (ADR 0238 §5.6):
//! every read runs under the caller's live `Access` authority, enforces
//! `thread.read`, `task.read`, `run_visible`, and `human_visible` checks, and
//! tracks ADR 0133 silent Nodes per row.

use crate::{
	Result,
	authorization::access::{Access, RowVisibility},
	database::native,
};
use aidash_domain::{
	HumanRequest, RunControl, RunMetadata, Task,
	nodes::NodeName,
	settlement::{
		CurrentWorkState, DeliverableId, ReportSnapshot, RetryClass, ScopedWorkProjection,
		SettlementRecord, StoppedWorkSummary, ViewerProjectionScope, WorkItemRollupInput,
		build_report_snapshot, current_state_from_task_and_settlement, is_failed_settlement,
		settlement_failure_public_code, summarize_queue_items,
	},
	threads::kanban::CardState,
	topology::{task_plan::ActivePlan, work_queue::QueueItemStatus},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

struct CardCandidate {
	id: Uuid,
	created_by: String,
	card_number: i64,
	closed_at: Option<chrono::DateTime<chrono::Utc>>,
	conducted: bool,
	has_team: bool,
}
crate::native_record!(CardCandidate {
	id,
	created_by,
	card_number,
	closed_at,
	conducted,
	has_team
});

struct PendingReqLink {
	pending_human_request_id: Uuid,
	task_id: Uuid,
}
crate::native_record!(PendingReqLink {
	pending_human_request_id,
	task_id
});

pub(crate) struct CardProjectionData {
	pub(crate) card_state: CardState,
	pub(crate) items: Vec<WorkItemRollupInput>,
	pub(crate) stopped: Vec<StoppedWorkSummary>,
	pub(crate) queue_statuses: Vec<QueueItemStatus>,
	pub(crate) has_queues: bool,
	pub(crate) silent_nodes: BTreeMap<String, u64>,
}

fn record_silence(silent_nodes: &mut BTreeMap<String, u64>, node: String) {
	*silent_nodes.entry(node).or_default() += 1;
}

/// Build the viewer-authorized [`ReportSnapshot`] for `node` across all
/// readable, non-archived, non-deleted top-level Card Threads.
pub(crate) async fn node_report(access: &mut Access, node: NodeName) -> Result<ReportSnapshot> {
	access.use_node(node.clone()).await?;
	let candidates: Vec<CardCandidate> = native::query_as(
		&Query::select()
			.columns(["id", "created_by", "card_number", "closed_at", "conducted"].map(Alias::new))
			.expr_as(
				Expr::exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("subnode_journal_events"))
						.and_where(
							Expr::col("subnode")
								.eq(Expr::col((Alias::new("threads"), Alias::new("id")))),
						)
						.to_owned(),
				),
				Alias::new("has_team"),
			)
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(access.identity.tenant.as_str()))
			.and_where(Expr::col("node").eq(node.as_str()))
			.and_where(Expr::col("card_thread_id").is_null())
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("archived_at").is_null())
			.and_where(
				Expr::col("id").not_in_subquery(
					Query::select()
						.column(Alias::new("thread_id"))
						.from(Alias::new("subnodes"))
						.to_owned(),
				),
			)
			.order_by(Alias::new("card_number"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;

	let mut silent_nodes = BTreeMap::new();
	let mut cards = Vec::new();
	let mut items = Vec::new();
	let mut stopped = Vec::new();
	let mut queue_statuses = Vec::new();
	let mut has_queues = false;

	for row in candidates {
		access.begin_row();
		let thread_outcome = access.allowed(row.id, "thread.read").await;
		match access.classify_row(thread_outcome).await? {
			RowVisibility::Visible => {}
			RowVisibility::Hidden => continue,
			RowVisibility::Unconfirmed(silent) => {
				record_silence(&mut silent_nodes, silent);
				continue;
			}
		}
		let Some(root) = super::conducted::latest_root(access, row.id).await? else {
			continue;
		};
		access.begin_row();
		let root_outcome = access.task_visible(&root).await;
		match access.classify_row(root_outcome).await? {
			RowVisibility::Visible => {}
			RowVisibility::Hidden => continue,
			RowVisibility::Unconfirmed(silent) => {
				record_silence(&mut silent_nodes, silent);
				continue;
			}
		}
		let owner = row.created_by == access.identity.subject;
		let data = collect_card_projection(
			access,
			row.id,
			root,
			owner,
			row.conducted,
			row.closed_at.is_some(),
			row.has_team,
			None,
			None,
		)
		.await?;
		cards.push(data.card_state);
		items.extend(data.items);
		stopped.extend(data.stopped);
		queue_statuses.extend(data.queue_statuses);
		has_queues |= data.has_queues;
		for (silent, count) in data.silent_nodes {
			*silent_nodes.entry(silent).or_default() += count;
		}
	}

	let scope = ViewerProjectionScope {
		viewer_id: access.identity.subject.clone(),
		placement_scope: format!("node:{node}"),
		policy_revision: access.snapshot.revision,
		silent_nodes,
	};
	let projection = ScopedWorkProjection::new(scope, items)?;
	let queue_counts = has_queues.then(|| summarize_queue_items(queue_statuses));
	Ok(build_report_snapshot(
		&projection,
		&cards,
		stopped,
		queue_counts,
	))
}

/// Shared per-Card authorized task, settlement, wait, taint, queue, and
/// `CardState` collector used by both `node_report` and Conductor
/// `TaskPlanSnapshot.settlement_rollup` so both projections return identical
/// counts for the same viewer and work set.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn collect_card_projection(
	access: &mut Access,
	card_thread_id: Uuid,
	root: Task,
	owner: bool,
	conducted: bool,
	closed: bool,
	has_team: bool,
	known_plan: Option<(&ActivePlan, &BTreeMap<String, Uuid>)>,
	known_teams: Option<
		&BTreeMap<Uuid, crate::apps::identity::services::execution::conductor::Saved>,
	>,
) -> Result<CardProjectionData> {
	let mut silent_nodes = BTreeMap::new();
	let mut visible_tasks = BTreeMap::<Uuid, Task>::new();
	visible_tasks.insert(root.id, root.clone());

	let loaded_plan;
	let (active_plan, plan_subnodes) = match known_plan {
		Some(pair) => pair,
		None => {
			loaded_plan =
				crate::apps::identity::services::execution::conductor::plan::stored_plan_and_subnodes(
					&mut **access.tx,
					card_thread_id,
				)
				.await?;
			(&loaded_plan.0, &loaded_plan.1)
		}
	};

	let card_tasks: Vec<Task> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card_thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut children = BTreeMap::<Option<Uuid>, Vec<Task>>::new();
	for task in card_tasks {
		children.entry(task.parent_id).or_default().push(task);
	}
	let mut stack = vec![root.clone()];
	while let Some(task) = stack.pop() {
		if let Some(kids) = children.remove(&Some(task.id)) {
			stack.extend(kids);
		}
		if task.id == root.id {
			continue;
		}
		access.begin_row();
		let outcome = access.task_visible(&task).await;
		match access.classify_row(outcome).await? {
			RowVisibility::Visible => {
				visible_tasks.insert(task.id, task);
			}
			RowVisibility::Hidden => {}
			RowVisibility::Unconfirmed(silent) => record_silence(&mut silent_nodes, silent),
		}
	}

	let mut queue_statuses = Vec::new();
	let mut has_queues = false;
	let mut processed_threads = BTreeSet::new();
	let mut processed_queue_threads = BTreeSet::new();
	let mut visible_subnode_threads = BTreeSet::new();
	let mut task_to_subnode_thread = BTreeMap::<Uuid, Uuid>::new();

	// Gather the Card's direct team subnode (if any).
	if has_team
		&& let Some(team) =
			crate::authorization::execution::conductor::saved(access, card_thread_id).await?
	{
		if !team.runtime.queues.is_empty() && processed_queue_threads.insert(card_thread_id) {
			has_queues = true;
			queue_statuses.extend(
				team.runtime
					.queues
					.values()
					.flat_map(|q| q.state.items.values())
					.map(|item| item.status),
			);
		}
		if let Some(subnode_id) = team.subnode {
			let sub_tid: Option<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode_id.0)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			if let Some(sub_tid) = sub_tid
				&& processed_threads.insert(sub_tid)
			{
				let (sub_visible, sub_tasks, _) =
					check_subnode_thread(access, sub_tid, None, &mut silent_nodes).await?;
				if sub_visible {
					visible_subnode_threads.insert(sub_tid);
					for task in sub_tasks {
						task_to_subnode_thread.insert(task.id, sub_tid);
						visible_tasks.entry(task.id).or_insert(task);
					}
				}
			}
		}
	}

	// Gather Task Plan subnode threads (matching `visible_cards_checked`).
	for &sub_tid in plan_subnodes.values() {
		if !processed_threads.insert(sub_tid) {
			continue;
		}
		let team_owned;
		let team_ref = match known_teams.and_then(|map| map.get(&sub_tid)) {
			Some(cached) => Some(cached),
			None => {
				team_owned = crate::apps::identity::services::execution::conductor::journal::read(
					&mut **access.tx,
					sub_tid,
				)
				.await?;
				team_owned.as_ref()
			}
		};
		let (sub_visible, sub_tasks, queues_visible) =
			check_subnode_thread(access, sub_tid, team_ref, &mut silent_nodes).await?;
		if sub_visible {
			visible_subnode_threads.insert(sub_tid);
			for task in sub_tasks {
				task_to_subnode_thread.insert(task.id, sub_tid);
				visible_tasks.entry(task.id).or_insert(task);
			}
			if queues_visible
				&& let Some(team) = team_ref
				&& !team.runtime.queues.is_empty()
				&& processed_queue_threads.insert(sub_tid)
			{
				has_queues = true;
				queue_statuses.extend(
					team.runtime
						.queues
						.values()
						.flat_map(|q| q.state.items.values())
						.map(|item| item.status),
				);
			}
		}
	}

	let visible_task_ids: Vec<Uuid> = visible_tasks.keys().copied().collect();
	let runs: Vec<RunMetadata> = if visible_task_ids.is_empty() {
		Vec::new()
	} else {
		crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(
					Expr::col("task_id").is_in(visible_task_ids.iter().copied().map(Expr::value)),
				)
				.order_by(Alias::new("created_at"), Order::Desc)
				.order_by(Alias::new("id"), Order::Desc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?
	};

	let mut latest_run_by_task = BTreeMap::<Uuid, &RunMetadata>::new();
	let mut waiting_on_person_tasks = BTreeSet::new();
	let mut paused_tasks = BTreeSet::new();
	let mut approvals: u64 = 0;
	let mut questions: u64 = 0;

	for run in &runs {
		latest_run_by_task.entry(run.task_id).or_insert(run);
	}
	for run in latest_run_by_task.values() {
		if run.control != RunControl::Paused {
			continue;
		}
		access.begin_row();
		let outcome = access.run_visible(run).await;
		match access.classify_row(outcome).await? {
			RowVisibility::Visible => {
				paused_tasks.insert(run.task_id);
			}
			RowVisibility::Hidden => {}
			RowVisibility::Unconfirmed(silent) => record_silence(&mut silent_nodes, silent),
		}
	}

	if !visible_task_ids.is_empty() {
		let waiting: Vec<RunMetadata> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(
					Expr::col("task_id").is_in(visible_task_ids.iter().copied().map(Expr::value)),
				)
				.and_where(super::kanban::approval_wait())
				.and_where(Expr::col("pending_human_request_id").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		for run in waiting {
			access.begin_row();
			let outcome = access.run_visible(&run).await;
			match access.classify_row(outcome).await? {
				RowVisibility::Visible => {
					approvals += 1;
					waiting_on_person_tasks.insert(run.task_id);
				}
				RowVisibility::Hidden => {}
				RowVisibility::Unconfirmed(silent) => record_silence(&mut silent_nodes, silent),
			}
		}
	}

	// Match Kanban's root_paused definition (`topology::root_execution`).
	let latest_root_run: Option<RunMetadata> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(super::topology::root_execution(root.id))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let root_paused = if let Some(run) = latest_root_run {
		if run.control == RunControl::Paused {
			access.begin_row();
			let outcome = access.run_visible(&run).await;
			match access.classify_row(outcome).await? {
				RowVisibility::Visible => true,
				RowVisibility::Hidden => false,
				RowVisibility::Unconfirmed(silent) => {
					record_silence(&mut silent_nodes, silent);
					false
				}
			}
		} else {
			false
		}
	} else {
		false
	};

	if !visible_task_ids.is_empty() {
		let pending_req_ids = Query::select()
			.column(Alias::new("pending_human_request_id"))
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col("task_id").is_in(visible_task_ids.iter().copied().map(Expr::value)),
			)
			.to_owned();
		let requests: Vec<HumanRequest> =
			crate::database::query_as(
				&Query::select()
					.column(ColumnRef::Asterisk)
					.from(Alias::new("human_requests"))
					.and_where(Expr::col("id").in_subquery(pending_req_ids).or(
						Expr::col("thread_id").eq(Expr::value(root.thread_id)).and(
							Expr::col("participant_recipient").eq(access.identity.subject.as_str()),
						),
					))
					.and_where(Expr::col("participant_recipient").is_null().or(
						Expr::col("participant_recipient").eq(access.identity.subject.as_str()),
					))
					.and_where(Expr::col("response").is_null())
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **access.tx)
			.await?;
		let pending_links: Vec<PendingReqLink> = native::query_as(
			&Query::select()
				.columns([
					Alias::new("pending_human_request_id"),
					Alias::new("task_id"),
				])
				.from(Alias::new("task_executions"))
				.and_where(
					Expr::col("task_id").is_in(visible_task_ids.iter().copied().map(Expr::value)),
				)
				.and_where(Expr::col("pending_human_request_id").is_not_null())
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let task_by_req: BTreeMap<Uuid, Vec<Uuid>> =
			pending_links
				.into_iter()
				.fold(BTreeMap::new(), |mut acc, link| {
					acc.entry(link.pending_human_request_id)
						.or_default()
						.push(link.task_id);
					acc
				});
		for req in requests {
			access.begin_row();
			let outcome = access.human_visible(&req).await;
			match access.classify_row(outcome).await? {
				RowVisibility::Visible => {
					if req.kind == "APPROVAL_REQUIRED" || req.kind == "CONFIRMATION" {
						approvals += 1;
					} else {
						questions += 1;
					}
					if let Some(tids) = task_by_req.get(&req.id) {
						for &tid in tids {
							waiting_on_person_tasks.insert(tid);
						}
					} else {
						waiting_on_person_tasks.insert(root.id);
					}
				}
				RowVisibility::Hidden => {}
				RowVisibility::Unconfirmed(silent) => record_silence(&mut silent_nodes, silent),
			}
		}
	}

	let graph =
		super::lineage::load_graph_in(&mut **access.tx, &access.identity.tenant, root.id).await?;
	let mut tainted_task_ids = BTreeSet::new();
	if !graph.taints().is_empty() {
		let tainted_delivs: BTreeSet<DeliverableId> = graph.taints().keys().copied().collect();
		for &tid in &visible_task_ids {
			let key = tid.to_string();
			let produced_tainted = graph
				.produced()
				.iter()
				.any(|(id, p)| p.producer_task() == key && tainted_delivs.contains(id));
			let consumed_tainted = graph.consumptions().iter().any(|c| {
				c.consumer_task == key && c.deliverables.iter().any(|d| tainted_delivs.contains(d))
			});
			if produced_tainted || consumed_tainted {
				tainted_task_ids.insert(tid);
			}
		}
		let plan_tainted_keys = active_plan.taint_affected_tasks(&graph);
		let tainted_subnode_threads: BTreeSet<Uuid> = plan_tainted_keys
			.iter()
			.filter_map(|key| plan_subnodes.get(key).copied())
			.filter(|tid| visible_subnode_threads.contains(tid))
			.collect();
		if !tainted_subnode_threads.is_empty() {
			for (&task_id, &sub_tid) in &task_to_subnode_thread {
				if tainted_subnode_threads.contains(&sub_tid) {
					tainted_task_ids.insert(task_id);
				}
			}
		}
		if owner || !tainted_task_ids.is_empty() {
			tainted_task_ids.insert(root.id);
		}
	}

	let settlements =
		load_settlements_for_tasks(&mut **access.tx, &access.identity.tenant, &visible_task_ids)
			.await?;

	let mut items = Vec::with_capacity(visible_tasks.len());
	let mut stopped = Vec::new();
	for task in visible_tasks.values() {
		let task_settlements = settlements.get(&task.id);
		let latest = task_settlements.and_then(|rows| rows.first());
		let historical_failed_attempts = task_settlements
			.map(|rows| {
				rows.iter()
					.filter(|record| is_failed_settlement(record.outcome()))
					.count() as u64
			})
			.unwrap_or(0);
		let paused = paused_tasks.contains(&task.id);
		let waiting = waiting_on_person_tasks.contains(&task.id);
		let current_state = current_state_from_task_and_settlement(
			task.status,
			waiting,
			paused,
			latest.map(SettlementRecord::outcome),
		);
		let tainted = tainted_task_ids.contains(&task.id);
		items.push(WorkItemRollupInput {
			current_state,
			tainted,
			historical_failed_attempts,
		});
		if current_state == CurrentWorkState::Failed || paused {
			stopped.push(StoppedWorkSummary {
				task_id: task.id,
				thread_id: task.thread_id,
				failure_public_code: latest
					.and_then(|r| settlement_failure_public_code(r.outcome()).map(str::to_owned)),
				retry_class: latest
					.map(|r| r.outcome().retry_class())
					.unwrap_or(RetryClass::RequiresHuman),
				tainted,
			});
		}
	}

	let card_state = CardState {
		conducted,
		closed,
		root: root.status,
		root_paused,
		waiting_for_person: questions + approvals > 0,
		has_team,
	};

	Ok(CardProjectionData {
		card_state,
		items,
		stopped,
		queue_statuses,
		has_queues,
		silent_nodes,
	})
}

async fn check_subnode_thread(
	access: &mut Access,
	sub_tid: Uuid,
	team: Option<&crate::apps::identity::services::execution::conductor::Saved>,
	silent_nodes: &mut BTreeMap<String, u64>,
) -> Result<(bool, Vec<Task>, bool)> {
	access.begin_row();
	let thread_outcome = access.allowed(sub_tid, "thread.read").await;
	match access.classify_row(thread_outcome).await? {
		RowVisibility::Visible => {}
		RowVisibility::Hidden => return Ok((false, Vec::new(), false)),
		RowVisibility::Unconfirmed(silent) => {
			record_silence(silent_nodes, silent);
			return Ok((false, Vec::new(), false));
		}
	}
	let member_task_ids: Vec<Uuid> = team
		.map(|t| {
			t.runtime
				.members
				.values()
				.map(|m| m.task)
				.chain(t.runtime.node_tasks.keys().copied())
				.collect()
		})
		.unwrap_or_default();
	let task_filter = if member_task_ids.is_empty() {
		Expr::col("thread_id").eq(Expr::value(sub_tid))
	} else {
		Expr::col("thread_id")
			.eq(Expr::value(sub_tid))
			.or(Expr::col("id").is_in(member_task_ids.into_iter().map(Expr::value)))
	};
	let tasks: Vec<Task> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(task_filter)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut visible = Vec::new();
	for task in tasks {
		access.begin_row();
		let outcome = access.task_visible(&task).await;
		match access.classify_row(outcome).await? {
			RowVisibility::Visible => visible.push(task),
			RowVisibility::Hidden => {}
			RowVisibility::Unconfirmed(silent) => record_silence(silent_nodes, silent),
		}
	}
	// A subnode thread exposes queue items when the viewer can read at least one
	// task inside it or the thread has no tasks at all (matching `visible_cards_checked`).
	let queues_visible = !visible.is_empty()
		|| team.is_some_and(|t| t.runtime.members.is_empty() && t.runtime.node_tasks.is_empty());
	Ok((true, visible, queues_visible))
}

async fn load_settlements_for_tasks(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	task_ids: &[Uuid],
) -> Result<BTreeMap<Uuid, Vec<SettlementRecord>>> {
	if task_ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows = native::query(
		&Query::select()
			.columns([Alias::new("task_id"), Alias::new("payload")])
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("task_id").is_in(task_ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("settled_at"), Order::Desc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut grouped = BTreeMap::<Uuid, Vec<SettlementRecord>>::new();
	for row in rows {
		let task_id: Uuid = row.try_get("task_id")?;
		let payload: serde_json::Value = row.try_get("payload")?;
		let record: SettlementRecord = serde_json::from_value(payload)?;
		grouped.entry(task_id).or_default().push(record);
	}
	Ok(grouped)
}

#[cfg(test)]
mod tests;
