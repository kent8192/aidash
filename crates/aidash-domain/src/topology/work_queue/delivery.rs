//! Evidence and decisions for a single result reaching a single recipient (ADR 0212).
use super::QueueEvent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
	Waiting,
	Member {
		task: Uuid,
		message: Uuid,
	},
	Queue {
		queue: String,
		item: String,
	},
	Node {
		key: String,
		task: Option<Uuid>,
		delivered: bool,
	},
}

/// Immutable Exit identity captured when the Card Writer creates a delivery.
/// The Attempt is the original item attempt, including on an amendment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryProducer {
	pub participant: String,
	pub task_id: Uuid,
	pub run_id: Uuid,
	pub attempt_id: crate::settlement::AttemptId,
	pub agent_binding: crate::registry::EntityRef,
	pub deliverable_id: crate::settlement::DeliverableId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub producer: Option<DeliveryProducer>,
	pub recipient: String,
	pub destination: Destination,
	/// None denotes an old result with incomplete lineage.
	pub requests: Option<BTreeSet<String>>,
	pub decisions: Vec<Decision>,
	#[serde(default)]
	pub waiting_for_evidence: bool,
	/// The message that carried this result, when no input of its recipient shows it.
	/// Only that message, sent again, delivers the result.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lost_message: Option<Uuid>,
	/// The other results in the message that carries this one, as the host put them there.
	/// The message is one text, so it goes again only when all of them can be checked.
	/// `None` when this is not recorded, which never means that there are no others.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sent_with: Option<BTreeSet<Uuid>>,
	/// Whether the host verified the required evidence when accepting.
	/// This records the check for the Goal, never a reusable read grant.
	#[serde(default)]
	pub verified_at_acceptance: bool,
	#[serde(default)]
	pub reported_block: bool,
	/// Post-settlement consumer-authority verification receipt bound directly to
	/// this individual Delivery without waiting for a wave manifest (ADR 0253 Section 4).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub consumer_receipt: Option<crate::settlement::ConsumerReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionState {
	Undecided,
	OnHold,
	Accepted,
	Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "DeliveryReason")]
pub enum Reason {
	UnconfirmedReply,
	Access,
	MissingOutput,
	Mismatch,
	HumanReview,
	Other,
}

impl Reason {
	/// The code as it is written.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::UnconfirmedReply => "unconfirmed_reply",
			Self::Access => "access",
			Self::MissingOutput => "missing_output",
			Self::Mismatch => "mismatch",
			Self::HumanReview => "human_review",
			Self::Other => "other",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
	Accept,
	Hold,
	Reject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
	pub decision: Action,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<Reason>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub explanation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
	Verified,
	Absent,
	Unverifiable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reply {
	pub ask: u64,
	pub responder: String,
	pub method: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Evidence {
	pub status: EvidenceStatus,
	pub replies: Vec<Reply>,
}

impl Evidence {
	pub fn unavailable() -> Self {
		Self {
			status: EvidenceStatus::Unverifiable,
			replies: Vec::new(),
		}
	}
}

/// Safe to use for Graph View after checking the viewer's current access.
/// The reference, operation keys, raw request addresses and free text stay private.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeliveryView {
	pub recipient: String,
	pub state: DecisionState,
	pub version: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<Reason>,
	pub evidence: EvidenceStatus,
}

impl Delivery {
	pub fn new(
		recipient: String,
		requests: Option<BTreeSet<String>>,
		producer: DeliveryProducer,
	) -> Self {
		Self {
			producer: Some(producer),
			..Self::legacy(recipient, requests)
		}
	}

	/// Historical or legacy fallback delivery whose exact delivering Exit Agent
	/// identity was not recorded at creation time. Newly labeled deliveries
	/// must pass an immutable [`DeliveryProducer`] via [`Self::new`].
	pub fn legacy(recipient: String, requests: Option<BTreeSet<String>>) -> Self {
		Self {
			producer: None,
			recipient,
			requests,
			destination: Destination::Waiting,
			decisions: Vec::new(),
			waiting_for_evidence: false,
			lost_message: None,
			sent_with: None,
			verified_at_acceptance: false,
			reported_block: false,
			consumer_receipt: None,
		}
	}

