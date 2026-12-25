use super::super::Saved;
use super::{OpenRequestKind, queue_members_in_doc};
use crate::Result;
use aidash_domain::run_state::{ProgressContext, ProgressContract};
use aidash_domain::topology::team::deadlock::{
	ProgressOwner, UnownedWait, WaitEdge, WaitGraph, WaitKind, WaitNode, affected_items,
	format_cycle, format_unowned_wait,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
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

fn owner_from_progress(progress: Option<&ProgressContract>) -> ProgressOwner {
	match progress {
		Some(
			ProgressContract::AutoRecovering(_)
			| ProgressContract::Ending
			| ProgressContract::TenantDeletionOwned { .. },
		) => ProgressOwner::AutoProgressing,
		Some(ProgressContract::NeedsIntervention { resolvers, .. }) => {
			if resolvers.is_empty() {
				ProgressOwner::Unowned {
					reason: "Intervention has no eligible resolver".into(),
				}
			} else {
				ProgressOwner::Resolver {
					resolvers: resolvers.clone(),
				}
			}
		}
		Some(ProgressContract::Terminal) => ProgressOwner::Unowned {
			reason: "Run ended while still waited on".into(),
		},
		None => ProgressOwner::Unowned {
			reason: "tracked Run missing".into(),
		},
	}
}

/// Build the wait graph annotated with each node's [`ProgressOwner`] derived
/// from PR 2's [`ProgressContract`] (ADR 0227 §5).
pub(super) fn build_wait_graph_with_owners(
	state: &Saved,
	run_progress: &BTreeMap<Uuid, ProgressContract>,
) -> WaitGraph {
	let mut graph = build_wait_graph(state);
	let team_stopped = state.runtime.stopped.is_some() || state.state.stopped.is_some();

	for (name, member) in state
		.runtime
		.members
		.iter()
		.chain(state.runtime.draining_members.iter())
	{
		let node = WaitNode::TeamParticipant {
			participant: name.clone(),
		};
		let owner = match member.run {
			Some(run_id) => {
				let progress = run_progress.get(&run_id);
				if member.returned && matches!(progress, Some(ProgressContract::Terminal) | None) {
					continue;
				}
				owner_from_progress(progress)
			}
			None if !member.pending.is_empty() && !team_stopped => ProgressOwner::AutoProgressing,
			None if member.returned => continue,
			None => ProgressOwner::Unowned {
				reason: "participant has no active Run or pending work".into(),
			},
		};
		graph.set_owner(node, owner);
	}

	for (queue_name, queue_rt) in &state.runtime.queues {
		let queue_stopped = team_stopped || queue_rt.state.stopped;
		for item in queue_rt.state.items.values() {
			if item.status.is_terminal() {
				continue;
			}
			let item_node = WaitNode::QueueItem {
				queue: queue_name.clone(),
				item_id: item.item_id.clone(),
			};
			if !queue_rt.executions.contains_key(&item.item_id) {
				let owner = if queue_stopped {
					ProgressOwner::Unowned {
						reason: "queue stopped with unfinished item".into(),
					}
				} else {
					ProgressOwner::AutoProgressing
				};
				graph.set_owner(item_node, owner);
			}
		}
		for (item_id, exec) in &queue_rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			let item_node = WaitNode::QueueItem {
				queue: queue_name.clone(),
				item_id: item_id.clone(),
			};
			let mut has_live_participant = false;
			for (part_name, part) in &exec.participants {
				if part.status.is_terminal() {
					continue;
				}
				has_live_participant = true;
				let node = WaitNode::ItemParticipant {
					queue: queue_name.clone(),
					item_id: item_id.clone(),
					participant: part_name.clone(),
				};
				let owner = match part.run {
					Some(run_id) => owner_from_progress(run_progress.get(&run_id)),
					None if queue_stopped => ProgressOwner::Unowned {
						reason: "queue stopped before item participant started".into(),
					},
					None => ProgressOwner::AutoProgressing,
				};
				graph.set_owner(node, owner);
			}
			if !has_live_participant {
				let owner = if queue_stopped {
					ProgressOwner::Unowned {
						reason: "queue stopped with no live item participant".into(),
					}
				} else {
					ProgressOwner::AutoProgressing
				};
				graph.set_owner(item_node, owner);
			}
		}
	}

	graph
}

fn tracked_run_ids(state: &Saved) -> BTreeSet<Uuid> {
	let mut ids = BTreeSet::new();
	for member in state
		.runtime
		.members
		.values()
		.chain(state.runtime.draining_members.values())
	{
		if let Some(run_id) = member.run {
			ids.insert(run_id);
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
					ids.insert(run_id);
				}
			}
		}
	}
	ids
}

/// Evaluate non-cyclic unowned waits for `saved` using non-locking MVCC reads
/// of `task_executions` and `run_interventions` (ADR 0227 §5).
pub(crate) async fn detect_unowned_waits_for_saved(
	tx: &mut dyn TransactionExecutor,
	saved: &Saved,
	card: Uuid,
	trigger: &str,
) -> Result<Vec<UnownedWait>> {
	let run_ids: Vec<Uuid> = tracked_run_ids(saved).into_iter().collect();
	let mut run_progress = BTreeMap::new();
	if !run_ids.is_empty() {
		let open_interventions =
			crate::apps::execution::repositories::interventions::summaries(tx, &run_ids).await?;
		let rows: Vec<aidash_domain::run_state::RawRun> = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").is_in(run_ids.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for raw in rows {
			let Ok((state, recovery, tenant_deletion)) =
				aidash_domain::run_state::decode_with_deletion(raw.metadata.phase, raw.pending)
			else {
				run_progress.insert(
					raw.metadata.id,
					ProgressContract::NeedsIntervention {
						kind: aidash_domain::intervention::Kind::ContextRecovery,
						origin: aidash_domain::ControlSource::System,
						protection: aidash_domain::intervention::Protection::None,
						resolvers: vec![aidash_domain::intervention::Resolver::RunControl],
					},
				);
				continue;
			};
			let active_intervention = open_interventions
				.get(&raw.metadata.id)
				.map(|summary| summary.kind);
			let slot = aidash_domain::run_state::RunSlot {
				state,
				recovery,
				control: raw.metadata.control,
				control_revision: raw.metadata.control_revision,
				control_source: raw.metadata.control_source,
				causes: raw.metadata.causes,
				tenant_deletion,
				active_intervention,
				step: raw.metadata.step,
				observed_input_seq: raw.metadata.observed_input_seq,
				lease_owner: raw.metadata.lease_owner,
			};
			let progress = slot.progress(ProgressContext {
				conducted_child: true,
				..ProgressContext::default()
			});
			run_progress.insert(raw.metadata.id, progress);
		}
	}
	let graph = build_wait_graph_with_owners(saved, &run_progress);
	let unowned = graph.find_unowned_waits();
	for wait in &unowned {
		metrics::counter!(
			"aidash_wait_graph_unowned_total",
			"trigger" => trigger.to_owned()
		)
		.increment(1);
		tracing::warn!(
			%card,
			trigger,
			wait = %format_unowned_wait(wait),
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
) -> Result<Vec<UnownedWait>> {
	let Some(saved) = super::super::journal::read(tx, card).await? else {
		return Ok(Vec::new());
	};
	detect_unowned_waits_for_saved(tx, &saved, card, trigger).await
}
