use super::super::Saved;
use super::{
	ItemParticipantStatus, ItemPhase, OpenRequestKind, WorkQueueRuntime, queue_members_in_doc,
};
use crate::{Error, Result};
use aidash_domain::run_state::{
	HumanWaitKind, ProgressContext, ProgressContract, WaitResolverSummary,
};
use aidash_domain::topology::journal::EndKind;
use aidash_domain::topology::team::{
	Work,
	deadlock::{
		ProgressOwner, UnresolvableWait, WaitEdge, WaitGraph, WaitKind, WaitNode, affected_items,
		format_cycle, format_unresolvable_wait,
	},
};
use aidash_domain::topology::work_queue::{QueueItemRecord, QueueItemStatus, QueueOutlook};
use reinhardt::db::backends::TransactionExecutor;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// How the nodes of one Subnode's graph are qualified. Tool-call checks and
/// destructive cycle handling use one Subnode's unqualified graph; a
/// Card-wide graph qualifies every node with its Subnode and every
/// item-internal Participant with its item attempt (ADR 0240 §6).
#[derive(Clone, Copy, Default)]
struct Scope {
	subnode: Option<Uuid>,
}

impl Scope {
	fn of(state: &Saved) -> Self {
		Self {
			subnode: state.subnode.map(|subnode| subnode.0),
		}
	}

	fn team(self, participant: &str) -> WaitNode {
		WaitNode::TeamParticipant {
			subnode: self.subnode,
			participant: participant.to_owned(),
		}
	}

	fn queue_item(self, queue: &str, item_id: &str) -> WaitNode {
		WaitNode::QueueItem {
			subnode: self.subnode,
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
		}
	}

	fn item_participant(self, queue: &str, item_id: &str, attempt: u32, name: &str) -> WaitNode {
		WaitNode::ItemParticipant {
			subnode: self.subnode,
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
			attempt: self.subnode.map(|_| attempt),
			participant: name.to_owned(),
		}
	}
}

/// The item attempt a Conductor Request of the item names (ADR 0240 §2).
fn item_attempt(queue: &WorkQueueRuntime, item_id: &str) -> u32 {
	queue
		.state
		.items
		.get(item_id)
		.map_or(0, |record| record.attempts)
}

/// Build the full cross-boundary wait graph covering parent team work,
/// per-item internal `Work`, wave waiters, and cross-boundary `ask` requests.
pub(super) fn build_wait_graph(state: &Saved) -> WaitGraph {
	graph_for_work(state, &state.runtime.work)
}

fn graph_for_work(state: &Saved, work: &Work) -> WaitGraph {
	scoped_graph(state, work, Scope::default())
}

fn scoped_graph(state: &Saved, work: &Work, scope: Scope) -> WaitGraph {
	let mut graph = WaitGraph::default();
	match scope.subnode {
		Some(subnode) => graph.add_team_work_in_subnode(subnode, &state.document, work),
		None => graph.add_team_work(&state.document, work),
	}

	for (queue_name, queue_rt) in &state.runtime.queues {
		for item in queue_rt.state.items.values() {
			if item.status.is_terminal() {
				continue;
			}
			let waiter = queue_rt
				.wave_waiters
				.get(&item.wave)
				.and_then(|entry| entry.as_deref())
				.or_else(|| {
					if queue_rt.wave_waiters.contains_key(&item.wave) {
						None
					} else {
						queue_rt.waiter.as_deref()
					}
				});
			if let Some(waiter_name) = waiter {
				graph.add_edge(
					scope.team(waiter_name),
					scope.queue_item(queue_name, &item.item_id),
					WaitKind::DownstreamResult,
					format!(
						"{waiter_name} waiting on wave {} ({queue_name}/{})",
						item.wave, item.item_id
					),
				);
			}
		}

		for (item_id, exec) in &queue_rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			let doc = exec.pinned_document().unwrap_or(&state.document);
			let mut members = queue_members_in_doc(doc, queue_name)
				.unwrap_or_else(|| queue_rt.slot.members.clone());
			members.extend(exec.participants.keys().cloned());
			let attempt = item_attempt(queue_rt, item_id);
			match scope.subnode {
				Some(subnode) => graph.add_item_work_in_subnode(
					subnode, doc, queue_name, item_id, attempt, &members, &exec.work,
				),
				None => graph.add_item_work(doc, queue_name, item_id, &members, &exec.work),
			}
			for req in &exec.open_requests {
				if req.kind == OpenRequestKind::ExternalNode {
					graph.add_request_wait(
						scope.item_participant(queue_name, item_id, attempt, &req.asker),
						req.request_id.clone(),
						scope.team(&req.target),
						format!(
							"{queue_name}/{item_id}: {} waiting on external node {}",
							req.asker, req.target
						),
					);
				}
			}
		}
	}

	graph
}

/// Check if adding an `ask` from an item Participant would close a wait cycle across
/// items or with the outer team.
pub(super) fn check_proposed_ask(
	state: &Saved,
	queue_name: &str,
	item_id: &str,
	from: &str,
	to: &str,
	to_in_same_item: bool,
	req_id: &str,
) -> std::result::Result<(), String> {
	let mut graph = build_wait_graph(state);
	let waiter = WaitNode::item_participant(queue_name, item_id, from);
	let blocker = if to_in_same_item {
		WaitNode::item_participant(queue_name, item_id, to)
	} else {
		WaitNode::team(to)
	};
	let req_node = WaitNode::request(req_id);
	let detail = format!("{queue_name}/{item_id}: {from} waiting on {to}");
	graph.add_edge(req_node.clone(), blocker, WaitKind::Ask, detail.clone());
	let proposed = WaitEdge {
		waiter,
		blocker: req_node,
		kind: WaitKind::Ask,
		detail,
	};
	if let Some(cycle) = graph.would_close_cycle(proposed) {
		return Err(format_cycle(&cycle));
	}
	Ok(())
}

/// Check if an outside Participant asking another Participant would close a cross-boundary cycle
/// involving active queue items.
pub(super) fn check_proposed_outside_ask(
	state: &Saved,
	from: &str,
	to: &str,
	req_id: Option<&str>,
) -> std::result::Result<(), String> {
	let mut graph = build_wait_graph(state);
	let waiter = WaitNode::team(from);
	let blocker = WaitNode::team(to);
	let detail = format!("{from} waiting on {to}");
	let proposed = if let Some(req_id) = req_id {
		let req_node = WaitNode::request(req_id);
		graph.add_edge(req_node.clone(), blocker, WaitKind::Ask, detail.clone());
		WaitEdge {
			waiter,
			blocker: req_node,
			kind: WaitKind::Ask,
			detail,
		}
	} else {
		WaitEdge {
			waiter,
			blocker,
			kind: WaitKind::Ask,
			detail,
		}
	};
	if let Some(cycle) = graph.would_close_cycle(proposed) {
		return Err(format_cycle(&cycle));
	}
	Ok(())
}