	/// Bind a verified [`crate::settlement::ConsumerReceipt`] directly to this
	/// individual Delivery without waiting for sibling items or a wave manifest.
	/// It proves the bytes, not the recipient's decision about them, so evidence
	/// an acceptance still waits for stays open.
	pub fn bind_consumer_receipt(
		&mut self,
		queue: &str,
		item_id: &str,
		receipt: crate::settlement::ConsumerReceipt,
	) -> Result<crate::settlement::DeliverableBinding, &'static str> {
		let binding = receipt.binding();
		if binding.route.queue.queue() != queue || binding.delivery.item_id != item_id {
			return Err("ConsumerReceipt belongs to another Work Queue item.");
		}
		if !self.delivered() {
			return Err("Cannot bind a ConsumerReceipt before the delivery reaches its recipient.");
		}
		if !binding.route.endpoints.is_consumer(&self.recipient) {
			return Err("ConsumerReceipt consumer does not match this delivery's recipient.");
		}
		let deliverable_id = receipt.deliverable_id();
		self.consumer_receipt = Some(receipt);
		Ok(crate::settlement::DeliverableBinding::WorkQueueDelivery {
			deliverable_id,
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
			recipient: self.recipient.clone(),
			delivery_version: self.version(),
		})
	}

	/// Convert the bound [`crate::settlement::ConsumerReceipt`], if present, into
	/// a lineage [`crate::settlement::DeliverableBinding::ConsumerVerified`] fact.
	pub fn consumer_verified_binding(&self) -> Option<crate::settlement::DeliverableBinding> {
		self.consumer_receipt.clone().map(|receipt| {
			crate::settlement::DeliverableBinding::ConsumerVerified {
				receipt: Box::new(receipt),
			}
		})
	}

	/// An outgoing handoff binds a Task before the host contacts the peer.
	pub fn reserve_node(&mut self, key: &str, id: Uuid) {
		if let Destination::Node {
			key: reserved,
			task,
			..
		} = &mut self.destination
			&& reserved == key
			&& task.is_none()
		{
			*task = Some(id);
		}
	}

	/// A retry must never acknowledge a replacement handoff or claim a vacant one.
	pub fn acknowledge_node(&mut self, key: &str, id: Uuid) -> bool {
		if let Destination::Node {
			key: reserved,
			task: Some(task),
			delivered,
		} = &mut self.destination
			&& reserved == key
			&& *task == id
			&& !*delivered
		{
			*delivered = true;
			return true;
		}
		false
	}

	pub fn delivered(&self) -> bool {
		!matches!(
			self.destination,
			Destination::Waiting
				| Destination::Node {
					delivered: false,
					..
				}
		)
	}

	pub fn state(&self) -> DecisionState {
		match self.decisions.last().map(|d| d.decision) {
			None => DecisionState::Undecided,
			Some(Action::Accept) => DecisionState::Accepted,
			Some(Action::Hold) => DecisionState::OnHold,
			Some(Action::Reject) => DecisionState::Rejected,
		}
	}

	/// Number of recipient decisions. It never identifies file content.
	pub fn version(&self) -> u64 {
		self.decisions.len() as u64
	}

