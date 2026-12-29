//! How a Work Queue goes on while its team's Conductor sleeps (ADR 0240 §6).
use super::{
	ItemActivity, ItemWaitResolver, QueueAdmissionWait, QueueItemRecord, QueueItemStatus,
	WorkQueueState,
	execution::{ItemExecution, ItemParticipantStatus, ItemPhase},
};
use crate::{
	run_state::WaitResolverSummary,
	settlement::QueueAdmissionDecision,
	topology::{
		Topology,
		team::{
			deadlock::{ProgressGap, ProgressOwner, UnprovenWait, WaitGraph, WaitNode},
			seats_behind,
		},
	},
};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use uuid::Uuid;

/// How one Work Queue of a Card's teams goes on while the Conductor sleeps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueOutlook {
	/// The wait is for this queue's team, so the queue's progress backs it. Any
	/// other queue only keeps the seats going that wait for it.
	pub awaited: bool,
	/// A queue starts its next item itself: now, or once a person, a timer or
	/// the host lifts what stops it.
	pub starts: bool,
	/// Items under way. Whoever holds one says whether it goes on.
	pub under_way: Vec<WaitNode>,
	/// Items that stay until the Conductor decides. One item stands for all that
	/// wait behind the same hold of their queue.
	pub held: Vec<WaitNode>,
	/// The seats outside the queue that its results reach.
	pub behind: Vec<WaitNode>,
}

impl QueueOutlook {
	pub fn new(
		subnode: Option<Uuid>,
		doc: &Topology,
		queue: &WorkQueueState,
		executions: &BTreeMap<String, ItemExecution>,
		now: DateTime<Utc>,
	) -> Self {
		use QueueAdmissionDecision::{
			HoldForPilotRepair, HoldWaitingForPilot, RequireIntervention,
		};
		use QueueAdmissionWait as Hold;
		let node = |item_id: &str| WaitNode::QueueItem {
			subnode,
			queue: queue.queue.clone(),
			item_id: item_id.to_owned(),
		};
		let mut outlook = Self {
			behind: seats_behind(doc, &queue.queue)
				.into_iter()
				.map(|participant| WaitNode::TeamParticipant {
					subnode,
					participant,
				})
				.collect(),
			..Self::default()
		};
		let sample_open = queue
			.items
			.values()
			.any(|item| !item.status.is_terminal() && queue.is_pilot_item(&item.item_id));
		let mut next_held = None;
		for item in queue.items.values() {
			let exec = executions.get(&item.item_id);
			match queue.item_activity(item, exec, &BTreeMap::new(), now) {
				ItemActivity::Terminal => {}
				ItemActivity::Suspended(ItemWaitResolver::QueueAdmission(hold)) => match hold {
					// A closed queue starts nothing more, a full one waits for the
					// items under way, and a Breaker Hold is read below.
					Hold::QueueClosed
					| Hold::ConcurrencyWindowFull { .. }
					| Hold::CircuitBreakerOpen => {}
					Hold::TaintedInput => next_held = next_held.or(Some(&item.item_id)),
					Hold::PilotGate(decision) => match *decision {
						RequireIntervention { .. } => {
							next_held = next_held.or(Some(&item.item_id));
						}
						HoldWaitingForPilot { .. } | HoldForPilotRepair { .. } if sample_open => {}
						// The host checks the sample or picks the next one.
						_ => outlook.starts = true,
					},
					Hold::InterventionHold(_)
					| Hold::SignInHold(_)
					| Hold::OutageHold(_)
					| Hold::BudgetRefused
					| Hold::CapacityWaiting
					| Hold::DispatchHoldUntil { .. } => outlook.starts = true,
				},
				ItemActivity::Runnable if item.status == QueueItemStatus::Pending => {
					outlook.starts = true;
				}
				_ if exec.is_some_and(|exec| in_observation_gap(item, exec)) => {
					outlook.held.push(node(&item.item_id));
				}
				_ => outlook.under_way.push(node(&item.item_id)),
			}
		}
		if let Some(hold) = queue.breaker_hold() {
			if hold.person_required {
				outlook.starts = true;
			} else {
				outlook
					.held
					.extend(hold.failed_items.first().map(|id| node(id)));
			}
		}
		outlook.held.extend(next_held.map(|id| node(id)));
		outlook
	}

	/// Whether `gap` is only a wait for this queue: of a seat that sleeps until
	/// the next result, or of a feeder that wants all items of its wave. A seat
	/// whose Run ended takes no result. One parked for a reply wakes only for that.
	pub fn explains(&self, gap: &UnprovenWait, graph: &WaitGraph) -> bool {
		let seat = &gap.terminal_blocker;
		let sleeps = matches!(
			graph.owner(seat),
			Some(ProgressOwner::Resolver(
				WaitResolverSummary::ActivationWatch { .. }
			))
		);
		(sleeps && gap.gap == ProgressGap::NoIndependentProof && self.behind.contains(seat))
			|| gap.path.iter().any(|edge| {
				self.under_way.contains(&edge.blocker) || self.held.contains(&edge.blocker)
			})
	}
}

/// Whether the item was returned but its judge could not see enough to decide.
/// No pass judges it again. An item whose External Agent was lost has the same
/// phase, but the host starts that seat again.
fn in_observation_gap(item: &QueueItemRecord, exec: &ItemExecution) -> bool {
	item.status == QueueItemStatus::Running
		&& exec.phase == ItemPhase::WaitingForRecovery
		&& !exec
			.participants
			.values()
			.any(|seat| seat.status == ItemParticipantStatus::RetryPending)
}

#[cfg(test)]
mod tests;
