//! How a Work Queue goes on while its team's Conductor sleeps (ADR 0240 §6).
use super::{
	ItemActivity, ItemWaitResolver, QueueAdmissionWait, QueueItemRecord, QueueItemStatus,
	WorkQueueState,
	execution::{ItemExecution, ItemParticipantStatus, ItemPhase},
};
use crate::{
	settlement::QueueAdmissionDecision,
	topology::{
		Topology,
		team::{deadlock::WaitNode, forward_passes},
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
	/// It would start the next result that reaches it in the same way: a new
	/// item, or the correction that one of its items waits for.
	pub takes_more: bool,
	/// Items that do not need a slot next. Whoever holds one says whether it
	/// goes on.
	pub under_way: Vec<WaitNode>,
	/// Items that need a slot. They start only if their queue goes on.
	pub waiting: Vec<WaitNode>,
	/// Items that stay until the Conductor decides. One item stands for all that
	/// wait behind the same hold of their queue.
	pub held: Vec<WaitNode>,
	/// The seats that work on its items.
	pub members: Vec<WaitNode>,
	/// Who hands work on to whom in its team.
	pub passes: Vec<[WaitNode; 2]>,
}

/// What lets an item start that waits at the gate of its queue. When several holds
/// are in front of it, the one that is listed last here decides.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
	/// The queue itself, now or once a person, a timer or the host lifts a hold.
	Queue,
	/// The end of an item under way. A closed queue starts nothing more.
	Others,
	Conductor,
}

impl QueueOutlook {
	pub fn new(
		subnode: Option<Uuid>,
		doc: &Topology,
		queue: &WorkQueueState,
		executions: &BTreeMap<String, ItemExecution>,
		now: DateTime<Utc>,
	) -> Self {
		use ItemActivity::{Runnable, Suspended, Terminal};
		use ItemWaitResolver as Wait;
		use QueueAdmissionDecision::{
			HoldForPilotRepair, HoldWaitingForPilot, RequireIntervention,
		};
		use QueueAdmissionWait as Hold;
		let node = |item_id: &str| WaitNode::QueueItem {
			subnode,
			queue: queue.queue.clone(),
			item_id: item_id.to_owned(),
		};
		let seat = |participant: &str| WaitNode::TeamParticipant {
			subnode,
			participant: participant.to_owned(),
		};
		let sample_open = queue
			.items
			.values()
			.any(|item| !item.status.is_terminal() && queue.is_pilot_item(&item.item_id));
		let gate = |hold: Hold| match hold {
			Hold::CircuitBreakerOpen if queue.circuit_breaker.person_required() => Gate::Queue,
			// Any other Breaker Hold is read below.
			Hold::QueueClosed | Hold::CircuitBreakerOpen => Gate::Others,
			Hold::TaintedInput => Gate::Conductor,
			Hold::PilotGate(decision) => match *decision {
				RequireIntervention { .. } => Gate::Conductor,
				HoldWaitingForPilot { .. } | HoldForPilotRepair { .. } if sample_open => {
					Gate::Others
				}
				// The host checks the sample or picks the next one.
				_ => Gate::Queue,
			},
			Hold::InterventionHold(_)
			| Hold::SignInHold(_)
			| Hold::OutageHold(_)
			| Hold::BudgetRefused
			| Hold::CapacityWaiting
			| Hold::DispatchHoldUntil { .. }
			| Hold::ConcurrencyWindowFull { .. } => Gate::Queue,
		};
		// The host widens a full window by itself, up to the limit that a person set.
		let at_limit = queue.window_full() && !queue.scaler.may_grow();
		let opens = |item_id: &str| {
			let holds = [queue.admission_wait_at(now), queue.item_wait(item_id, now)];
			let gates = holds.into_iter().flatten().map(gate);
			gates
				.chain(at_limit.then_some(Gate::Others))
				.max()
				.unwrap_or(Gate::Queue)
		};
		let members = doc
			.load_balancing
			.iter()
			.filter(|entry| entry.queue == queue.queue)
			.flat_map(|entry| &entry.members);
		let mut outlook = Self {
			// No item has an empty ID.
			takes_more: opens("") == Gate::Queue,
			members: members.map(|name| seat(name)).collect(),
			passes: forward_passes(doc)
				.into_iter()
				.map(|pass| pass.map(seat))
				.collect(),
			..Self::default()
		};
		let mut next_held = None;
		for item in queue.items.values() {
			let id = item.item_id.as_str();
			let exec = executions.get(id);
			let activity = queue.item_activity(item, exec, &BTreeMap::new(), now);
			let list = match activity {
				Terminal => continue,
				// It needs a slot, now or once what it waits for is here.
				Runnable
				| Suspended(
					Wait::QueueAdmission(_)
					| Wait::AwaitingCorrection
					| Wait::AwaitingRecovery
					| Wait::ProfileHolds(_)
					| Wait::OutageHold { .. },
				) if !item.holds_slot() => match (opens(id), activity) {
					(Gate::Queue, Runnable | Suspended(Wait::QueueAdmission(_))) => {
						outlook.starts = true;
						&mut outlook.waiting
					}
					(Gate::Queue, Suspended(Wait::AwaitingCorrection)) => {
						outlook.takes_more = true;
						&mut outlook.waiting
					}
					// A person, a timer or the host lets it on first.
					(Gate::Queue, _) => &mut outlook.under_way,
					(Gate::Others, _) => &mut outlook.waiting,
					(Gate::Conductor, _) => {
						next_held = next_held.or(Some(id));
						&mut outlook.waiting
					}
				},
				_ if exec.is_some_and(|exec| in_observation_gap(item, exec)) => &mut outlook.held,
				_ => &mut outlook.under_way,
			};
			list.push(node(id));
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
		outlook.held.extend(next_held.map(node));
		outlook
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
