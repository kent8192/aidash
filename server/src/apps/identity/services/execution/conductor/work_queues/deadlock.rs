use super::super::Saved;
use super::{OpenRequestKind, queue_members_in_doc};
use aidash_domain::topology::team::deadlock::{
	WaitEdge, WaitGraph, WaitKind, WaitNode, affected_items, format_cycle,
};
use std::collections::BTreeSet;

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
