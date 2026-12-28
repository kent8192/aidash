//! Card Writer decisions for Delivery Follow-ups (ADR 0274). A request is
//! outside the original item's Work, Layer, judge and dispatch pool.
use super::delivery::{Delivery, DeliveryProducer, Destination};
use crate::{
	coordination::call::CallRefusal,
	registry::EntityRef,
	settlement::{AttemptId, DeliverableId},
	topology::team::{
		ask_request_id,
		deadlock::{WaitGraph, WaitNode},
	},
};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub const ROUNDS: usize = 2;
pub const DEADLINE_SECONDS: i64 = 900;
pub const QUEUE_CAPACITY: usize = 2;
/// Idempotency key prefix shared by Delivery Follow-up Tasks (ADR 0274).
pub const FOLLOW_UP_TASK_KEY_PREFIX: &str = "delivery-follow-up-task:";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
	pub participant: String,
	pub task_id: Uuid,
	pub run_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
	pub origin: Origin,
	pub operation: String,
	pub delivery_ref: Uuid,
	pub question: String,
}

impl Question {
	pub fn request_id(&self) -> String {
		ask_request_id(self.origin.run_id, &self.operation)
	}
}

/// Facts checked under the writer lock. No arbitrary revision participates.
pub struct Admission<'a> {
	pub authorized: bool,
	pub same_node: bool,
	pub subnode_live: bool,
	pub producer_binding: Option<&'a EntityRef>,
	pub queue: &'a str,
	pub item: &'a str,
	pub delivery: Option<&'a Delivery>,
	pub graph: &'a WaitGraph,
	pub requester: WaitNode,
	/// A scarce resource the new Task cannot acquire until its holder releases it.
	pub resource_holder: Option<WaitNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
	pub request_id: String,
	pub question: Question,
	pub producer: DeliveryProducer,
	pub queue: String,
	pub item: String,
	pub task_id: Uuid,
	pub attempt_id: AttemptId,
	pub deadline: DateTime<Utc>,
}