/// Check if enqueuing items into `queue_name` while `caller` holds asks/waits would close a
/// cross-boundary deadlock cycle.
pub(super) fn check_proposed_enqueue(
	state: &Saved,
	work: &Work,
	caller: &str,
	queue_name: &str,
	item_ids: &[String],
) -> std::result::Result<(), String> {
	let graph = graph_for_work(state, work);
	for item_id in item_ids {
		let proposed = WaitEdge {
			waiter: WaitNode::team(caller),
			blocker: WaitNode::queue_item(queue_name, item_id),
			kind: WaitKind::DownstreamResult,
			detail: format!("{caller} waiting on {queue_name}/{item_id}"),
		};
		if let Some(cycle) = graph.would_close_cycle(proposed) {
			return Err(format_cycle(&cycle));
		}
	}
	Ok(())
}

/// Scan the whole team + Work Queues wait graph for any runtime cycles. Only
/// committed work cycles reach destructive handling (ADR 0240 §6).
pub(super) fn detect_runtime_cycles(state: &Saved) -> Vec<(String, BTreeSet<(String, String)>)> {
	let graph = build_wait_graph(state);
	graph
		.find_actual_work_cycles()
		.into_iter()
		.map(|cycle| {
			let items = affected_items(std::slice::from_ref(&cycle));
			(format_cycle(&cycle), items)
		})
		.collect()
}

/// Who moves an unsettled item next. The queue drives admission, judging and
/// settlement by itself, except where it gave up: a Judgment Hold whose
/// retries are spent and an item whose outcome is unknown stay until the
/// Conductor decides (ADR 0211). An unknown outcome that a live Run asked a
/// person about waits for that person instead (ADR 0252 §4).
fn item_owner(state: &Saved, queue: &str, item: &QueueItemRecord) -> ProgressOwner {
	if state
		.runtime
		.queues
		.get(queue)
		.and_then(|q| q.executions.get(&item.item_id))
		.is_some_and(|exec| exec.held_image_reader.is_some())
	{
		return ProgressOwner::ConductorDispatch;
	}
	let judging_ended = state
		.runtime
		.queues
		.get(queue)
		.and_then(|rt| rt.executions.get(&item.item_id))
		.is_some_and(|exec| exec.phase == ItemPhase::JudgmentHold)
		&& state
			.state
			.current_attempt(queue, &item.item_id)
			.is_some_and(|attempt| attempt.judge_exhausted());
	if judging_ended {
		return ProgressOwner::ConductorDispatch;
	}
	match item.status {
		QueueItemStatus::NeedsReconciliation if item.unreconciled.is_empty() => {
			ProgressOwner::ConductorDispatch
		}
		QueueItemStatus::NeedsReconciliation => {
			ProgressOwner::Resolver(WaitResolverSummary::HumanRequest {
				answer_by: None,
				human: HumanWaitKind::Reconciliation,
			})
		}
		_ => ProgressOwner::Runnable,
	}
}

/// A seat whose Run ended while an Ask or a Conductor Request of its own is
/// open progresses only through what it waits on. The reply to an Ask restarts
/// it; for a Conductor Request the Card ledger says who moves it next
/// ([`WaitGraph::add_conductor_requests`]).
fn ended_owner(owner: ProgressOwner, waiting_for_reply: bool) -> ProgressOwner {
	match owner {
		ProgressOwner::Terminal if waiting_for_reply => ProgressOwner::Unbound,
		owner => owner,
	}
}

/// Who moves a participant on whose Run ended before its prompt was sent: its
/// account's hold (ADR 0252 §6). The ended Run must count neither as its owner
/// nor as a lost one. Once the hold is released, the seat is `RetryPending`.
fn held_owner(state: &Saved, queue: &str, item: &str, participant: &str) -> Option<ProgressOwner> {
	let journal = state.state.queues.get(queue)?;
	let seat = state
		.state
		.current_attempt(queue, item)?
		.participants
		.get(participant)?;
	journal
		.state
		.profile_holds
		.iter()
		.find(|hold| seat.held_by_hold_ids.contains(&hold.hold_id))
		.map(|hold| ProgressOwner::Resolver(WaitResolverSummary::ProfileHold { hold: hold.kind }))
}

