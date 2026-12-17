//! The event stream of one Subnode (ADR 0197). The storage key scopes every
//! sequence to that Subnode. A Card supplies the trace across all its streams.
use super::{QueueItemSpec, Topology, team::Work, work_queue::*};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
	/// Authenticated local Task on Participant writes.
	#[serde(default)]
	pub sender_task: Option<Uuid>,
	pub sequence: u64,
	pub cause: Option<u64>,
	pub dedup_key: String,
	pub trace_id: Uuid,
	pub at: DateTime<Utc>,
	pub change: Change,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub send_hold: Option<SendHold>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub additional_send_holds: Vec<SendHold>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppliedTopology {
	/// Agent, External Agent and explicit model references are exact id@version.
	pub document: Topology,
	pub conductor: Uuid,
	pub links: BTreeMap<String, Uuid>,
	pub limits: BTreeMap<String, u32>,
	#[serde(default)]
	pub bindings: BTreeMap<String, ParticipantBinding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParticipantBinding {
	pub agent: crate::registry::EntityRef,
	pub model: Option<crate::TaskModel>,
	pub allowance: crate::subnodes::Allowance,
	pub role_prompt: Option<crate::role_prompts::Pinned>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
	pub task: Uuid,
	pub run: Option<Uuid>,
	pub returned: bool,
	pub pending: Vec<(Uuid, String)>,
	pub receives_node_inputs: bool,
	pub stopped: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
	/// A person published this Message to a linked Thread under its write policy.
	PersonNote {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		from: Option<String>,
		message: Uuid,
		thread: String,
		named: Vec<String>,
		text: String,
	},
	PlanProposed {
		from: String,
		proposal: Uuid,
		reason: String,
	},
	Progress {
		from: String,
		result: String,
		text: String,
	},
	TopologyRequested {
		from: String,
		message: Uuid,
		reason: String,
	},
	NoteRead {
		participant: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		result: Option<String>,
	},
	HandedOff {
		text: String,
	},
	Asked {
		from: String,
		thread: String,
		to: String,
		text: String,
	},
	Passed {
		from: String,
		text: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		choice: Option<super::team::LoopChoice>,
		#[serde(default = "default_max_rounds")]
		max_rounds: u64,
	},
	Answered {
		from: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		request_id: Option<String>,
		node_task: Option<Uuid>,
		text: String,
	},
	Note {
		from: String,
		thread: String,
		named: Vec<String>,
		text: String,
	},
	NodeBound {
		participant: String,
		task: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		queue_key: Option<String>,
	},
	/// The host sent a finished holder's Completion Message on its behalf
	/// (ADR 0216). Pieces without a unique destination stay held.
	HostReturned {
		from: String,
		text: String,
		input: crate::federation::execution::node_handoff::ConfirmedInput,
		#[serde(default = "default_max_rounds")]
		max_rounds: u64,
	},
}

fn default_max_rounds() -> u64 {
	super::DEFAULT_MAX_ROUNDS
}

/// The remote task and executor are pinned before a dispatch can be retried.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PendingNode {
	Notice {
		#[serde(rename = "participant")]
		seat: String,
		target: crate::nodes::NodeAddress,
		content: String,
	},
	Dispatch {
		task: Uuid,
		target: crate::nodes::NodeAddress,
		model: Option<crate::TaskModel>,
		agent: crate::registry::EntityRef,
	},
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	CapacityReturned,
	Completed {
		summary: Option<String>,
		acp: Option<AcpItemMetadata>,
	},
	Conflict(String),
	Failed(String),
	Retry(String),
	SignIn {
		profile: AcpProfileKey,
		request_id: String,
	},
	Outage {
		profile: AcpProfileKey,
		reset_at: Option<String>,
		reason: String,
	},
	Reconcile(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
	Item {
		queue: String,
		item: String,
	},
	Participant(String),
	Subnode,
	Parent,
	/// The holder whose Run ended with this Task left Orphaned Work, so the
	/// whole team failed (ADR 0216).
	Orphaned(Uuid),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
	/// A host transaction can advance several items together (fan-out, cancellation,
	/// or transfer between queues). All affected rows share one sequence.
	ItemsAdvanced(Box<ItemProgress>),
	NodeMigration(Box<super::migration::nodes::Event>),
	/// The same pinned seat continues. Pending replies and deliveries still
	/// belong to its work and must survive replacement of its terminal Run.
	MemberRestarted {
		participant: String,
		previous: Uuid,
		task: Uuid,
		run: Uuid,
	},
	MemberTaskEnded {
		participant: String,
		task: Uuid,
	},
	QueuesClosed {
		reason: String,
	},
	/// The same transaction applies the document after departing members leave.
	WorkMigrated {
		record: Box<super::migration::Record>,
		document: Box<Topology>,
	},
	TopologyApplied(Box<AppliedTopology>),
	PlaybookInstructions {
		instructions: BTreeMap<String, String>,
	},
	PlaybookInstructionDelivered {
		participant: String,
	},
	ParticipantJoined {
		participant: String,
		task: Uuid,
	},
	ParticipantLeft {
		participant: String,
	},
	RunBound {
		participant: String,
		run: Uuid,
	},
	Woken {
		participant: String,
		pending: Option<(Uuid, String)>,
		receives_node_inputs: bool,
	},
	Routed(Route),
	/// A return delivered by the Node question path.
	NodeQuestionAnswered {
		from: String,
		question: Uuid,
		text: String,
	},
	CostRecorded {
		participant: String,
		nanocredits: u64,
	},
	SendHoldLifted {
		hold: u64,
		by: LiftBy,
	},
	Enqueued {
		queue: String,
		waiter: Option<String>,
		wave: Option<String>,
		items: Vec<QueueItemSpec>,
	},
	QueuePassEnqueued {
		queue: String,
		holder: String,
		item: QueueItemSpec,
		source: Uuid,
	},
	QueuePassRecorded {
		queue: String,
		item: String,
		task: Uuid,
		pass: QueuePass,
		max_rounds: u64,
	},
	QueueDelivered {
		queue: String,
		item: String,
		content: String,
		max_rounds: u64,
	},
	NodeDelivery {
		key: String,
		delivery: Option<Box<PendingNode>>,
	},
	/// Park or resume this exact Item Task without ending the wave or charging a retry.
	JudgmentHold {
		queue: String,
		item: String,
		task: Uuid,
		held: bool,
	},
	/// One eligible item, replayed against the queue at this position (ADR 0215).
	ItemDispatched {
		queue: String,
		item: String,
		task: Uuid,
		budget_refused: bool,
		/// The Item Task's Thread, which assigns the Item Output Folder (#1846).
		#[serde(default, skip_serializing_if = "Option::is_none")]
		thread: Option<Uuid>,
	},
	/// The complete batch selected under the original admission rule.
	Taken {
		queue: String,
		tasks: BTreeMap<String, Uuid>,
		budget_refused: bool,
		/// The Item Tasks' Thread, which assigns their Item Output Folders (#1846).
		#[serde(default, skip_serializing_if = "Option::is_none")]
		thread: Option<Uuid>,
	},
	Settled {
		queue: String,
		item: String,
		task: Uuid,
		outcome: Outcome,
	},
	LimitChanged {
		queue: String,
		limit: Option<u32>,
	},
	Evaluated {
		queue: String,
		signals: ScalingSignals,
		capacity_waiting: bool,
	},
	HoldReleased {
		queue: String,
		sign_in: bool,
	},
	/// The Conductor or a person resumed a Breaker Hold (#1849).
	BreakerResumed {
		queue: String,
		by: LiftBy,
	},
	/// A person closed one Work Queue, typically one in a Breaker Hold. Its
	/// held failures become final and its pending items are cancelled (#1849).
	QueueClosed {
		queue: String,
		reason: String,
	},
	Stopped {
		scope: Stop,
		reason: String,
	},
	NodeStopRequested {
		task: Uuid,
	},
	NodeStopConfirmed {
		task: Uuid,
	},
	Refused(Refusal),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
	Stopped,
	StaleHolder,
	SendHeld,
	PersonRequired,
	UnknownSendHold,
	Unlinked,
	UnknownParticipant,
	UnknownQueue,
	UnknownItem,
	DuplicateTask,
	Ended,
	UnresolvedVersion,
	Invalid(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemProgress {
	pub revision: u64,
	/// Queue metadata with just the changed rows and executions.
	pub queues: BTreeMap<String, Queue>,
	pub work: Option<Work>,
	pub draining: Option<BTreeMap<String, (Member, ParticipantBinding)>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Queue {
	#[serde(default)]
	pub executions: BTreeMap<String, execution::ItemExecution>,
	#[serde(default)]
	pub wave_waiters: BTreeMap<String, Option<String>>,
	pub state: WorkQueueState,
	pub waiter: Option<String>,
	pub capacity_waiting: bool,
	pub last_evaluated_at: Option<DateTime<Utc>>,
	pub settled_trees: Vec<(Uuid, DateTime<Utc>)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
	pub sequence: u64,
	pub revision: u64,
	pub topology: Option<Box<AppliedTopology>>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub playbook_instructions: BTreeMap<String, String>,
	pub members: BTreeMap<String, Member>,
	#[serde(default)]
	pub draining: BTreeMap<String, (Member, ParticipantBinding)>,
	pub queues: BTreeMap<String, Queue>,
	pub work: Work,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub migrations: BTreeMap<String, super::migration::Record>,
	#[serde(
		default,
		skip_serializing_if = "super::migration::nodes::State::is_empty"
	)]
	pub node_migrations: super::migration::nodes::State,
	pub stopped: Option<String>,
	/// The Task whose end left Orphaned Work and failed the team (ADR 0216).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub orphaned_by: Option<Uuid>,
	pub inactive_participants: BTreeSet<String>,
	pub pending_node_stops: BTreeSet<Uuid>,
	#[serde(default)]
	pub pending_nodes: BTreeMap<String, PendingNode>,
	pub node_tasks: BTreeMap<Uuid, String>,
	pub used_tasks: BTreeSet<Uuid>,
	pub started_at: Option<DateTime<Utc>>,
	pub last_change_at: Option<DateTime<Utc>>,
	pub seen: BTreeMap<String, u64>,
	pub trace_id: Option<Uuid>,
	#[serde(default)]
	pub send_holds: BTreeMap<String, SendHold>,
	#[serde(default)]
	send_counts: BTreeMap<String, Vec<SendCount>>,
	#[serde(default)]
	spend: BTreeMap<String, u64>,
	#[serde(default)]
	lifted: BTreeSet<String>,
	#[serde(default)]
	last_hold: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CostAttribution {
	pub requester: String,
	pub card: Uuid,
	pub participant: String,
	pub model: crate::registry::EntityRef,
}

mod queues;
mod routing;
mod send_hold;
use send_hold::SendCount;
pub use send_hold::{HoldReason, LiftBy, SendHold};

use super::team::Notice;

/// A writer keeps the sequence observed when its command was authorized.
pub struct Command {
	/// The initiating Task, retained across optimistic retries.
	pub sender_task: Option<Uuid>,
	pub expected_sequence: u64,
	pub cause: Option<u64>,
	pub dedup_key: String,
	pub trace_id: Uuid,
	pub at: DateTime<Utc>,
	pub change: Change,
}

pub enum Decision {
	Accepted { event: Event, notices: Vec<Notice> },
	Refused { event: Event, reason: Refusal },
	Duplicate,
}

/// The Topology is the last resolved document in state, or the document
/// supplied by TopologyApplied. Refusals are appendable at the current head.
pub fn decide(state: &State, command: Command) -> Result<Decision, Refusal> {
	state.check_identity(command.trace_id, &command.dedup_key)?;
	if state.seen.contains_key(&command.dedup_key) {
		return Ok(Decision::Duplicate);
	}
	let mut event = Event {
		sender_task: command.sender_task,
		sequence: state
			.sequence
			.checked_add(1)
			.ok_or_else(|| Refusal::Invalid("Sequence exhausted".into()))?,
		cause: command.cause,
		dedup_key: command.dedup_key,
		trace_id: command.trace_id,
		at: command.at,
		change: command.change,
		send_hold: None,
		additional_send_holds: vec![],
	};
	let result = if state.sequence != command.expected_sequence {
		Err(Refusal::StaleHolder)
	} else {
		let mut next = state.clone();
		next.apply_transition(&event).map(|(mut notices, holds)| {
			notices.extend(holds.iter().map(SendHold::notice));
			let mut holds = holds.into_iter();
			event.send_hold = holds.next();
			event.additional_send_holds = holds.collect();
			notices
		})
	};
	Ok(match result {
		Ok(notices) => Decision::Accepted { event, notices },
		Err(reason) => {
			event.change = Change::Refused(reason.clone());
			Decision::Refused { event, reason }
		}
	})
}

/// Replay a contiguous stream, accepting at-least-once delivery. A corrupt
/// event or gap returns an error without exposing a partial state.
pub fn fold<'a>(events: impl IntoIterator<Item = &'a Event>) -> Result<State, Refusal> {
	let mut state = State::default();
	for event in events {
		state.append(event)?;
	}
	Ok(state)
}

fn check_pinned_binding(
	agent: &crate::registry::EntityRef,
	model: Option<&crate::TaskModel>,
) -> Result<(), Refusal> {
	if std::iter::once(agent)
		.chain(model.map(|m| &m.model))
		.any(|r| r.id.is_empty() || semver::Version::parse(&r.version).is_err())
	{
		return Err(Refusal::UnresolvedVersion);
	}
	Ok(())
}

impl State {
	pub fn apply(&mut self, event: &Event) -> Result<(), Refusal> {
		let mut next = self.clone();
		next.append(event)?;
		*self = next;
		Ok(())
	}

	fn check_identity(&self, trace: Uuid, key: &str) -> Result<(), Refusal> {
		if self.trace_id.is_some_and(|id| id != trace) || key.trim().is_empty() {
			return Err(Refusal::Invalid(
				"Expected the Card trace and a nonempty deduplication key".into(),
			));
		}
		Ok(())
	}

	fn append(&mut self, event: &Event) -> Result<(), Refusal> {
		self.check_identity(event.trace_id, &event.dedup_key)?;
		if self.seen.get(&event.dedup_key) == Some(&event.sequence) {
			return Ok(());
		}
		if self.sequence.checked_add(1) != Some(event.sequence)
			|| self.seen.contains_key(&event.dedup_key)
		{
			return Err(Refusal::Invalid(
				"Non-contiguous or conflicting Journal event".into(),
			));
		}
		let (_, calculated) = self.apply_transition(event)?;
		// A historical cost event can lack holds for earlier spenders.
		for hold in event.send_hold.iter().chain(&event.additional_send_holds) {
			if hold.id <= self.last_hold
				|| !calculated.iter().any(|candidate| {
					candidate.participant == hold.participant
						&& candidate.reason == hold.reason
						&& (candidate.id == hold.id || hold.id == event.sequence)
				}) {
				return Err(Refusal::Invalid("Inconsistent Send Hold".into()));
			}
			self.last_hold = hold.id;
			self.send_holds
				.insert(hold.participant.clone(), hold.clone());
		}
		// Replay assigns the same identities to work created before ADR 0213.
		self.work.identify(event.sequence);
		self.trace_id = Some(event.trace_id);
		self.sequence = event.sequence;
		self.seen.insert(event.dedup_key.clone(), event.sequence);
		Ok(())
	}

	pub fn finished(&self) -> bool {
		self.work.is_empty() && self.pending_nodes.is_empty() && !self.has_unfinished_items()
	}

	pub fn has_unfinished_items(&self) -> bool {
		self.queues.values().any(|queue| {
			queue
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal())
		})
	}

	fn document(&self) -> Result<&Topology, Refusal> {
		self.topology
			.as_ref()
			.map(|t| &t.document)
			.ok_or(Refusal::Unlinked)
	}

	fn member(&mut self, id: &str) -> Result<&mut Member, Refusal> {
		match self.members.get_mut(id) {
			Some(m) if m.stopped => Err(Refusal::Stopped),
			Some(m) => Ok(m),
			None => Err(Refusal::UnknownParticipant),
		}
	}

	fn reserve(&mut self, task: Uuid) -> Result<(), Refusal> {
		self.used_tasks
			.insert(task)
			.then_some(())
			.ok_or(Refusal::DuplicateTask)
	}

	fn transition(&mut self, change: &Change, now: DateTime<Utc>) -> Result<Vec<Notice>, Refusal> {
		use Change::*;
		match change {
			Refused(_) | CostRecorded { .. } | NodeQuestionAnswered { .. } => return Ok(vec![]),
			SendHoldLifted { hold, by } => {
				let LiftBy::Person { subject } = by else {
					return Err(Refusal::PersonRequired);
				};
				if subject.is_empty() {
					return Err(Refusal::PersonRequired);
				}
				let participant = self
					.send_holds
					.values()
					.find(|opened| opened.id == *hold)
					.ok_or(Refusal::UnknownSendHold)?
					.participant
					.clone();
				self.send_holds.remove(&participant);
				self.send_counts.remove(&participant);
				self.lifted.insert(participant);
			}
			MemberRestarted {
				participant,
				previous,
				task,
				run,
			} => {
				if self.stopped.is_some() {
					return Err(Refusal::Stopped);
				}
				let m = self.member(participant)?;
				if m.task != *previous || m.run.is_none() || m.run == Some(*run) {
					return Err(Refusal::StaleHolder);
				}
				self.reserve(*task)?;
				let m = self.member(participant)?;
				m.task = *task;
				m.run = Some(*run);
				m.returned = false;
				m.receives_node_inputs = false;
				m.pending.clear();
			}
			MemberTaskEnded { participant, task } => {
				let m = self
					.members
					.get_mut(participant)
					.ok_or(Refusal::UnknownParticipant)?;
				if m.task != *task {
					return Err(Refusal::StaleHolder);
				}
				m.stopped = true;
				m.pending.clear();
				self.inactive_participants.insert(participant.clone());
				self.work.withdraw(participant);
			}
			QueuesClosed { reason } => {
				self.pending_nodes.clear();
				for q in self.queues.values_mut() {
					q.state.close(reason);
				}
			}
			NodeStopRequested { task } | NodeStopConfirmed { task } => {
				if !self.node_tasks.contains_key(task) {
					return Err(Refusal::UnknownItem);
				}
				if matches!(change, NodeStopRequested { .. }) {
					self.pending_node_stops.insert(*task);
				} else {
					self.pending_node_stops.remove(task);
					self.node_tasks.remove(task);
				}
			}
			NodeMigration(event) => self
				.node_migrations
				.apply(event)
				.map_err(Refusal::Invalid)?,
			_ if self.stopped.is_some() => return Err(Refusal::Stopped),
			WorkMigrated { record, document } => {
				if self.topology.is_none()
					|| self.revision != record.from_revision
					|| self.migrations.contains_key(&record.plan.id)
				{
					return Err(Refusal::StaleHolder);
				}
				let pieces = self.work.pieces();
				let checked = record
					.plan
					.clone()
					.resolve(&pieces)
					.map_err(Refusal::Invalid)?;
				if record.plan != checked || record.sources != checked.selected(&pieces) {
					return Err(Refusal::StaleHolder);
				}
				let notices = self
					.work
					.migrate(document, &record.plan)
					.map_err(Refusal::Invalid)?;
				self.migrations
					.insert(record.plan.id.clone(), record.as_ref().clone());
				return Ok(notices);
			}
			TopologyApplied(applied) => self.replace(applied, now)?,
			ItemsAdvanced(progress) => self.advance_items(progress, now)?,
			PlaybookInstructions { instructions } => {
				let document = self.document()?;
				if instructions
					.keys()
					.any(|id| !document.participants.iter().any(|p| p.id() == id))
				{
					return Err(Refusal::UnknownParticipant);
				}
				self.playbook_instructions.clone_from(instructions);
			}
			PlaybookInstructionDelivered { participant } => {
				if self.playbook_instructions.remove(participant).is_none() {
					return Err(Refusal::StaleHolder);
				}
			}
			ParticipantJoined { participant, task } => {
				if !self
					.document()?
					.participants
					.iter()
					.any(|p| p.id() == participant)
				{
					return Err(Refusal::Unlinked);
				}
				if self.members.contains_key(participant) {
					return Err(Refusal::Invalid("Participant already joined".into()));
				}
				self.reserve(*task)?;
				self.inactive_participants.remove(participant);
				self.clear_send_history(participant);
				self.members.insert(
					participant.clone(),
					Member {
						task: *task,
						run: None,
						returned: false,
						pending: vec![],
						receives_node_inputs: false,
						stopped: false,
					},
				);
			}
			ParticipantLeft { participant } => {
				if self.work.unfinished(participant) {
					return Err(Refusal::Invalid("Participant has unfinished work".into()));
				}
				self.inactive_participants.insert(participant.clone());
				self.clear_send_history(participant);
				self.members
					.remove(participant)
					.ok_or(Refusal::UnknownParticipant)?;
			}
			RunBound { participant, run } => {
				let m = self.member(participant)?;
				if m.run.is_some() {
					return Err(Refusal::StaleHolder);
				}
				m.run = Some(*run);
				m.pending.clear();
			}
			Woken {
				participant,
				pending,
				receives_node_inputs,
			} => {
				let m = self.member(participant)?;
				m.returned = false;
				m.receives_node_inputs |= receives_node_inputs;
				if let Some(message) = pending {
					m.pending.push(message.clone());
				}
			}
			NodeDelivery { key, delivery } => {
				if let Some(delivery) = delivery {
					match delivery.as_ref() {
						PendingNode::Notice { seat, target, .. } => {
							let linked = self.document()?.participants.iter().any(|p| {
								matches!(p, super::Participant::Node { id, node, .. }
									if id == seat && *node == target.to_string())
							});
							if !linked || self.inactive_participants.contains(seat) {
								return Err(Refusal::Unlinked);
							}
							self.work
								.bind_queue(seat, key)
								.map_err(|e| Refusal::Invalid(e.into()))?;
						}
						PendingNode::Dispatch {
							task,
							target,
							model,
							agent,
						} => {
							check_pinned_binding(agent, model.as_ref())?;
							let Some(PendingNode::Notice {
								seat,
								target: original,
								..
							}) = self.pending_nodes.get(key)
							else {
								return Err(Refusal::StaleHolder);
							};
							if self.node_tasks.get(task) != Some(seat) || original != target {
								return Err(Refusal::StaleHolder);
							}
						}
					}
					self.pending_nodes
						.insert(key.clone(), delivery.as_ref().clone());
				} else {
					self.pending_nodes.remove(key);
				}
			}
			Routed(route) => return self.route(route, now),
			Stopped { scope, reason } => self.stop(scope, reason)?,
			_ => return self.queue_change(change, now),
		}
		Ok(vec![])
	}

	fn stop(&mut self, scope: &Stop, reason: &str) -> Result<(), Refusal> {
		match scope {
			Stop::Parent | Stop::Subnode | Stop::Orphaned(_) => {
				if let Stop::Orphaned(task) = scope {
					self.orphaned_by = Some(*task);
				}
				self.stopped = Some(reason.into());
				self.work = Work::default();
				self.pending_nodes.clear();
				for m in self.members.values_mut() {
					m.stopped = true;
					m.pending.clear();
				}
				for q in self.queues.values_mut() {
					q.state.close(reason);
				}
				self.pending_node_stops
					.extend(self.node_tasks.keys().copied());
			}
			Stop::Participant(id) => {
				if !self.document()?.participants.iter().any(|p| p.id() == id) {
					return Err(Refusal::UnknownParticipant);
				}
				self.inactive_participants.insert(id.clone());
				if let Some(m) = self.members.get_mut(id) {
					for queue in self.queues.values_mut() {
						for item in
							queue.state.items.values_mut().filter(|i| {
								i.source_task_id == Some(m.task) && !i.status.is_terminal()
							}) {
							item.status = QueueItemStatus::Cancelled;
							item.error = Some(reason.into());
						}
					}
					m.stopped = true;
					m.pending.clear();
				}
				self.work.withdraw(id);
				self.pending_nodes.retain(|_, delivery| match delivery {
					PendingNode::Notice { seat, .. } => seat != id,
					PendingNode::Dispatch { task, .. } => self.node_tasks.get(task) != Some(id),
				});
				self.pending_node_stops.extend(
					self.node_tasks
						.iter()
						.filter_map(|(k, v)| (v == id).then_some(*k)),
				);
				let slots = super::team::queued_slots(self.document()?);
				for slot in slots.into_iter().filter(|s| s.members.contains(id)) {
					if let Some(q) = self.queues.get_mut(&slot.queue) {
						q.state.close(reason);
					}
				}
			}
			Stop::Item { queue, item } => {
				let i = self
					.queues
					.get_mut(queue)
					.ok_or(Refusal::UnknownQueue)?
					.state
					.items
					.get_mut(item)
					.ok_or(Refusal::UnknownItem)?;
				if i.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				i.status = QueueItemStatus::Cancelled;
				i.error = Some(reason.into());
			}
		}
		Ok(())
	}
}

#[cfg(test)]
mod migration_tests {
	use super::*;
	use crate::topology::migration::{Plan, Record};

	fn submit(state: &State, change: Change, sender_task: Option<Uuid>) -> Decision {
		decide(
			state,
			Command {
				sender_task,
				expected_sequence: state.sequence,
				cause: (state.sequence > 0).then_some(state.sequence),
				dedup_key: format!("event-{}", state.sequence),
				trace_id: Uuid::nil(),
				at: Utc::now(),
				change,
			},
		)
		.unwrap()
	}

	fn push(events: &mut Vec<Event>, change: Change) {
		match submit(&fold(&*events).unwrap(), change, None) {
			Decision::Accepted { event, .. } => events.push(event),
			Decision::Refused { reason, .. } => panic!("unexpected refusal {reason:?}"),
			Decision::Duplicate => panic!("unexpected duplicate"),
		}
	}

	#[test]
	fn host_rebinds_a_terminal_seat_without_losing_work_or_admitting_the_old_task() {
		let mut events = Vec::new();
		let document: Topology = serde_json::from_value(serde_json::json!({
			"participants":[{"id":"writer","agent":"author@1.0.0","why":"Draft the report."}],
			"entry_points":["writer"],"exit_points":["writer"],"threads":[],
			"why_entry_exit":"The writer drafts and returns the report."
		}))
		.unwrap();
		let applied = AppliedTopology {
			document: document.clone(),
			conductor: Uuid::new_v4(),
			links: Default::default(),
			limits: Default::default(),
			bindings: Default::default(),
		};
		let task = Uuid::new_v4();
		push(
			&mut events,
			Change::TopologyApplied(Box::new(applied.clone())),
		);
		push(
			&mut events,
			Change::ParticipantJoined {
				participant: "writer".into(),
				task,
			},
		);
		push(
			&mut events,
			Change::RunBound {
				participant: "writer".into(),
				run: Uuid::new_v4(),
			},
		);
		push(
			&mut events,
			Change::Routed(Route::HandedOff {
				text: "Draft a report".into(),
			}),
		);
		let before = fold(&events).unwrap();
		let work = before.work.pieces();
		assert_eq!(work.len(), 1);
		let replacement = Uuid::new_v4();
		let restart = Change::MemberRestarted {
			participant: "writer".into(),
			previous: task,
			task: replacement,
			run: Uuid::new_v4(),
		};
		assert!(matches!(
			submit(&before, restart.clone(), Some(task)),
			Decision::Refused { .. }
		));
		push(&mut events, restart.clone());
		let rebound = fold(&events).unwrap();
		assert_eq!(rebound.members["writer"].task, replacement);
		assert_eq!(rebound.work.pieces(), work);
		assert!(matches!(
			submit(&rebound, restart, None),
			Decision::Refused {
				reason: Refusal::StaleHolder,
				..
			}
		));
		let migration = Change::WorkMigrated {
			record: Box::new(Record {
				plan: Plan {
					id: "retry".into(),
					reason: "Continue the original work".into(),
					evidence: "Recovery exhausted".into(),
					mappings: Vec::new(),
				},
				signature: "original".into(),
				reorganization: "retry-writer".into(),
				from_revision: 1,
				sources: Vec::new(),
			}),
			document: Box::new(document),
		};
		assert!(matches!(
			submit(&rebound, migration.clone(), Some(replacement)),
			Decision::Refused { .. }
		));
		push(&mut events, migration.clone());
		push(&mut events, Change::TopologyApplied(Box::new(applied)));
		let stored: Vec<Event> =
			serde_json::from_slice(&serde_json::to_vec(&events).unwrap()).unwrap();
		let after = fold(&stored).unwrap();
		assert_eq!(after.revision, 2);
		assert_eq!(after.migrations["retry"].signature, "original");
		assert_eq!(after.work.pieces(), work);
		assert!(matches!(
			submit(&after, migration, None),
			Decision::Refused { .. }
		));
	}
}
