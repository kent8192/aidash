//! What a Run keeps about Conductor Requests across its own waits (ADR 0240 §2, §6).
use super::ConductorRequestId;
use crate::run_state::WaitResolver;
use serde::{Deserialize, Serialize};

/// The Conductor Request a waiting Participant Run is gated on.
///
/// The Run parks in an ordinary Task Wait whose wake filter admits only a
/// Conductor reply input. Whatever wakes it (a reply, the ceiling or a
/// recovery), it resumes only once the host confirms the reply was delivered
/// to this Run and is among its readable inputs; otherwise it parks again
/// without a model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConductorRequestGate {
	pub request: ConductorRequestId,
	/// The Conductor decided and the host still owes the delivery.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub pending_delivery: bool,
}

impl ConductorRequestGate {
	/// A gate on a request that is still undecided.
	pub fn awaiting_decision(request: ConductorRequestId) -> Self {
		Self {
			request,
			pending_delivery: false,
		}
	}

	/// The resolver that owns the gated wait.
	pub fn resolver(&self) -> WaitResolver {
		if self.pending_delivery {
			WaitResolver::PendingConductorDelivery {
				request_id: self.request,
			}
		} else {
			WaitResolver::AwaitingConductorDecision {
				request_id: self.request,
			}
		}
	}
}

/// The Conductor's consecutive refused turn ends over the same open requests.
///
/// The second refusal with an identical set opens a Run-owned Intervention on
/// the Root Conductor Run (ADR 0240 §6). A different set starts over, and a
/// successor Conductor Run starts without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConductorRefusals {
	/// The open requests of the last refusal, sorted.
	pub open: Vec<ConductorRequestId>,
	pub count: u32,
}

/// Refusals with the identical open set that open the Intervention.
pub const REFUSALS_BEFORE_INTERVENTION: u32 = 2;

impl ConductorRefusals {
	/// Count a refused turn end over `open` and answer whether it is the
	/// refusal that opens the Intervention. A count that already opened one
	/// starts over, so a Run a person resumed gets two more turn ends. A
	/// refusal with no open request leaves nothing unresolved to count.
	pub fn record(slot: &mut Option<Self>, mut open: Vec<ConductorRequestId>) -> bool {
		if open.is_empty() {
			*slot = None;
			return false;
		}
		open.sort();
		open.dedup();
		let count = match slot {
			Some(previous)
				if previous.open == open && previous.count < REFUSALS_BEFORE_INTERVENTION =>
			{
				previous.count + 1
			}
			_ => 1,
		};
		*slot = Some(Self { open, count });
		count == REFUSALS_BEFORE_INTERVENTION
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use uuid::Uuid;

	fn id(n: u128) -> ConductorRequestId {
		ConductorRequestId::mint(Uuid::from_u128(1), &n.to_string())
	}

	#[test]
	fn the_second_refusal_of_the_same_set_opens_the_intervention_once() {
		let mut slot = None;
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1), id(2)]));
		// Order does not change the set.
		assert!(ConductorRefusals::record(&mut slot, vec![id(2), id(1)]));
		// After the Intervention a resumed Run starts over and pauses again
		// on its second identical refusal.
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1), id(2)]));
		assert_eq!(slot.as_ref().unwrap().count, 1);
		assert!(ConductorRefusals::record(&mut slot, vec![id(1), id(2)]));
	}

	#[test]
	fn a_changed_open_set_starts_the_count_over() {
		let mut slot = None;
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1)]));
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1), id(2)]));
		assert_eq!(slot.as_ref().unwrap().count, 1);
		assert!(ConductorRefusals::record(&mut slot, vec![id(1), id(2)]));
	}

	#[test]
	fn a_refusal_without_an_open_request_never_counts() {
		let mut slot = None;
		assert!(!ConductorRefusals::record(&mut slot, vec![]));
		assert!(!ConductorRefusals::record(&mut slot, vec![]));
		assert_eq!(slot, None);
		// It also ends the streak of an earlier set, which was settled.
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1)]));
		assert!(!ConductorRefusals::record(&mut slot, vec![]));
		assert!(!ConductorRefusals::record(&mut slot, vec![id(1)]));
	}

	#[test]
	fn the_gate_names_its_resolver() {
		let mut gate = ConductorRequestGate::awaiting_decision(id(1));
		assert_eq!(
			gate.resolver(),
			WaitResolver::AwaitingConductorDecision { request_id: id(1) }
		);
		gate.pending_delivery = true;
		assert_eq!(
			gate.resolver(),
			WaitResolver::PendingConductorDelivery { request_id: id(1) }
		);
		let json = serde_json::to_value(ConductorRequestGate::awaiting_decision(id(1))).unwrap();
		assert!(json.get("pending_delivery").is_none(), "{json}");
	}
}