/// Overlay journal obligations on the Run activity snapshot. A protected
/// stop retains its work and asks even when normal scheduling has stopped.
/// Nodes of a Subnode are qualified with it, so the graphs of a Card's
/// Subnodes merge into one ([`build_card_liveness_wait_graph`]).
pub(super) fn build_liveness_wait_graph(
	state: &Saved,
	run_owners: &BTreeMap<Uuid, ProgressOwner>,
) -> WaitGraph {
	let scope = Scope::of(state);
	let mut graph = scoped_graph(state, &state.runtime.work, scope);
	let stops = &state.state.deferred_stops;
	let ends: BTreeSet<_> = state
		.state
		.ends_unconfirmed
		.iter()
		.map(|end| (end.kind, end.id))
		.collect();
	let owner = |run: Option<Uuid>| {
		let Some(id) = run else {
			// A seat without a Run waits for the Conductor to dispatch it, so it
			// never proves progress while the Conductor waits (ADR 0240 §6).
			return ProgressOwner::ConductorDispatch;
		};
		if stops.awaiting_human.contains_key(&id) {
			ProgressOwner::HumanProtectedStop
		} else if stops.busy.contains_key(&id) {
			ProgressOwner::DeferredBusyRetry
		} else if ends.contains(&(EndKind::Run, id)) {
			ProgressOwner::AwaitingRunEndConfirmation
		} else if state
			.state
			.member_runs
			.get(&id)
			.is_some_and(|record| !record.is_live())
		{
			ProgressOwner::Terminal
		} else {
			run_owners
				.get(&id)
				.cloned()
				.unwrap_or(ProgressOwner::Missing)
		}
	};
	let runtime = &state.runtime;
	// Work may survive loss of a binding without producing an ask or join.
	for participant in &state.document.participants {
		if runtime.work.unfinished(participant.id())
			&& !runtime
				.queues
				.values()
				.any(|rt| rt.slot.members.contains(participant.id()))
		{
			// A Join holding one branch has no Run yet. Its other branches own it.
			graph.register_node(scope.team(participant.id()), ProgressOwner::Unbound);
		}
	}
	for pending in runtime.pending_nodes.values() {
		if let super::PendingNode::Notice { seat, .. } = pending {
			graph.register_node(scope.team(seat), ProgressOwner::Runnable);
		}
	}
	for (name, member) in &runtime.draining_members {
		graph.register_node(scope.team(name), owner(member.run));
	}
	for (name, member) in &runtime.members {
		let waiting_for_reply = state
			.state
			.members
			.get(name)
			.is_some_and(|seat| seat.task == member.task && seat.waiting_for_reply);
		graph.register_node(
			scope.team(name),
			ended_owner(owner(member.run), waiting_for_reply),
		);
	}
	for (task, name) in &runtime.node_tasks {
		let progress = if ends.contains(&(EndKind::Node, *task)) {
			ProgressOwner::AwaitingRunEndConfirmation
		} else {
			ProgressOwner::Runnable
		};
		graph.register_node(scope.team(name), progress);
	}
	for (queue, rt) in &runtime.queues {
		// ItemCompletion edges additionally require every participant that
		// still holds the item to make progress.
		for item in rt
			.state
			.items
			.values()
			.filter(|item| !item.status.is_terminal())
		{
			graph.register_node(
				scope.queue_item(queue, &item.item_id),
				item_owner(state, queue, item),
			);
		}
		for (id, exec) in &rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			let item = scope.queue_item(queue, id);
			let attempt = item_attempt(rt, id);
			if graph.owner(&item).is_none() {
				graph.register_node(item.clone(), ProgressOwner::Runnable);
			}
			let seats = state
				.state
				.current_attempt(queue, id)
				.map(|record| &record.participants);
			for (name, participant) in &exec.participants {
				let node = scope.item_participant(queue, id, attempt, name);
				if participant.status.is_terminal() {
					graph.register_node(node, ProgressOwner::Terminal);
					continue;
				}
				let progress = if participant.status == ItemParticipantStatus::RetryPending {
					// The host starts the seat's next Run by itself.
					ProgressOwner::Runnable
				} else {
					let waiting_for_reply =
						seats.and_then(|seats| seats.get(name)).is_some_and(|seat| {
							seat.task == participant.task && seat.waiting_for_reply
						});
					match owner(participant.run) {
						stop @ (ProgressOwner::HumanProtectedStop
						| ProgressOwner::DeferredBusyRetry
						| ProgressOwner::AwaitingRunEndConfirmation) => stop,
						own => held_owner(state, queue, id, name)
							.unwrap_or_else(|| ended_owner(own, waiting_for_reply)),
					}
				};
				graph.register_node(node.clone(), progress);
				// The item settles only once each Participant that still holds it
				// does, even one its Work no longer names: a Runnable item never
				// stands in for a Participant without a progress owner. A seat
				// that handed its work on holds nothing.
				if !exec.held_by(name)
					&& !state
						.state
						.item_seat_awaits_conductor(queue, id, attempt, name)
				{
					continue;
				}
				let completes = graph.edges().iter().any(|edge| {
					edge.waiter == item
						&& edge.blocker == node
						&& edge.kind == WaitKind::ItemCompletion
				});
				if !completes {
					graph.add_edge(
						item.clone(),
						node,
						WaitKind::ItemCompletion,
						format!("item {queue}/{id} waiting on {name}"),
					);
				}
			}
		}
	}
	// Requests are routing nodes. Their outgoing edges lead to the responder.
	// Keep other unknown endpoints explicit so even a wholly orphaned graph
	// has an ownership snapshot.
	let endpoints: BTreeSet<_> = graph
		.edges()
		.iter()
		.flat_map(|edge| [&edge.waiter, &edge.blocker])
		.filter(|node| graph.owner(node).is_none())
		.cloned()
		.collect();
	for node in endpoints {
		let progress = if matches!(node, WaitNode::Request { .. }) {
			ProgressOwner::Runnable
		} else {
			ProgressOwner::Unbound
		};
		graph.register_node(node, progress);
	}
	graph
}

/// The Card-wide liveness graph: every Subnode's qualified graph in one, so
/// same-named Participants and Queues of different Subnodes never merge and
/// a Conductor wait is judged against the whole Card (ADR 0240 §6).
pub(crate) fn build_card_liveness_wait_graph<'a>(
	subnodes: impl IntoIterator<Item = &'a Saved>,
	run_owners: &BTreeMap<Uuid, ProgressOwner>,
) -> WaitGraph {
	let mut card = WaitGraph::default();
	for state in subnodes {
		let graph = build_liveness_wait_graph(state, run_owners);
		for (node, owner) in graph.nodes() {
			card.register_node(node.clone(), owner.clone());
		}
		for edge in graph.edges() {
			card.add_edge(
				edge.waiter.clone(),
				edge.blocker.clone(),
				edge.kind,
				edge.detail.clone(),
			);
		}
	}
	card
}

/// The node a Conductor's wait on `task` relies on, if the Task is one of
/// `team`'s. The inner `None`: its seat holds no unfinished work, so the wait
/// does not depend on it, and its parked Run proves nothing either way.
pub(crate) fn awaited_node(team: &Saved, task: Uuid) -> Option<Option<WaitNode>> {
	let scope = Scope::of(team);
	let runtime = &team.runtime;
	let seat = runtime
		.members
		.iter()
		.chain(runtime.draining_members.iter())
		.find(|(_, member)| member.task == task)
		.map(|(name, _)| name)
		// A seat on another Node has no Run here, so it is no member.
		.or_else(|| runtime.node_tasks.get(&task));
	if let Some(name) = seat {
		return Some(runtime.work.unfinished(name).then(|| scope.team(name)));
	}
	runtime.queues.iter().find_map(|(queue, rt)| {
		rt.state
			.items
			.values()
			.find(|item| item.child_task_id == Some(task))
			.map(|item| Some(scope.queue_item(queue, &item.item_id)))
	})
}

/// How each Work Queue of a Card's running teams goes on while its Conductor
/// sleeps in a wait that names `tasks`. A stopped team starts nothing more.
///
/// The wait is for the teams whose Tasks it names. A team without members may
/// have none to name, and reports its own end to the Conductor (ADR 0195), so
/// a wait for any team is for it too. A wait that names no Task is for every
/// team, one for a single hand-over for none.
pub(crate) fn queue_outlooks(teams: &[Saved], tasks: &[Uuid]) -> Vec<QueueOutlook> {
	let now = chrono::Utc::now();
	let named = |team: &Saved| tasks.iter().any(|task| awaited_node(team, *task).is_some());
	let for_a_team = teams.iter().any(named);
	teams
		.iter()
		.filter(|team| team.state.stopped.is_none() && team.state.orphaned_by.is_none())
		.flat_map(|team| {
			let awaited =
				tasks.is_empty() || named(team) || (for_a_team && team.runtime.members.is_empty());
			team.runtime.queues.values().map(move |queue| QueueOutlook {
				awaited,
				..QueueOutlook::new(
					Scope::of(team).subnode,
					&team.document,
					&queue.state,
					&queue.executions,
					now,
				)
			})
		})
		.collect()
}