impl Request {
	pub fn add_waits(&self, graph: &mut WaitGraph, requester: WaitNode, holder: Option<WaitNode>) {
		let worker = WaitNode::task(self.task_id.to_string());
		graph.add_request_wait(
			requester,
			&self.request_id,
			worker.clone(),
			"Delivery Follow-up",
		);
		if let Some(holder) = holder {
			graph.add_downstream_wait(worker, holder, "Resource held by another Task");
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
	pub answer: String,
	pub additions: BTreeSet<DeliverableId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Closure {
	Cancelled,
	OriginEnded,
	AuthorityRevoked,
	Expired,
	SubnodeEnded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
	/// This event is also the wake obligation until the new Task starts.
	Admitted(Box<Request>),
	Started {
		request_id: String,
		task_id: Uuid,
		run_id: Uuid,
	},
	Completed {
		queue: String,
		item: String,
		request_id: String,
		run_id: Uuid,
		reply: Reply,
	},
	Delivered {
		request_id: String,
		run_id: Uuid,
	},
	Observed {
		request_id: String,
		run_id: Uuid,
	},
	Closed {
		request_id: String,
		reason: Closure,
	},
	Refused {
		request_id: String,
		delivery_ref: Uuid,
		cause: CallRefusal,
		notified_conductor: bool,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
	Record(Event),
	/// The recorded operation result, with no new wake or notification.
	Replay(Result<String, CallRefusal>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpState {
	Admitted,
	Running,
	Completed,
	Delivered,
	Observed,
	Closed(Closure),
}

/// Content-free Graph View and Replay summary for one Delivery Follow-up.
/// Keeps question and clarification text private to authorized participants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FollowUpSummary {
	pub request_id: String,
	pub delivery_ref: Uuid,
	pub requester: String,
	pub producer: String,
	pub original_deliverable: DeliverableId,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub additions: Vec<DeliverableId>,
	pub state: FollowUpState,
	pub deadline: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
	request: Request,
	run: Option<Uuid>,
	reply: Option<Reply>,
	delivered: bool,
	observed: bool,
	closed: Option<Closure>,
}

impl Entry {
	fn open(&self) -> bool {
		self.closed.is_none() && !self.observed
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActiveRefusal {
	cause: CallRefusal,
	notified_conductor: bool,
}

/// Admissions are the debit ledger. Closed requests remain in it forever.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
	requests: BTreeMap<String, Entry>,
	refused: BTreeMap<String, CallRefusal>,
	active_refusals: BTreeMap<Uuid, Vec<ActiveRefusal>>,
}

impl Ledger {
	pub fn is_empty(&self) -> bool {
		self.requests.is_empty() && self.refused.is_empty()
	}

	pub fn pending_wakes(&self, now: DateTime<Utc>) -> impl Iterator<Item = &Request> {
		self.requests
			.values()
			.filter(move |e| e.open() && e.run.is_none() && now < e.request.deadline)
			.map(|e| &e.request)
	}

	pub fn expired(&self, now: DateTime<Utc>) -> impl Iterator<Item = Event> + '_ {
		self.requests
			.iter()
			.filter(move |(_, e)| e.open() && now >= e.request.deadline)
			.map(|(id, _)| Event::Closed {
				request_id: id.clone(),
				reason: Closure::Expired,
			})
	}

	/// This is folded from the same Journal event as the origin lifecycle
	/// change, so a reply can never slip between termination and closure.
	pub(in crate::topology) fn reconcile(
		&mut self,
		now: DateTime<Utc>,
		ended: bool,
		mut origin_ended: impl FnMut(&Origin) -> bool,
	) {
		for entry in self.requests.values_mut().filter(|e| e.open()) {
			entry.closed = if ended {
				Some(Closure::SubnodeEnded)
			} else if origin_ended(&entry.request.question.origin) {
				Some(Closure::OriginEnded)
			} else if now >= entry.request.deadline {
				Some(Closure::Expired)
			} else {
				None
			};
		}
	}

	pub fn request(&self, id: &str) -> Option<&Request> {
		self.requests.get(id).map(|e| &e.request)
	}

	pub fn get(&self, id: &str) -> Option<&Request> {
		self.request(id)
	}

	pub fn is_open(&self, id: &str) -> bool {
		self.requests.get(id).is_some_and(Entry::open)
	}

	pub fn open_requests(&self) -> impl Iterator<Item = &Request> {
		self.requests
			.values()
			.filter(|e| e.open())
			.map(|e| &e.request)
	}

	pub fn has_open_for_item(&self, queue: &str, item: &str) -> bool {
		self.requests
			.values()
			.any(|e| e.open() && e.request.queue == queue && e.request.item == item)
	}

	pub fn is_follow_up_task(&self, task_id: Uuid) -> bool {
		self.requests.values().any(|e| e.request.task_id == task_id)
	}

	pub fn find_by_task(&self, task_id: Uuid) -> Option<&Request> {
		self.requests
			.values()
			.find(|e| e.request.task_id == task_id)
			.map(|e| &e.request)
	}

	pub fn find_by_run(&self, run_id: Uuid) -> Option<&Request> {
		self.requests
			.values()
			.find(|e| e.run == Some(run_id))
			.map(|e| &e.request)
	}

	pub fn has_live_for_delivery(&self, delivery_ref: Uuid, now: DateTime<Utc>) -> bool {
		self.requests.values().any(|e| {
			e.request.question.delivery_ref == delivery_ref && e.open() && now < e.request.deadline
		})
	}

	pub fn is_budget_exhausted(&self, attempt_id: AttemptId, now: DateTime<Utc>) -> bool {
		let mut lineage = self
			.requests
			.values()
			.filter(|e| e.request.producer.attempt_id == attempt_id);
		let Some(first) = lineage.next() else {
			return false;
		};
		now >= first.request.deadline || lineage.count() + 1 >= ROUNDS
	}

	pub fn pending_deliveries(
		&self,
		now: DateTime<Utc>,
	) -> impl Iterator<Item = (&Request, &Reply)> {
		self.requests.values().filter_map(move |e| {
			if e.open() && !e.delivered && now < e.request.deadline {
				e.reply.as_ref().map(|reply| (&e.request, reply))
			} else {
				None
			}
		})
	}

	pub fn pending_observations(&self, now: DateTime<Utc>) -> impl Iterator<Item = &Request> {
		self.requests.values().filter_map(move |e| {
			if e.open() && e.delivered && !e.observed && now < e.request.deadline {
				Some(&e.request)
			} else {
				None
			}
		})
	}

	pub fn item_summaries(&self, queue: &str, item: &str) -> Vec<FollowUpSummary> {
		self.requests
			.values()
			.filter(|e| e.request.queue == queue && e.request.item == item)
			.map(|e| {
				let state = if let Some(reason) = e.closed {
					FollowUpState::Closed(reason)
				} else if e.observed {
					FollowUpState::Observed
				} else if e.delivered {
					FollowUpState::Delivered
				} else if e.reply.is_some() {
					FollowUpState::Completed
				} else if e.run.is_some() {
					FollowUpState::Running
				} else {
					FollowUpState::Admitted
				};
				FollowUpSummary {
					request_id: e.request.request_id.clone(),
					delivery_ref: e.request.question.delivery_ref,
					requester: e.request.question.origin.participant.clone(),
					producer: e.request.producer.participant.clone(),
					original_deliverable: e.request.producer.deliverable_id,
					additions: e
						.reply
						.as_ref()
						.map(|r| r.additions.iter().copied().collect())
						.unwrap_or_default(),
					state,
					deadline: e.request.deadline,
				}
			})
			.collect()
	}

	pub fn decide(&self, question: Question, live: Admission<'_>, now: DateTime<Utc>) -> Decision {
		let request_id = question.request_id();
		// Check authority even for idempotent redelivery. Never expose a
		// previous address to a caller that no longer has access.
		if !live.authorized {
			return self.refuse(&question, CallRefusal::AuthorityRevoked);
		}
		if let Some(cause) = self.refused.get(&request_id) {
			return Decision::Replay(Err(cause.clone()));
		}
		if let Some(entry) = self.requests.get(&request_id) {
			return Decision::Replay(if entry.request.question == question {
				Ok(request_id)
			} else {
				Err(CallRefusal::FollowUpDuplicateRefusal)
			});
		}
		let producer = match self.producer(&question, &live) {
			Ok(producer) => producer,
			Err(cause) => return self.refuse(&question, cause),
		};
		let deadline = match self.check_capacity(producer, live.queue, now) {
			Ok(deadline) => deadline,
			Err(cause) => return self.refuse(&question, cause),
		};
		let task_id = Uuid::new_v5(
			&question.origin.run_id,
			format!("delivery-follow-up:{request_id}").as_bytes(),
		);
		let request = Request {
			request_id,
			question,
			producer: producer.clone(),
			queue: live.queue.into(),
			item: live.item.into(),
			task_id,
			attempt_id: AttemptId::for_task(task_id, 0),
			deadline,
		};
		let mut graph = live.graph.clone();
		let mut proposed = WaitGraph::default();
		request.add_waits(&mut proposed, live.requester, live.resource_holder);
		for edge in proposed.edges() {
			if graph.would_close_cycle(edge.clone()).is_some() {
				return self.refuse(&request.question, CallRefusal::FollowUpCapacityWait);
			}
			graph.add_edge(
				edge.waiter.clone(),
				edge.blocker.clone(),
				edge.kind,
				edge.detail.clone(),
			);
		}
		Decision::Record(Event::Admitted(Box::new(request)))
	}

	fn producer<'a>(
		&self,
		q: &Question,
		live: &Admission<'a>,
	) -> Result<&'a DeliveryProducer, CallRefusal> {
		if !live.same_node {
			return Err(CallRefusal::CrossNodeUnsupported);
		}
		if !live.subnode_live {
			return Err(CallRefusal::SubnodeEnded);
		}
		if self
			.requests
			.values()
			.any(|e| e.request.task_id == q.origin.task_id)
		{
			return Err(CallRefusal::FollowUpNestedForbidden);
		}
		let delivery = live
			.delivery
			.filter(|d| {
				d.recipient == q.origin.participant && d.delivered() && d.lost_message.is_none()
			})
			.ok_or(CallRefusal::AuthorityRevoked)?;
		if matches!(delivery.destination,Destination::Member{task,..} if task!=q.origin.task_id) {
			return Err(CallRefusal::AuthorityRevoked);
		}
		if matches!(delivery.destination, Destination::Node { .. }) {
			return Err(CallRefusal::CrossNodeUnsupported);
		}
		let producer = delivery
			.producer
			.as_ref()
			.filter(|p| !p.agent_binding.is_latest())
			.ok_or(CallRefusal::ProducerUnidentifiable)?;
		if live.producer_binding != Some(&producer.agent_binding) {
			return Err(CallRefusal::ParticipantReplaced);
		}
		Ok(producer)
	}

	fn check_capacity(
		&self,
		p: &DeliveryProducer,
		queue: &str,
		now: DateTime<Utc>,
	) -> Result<DateTime<Utc>, CallRefusal> {
		// A new delivery address or the follow-up Task's own Attempt must
		// never re-key a result that already belongs to a recorded lineage.
		if self.requests.values().any(|e| {
			let original = &e.request.producer;
			(original.deliverable_id == p.deliverable_id
				|| e.reply
					.as_ref()
					.is_some_and(|r| r.additions.contains(&p.deliverable_id)))
				&& original.attempt_id != p.attempt_id
		}) {
			return Err(CallRefusal::ProducerUnidentifiable);
		}
		let mut lineage = self
			.requests
			.values()
			.filter(|e| e.request.producer.attempt_id == p.attempt_id);
		let deadline = if let Some(first) = lineage.next() {
			if now >= first.request.deadline {
				return Err(CallRefusal::FollowUpDeadlineExceeded);
			}
			if lineage.count() + 1 >= ROUNDS {
				return Err(CallRefusal::FollowUpBudgetExhausted);
			}
			first.request.deadline
		} else {
			now.checked_add_signed(Duration::seconds(DEADLINE_SECONDS))
				.ok_or(CallRefusal::FollowUpDeadlineExceeded)?
		};
		let active = || self.requests.values().filter(|e| e.open());
		if active().any(|e| e.request.producer.deliverable_id == p.deliverable_id)
			|| active().filter(|e| e.request.queue == queue).count() >= QUEUE_CAPACITY
		{
			return Err(CallRefusal::FollowUpCapacityWait);
		}
		Ok(deadline)
	}

	fn refuse(&self, q: &Question, cause: CallRefusal) -> Decision {
		let request_id = q.request_id();
		if cause == CallRefusal::AuthorityRevoked
			&& (self.requests.contains_key(&request_id) || self.refused.contains_key(&request_id))
		{
			return Decision::Replay(Err(cause));
		}
		let duplicate = self
			.active_refusals
			.get(&q.delivery_ref)
			.is_some_and(|causes| {
				causes
					.iter()
					.any(|prior| prior.cause == cause && prior.notified_conductor)
			});
		let notify = !duplicate && cause != CallRefusal::AuthorityRevoked;
		let cause = if duplicate && cause != CallRefusal::AuthorityRevoked {
			CallRefusal::FollowUpDuplicateRefusal
		} else {
			cause
		};
		Decision::Record(Event::Refused {
			request_id,
			delivery_ref: q.delivery_ref,
			cause,
			notified_conductor: notify,
		})
	}

	/// Only the origin can receive or observe a reply, including on redelivery.
	pub fn reply(
		&self,
		id: &str,
		origin: &Origin,
		authorized: bool,
		now: DateTime<Utc>,
	) -> Option<&Reply> {
		if !authorized {
			return None;
		}
		let e = self.requests.get(id)?;
		(e.request.question.origin == *origin && e.closed.is_none() && now < e.request.deadline)
			.then_some(e.reply.as_ref())
			.flatten()
	}

	pub fn complete(
		&self,
		id: &str,
		run_id: Uuid,
		reply: Reply,
		authorized: bool,
		now: DateTime<Utc>,
	) -> Result<Event, CallRefusal> {
		if !authorized {
			return Err(CallRefusal::AuthorityRevoked);
		}
		let entry = self
			.requests
			.get(id)
			.filter(|e| e.run == Some(run_id) && e.open() && e.reply.is_none())
			.ok_or(CallRefusal::RequestIdNotOpen)?;
		let r = &entry.request;
		if now >= r.deadline {
			return Err(CallRefusal::FollowUpDeadlineExceeded);
		}
		Ok(Event::Completed {
			queue: r.queue.clone(),
			item: r.item.clone(),
			request_id: id.into(),
			run_id,
			reply,
		})
	}

	pub(in crate::topology) fn apply(
		&mut self,
		event: &Event,
		now: DateTime<Utc>,
	) -> Result<(), CallRefusal> {
		let stale = CallRefusal::RequestIdNotOpen;
		match event {
			Event::Admitted(r) => {
				if self.requests.contains_key(&r.request_id)
					|| self.refused.contains_key(&r.request_id)
					|| r.request_id != r.question.request_id()
					|| r.question.operation.trim().is_empty()
					|| r.question.question.trim().is_empty()
					|| r.task_id == r.producer.task_id
					|| r.attempt_id == r.producer.attempt_id
					|| self.requests.values().any(|e| {
						e.request.task_id == r.question.origin.task_id
							|| e.request.task_id == r.task_id
					}) || self.check_capacity(&r.producer, &r.queue, now)? != r.deadline
				{
					return Err(stale);
				}
				self.active_refusals.remove(&r.question.delivery_ref);
				self.requests.insert(
					r.request_id.clone(),
					Entry {
						request: *r.clone(),
						run: None,
						reply: None,
						delivered: false,
						observed: false,
						closed: None,
					},
				);
			}
			Event::Refused {
				request_id,
				delivery_ref,
				cause,
				notified_conductor,
			} => {
				if self.requests.contains_key(request_id) || self.refused.contains_key(request_id) {
					return Err(stale);
				}
				let prior = self
					.active_refusals
					.get(delivery_ref)
					.into_iter()
					.flatten()
					.find(|old| old.cause == *cause);
				if *notified_conductor
					&& (matches!(
						cause,
						CallRefusal::AuthorityRevoked | CallRefusal::FollowUpDuplicateRefusal
					) || prior.is_some_and(|old| old.notified_conductor))
				{
					return Err(stale);
				}
				if cause != &CallRefusal::FollowUpDuplicateRefusal && prior.is_none() {
					self.active_refusals
						.entry(*delivery_ref)
						.or_default()
						.push(ActiveRefusal {
							cause: cause.clone(),
							notified_conductor: *notified_conductor,
						});
				}
				self.refused.insert(request_id.clone(), cause.clone());
			}
			Event::Started {
				request_id,
				task_id,
				run_id,
			} => {
				let e = self.active(request_id, now)?;
				if e.request.task_id != *task_id
					|| e.run.is_some()
					|| *run_id == e.request.producer.run_id
				{
					return Err(stale);
				}
				e.run = Some(*run_id);
			}
			Event::Completed {
				queue,
				item,
				request_id,
				run_id,
				reply,
			} => {
				if reply.answer.trim().is_empty() && reply.additions.is_empty()
					|| self.requests.values().any(|e| {
						reply.additions.contains(&e.request.producer.deliverable_id)
							|| e.reply
								.as_ref()
								.is_some_and(|old| !old.additions.is_disjoint(&reply.additions))
					}) {
					return Err(stale);
				}
				let e = self.active(request_id, now)?;
				if e.run != Some(*run_id)
					|| e.reply.is_some()
					|| e.request.queue != *queue
					|| e.request.item != *item
				{
					return Err(stale);
				}
				e.reply = Some(reply.clone());
			}
			Event::Delivered { request_id, run_id } | Event::Observed { request_id, run_id } => {
				let e = self.active(request_id, now)?;
				if e.request.question.origin.run_id != *run_id || e.reply.is_none() {
					return Err(stale);
				}
				if matches!(event, Event::Observed { .. }) {
					if !e.delivered {
						return Err(stale);
					}
					e.observed = true;
				} else {
					e.delivered = true;
				}
			}
			Event::Closed { request_id, reason } => {
				let e = self
					.requests
					.get_mut(request_id)
					.filter(|e| e.open())
					.ok_or(stale.clone())?;
				if *reason == Closure::Expired && now < e.request.deadline {
					return Err(stale);
				}
				e.closed = Some(*reason);
			}
		}
		Ok(())
	}

	fn active(&mut self, id: &str, now: DateTime<Utc>) -> Result<&mut Entry, CallRefusal> {
		self.requests
			.get_mut(id)
			.filter(|e| e.open() && now < e.request.deadline)
			.ok_or(CallRefusal::RequestIdNotOpen)
	}
}

#[cfg(test)]
mod tests;
