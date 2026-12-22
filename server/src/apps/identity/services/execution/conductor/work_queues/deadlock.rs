use super::super::Saved;
use super::{ItemParticipantStatus, OpenRequestKind, queue_members_in_doc};
use aidash_domain::run_state::WaitResolverSummary;
use aidash_domain::topology::journal::EndKind;
use aidash_domain::topology::team::deadlock::{
	ProgressOwner, WaitEdge, WaitGraph, WaitKind, WaitNode, affected_items, format_cycle,
	format_unresolvable_wait,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Build the full cross-boundary wait graph covering parent team work,
/// per-item internal `Work`, wave waiters, and cross-boundary `ask` requests.
pub(super) fn build_wait_graph(state: &Saved) -> WaitGraph {
	graph_for_work(state, &state.runtime.work)
}
fn graph_for_work(state: &Saved, work: &aidash_domain::topology::team::Work) -> WaitGraph {
	let mut graph = WaitGraph::default();
	graph.add_team_work(&state.document, work);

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
					WaitNode::TeamParticipant {
						participant: waiter_name.to_owned(),
					},
					WaitNode::QueueItem {
						queue: queue_name.clone(),
						item_id: item.item_id.clone(),
					},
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
			let doc = exec.document.as_ref().unwrap_or(&state.document);
			let mut members = queue_members_in_doc(doc, queue_name)
				.unwrap_or_else(|| queue_rt.slot.members.clone());
			members.extend(exec.participants.keys().cloned());
			graph.add_item_work(doc, queue_name, item_id, &members, &exec.work);
			for req in &exec.open_requests {
				if req.kind == OpenRequestKind::ExternalNode {
					graph.add_request_wait(
						WaitNode::ItemParticipant {
							queue: queue_name.clone(),
							item_id: item_id.clone(),
							participant: req.asker.clone(),
						},
						req.request_id.clone(),
						WaitNode::TeamParticipant {
							participant: req.target.clone(),
						},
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
	let waiter = WaitNode::ItemParticipant {
		queue: queue_name.to_owned(),
		item_id: item_id.to_owned(),
		participant: from.to_owned(),
	};
	let blocker = if to_in_same_item {
		WaitNode::ItemParticipant {
			queue: queue_name.to_owned(),
			item_id: item_id.to_owned(),
			participant: to.to_owned(),
		}
	} else {
		WaitNode::TeamParticipant {
			participant: to.to_owned(),
		}
	};
	let req_node = WaitNode::Request {
		request_id: req_id.to_owned(),
	};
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
	let waiter = WaitNode::TeamParticipant {
		participant: from.to_owned(),
	};
	let blocker = WaitNode::TeamParticipant {
		participant: to.to_owned(),
	};
	let detail = format!("{from} waiting on {to}");
	let proposed = if let Some(req_id) = req_id {
		let req_node = WaitNode::Request {
			request_id: req_id.to_owned(),
		};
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
	work: &aidash_domain::topology::team::Work,
	caller: &str,
	queue_name: &str,
	item_ids: &[String],
) -> std::result::Result<(), String> {
	let graph = graph_for_work(state, work);
	for item_id in item_ids {
		let proposed = WaitEdge {
			waiter: WaitNode::TeamParticipant {
				participant: caller.to_owned(),
			},
			blocker: WaitNode::QueueItem {
				queue: queue_name.to_owned(),
				item_id: item_id.clone(),
			},
			kind: WaitKind::DownstreamResult,
			detail: format!("{caller} waiting on {queue_name}/{item_id}"),
		};
		if let Some(cycle) = graph.would_close_cycle(proposed) {
			return Err(format_cycle(&cycle));
		}
	}
	Ok(())
}

/// Scan the whole team + Work Queues wait graph for any runtime cycles.
pub(super) fn detect_runtime_cycles(state: &Saved) -> Vec<(String, BTreeSet<(String, String)>)> {
	let graph = build_wait_graph(state);
	graph
		.find_cycles()
		.into_iter()
		.map(|cycle| {
			let items = affected_items(std::slice::from_ref(&cycle));
			(format_cycle(&cycle), items)
		})
		.collect()
}

/// Who moves a participant on whose Run ended before its prompt was sent: its
/// account's hold (ADR 0252 §6), or after that the item's next dispatch. The ended
/// Run must count neither as its owner nor as a lost one.
fn recovery_owner(
	state: &Saved,
	queue: &str,
	item: &str,
	participant: &str,
	status: ItemParticipantStatus,
) -> Option<ProgressOwner> {
	let held = state.state.queues.get(queue).and_then(|journal| {
		let attempt = journal.state.items.get(item)?.attempts;
		let seat = journal
			.attempts
			.get(item)?
			.get(&attempt)?
			.participants
			.get(participant)?;
		journal
			.state
			.profile_holds
			.iter()
			.find(|hold| seat.held_by_hold_ids.contains(&hold.hold_id))
	});
	match held {
		Some(hold) => Some(ProgressOwner::Resolver(WaitResolverSummary::ProfileHold {
			hold: hold.kind,
		})),
		None => {
			(status == ItemParticipantStatus::RetryPending).then_some(ProgressOwner::WorkQueueWait)
		}
	}
}

/// Overlay journal obligations on the Run activity snapshot. A protected
/// stop retains its work and asks even when normal scheduling has stopped.
#[allow(dead_code)] // Phase 3 Card Writer / 30s reconcile sweep entry point (ADR 0227 §5).
pub(super) fn build_liveness_wait_graph(
	state: &Saved,
	run_owners: &BTreeMap<Uuid, ProgressOwner>,
) -> WaitGraph {
	let mut graph = build_wait_graph(state);
	let stops = &state.state.deferred_stops;
	let ends: BTreeSet<_> = state
		.state
		.ends_unconfirmed
		.iter()
		.map(|end| (end.kind, end.id))
		.collect();
	let owner = |run: Option<Uuid>| {
		let Some(id) = run else {
			// Dispatch of a seat without a Run belongs to the Conductor.
			return ProgressOwner::Runnable;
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
			graph.register_node(
				WaitNode::TeamParticipant {
					participant: participant.id().to_owned(),
				},
				ProgressOwner::Unbound,
			);
		}
	}
	for pending in runtime.pending_nodes.values() {
		if let super::PendingNode::Notice { seat, .. } = pending {
			graph.register_node(
				WaitNode::TeamParticipant {
					participant: seat.clone(),
				},
				ProgressOwner::Runnable,
			);
		}
	}
	for (name, member) in runtime.draining_members.iter().chain(&runtime.members) {
		graph.register_node(
			WaitNode::TeamParticipant {
				participant: name.clone(),
			},
			owner(member.run),
		);
	}
	for (task, name) in &runtime.node_tasks {
		let progress = if ends.contains(&(EndKind::Node, *task)) {
			ProgressOwner::AwaitingRunEndConfirmation
		} else {
			ProgressOwner::Runnable
		};
		graph.register_node(
			WaitNode::TeamParticipant {
				participant: name.clone(),
			},
			progress,
		);
	}
	for (queue, rt) in &runtime.queues {
		let item_node = |id: &str| WaitNode::QueueItem {
			queue: queue.clone(),
			item_id: id.to_owned(),
		};
		// The queue drives admission and settlement. ItemCompletion edges
		// additionally require every unfinished participant to make progress.
		for item in rt
			.state
			.items
			.values()
			.filter(|item| !item.status.is_terminal())
		{
			graph.register_node(item_node(&item.item_id), ProgressOwner::Runnable);
		}
		for (id, exec) in &rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			graph.register_node(item_node(id), ProgressOwner::Runnable);
			for (name, participant) in &exec.participants {
				let progress = if participant.status.is_terminal() {
					ProgressOwner::Terminal
				} else {
					match owner(participant.run) {
						stop @ (ProgressOwner::HumanProtectedStop
						| ProgressOwner::DeferredBusyRetry
						| ProgressOwner::AwaitingRunEndConfirmation) => stop,
						own => recovery_owner(state, queue, id, name, participant.status)
							.unwrap_or(own),
					}
				};
				graph.register_node(
					WaitNode::ItemParticipant {
						queue: queue.clone(),
						item_id: id.clone(),
						participant: name.clone(),
					},
					progress,
				);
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

/// Task Plan is loaded separately by conductor::plan::stored. After building
/// the liveness graph, register task owners and add outstanding (task, prerequisite)
/// pairs here before calling find_unresolvable_waits.
#[allow(dead_code)] // Phase 3 Card Writer / 30s reconcile sweep entry point (ADR 0227 §5).
pub(super) fn add_task_dependencies<'a>(
	graph: &mut WaitGraph,
	dependencies: impl IntoIterator<Item = (&'a str, &'a str)>,
) {
	for (task, dependency) in dependencies {
		graph.add_task_dependency(task, dependency);
	}
}

/// Diagnostics only. Never feed these paths into cycle cancellation.
#[allow(dead_code)] // Phase 3 Card Writer / 30s reconcile sweep entry point (ADR 0227 §5).
pub(super) fn detect_unresolvable_waits(
	state: &Saved,
	run_owners: &BTreeMap<Uuid, ProgressOwner>,
) -> Vec<(String, BTreeSet<(String, String)>)> {
	build_liveness_wait_graph(state, run_owners)
		.find_unresolvable_waits()
		.into_iter()
		.map(|wait| {
			let mut items = affected_items(std::slice::from_ref(&wait.path));
			if wait.path.is_empty()
				&& let WaitNode::QueueItem { queue, item_id }
				| WaitNode::ItemParticipant { queue, item_id, .. } = &wait.node
			{
				items.insert((queue.clone(), item_id.clone()));
			}
			(format_unresolvable_wait(&wait), items)
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::super::{
		ItemExecution, ItemParticipant, ItemParticipantKind, ItemParticipantStatus,
		WorkQueueRuntime, queued_slots, teams,
	};
	use super::*;
	use aidash_domain::{
		registry::EntityRef,
		topology::{self, journal::UnconfirmedEnd},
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
			},
		);
		let node = WaitNode::TeamParticipant {
			participant: "feeder".into(),
		};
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
		let mut exec = ItemExecution::new("p1", attempt, BTreeSet::from(["reader".into()]));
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
			queue: "pages".into(),
			item_id: "p1".into(),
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
		check(&state, ProgressOwner::WorkQueueWait);
	}

	#[test]
	fn isolated_item_participant_reports_its_queue_until_the_run_has_an_owner() {
		let mut state = saved();
		let slot = queued_slots(&state.document).pop().unwrap();
		let mut queue = WorkQueueRuntime::new("pages", None, slot);
		let mut exec = ItemExecution::new("p1", 1, BTreeSet::from(["reader".into()]));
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
		let waits = detect_unresolvable_waits(&state, &BTreeMap::new());
		assert_eq!(waits.len(), 1);
		assert_eq!(waits[0].1, BTreeSet::from([("pages".into(), "p1".into())]));
		let mut graph =
			build_liveness_wait_graph(&state, &BTreeMap::from([(run, ProgressOwner::Runnable)]));
		assert!(graph.find_unresolvable_waits().is_empty());
		assert_eq!(
			graph.owner(&WaitNode::QueueItem {
				queue: "pages".into(),
				item_id: "p1".into()
			}),
			Some(&ProgressOwner::Runnable)
		);
		add_task_dependencies(&mut graph, [("batch", "input")]);
		assert!(graph.find_unresolvable_waits().iter().any(|wait| wait.node
			== WaitNode::Task {
				task_id: "batch".into()
			}));
	}
}