/// Tracks `(run_id -> seat_already_returned)` across live seats in `state`.
fn tracked_run_states(state: &Saved) -> BTreeMap<Uuid, bool> {
	let mut runs = BTreeMap::new();
	for member in state
		.runtime
		.members
		.values()
		.chain(state.runtime.draining_members.values())
	{
		if let Some(run_id) = member.run {
			runs.insert(run_id, member.returned);
		}
	}
	for queue_rt in state.runtime.queues.values() {
		for exec in queue_rt.executions.values() {
			if exec.phase.is_terminal() {
				continue;
			}
			for part in exec.participants.values() {
				if !part.status.is_terminal()
					&& let Some(run_id) = part.run
				{
					runs.insert(run_id, false);
				}
			}
		}
	}
	runs
}

/// Evaluate non-cyclic unowned waits for `saved` using non-locking MVCC reads
/// of `task_executions` and `run_interventions` (ADR 0227 §5).
pub(crate) async fn detect_unowned_waits_for_saved(
	tx: &mut dyn TransactionExecutor,
	saved: &Saved,
	card: Uuid,
	trigger: &str,
) -> Result<Vec<UnresolvableWait>> {
	let tracked = tracked_run_states(saved);
	let mut run_owners = BTreeMap::new();
	if !tracked.is_empty() {
		let run_ids: Vec<Uuid> = tracked.keys().copied().collect();
		let open_interventions =
			crate::apps::execution::repositories::interventions::summaries(tx, &run_ids).await?;
		for (run_id, returned) in tracked {
			let run = match crate::apps::execution::models::RunInput::read_run(tx, run_id).await {
				Ok(run) => run,
				Err(Error::NotFound(_)) => {
					if !returned {
						run_owners.insert(run_id, ProgressOwner::Missing);
					}
					continue;
				}
				Err(error) => return Err(error),
			};
			let mut slot = aidash_domain::run_state::RunSlot::from_run(&run);
			slot.active_intervention = open_interventions.get(&run_id).map(|summary| summary.kind);
			let owner = match slot.progress(ProgressContext {
				conducted_child: true,
				..ProgressContext::default()
			}) {
				ProgressContract::AutoRecovering(_)
				| ProgressContract::Ending
				| ProgressContract::TenantDeletionOwned { .. } => ProgressOwner::Runnable,
				ProgressContract::NeedsIntervention { resolvers, .. } if resolvers.is_empty() => {
					ProgressOwner::Missing
				}
				ProgressContract::NeedsIntervention { .. } => ProgressOwner::Runnable,
				ProgressContract::Terminal if returned => ProgressOwner::Terminal,
				ProgressContract::Terminal => ProgressOwner::Missing,
			};
			run_owners.insert(run_id, owner);
		}
	}
	let graph = build_liveness_wait_graph(saved, &run_owners);
	let unowned = graph.find_unresolvable_waits();
	for wait in &unowned {
		metrics::counter!(
			"aidash_wait_graph_unowned_total",
			"trigger" => trigger.to_owned()
		)
		.increment(1);
		tracing::warn!(
			%card,
			trigger,
			wait = %format_unresolvable_wait(wait),
			"Non-cyclic wait graph node has no progress owner or resolver"
		);
	}
	Ok(unowned)
}

/// Evaluate non-cyclic unowned waits for `card` on a non-locking MVCC read.
/// Called only on significant Card Writer transitions (Intervention enter/clear,
/// Stop, Settle) and during the 30-second reconcile sweep (never on routine steps
/// or heartbeats).
pub(crate) async fn detect_card_unowned_waits(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	trigger: &str,
) -> Result<Vec<UnresolvableWait>> {
	let Some(saved) = super::super::journal::read(tx, card).await? else {
		return Ok(Vec::new());
	};
	detect_unowned_waits_for_saved(tx, &saved, card, trigger).await
}