	pub fn decide(&mut self, expected: u64, next: Decision) -> Result<(), &'static str> {
		if !self.delivered() {
			return Err("The result has not reached this recipient.");
		}
		if self.version() != expected {
			return Err("Read the current delivery decision before changing it.");
		}
		if next
			.explanation
			.as_ref()
			.is_some_and(|s| s.chars().count() > 1024 || s.trim().is_empty())
		{
			return Err("Provide an explanation of 1 to 1024 characters or omit it.");
		}
		if next.reason.is_none()
			&& (next.decision != Action::Accept
				|| matches!(
					self.state(),
					DecisionState::Accepted | DecisionState::Rejected
				)) {
			return Err("Give a reason for a hold, rejection or correction.");
		}
		if self.decisions.last() == Some(&next) {
			return Err("The decision is unchanged.");
		}
		self.waiting_for_evidence = next.decision == Action::Hold
			&& matches!(next.reason, Some(Reason::Access | Reason::UnconfirmedReply));
		self.verified_at_acceptance = false;
		self.reported_block = false;
		// The receipt proves the version it was read at (ADR 0253 Section 4).
		self.consumer_receipt = None;
		self.decisions.push(next);
		Ok(())
	}

	/// Call only after authorizing this delivery and its routing records.
	pub fn evidence(&self, history: &[QueueEvent]) -> Evidence {
		let Some(requests) = &self.requests else {
			return Evidence::unavailable();
		};
		if history
			.iter()
			.enumerate()
			.any(|(i, e)| e.seq != i as u64 + 1)
		{
			return Evidence::unavailable();
		}
		let mut replies = Vec::new();
		for id in requests {
			let mut events = history.iter().filter(|e| {
				e.request_id.as_ref() == Some(id)
					&& matches!(e.operation.as_str(), "ask" | "work_return" | "host_return")
			});
			let (Some(ask), Some(reply), None) = (events.next(), events.next(), events.next())
			else {
				return Evidence::unavailable();
			};
			if ask.operation != "ask"
				|| ask.seq >= reply.seq
				|| ask.from.is_none()
				|| ask.from != reply.to
				|| ask.to.is_none()
				|| !matches!(reply.operation.as_str(), "work_return" | "host_return")
			{
				return Evidence::unavailable();
			}
			let Some(responder) = reply.from.as_ref() else {
				return Evidence::unavailable();
			};
			replies.push(Reply {
				ask: ask.seq,
				responder: responder.clone(),
				method: reply.operation.clone(),
			});
		}
		replies.sort_by_key(|r| r.ask);
		Evidence {
			status: if replies.is_empty() {
				EvidenceStatus::Absent
			} else {
				EvidenceStatus::Verified
			},
			replies,
		}
	}

	pub fn view(&self, evidence: EvidenceStatus) -> DeliveryView {
		DeliveryView {
			recipient: self.recipient.clone(),
			version: self.version(),
			state: self.state(),
			reason: self.decisions.last().and_then(|d| d.reason),
			evidence,
		}
	}
}

#[derive(Default, Debug, Serialize, PartialEq, Eq)]
pub struct Counts {
	pub deliveries: usize,
	pub accepted: usize,
	pub on_hold: usize,
	pub rejected: usize,
	pub undecided: usize,
	pub accepted_items: usize,
	pub selected_accepted_items: usize,
}

impl Counts {
	pub fn count_item<'a>(
		&mut self,
		deliveries: impl Iterator<Item = &'a Delivery>,
		selected: &BTreeSet<String>,
	) {
		let mut all = true;
		let mut any = false;
		let mut accepted = BTreeSet::new();
		let mut blocked = BTreeSet::new();
		for d in deliveries {
			any = true;
			let ok = d.delivered() && d.state() == DecisionState::Accepted;
			all &= ok;
			if ok {
				accepted.insert(&d.recipient);
			} else {
				blocked.insert(&d.recipient);
			}
			if !d.delivered() {
				continue;
			}
			self.deliveries += 1;
			match d.state() {
				DecisionState::Accepted => self.accepted += 1,
				DecisionState::OnHold => self.on_hold += 1,
				DecisionState::Rejected => self.rejected += 1,
				DecisionState::Undecided => self.undecided += 1,
			}
		}
		self.accepted_items += usize::from(any && all);
		self.selected_accepted_items += usize::from(
			!selected.is_empty()
				&& selected
					.iter()
					.all(|r| accepted.contains(r) && !blocked.contains(r)),
		);
	}
}