/// Diagnostics only. Never feed these paths into cycle cancellation: an
/// [`aidash_domain::topology::team::deadlock::UnresolvableWait`] names its
/// items through `items()`, which destructive handling cannot take.
#[allow(dead_code)] // Phase 3 Card Writer / 30s reconcile sweep entry point (ADR 0227 §5).
pub(super) fn detect_unresolvable_waits(
	state: &Saved,
	run_owners: &BTreeMap<Uuid, ProgressOwner>,
) -> Vec<(String, BTreeSet<(String, String)>)> {
	build_liveness_wait_graph(state, run_owners)
		.find_unresolvable_waits()
		.into_iter()
		.map(|wait| (format_unresolvable_wait(&wait), wait.items()))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::super::{ItemExecution, ItemParticipant, ItemParticipantKind, queued_slots, teams};
	use super::*;
	use aidash_domain::{
		conductor_request::{ConductorRequestLedger, ConductorSeat},
		conductor_wait::{AbandoningWait, CardWaitSnapshot, ConductorWaitIntent},
		registry::EntityRef,
		topology::{
			self, journal::UnconfirmedEnd, team::deadlock::ProgressGap, work_queue::BreakerHold,
		},
	};
	use serde_json::json;

	fn saved() -> Saved {
		let participants = ["feeder", "reader", "collector"]
			.map(|id| json!({"id": id, "agent": "worker@1.0.0", "why": "Handle work"}));
		let threads = [("feeder", "reader"), ("reader", "collector")].map(|(from, to)| {
			json!({
				"id": format!("{from}-{to}"), "participants": [from, to],
				"writers": [from, to], "pass": [[from, to]], "ask": [], "why": "Forward work"
			})
		});
		let raw = json!({
			"participants": participants, "threads": threads,
			"entry_points": ["feeder"], "exit_points": ["collector"],
			"why_entry_exit": "Collect the result",
			"load_balancing": [{
				"queue": "pages", "members": ["reader"], "completion_criteria": "Read", "why": "Read pages"
			}]
		});
		let document = topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap();
		Saved {
			document,
			revision: 1,
			subnode: None,
			stream: None,
			state: Default::default(),
			pending_stop_effects: false,
			runtime: Default::default(),
		}
	}

	#[test]
	fn journal_owns_stopping_runs_before_activity_lookup() {
		let mut state = saved();
		state
			.runtime
			.work
			.handoff(&state.document, "Start batch")
			.unwrap();
		assert_eq!(detect_unresolvable_waits(&state, &BTreeMap::new()).len(), 1);
		let task = Uuid::new_v4();
		let run = Uuid::new_v4();
		state.runtime.members.insert(
			"feeder".into(),
			teams::Member {
				task,
				run: Some(run),
				pending: vec![],
				allowance: Default::default(),
				agent: EntityRef {
					id: "worker".into(),
					version: "1.0.0".into(),
				},
				receives_node_inputs: false,
				model: None,
				role_prompt: None,
				returned: false,
				external_agent: None,
			},
		);
		let node = WaitNode::team("feeder");
		let owners = BTreeMap::from([(run, ProgressOwner::Runnable)]);
		let check = |state: &Saved, expected: ProgressOwner| {
			let graph = build_liveness_wait_graph(state, &owners);
			assert_eq!(graph.owner(&node), Some(&expected));
			assert!(graph.find_unresolvable_waits().is_empty());
		};
		check(&state, ProgressOwner::Runnable);
		state.state.deferred_stops.awaiting_human.insert(run, task);
		check(&state, ProgressOwner::HumanProtectedStop);
		assert!(detect_unresolvable_waits(&state, &BTreeMap::new()).is_empty());
		state.state.deferred_stops.awaiting_human.clear();
		state.state.deferred_stops.busy.insert(run, task);
		check(&state, ProgressOwner::DeferredBusyRetry);
		state.state.deferred_stops.busy.clear();
		state.state.ends_unconfirmed.push(UnconfirmedEnd {
			kind: EndKind::Run,
			id: run,
			task,
			requested_at: chrono::Utc::now(),
			warned: false,
		});
		check(&state, ProgressOwner::AwaitingRunEndConfirmation);
		state.state.ends_unconfirmed.clear();
		let waits = detect_unresolvable_waits(&state, &BTreeMap::new());
		assert_eq!(
			waits,
			vec![(
				"participant feeder: missing progress owner".to_owned(),
				BTreeSet::new()
			)]
		);
	}

	/// A held participant's Run has ended, so nothing reports an owner for it. Its
	/// hold keeps the item out of the deadlock report until it is dispatched again.
	#[test]
	fn a_participant_that_waits_for_its_account_is_not_an_ownerless_wait() {
		use aidash_domain::{
			external_agent::{AcpProfileKey, Harness, ProfileHoldKind},
			topology::{
				journal::{AttemptParticipant, AttemptRecord, Queue},
				work_queue::ProfileHoldRecord,
			},
		};
		let mut state = saved();
		let slot = queued_slots(&state.document).pop().unwrap();
		let mut queue = WorkQueueRuntime::new("pages", None, slot);
		let spec = serde_json::from_value(json!({
			"item_id": "p1", "inputs": ["p1"], "instruction": "Read"
		}))
		.unwrap();
		queue
			.state
			.enqueue_wave("reader", None, vec![spec])
			.unwrap();
		let (task, run) = (Uuid::new_v4(), Uuid::new_v4());
		let attempt = queue.state.items["p1"].attempts;
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		exec.participants.insert(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task,
				run: Some(run),
				status: ItemParticipantStatus::Waiting,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);
		let hold = |kind| ProfileHoldRecord {
			hold_id: Uuid::from_u128(7),
			profile: AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap(),
			kind,
			hold_generation: 1,
			credential_generation: 1,
			reason: "waiting for the account".into(),
			resets_at: None,
			expired: false,
		};
		let mut record = AttemptRecord::new(attempt, Uuid::new_v4());
		record.participants.insert(
			"reader".into(),
			AttemptParticipant {
				task,
				run: Some(run),
				status: ItemParticipantStatus::Waiting,
				wait_reason: None,
				held_by_hold_ids: BTreeSet::from([Uuid::from_u128(7)]),
				reconciling: None,
				ended: false,
				waiting_for_reply: false,
			},
		);
		state.state.queues.insert(
			"pages".into(),
			Queue {
				executions: BTreeMap::new(),
				attempts: BTreeMap::from([("p1".into(), BTreeMap::from([(attempt, record)]))]),
				wave_waiters: BTreeMap::new(),
				state: queue.state.clone(),
				waiter: None,
				capacity_waiting: false,
				last_evaluated_at: None,
				settled_trees: vec![],
			},
		);
		queue.executions.insert("p1".into(), exec);
		state.runtime.queues.insert("pages".into(), queue);
		let node = WaitNode::ItemParticipant {
			subnode: None,
			queue: "pages".into(),
			item_id: "p1".into(),
			attempt: Some(attempt),
			participant: "reader".into(),
		};
		let check = |state: &Saved, expected: ProgressOwner| {
			let graph = build_liveness_wait_graph(state, &BTreeMap::new());
			assert_eq!(graph.owner(&node), Some(&expected));
			assert!(graph.find_unresolvable_waits().is_empty());
		};
		// The owner keeps the kind: only a person ends a sign-in or a missing key,
		// and an outage ends by itself.
		for kind in [
			ProfileHoldKind::SignIn,
			ProfileHoldKind::ApiKey,
			ProfileHoldKind::AllowanceOutage,
		] {
			state
				.state
				.queues
				.get_mut("pages")
				.unwrap()
				.state
				.profile_holds = vec![hold(kind)];
			check(
				&state,
				ProgressOwner::Resolver(WaitResolverSummary::ProfileHold { hold: kind }),
			);
		}
		// Released, and not dispatched again yet.
		let journal = state.state.queues.get_mut("pages").unwrap();
		journal.state.profile_holds.clear();
		state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap()
			.participants
			.get_mut("reader")
			.unwrap()
			.status = ItemParticipantStatus::RetryPending;
		check(&state, ProgressOwner::Runnable);
	}

	/// Nobody but the Conductor decides an item whose outcome is unknown, unless
	/// one of its live Runs already asked a person.
	#[test]
	fn an_unknown_outcome_waits_for_the_person_a_live_run_asked() {
		let state = saved();
		let slot = queued_slots(&state.document).pop().unwrap();
		let mut queue = WorkQueueRuntime::new("pages", None, slot);
		let spec = serde_json::from_value(json!({
			"item_id": "p1", "inputs": ["p1"], "instruction": "Read"
		}))
		.unwrap();
		queue
			.state
			.enqueue_wave("reader", None, vec![spec])
			.unwrap();
		queue
			.state
			.record_acp_unknown_disconnect("p1", "disconnected".into());
		let owner =
			|queue: &WorkQueueRuntime| item_owner(&state, "pages", &queue.state.items["p1"]);
		assert_eq!(owner(&queue), ProgressOwner::ConductorDispatch);
		queue
			.state
			.open_reconciliation("p1", Uuid::new_v4(), "asked".into());
		assert_eq!(
			owner(&queue),
			ProgressOwner::Resolver(WaitResolverSummary::HumanRequest {
				answer_by: None,
				human: HumanWaitKind::Reconciliation,
			})
		);
	}

	#[test]
	fn isolated_item_participant_reports_its_queue_until_the_run_has_an_owner() {
		let mut state = saved();
		let slot = queued_slots(&state.document).pop().unwrap();
		let mut queue = WorkQueueRuntime::new("pages", None, slot);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		let run = Uuid::new_v4();
		exec.participants.insert(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task: Uuid::new_v4(),
				run: Some(run),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);
		queue.executions.insert("p1".into(), exec);
		state.runtime.queues.insert("pages".into(), queue);
		// The Participant and the item it keeps from settling both report it.
		let waits = detect_unresolvable_waits(&state, &BTreeMap::new());
		assert_eq!(waits.len(), 2, "{waits:?}");
		for (_, items) in &waits {
			assert_eq!(*items, BTreeSet::from([("pages".into(), "p1".into())]));
		}
		let mut graph =
			build_liveness_wait_graph(&state, &BTreeMap::from([(run, ProgressOwner::Runnable)]));
		assert!(graph.find_unresolvable_waits().is_empty());
		assert_eq!(
			graph.owner(&WaitNode::queue_item("pages", "p1")),
			Some(&ProgressOwner::Runnable)
		);
		graph.add_task_dependency("batch", "input");
		assert!(graph.find_unresolvable_waits().iter().any(|wait| wait.node
			== WaitNode::Task {
				task_id: "batch".into()
			}));
	}

	fn member(run: Option<Uuid>) -> teams::Member {
		teams::Member {
			task: Uuid::new_v4(),
			run,
			pending: vec![],
			allowance: Default::default(),
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			receives_node_inputs: false,
			model: None,
			role_prompt: None,
			returned: false,
			external_agent: None,
		}
	}

	fn in_subnode(subnode: Uuid) -> Saved {
		let mut state = saved();
		state.subnode = Some(aidash_domain::subnodes::SubnodeId(subnode));
		state
	}

	fn reading_item(state: &mut Saved, reader_run: Option<Uuid>, attempts: u32) {
		let slot = queued_slots(&state.document).pop().unwrap();
		let mut queue = WorkQueueRuntime::new("pages", None, slot);
		queue
			.state
			.enqueue_wave(
				"reader",
				None,
				vec![aidash_domain::topology::QueueItemSpec {
					item_id: "p1".into(),
					instruction: "Read p1".into(),
					inputs: vec![],
					evidence_requirements: vec![],
					completion_criteria: None,
				}],
			)
			.unwrap();
		queue.state.items.get_mut("p1").unwrap().attempts = attempts;
		let readers = BTreeSet::from(["reader".to_owned()]);
		let mut exec = ItemExecution::new("p1", readers.clone());
		// The reader holds the item's work, so its Work names it too.
		exec.work
			.start_item(&state.document, &readers, "Read p1")
			.unwrap();
		exec.participants.insert(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task: Uuid::new_v4(),
				run: reader_run,
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		);
		queue.executions.insert("p1".into(), exec);
		state.runtime.queues.insert("pages".into(), queue);
	}

	#[test]
	fn a_seat_without_a_run_moves_only_when_the_conductor_dispatches_it() {
		let mut state = saved();
		state.runtime.members.insert("feeder".into(), member(None));
		let graph = build_liveness_wait_graph(&state, &BTreeMap::new());
		let feeder = WaitNode::team("feeder");
		assert_eq!(
			graph.owner(&feeder),
			Some(&ProgressOwner::ConductorDispatch)
		);
		// Diagnostics count the Conductor's dispatch as an owner.
		assert!(graph.find_unresolvable_waits().is_empty());
		// A Conductor about to sleep cannot count on it.
		let gaps = graph.find_unresolvable_for_conductor_wait(std::slice::from_ref(&feeder));
		assert!(!gaps.progress_proven);
		assert_eq!(gaps.missing_progress[0].gap, ProgressGap::ConductorOnly);

		let run = Uuid::new_v4();
		state
			.runtime
			.members
			.insert("feeder".into(), member(Some(run)));
		let graph =
			build_liveness_wait_graph(&state, &BTreeMap::from([(run, ProgressOwner::Runnable)]));
		let gaps = graph.find_unresolvable_for_conductor_wait(&[feeder]);
		assert!(gaps.progress_proven && gaps.missing_progress.is_empty());
	}

	#[test]
	fn a_runnable_item_never_stands_in_for_its_participants() {
		let mut state = saved();
		reading_item(&mut state, None, 1);
		let item = WaitNode::queue_item("pages", "p1");
		let reader = WaitNode::item_participant("pages", "p1", "reader");
		let graph = build_liveness_wait_graph(&state, &BTreeMap::new());
		assert_eq!(graph.owner(&item), Some(&ProgressOwner::Runnable));
		assert_eq!(
			graph.owner(&reader),
			Some(&ProgressOwner::ConductorDispatch)
		);
		assert!(graph.edges().iter().any(|edge| edge.waiter == item
			&& edge.blocker == reader
			&& edge.kind == WaitKind::ItemCompletion));
		let gaps = graph.find_unresolvable_for_conductor_wait(std::slice::from_ref(&item));
		assert_eq!(gaps.missing_progress.len(), 1);
		assert_eq!(gaps.missing_progress[0].terminal_blocker, reader);
		assert_eq!(gaps.missing_progress[0].gap, ProgressGap::ConductorOnly);
		// The edge is added once even where the item's Work names the Participant.
		let edges = graph
			.edges()
			.iter()
			.filter(|edge| edge.waiter == item && edge.blocker == reader)
			.count();
		assert_eq!(edges, 1);
	}

	#[test]
	fn a_seat_that_handed_its_work_on_no_longer_holds_the_item() {
		let mut state = saved();
		let parked = Uuid::new_v4();
		reading_item(&mut state, Some(parked), 1);
		let exec = state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap();
		exec.work = Work::default();
		let mut reviewer = exec.participants["reader"].clone();
		exec.participants.get_mut("reader").unwrap().status = ItemParticipantStatus::Returned;
		let reviewing = Uuid::new_v4();
		reviewer.name = "reviewer".into();
		reviewer.task = Uuid::new_v4();
		reviewer.run = Some(reviewing);
		exec.participants.insert("reviewer".into(), reviewer);
		// The idle Reader sleeps on a generic watch, which proves nothing.
		let watch = ProgressOwner::Resolver(
			aidash_domain::run_state::WaitResolverSummary::ActivationWatch {
				wake_at: chrono::Utc::now(),
				team_wait: true,
			},
		);
		let owners = BTreeMap::from([
			(parked, watch.clone()),
			(reviewing, ProgressOwner::Runnable),
		]);
		let item = WaitNode::queue_item("pages", "p1");
		let gaps = |state: &Saved, owners: &BTreeMap<Uuid, ProgressOwner>| {
			build_liveness_wait_graph(state, owners)
				.find_unresolvable_for_conductor_wait(std::slice::from_ref(&item))
				.missing_progress
		};
		assert!(gaps(&state, &owners).is_empty());

		// A Reviewer at work without a Run owner still holds the item.
		let lost = gaps(&state, &BTreeMap::from([(parked, watch.clone())]));
		assert_eq!(lost.len(), 1);
		assert_eq!(
			lost[0].terminal_blocker,
			WaitNode::item_participant("pages", "p1", "reviewer")
		);

		// The host restarts a seat due a retry by itself.
		state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap()
			.participants
			.get_mut("reviewer")
			.unwrap()
			.status = ItemParticipantStatus::RetryPending;
		let ended = BTreeMap::from([(parked, watch), (reviewing, ProgressOwner::Terminal)]);
		assert!(gaps(&state, &ended).is_empty());
	}

	#[test]
	fn a_seat_that_ended_with_a_question_open_follows_its_answer() {
		let mut state = saved();
		let run = Uuid::new_v4();
		let asker = member(Some(run));
		let mut seat = topology::journal::Member {
			task: asker.task,
			run: Some(run),
			run_ended: true,
			returned: false,
			pending: vec![],
			receives_node_inputs: false,
			stopped: false,
			waiting_for_reply: true,
		};
		state.runtime.members.insert("feeder".into(), asker);
		state.state.members.insert("feeder".into(), seat.clone());
		let owners = BTreeMap::from([(run, ProgressOwner::Terminal)]);
		let feeder = WaitNode::team("feeder");
		let owner = |state: &Saved| {
			build_liveness_wait_graph(state, &owners)
				.owner(&feeder)
				.cloned()
		};
		assert_eq!(owner(&state), Some(ProgressOwner::Unbound));
		seat.waiting_for_reply = false;
		state.state.members.insert("feeder".into(), seat);
		assert_eq!(owner(&state), Some(ProgressOwner::Terminal));
	}

	#[test]
	fn an_item_whose_outcome_is_unknown_waits_for_the_conductor() {
		let mut state = saved();
		reading_item(&mut state, None, 1);
		let queue = state.runtime.queues.get_mut("pages").unwrap();
		queue.executions.clear();
		queue
			.state
			.record_acp_unknown_disconnect("p1", "The harness connection was lost".into());
		let graph = build_liveness_wait_graph(&state, &BTreeMap::new());
		let item = WaitNode::queue_item("pages", "p1");
		assert_eq!(graph.owner(&item), Some(&ProgressOwner::ConductorDispatch));
		let gaps = graph.find_unresolvable_for_conductor_wait(&[item]);
		assert_eq!(gaps.missing_progress[0].gap, ProgressGap::ConductorOnly);
	}

	#[test]
	fn a_wait_on_a_seat_of_another_node_relies_on_its_unfinished_work() {
		let subnode = Uuid::from_u128(0x51);
		let mut state = in_subnode(subnode);
		let task = Uuid::new_v4();
		state.runtime.node_tasks.insert(task, "feeder".into());
		assert_eq!(awaited_node(&state, task), Some(None));
		state
			.runtime
			.work
			.handoff(&state.document, "Start batch")
			.unwrap();
		let seat = WaitNode::TeamParticipant {
			subnode: Some(subnode),
			participant: "feeder".into(),
		};
		assert_eq!(awaited_node(&state, task), Some(Some(seat.clone())));
		// The Node runs it, although no local Run shows that.
		let graph = build_liveness_wait_graph(&state, &BTreeMap::new());
		let gaps = graph.find_unresolvable_for_conductor_wait(&[seat]);
		assert!(gaps.progress_proven && gaps.missing_progress.is_empty());
		assert_eq!(awaited_node(&state, Uuid::new_v4()), None);
	}

	/// Whether a Conductor's wait that names `tasks` is permitted.
	fn may_wait(
		teams: &[Saved],
		tasks: &[Uuid],
		run_owners: &BTreeMap<Uuid, ProgressOwner>,
	) -> bool {
		let conductor = ConductorSeat::Accepting {
			run: Uuid::new_v4(),
		};
		let ledger = ConductorRequestLedger::new(Uuid::new_v4(), conductor);
		let awaits = tasks
			.iter()
			.filter_map(|task| teams.iter().find_map(|team| awaited_node(team, *task))?)
			.collect();
		CardWaitSnapshot::new(&ledger, build_card_liveness_wait_graph(teams, run_owners))
			.with_queues(queue_outlooks(teams, tasks))
			.evaluate(ConductorWaitIntent::Abandon {
				wait: AbandoningWait::TeamWait,
				awaits,
			})
			.is_ok()
	}

	#[test]
	fn a_team_that_is_over_has_no_queue_to_wait_for() {
		let mut teams = [0x51, 0x52, 0x53].map(|subnode| {
			let mut state = in_subnode(Uuid::from_u128(subnode));
			reading_item(&mut state, None, 0);
			state
		});
		teams[0].state.stopped = Some("Stopped".into());
		teams[2].state.orphaned_by = Some(Uuid::new_v4());
		let outlooks = queue_outlooks(&teams, &[]);
		assert!(matches!(&outlooks[..], [running] if running.starts));
	}

	#[test]
	fn a_wait_rests_only_on_queues_whose_end_reaches_the_conductor() {
		let (idle, other) = (member(None), member(None));
		let (idle_task, other_task) = (idle.task, other.task);
		let mut teams = [(0x51, idle), (0x52, other)].map(|(subnode, seat)| {
			let mut state = in_subnode(Uuid::from_u128(subnode));
			state.runtime.members.insert("collector".into(), seat);
			state
		});
		// Only the second team has work left, and all of it lies in its queue.
		reading_item(&mut teams[1], None, 0);
		let waits = |teams: &[Saved], tasks: &[Uuid]| may_wait(teams, tasks, &BTreeMap::new());

		// Nobody tells the Conductor when the unnamed member of that team ends.
		assert!(!waits(&teams, &[idle_task]));
		assert!(waits(&teams, &[idle_task, other_task]));
		assert!(waits(&teams, &[]));
		// A team without members reports its own end.
		teams[1].runtime.members.clear();
		assert!(waits(&teams, &[idle_task]));
		// So does one whose last member left the Topology and still drains.
		let draining = &mut teams[1].runtime.draining_members;
		draining.insert("collector".into(), member(None));
		assert!(waits(&teams, &[idle_task]));
		// A single hand-over is for no team.
		assert!(!waits(&teams, &[Uuid::new_v4()]));
	}

	/// The owner of a seat whose Run sleeps until its next input or the ceiling.
	fn asleep() -> ProgressOwner {
		ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
			wake_at: chrono::Utc::now(),
			team_wait: false,
		})
	}

	#[test]
	fn a_conductor_may_wait_while_its_collector_sleeps_until_the_next_result() {
		let mut state = in_subnode(Uuid::from_u128(0x51));
		let (reader, collector) = (Uuid::new_v4(), Uuid::new_v4());
		let seat = member(Some(collector));
		let task = seat.task;
		state.runtime.members.insert("collector".into(), seat);
		// It holds the first result. The next item is still being read.
		state.runtime.work = serde_json::from_value(json!({
			"pieces": [{"holder": "collector", "asker": null, "rounds": {}, "message": []}],
			"waiting": [], "answers": {}
		}))
		.unwrap();
		reading_item(&mut state, Some(reader), 1);
		let owners = BTreeMap::from([(reader, ProgressOwner::Runnable), (collector, asleep())]);
		assert!(may_wait(std::slice::from_ref(&state), &[task], &owners));
		// The last item is over, so nothing wakes the collector any more.
		let queue = state.runtime.queues.get_mut("pages").unwrap();
		queue.state.record_success("p1", None, None);
		queue.executions.clear();
		assert!(!may_wait(&[state], &[task], &owners));
	}

	#[test]
	fn a_feeder_goes_on_only_while_its_queue_starts_the_rest_of_its_wave() {
		let mut state = in_subnode(Uuid::from_u128(0x51));
		let feeder = Uuid::new_v4();
		let seat = member(Some(feeder));
		let task = seat.task;
		state.runtime.members.insert("feeder".into(), seat);
		let work = &mut state.runtime.work;
		work.handoff(&state.document, "Start batch").unwrap();
		reading_item(&mut state, None, 0);
		let queue = state.runtime.queues.get_mut("pages").unwrap();
		queue.executions.clear();
		queue.waiter = Some("feeder".into());
		let owners = BTreeMap::from([(feeder, asleep())]);
		assert!(may_wait(std::slice::from_ref(&state), &[task], &owners));
		// Its item gets no slot before the Conductor resumes the queue.
		let queue = state.runtime.queues.get_mut("pages").unwrap();
		queue.state.circuit_breaker.hold = Some(BreakerHold {
			reason: "five failures".into(),
			failed_items: BTreeSet::from(["p0".into()]),
		});
		assert!(!may_wait(&[state], &[task], &owners));
	}

	#[test]
	fn a_card_graph_keeps_same_named_subnodes_and_attempts_apart() {
		let (first, second) = (Uuid::from_u128(0x51), Uuid::from_u128(0x52));
		let run = Uuid::new_v4();
		let mut idle = in_subnode(first);
		idle.runtime.members.insert("feeder".into(), member(None));
		reading_item(&mut idle, None, 1);
		let mut busy = in_subnode(second);
		busy.runtime
			.members
			.insert("feeder".into(), member(Some(run)));
		reading_item(&mut busy, Some(run), 2);
		let owners = BTreeMap::from([(run, ProgressOwner::Runnable)]);
		let card = build_card_liveness_wait_graph([&idle, &busy], &owners);

		let feeder = |subnode| WaitNode::TeamParticipant {
			subnode: Some(subnode),
			participant: "feeder".into(),
		};
		let reader = |subnode, attempt| WaitNode::ItemParticipant {
			subnode: Some(subnode),
			queue: "pages".into(),
			item_id: "p1".into(),
			attempt: Some(attempt),
			participant: "reader".into(),
		};
		assert_eq!(
			card.owner(&feeder(first)),
			Some(&ProgressOwner::ConductorDispatch)
		);
		assert_eq!(card.owner(&feeder(second)), Some(&ProgressOwner::Runnable));
		assert_eq!(
			card.owner(&reader(first, 1)),
			Some(&ProgressOwner::ConductorDispatch)
		);
		assert_eq!(
			card.owner(&reader(second, 2)),
			Some(&ProgressOwner::Runnable)
		);
		assert_eq!(card.owner(&WaitNode::team("feeder")), None);
		for edge in card.edges() {
			assert!(edge.waiter.subnode().is_some(), "{edge:?}");
			assert_eq!(edge.waiter.subnode(), edge.blocker.subnode(), "{edge:?}");
		}
		let verdict = |node: WaitNode| {
			card.find_unresolvable_for_conductor_wait(&[node])
				.progress_proven
		};
		assert!(verdict(feeder(second)));
		assert!(!verdict(feeder(first)));
		assert!(verdict(WaitNode::QueueItem {
			subnode: Some(second),
			queue: "pages".into(),
			item_id: "p1".into(),
		}));
		assert!(!verdict(WaitNode::QueueItem {
			subnode: Some(first),
			queue: "pages".into(),
			item_id: "p1".into(),
		}));
		// Destructive cycle handling keeps reading one Subnode, unqualified.
		let local = build_wait_graph(&busy);
		assert!(!local.edges().is_empty());
		assert!(
			local
				.edges()
				.iter()
				.all(|edge| edge.waiter.subnode().is_none()
					&& edge.blocker == WaitNode::item_participant("pages", "p1", "reader"))
		);
	}

	#[test]
	fn a_join_branch_without_a_progress_owner_is_reported() {
		let participants = ["left", "right", "join"]
			.map(|id| json!({"id": id, "agent": "worker@1.0.0", "why": "Handle work"}));
		let threads = [("left", "join"), ("right", "join")].map(|(from, to)| {
			json!({
				"id": format!("{from}-{to}"), "participants": [from, to],
				"writers": [from, to], "pass": [[from, to]], "ask": [], "why": "Merge work"
			})
		});
		let raw = json!({
			"participants": participants, "threads": threads,
			"entry_points": ["left", "right"], "exit_points": ["join"],
			"why_entry_exit": "Merge both halves"
		});
		let mut state = saved();
		state.document = topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap();
		state
			.runtime
			.work
			.handoff(&state.document, "Start")
			.unwrap();
		state
			.runtime
			.work
			.pass(&state.document, "left", "left done", None, 32)
			.unwrap();
		let run = Uuid::new_v4();
		state
			.runtime
			.members
			.insert("join".into(), member(Some(run)));
		let owners = BTreeMap::from([(run, ProgressOwner::Runnable)]);

		// The right branch has no seat at all.
		let graph = build_liveness_wait_graph(&state, &owners);
		let gaps = graph.find_unresolvable_for_conductor_wait(&[]);
		assert_eq!(gaps.missing_join_branches.len(), 1, "{:?}", graph.edges());
		let branch = &gaps.missing_join_branches[0];
		assert_eq!(branch.node, WaitNode::team("join"));
		assert_eq!(branch.terminal_blocker, WaitNode::team("right"));
		assert_eq!(branch.path[0].kind, WaitKind::Join);

		// A seat only the Conductor can dispatch is no owner either.
		state.runtime.members.insert("right".into(), member(None));
		let gaps =
			build_liveness_wait_graph(&state, &owners).find_unresolvable_for_conductor_wait(&[]);
		assert_eq!(
			gaps.missing_join_branches[0].gap,
			ProgressGap::ConductorOnly
		);

		let right = Uuid::new_v4();
		state
			.runtime
			.members
			.insert("right".into(), member(Some(right)));
		let owners = BTreeMap::from([
			(run, ProgressOwner::Runnable),
			(right, ProgressOwner::Runnable),
		]);
		let gaps =
			build_liveness_wait_graph(&state, &owners).find_unresolvable_for_conductor_wait(&[]);
		assert!(gaps.missing_join_branches.is_empty());
	}
}
