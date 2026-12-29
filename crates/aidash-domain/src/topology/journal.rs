//! The event stream of one Subnode (ADR 0197). The storage key scopes every
//! sequence to that Subnode. A Card supplies the trace across all its streams.
mod erasure;
use super::{QueueItemSpec, Topology, team::Work, work_queue::*};
use crate::agent_result::{
	Explain, Explanation, NoticeText, Quote, QuoteAuthor, SameCall, TeamNotice,
};
use crate::conductor_request::{ConductorRequestId, ConductorRequestKind, ItemScope, RequestStage};
use crate::{agent_code, statement};
use chrono::{DateTime, Utc};
pub use erasure::ErasedItem;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
	/// Task Plan dependencies every Entry Point receives, in declared order
	/// with one entry per Message. They never change once the Subnode started
	/// (ADR 0260).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub confirmed_inputs: Vec<ConfirmedPlanInput>,
}

/// A confirmed Task Plan result handed to the Entry Points of a Subnode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedPlanInput {
	pub message_id: Uuid,
	/// The Thread holding the Message when the plan confirmed it.
	pub thread_id: Uuid,
}

impl ConfirmedPlanInput {
	/// Keep the first of each Message, in declared order. Two dependencies can
	/// name the same confirmed version.
	pub fn distinct(inputs: impl IntoIterator<Item = Self>) -> Vec<Self> {
		let mut seen = BTreeSet::new();
		inputs
			.into_iter()
			.filter(|input| seen.insert(input.message_id))
			.collect()
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParticipantBinding {
	pub agent: crate::registry::EntityRef,
	pub model: Option<crate::TaskModel>,
	pub allowance: crate::subnodes::Allowance,
	pub role_prompt: Option<crate::role_prompts::Pinned>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub external_agent: Option<crate::external_agent::ExternalAgentSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
	pub task: Uuid,
	pub run: Option<Uuid>,
	/// True once `RunEnded` has been observed for `run`.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub run_ended: bool,
	pub returned: bool,
	pub pending: Vec<(Uuid, String)>,
	pub receives_node_inputs: bool,
	pub stopped: bool,
	/// True if this member's Run completed while waiting on an open Ask (#1557).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub waiting_for_reply: bool,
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
		/// Not shown to be a person's own words: posted with a child credential
		/// (a Run's, ADR 0063) or by a subject that is not a user.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		delegated: bool,
	},
	/// A Task Plan proposal under review. `request_id` links the Conductor
	/// Request that only the Proposal's own transitions close (ADR 0240 §3).
	/// Events written before the Conductor Request contract have none.
	PlanProposed {
		from: String,
		proposal: Uuid,
		reason: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		request_id: Option<ConductorRequestId>,
	},
	Progress {
		from: String,
		result: String,
		text: String,
	},
	/// A Topology Request (ADR 0240 §1). `request_id` names the blocking
	/// Conductor Request the host admitted; events written before that
	/// contract have none and never open one on replay. `item` scopes a
	/// sender inside a Work Queue item attempt.
	TopologyRequested {
		from: String,
		message: Uuid,
		reason: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		request_id: Option<ConductorRequestId>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		item: Option<ItemScope>,
	},
	/// A Conductor Question (`conductor_ask`, ADR 0240 §1). It exists only
	/// under the Conductor Request contract, so it always names its request.
	ConductorAsked {
		from: String,
		request_id: ConductorRequestId,
		text: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		item: Option<ItemScope>,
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
		#[serde(default, skip_serializing_if = "Option::is_none")]
		request_id: Option<String>,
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
		content: Vec<NoticeText>,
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
	/// A person refused what the item needs, for example a sign-in. The item fails
	/// like [`Self::Failed`], and the Circuit Breaker does not count it.
	Refused(String),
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
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
	/// Its immutable event sequence is the effective sequence (ADR 0274).
	EvidenceGatesRetired,
	DeliveryFollowUp(follow_up::Event),
	AcceptanceWaitStarted {
		queue: String,
		item: String,
		deadline: DateTime<Utc>,
		budget: u32,
	},
	AcceptanceWaitSpent {
		queue: String,
		item: String,
	},
	/// The writer identifies work independently of the newly chosen item ID.
	Reenqueued {
		queue: String,
		waiter: Option<String>,
		wave: Option<String>,
		items: Vec<QueueItemSpec>,
		predecessors: BTreeMap<String, String>,
	},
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
	/// Legacy single-holder event. Existing streams supply execution metadata separately.
	QueuePassEnqueued {
		queue: String,
		holder: String,
		item: QueueItemSpec,
		source: Uuid,
	},
	/// Admit one pass per destination queue, including its isolated work when
	/// crossing queues. Only shared work needs a binding in the parent.
	QueuePassAdmitted {
		queue: String,
		entries: BTreeSet<String>,
		item: QueueItemSpec,
		source: Uuid,
		initial_work: Option<Box<Work>>,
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
		content: Vec<NoticeText>,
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
		/// Legacy holds and releases have no cause. New holds name the safety condition.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		cause: Option<crate::goal::machine::HoldCause>,
	},
	/// One eligible item, replayed against the queue at this position (ADR 0215).
	ItemDispatched {
		/// Missing on historic events. Replaying a dispatch must preserve its policy.
		#[serde(default, skip_serializing_if = "std::ops::Not::not")]
		investigate: bool,
		queue: String,
		item: String,
		task: Uuid,
		budget_refused: bool,
		/// The Item Task's Thread, which assigns the Item Output Folder (#1846).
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
		/// Scoped outage release fields (ADR 0187, ADR 0227 §6).
		#[serde(default, skip_serializing_if = "Option::is_none")]
		dependency_scope: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		item: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		attempt: Option<u32>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		generation: Option<u64>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		continuation: Option<OutageContinuation>,
	},
	/// Record an Intervention on a running item, returning its slot only when
	/// all four `SlotParkingSafety` invariants hold (ADR 0227 §6).
	InterventionParked {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
		intervention_id: Uuid,
		generation: i64,
		kind: crate::intervention::Kind,
		reason: String,
		safety: SlotParkingSafety,
	},
	/// Human Resume authorization for a parked item, separated from `Readmitted`
	/// slot allocation and worker Activation (ADR 0227 §6, ADR 0226 §4 Prop 4).
	InterventionResumeAuthorized {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
		intervention_id: Uuid,
		generation: i64,
	},
	/// Lift the separate Intervention queue hold without cancelling pending items.
	InterventionHoldCleared {
		queue: String,
		reason: String,
	},
	ProfileHoldOpened {
		queue: String,
		hold: ProfileHoldRecord,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		item: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		attempt: Option<u32>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		participant: Option<String>,
	},
	ProfileHoldResolved {
		queue: String,
		hold_id: Uuid,
		hold_generation: u64,
		profile: crate::external_agent::AcpProfileKey,
		kind: ProfileHoldKind,
		resolution: ProfileHoldResolution,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		item: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		attempt: Option<u32>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		participant: Option<String>,
	},
	/// A Participant's external Operation has an unknown outcome and `request`
	/// asks a person about it. The Run stays alive, the item returns its slot, and
	/// healthy siblings continue (ADR 0252).
	ItemReconciliationOpened {
		queue: String,
		item: String,
		attempt: u32,
		participant: String,
		request: Uuid,
		reason: String,
	},
	/// The request was answered. The Run continues once the item has a slot.
	ItemReconciliationClosed {
		queue: String,
		item: String,
		attempt: u32,
		request: Uuid,
	},
	/// What the Pilot Gate of a queue decided (ADR 0253 Section 4). The host
	/// decides before it journals; replay only applies the events.
	PilotGateRecorded {
		queue: String,
		gate: crate::settlement::QueueId,
		events: Vec<crate::settlement::PilotGateEvent>,
	},
	/// The unstarted items an unresolved Deliverable Taint on an input holds from
	/// here on, replacing the earlier set (ADR 0253 Section 3).
	TaintHoldsRecorded {
		queue: String,
		items: BTreeSet<String>,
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
	/// A stop with the current decision for each protected or unavailable
	/// Run. Replay uses these facts, never a later view of Run control.
	GuardedStop {
		scope: Stop,
		reason: String,
		deferred: DeferredStops,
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
	/// Terminal `phase` recorded for a Run in `task_executions` (same tx + 30 s reconcile).
	RunEnded {
		run: Uuid,
		task: Uuid,
		phase: crate::RunPhase,
	},
	/// Re-admit an existing non-terminal Item Task for the same attempt (#1714).
	Readmitted {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
	},
	/// ADR 0213 `migrate_item` under the Conductor Request contract (ADR 0240
	/// §3): the running `attempt` hands the item to a successor attempt whose
	/// Item Task is `task`, on the revision the host pinned for it. The old
	/// attempt's Tasks and Runs end through Journal effects and never receive
	/// the reply. Artifacts, open Asks, outputs and the work stay with the
	/// item; pending stop confirmations stay recorded. Host-only.
	ItemMigrated {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
		migration: String,
	},
	/// Fence a Goal Judge callback across the commit before provider I/O.
	/// Only the current holder can consume a result or spend a correction.
	JudgeLease {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
		generation: u64,
		action: JudgeAction,
	},
	/// Item Goal Judge error; retries at 1, 2, 4 min, then `JudgmentHold` (#1715).
	JudgeFailed {
		queue: String,
		item: String,
		attempt: u32,
		error: String,
	},
	/// Bind a Participant Task (and optional initial Run) inside an item attempt.
	ItemParticipantBound {
		queue: String,
		item: String,
		attempt: u32,
		participant: String,
		task: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		run: Option<Uuid>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		external_agent: Option<crate::external_agent::ExternalAgentSnapshot>,
	},
	/// Bind a new Run to an already-bound Item or Participant Task inside an attempt.
	ItemRunBound {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
		run: Uuid,
	},
	/// Record that an Item Task reached a terminal `TaskStatus` independently.
	ItemTaskEnded {
		queue: String,
		item: String,
		attempt: u32,
		task: Uuid,
	},
	/// Update a Participant's non-terminal execution status inside an item attempt.
	ItemParticipantUpdated {
		queue: String,
		item: String,
		attempt: u32,
		participant: String,
		status: execution::ItemParticipantStatus,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		wait_reason: Option<String>,
	},
	/// Advance `ItemExecution.phase` through the Journal instead of `ItemsAdvanced`.
	ItemPhaseChanged {
		queue: String,
		item: String,
		attempt: u32,
		phase: execution::ItemPhase,
	},
	/// Mark an unconfirmed end as having emitted its 10-minute warning once.
	EndWarningRecorded {
		kind: EndKind,
		id: Uuid,
	},
	/// The Card Writer mirrors a Conductor Request's lifecycle stage into the
	/// Subnode that routed it (ADR 0240 §1). Host-only.
	ConductorRequestStaged {
		request_id: ConductorRequestId,
		stage: RequestStage,
	},
	Refused(Refusal),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeAction {
	Reserve,
	AuthorizeDispatch,
	OutcomeUnknown,
	HandoffCommitted,
	Release,
	NotYet,
	LocalNotYet,
}

/// Durable judge dispatch state mirrored into the Journal so natural
/// `judge_until` expiry cannot reopen or increment `judge_generation` for an
/// authorized, dispatched, outcome-unknown, or handed-off attempt (ADR 0233 §1).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeDispatchState {
	DispatchAuthorized,
	DispatchedOutcomeUnknown,
	HandoffCommitted,
}

/// Judge backoff delays in minutes across the three retries before `JudgmentHold` (#1715).
pub const JUDGE_RETRY_DELAYS_MINUTES: [i64; 3] = [1, 2, 4];

/// Returns the backoff delay for `failures` (1-indexed after incrementing), or `None` once
/// all three retries are exhausted and the item enters `JudgmentHold`.
pub fn judge_retry_delay(failures: u32) -> Option<chrono::Duration> {
	failures
		.checked_sub(1)
		.and_then(|idx| JUDGE_RETRY_DELAYS_MINUTES.get(idx as usize).copied())
		.map(chrono::Duration::minutes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndKind {
	Node,
	Run,
}

/// An unconfirmed remote Node stop or local Run cancellation awaiting confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnconfirmedEnd {
	pub kind: EndKind,
	/// Task ID for [`EndKind::Node`]; Run ID for [`EndKind::Run`].
	pub id: Uuid,
	/// Associated Task ID (`id` for Node stops, `task_id` for Run ends).
	pub task: Uuid,
	pub requested_at: DateTime<Utc>,
	#[serde(default)]
	pub warned: bool,
}

/// Lifecycle state of a Run observed by this Subnode Journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
	pub run: Uuid,
	pub task: Uuid,
	/// `None` while live; `Some(phase)` once `RunEnded` records a terminal phase.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ended_phase: Option<crate::RunPhase>,
}

impl RunRecord {
	pub fn is_live(&self) -> bool {
		self.ended_phase.is_none()
	}
}

/// Participant seat state inside a single Work Queue item attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptParticipant {
	pub task: Uuid,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run: Option<Uuid>,
	pub status: execution::ItemParticipantStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_reason: Option<String>,
	/// The profile holds this participant waits for. It continues once the last
	/// one is resolved. Resolving a hold reaches every participant that names it,
	/// in every item.
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub held_by_hold_ids: BTreeSet<Uuid>,
	/// A request about an external Operation, or the Run itself while its
	/// saved failure awaits delivery. Only that Run can finish its delivery.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reconciling: Option<Uuid>,
	#[serde(default)]
	pub ended: bool,
	/// True when this participant's Run completed with an open Ask (#1557).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub waiting_for_reply: bool,
}

/// Per-attempt execution record inside a Work Queue item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
	pub attempt: u32,
	pub item_task: Uuid,
	#[serde(default)]
	pub item_task_ended: bool,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub participants: BTreeMap<String, AttemptParticipant>,
	/// All Runs bound to this attempt (Item Task or Participant Tasks), keyed by Run ID.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub runs: BTreeMap<Uuid, RunRecord>,
	#[serde(default)]
	pub judge_failures: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judge_retry_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_judge_error: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judge_dispatch_state: Option<JudgeDispatchState>,
}

impl AttemptRecord {
	pub fn new(attempt: u32, item_task: Uuid) -> Self {
		Self {
			attempt,
			item_task,
			item_task_ended: false,
			participants: BTreeMap::new(),
			runs: BTreeMap::new(),
			judge_failures: 0,
			judge_retry_at: None,
			last_judge_error: None,
			judge_dispatch_state: None,
		}
	}

	/// A capacity return ends the whole attempt. It cannot answer a
	/// sibling's reconciliation or cancel a seat that can still work.
	/// The producer also knows which Participant Task hit its Pod deadline.
	pub fn can_return_delivery_capacity(
		&self,
		item: &QueueItemRecord,
		trigger: Option<Uuid>,
	) -> bool {
		if item.child_task_id != Some(self.item_task)
			|| item.attempts != self.attempt
			|| self.item_task_ended
			|| item.status != QueueItemStatus::NeedsReconciliation
			|| item.keeps_slot
			|| self.has_working_participant()
			|| !item.held_by_hold_ids.is_empty()
			|| item.unreconciled.is_empty()
		{
			return false;
		}
		let mut triggered = trigger.is_none();
		for request in &item.unreconciled {
			let Some(run) = self.runs.get(request).filter(|run| run.is_live()) else {
				return false;
			};
			if !self.participants.values().any(|seat| {
				!seat.ended
					&& seat.task == run.task
					&& seat.run == Some(*request)
					&& seat.reconciling == seat.run
			}) {
				return false;
			}
			triggered |= trigger == Some(run.task);
		}
		triggered
	}

	pub fn has_live_runs(&self) -> bool {
		self.runs.values().any(RunRecord::is_live)
	}

	/// The host spent every judge retry of this attempt and never judges it
	/// again by itself (#1715).
	pub fn judge_exhausted(&self) -> bool {
		self.judge_failures > 0 && judge_retry_delay(self.judge_failures).is_none()
	}

	pub fn has_waiting_for_reply(&self) -> bool {
		self.participants.values().any(|p| p.waiting_for_reply)
	}

	/// Whether a Participant that waits for neither a hold nor a reconciliation
	/// may still work. A live Run counts even while it waits for something else,
	/// because it continues without asking the queue again.
	fn has_working_participant(&self) -> bool {
		self.participants.values().any(|seat| {
			!seat.ended
				&& seat.held_by_hold_ids.is_empty()
				&& seat.reconciling.is_none()
				&& (seat.status == execution::ItemParticipantStatus::Working
					|| seat
						.run
						.and_then(|run| self.runs.get(&run))
						.is_some_and(RunRecord::is_live))
		})
	}

	/// Whether any participant seat is still actively `Working` (not yet parked
	/// or settled) in this attempt.
	fn has_active_working_seat(&self) -> bool {
		self.participants
			.values()
			.any(|seat| !seat.ended && seat.status == execution::ItemParticipantStatus::Working)
	}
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
	/// No Conductor Request with this ID was routed through this Subnode.
	UnknownConductorRequest,
	/// A blocking Conductor Request or its delivery is still owed (ADR 0240).
	ConductorRequestsOpen,
	Invalid(String),
}

impl Explain for Refusal {
	fn explain(&self) -> Explanation {
		let (code, message, same_call) = match self {
			Self::Stopped => (
				agent_code!("team_stopped"),
				statement!("This team has been stopped."),
				SameCall::FailsAgain,
			),
			// Also a sequence or plan revision that moved on.
			Self::StaleHolder => (
				agent_code!("stale_holder"),
				statement!(
					"This action rests on a team state that has changed: the work it uses was \
					 handed on, returned or replaced, or the plan has a newer revision. The current \
					 team state shows who holds what."
				),
				SameCall::Unknown,
			),
			Self::SendHeld => (
				agent_code!("send_held"),
				statement!("A Send Hold keeps this message until a person lifts it."),
				SameCall::MaySucceed,
			),
			Self::PersonRequired => (
				agent_code!("person_required"),
				statement!("Only a person can do this."),
				SameCall::FailsAgain,
			),
			Self::UnknownSendHold => (
				agent_code!("unknown_send_hold"),
				statement!("No Send Hold has this ID."),
				SameCall::FailsAgain,
			),
			Self::Unlinked => (
				agent_code!("unlinked"),
				statement!("The team topology has no active link for this action."),
				SameCall::FailsAgain,
			),
			Self::UnknownParticipant => (
				agent_code!("unknown_participant"),
				statement!("The team has no participant with this ID."),
				SameCall::FailsAgain,
			),
			Self::UnknownQueue => (
				agent_code!("unknown_queue"),
				statement!("The team has no queue with this name."),
				SameCall::FailsAgain,
			),
			Self::UnknownItem => (
				agent_code!("unknown_item"),
				statement!("The queue has no item, attempt or Run that matches this action."),
				SameCall::Unknown,
			),
			Self::DuplicateTask => (
				agent_code!("duplicate_task"),
				statement!("This Task already belongs to a participant of the team."),
				SameCall::FailsAgain,
			),
			Self::Ended => (
				agent_code!("team_ended"),
				statement!("The team, or the part of it this action addresses, has ended."),
				SameCall::FailsAgain,
			),
			Self::UnresolvedVersion => (
				agent_code!("unresolved_version"),
				statement!("An Agent or model reference has no resolved version."),
				SameCall::FailsAgain,
			),
			Self::UnknownConductorRequest => (
				agent_code!("unknown_conductor_request"),
				statement!("No Conductor Request with this ID went through this team."),
				SameCall::FailsAgain,
			),
			Self::ConductorRequestsOpen => (
				agent_code!("conductor_requests_open"),
				statement!(
					"A blocking Conductor Request, or the delivery of its answer, is still open."
				),
				SameCall::MaySucceed,
			),
			Self::Invalid(detail) => {
				return Explanation::new(
					agent_code!("team_refused"),
					statement!("The team refused this action for the quoted reason."),
					SameCall::Unknown,
				)
				.quoting(Quote::new(QuoteAuthor::Node, detail.clone()));
			}
		};
		Explanation::new(code, message, same_call)
	}
}

/// The sentence a person or an Agent reads. Never the variant's Rust name.
impl std::fmt::Display for Refusal {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Invalid(detail) => f.write_str(detail),
			Self::Stopped
			| Self::StaleHolder
			| Self::SendHeld
			| Self::PersonRequired
			| Self::UnknownSendHold
			| Self::Unlinked
			| Self::UnknownParticipant
			| Self::UnknownQueue
			| Self::UnknownItem
			| Self::DuplicateTask
			| Self::Ended
			| Self::UnresolvedVersion
			| Self::UnknownConductorRequest
			| Self::ConductorRequestsOpen => f.write_str(self.explain().message().as_str()),
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemProgress {
	pub revision: u64,
	pub queues: BTreeMap<String, QueueProgress>,
	pub work: Option<Work>,
	pub draining: Option<BTreeMap<String, (Member, ParticipantBinding)>>,
}

/// Non-lifecycle queue fields carried by `Change::ItemsAdvanced`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueProgress {
	#[serde(default)]
	pub executions: BTreeMap<String, ItemExecutionProgress>,
	#[serde(default)]
	pub wave_waiters: BTreeMap<String, Option<String>>,
	pub waiter: Option<String>,
	pub last_evaluated_at: Option<DateTime<Utc>>,
	pub settled_trees: Vec<(Uuid, DateTime<Utc>)>,
}

/// Non-lifecycle routing, delivery, and evidence fields for an item execution.
///
/// Lifecycle fields (`phase`, `participants`, `judge_*`, `last_error`), the
/// attempt's `PinnedRevision` and queue item status/attempts are excluded so
/// `ItemsAdvanced` cannot mutate lifecycle state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemExecutionProgress {
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub deliveries: BTreeMap<Uuid, super::work_queue::delivery::Delivery>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub submitter_task: Option<Uuid>,
	pub item_id: String,
	#[serde(default)]
	pub entries: BTreeSet<String>,
	#[serde(default)]
	pub links: BTreeMap<String, Uuid>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub files: BTreeMap<String, Vec<execution::Exchange>>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub delivered_files: BTreeMap<String, Vec<execution::Exchange>>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub carried_texts: BTreeMap<String, Vec<execution::CarriedText>>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub outcome_warnings: Vec<execution::CarriedText>,
	#[serde(default)]
	pub work: Work,
	#[serde(default)]
	pub held_outside: Work,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub initial_work: Option<Work>,
	#[serde(default)]
	pub participant_outputs: BTreeMap<String, String>,
	#[serde(default)]
	pub output_sources: BTreeMap<String, execution::ItemSource>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub final_submissions: BTreeMap<String, execution::ItemSource>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub routed_replies: BTreeMap<String, execution::RoutedReply>,
	#[serde(default)]
	pub participant_start: BTreeMap<String, u64>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub correction_links: BTreeMap<String, String>,
	#[serde(default)]
	pub readings: Vec<execution::FirstReading>,
	#[serde(default)]
	pub evidence_history: Vec<serde_json::Value>,
	#[serde(default)]
	pub deferred_notices: Vec<execution::PendingItemNotice>,
	#[serde(default)]
	pub open_requests: Vec<execution::OpenRequest>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pending_cross_queue: Option<execution::PendingCrossQueue>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_exit_participant: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_link: Option<execution::ItemSourceLink>,
	#[serde(default)]
	pub history: Vec<QueueEvent>,
	#[serde(default)]
	pub next_seq: u64,
	#[serde(default)]
	pub pending_notices: Vec<execution::PendingItemNotice>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub held_pieces: Vec<execution::HeldPiece>,
}

impl ItemExecutionProgress {
	pub fn record_submission(&mut self, name: &str) {
		if let Some(source) = self.output_sources.get(name) {
			self.final_submissions
				.insert(name.to_owned(), source.clone());
		}
	}

	pub fn from_execution(exec: &execution::ItemExecution) -> Self {
		Self {
			deliveries: exec.deliveries.clone(),
			submitter_task: exec.submitter_task,
			item_id: exec.item_id.clone(),
			entries: exec.entries.clone(),
			links: exec.links.clone(),
			files: exec.files.clone(),
			delivered_files: exec.delivered_files.clone(),
			carried_texts: exec.carried_texts.clone(),
			outcome_warnings: exec.outcome_warnings.clone(),
			work: exec.work.clone(),
			held_outside: exec.held_outside.clone(),
			initial_work: exec.initial_work.clone(),
			participant_outputs: exec.participant_outputs.clone(),
			output_sources: exec.output_sources.clone(),
			final_submissions: exec.final_submissions.clone(),
			routed_replies: exec.routed_replies.clone(),
			participant_start: exec.participant_start.clone(),
			correction_links: exec.correction_links.clone(),
			readings: exec.readings.clone(),
			evidence_history: exec.evidence_history.clone(),
			deferred_notices: exec.deferred_notices.clone(),
			open_requests: exec.open_requests.clone(),
			pending_cross_queue: exec.pending_cross_queue.clone(),
			last_exit_participant: exec.last_exit_participant.clone(),
			source_link: exec.source_link.clone(),
			history: exec.history.clone(),
			next_seq: exec.next_seq,
			pending_notices: exec.pending_notices.clone(),
			held_pieces: exec.held_pieces.clone(),
		}
	}

	pub fn apply_to(&self, exec: &mut execution::ItemExecution) {
		exec.deliveries.clone_from(&self.deliveries);
		exec.submitter_task = self.submitter_task;
		exec.entries.clone_from(&self.entries);
		exec.links.clone_from(&self.links);
		exec.files.clone_from(&self.files);
		exec.delivered_files.clone_from(&self.delivered_files);
		exec.carried_texts.clone_from(&self.carried_texts);
		exec.outcome_warnings.clone_from(&self.outcome_warnings);
		exec.work.clone_from(&self.work);
		exec.held_outside.clone_from(&self.held_outside);
		exec.initial_work.clone_from(&self.initial_work);
		exec.participant_outputs
			.clone_from(&self.participant_outputs);
		exec.output_sources.clone_from(&self.output_sources);
		exec.final_submissions.clone_from(&self.final_submissions);
		exec.routed_replies.clone_from(&self.routed_replies);
		exec.participant_start.clone_from(&self.participant_start);
		exec.correction_links.clone_from(&self.correction_links);
		exec.readings.clone_from(&self.readings);
		exec.evidence_history.clone_from(&self.evidence_history);
		exec.deferred_notices.clone_from(&self.deferred_notices);
		exec.open_requests.clone_from(&self.open_requests);
		exec.pending_cross_queue
			.clone_from(&self.pending_cross_queue);
		exec.last_exit_participant
			.clone_from(&self.last_exit_participant);
		exec.source_link.clone_from(&self.source_link);
		exec.history.clone_from(&self.history);
		exec.next_seq = self.next_seq;
		exec.pending_notices.clone_from(&self.pending_notices);
		exec.held_pieces.clone_from(&self.held_pieces);
	}

	/// What a Participant says when its Run ends, after it handed its work over,
	/// belongs to its output: the judge reads it with the returned result.
	/// `source` is the Run that says it; the output of another one is replaced.
	pub fn record_closing_words(
		&mut self,
		source: Option<execution::ItemSource>,
		name: &str,
		words: &str,
	) {
		let words = words.trim();
		if words.is_empty() {
			return;
		}
		let returned = self
			.participant_outputs
			.get(name)
			.filter(|_| self.output_sources.get(name) == source.as_ref());
		let output = match returned {
			Some(returned) if returned.contains(words) => return,
			Some(returned) if !words.contains(returned.trim()) => {
				format!("{returned}\n\n[Final message]: {words}")
			}
			_ => words.to_owned(),
		};
		self.participant_outputs.insert(name.into(), output);
		if let Some(source) = source {
			self.output_sources.insert(name.into(), source);
		} else {
			self.output_sources.remove(name);
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queue {
	#[serde(default)]
	pub executions: BTreeMap<String, execution::ItemExecution>,
	/// Per-item attempt records keyed by `item_id -> attempt -> AttemptRecord`.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub attempts: BTreeMap<String, BTreeMap<u32, AttemptRecord>>,
	#[serde(default)]
	pub wave_waiters: BTreeMap<String, Option<String>>,
	pub state: WorkQueueState,
	pub waiter: Option<String>,
	pub capacity_waiting: bool,
	pub last_evaluated_at: Option<DateTime<Utc>>,
	pub settled_trees: Vec<(Uuid, DateTime<Utc>)>,
}

/// These Runs have not been cancelled. A contended Run has no
/// authority decision yet. A protected Run waits for a person.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredStops {
	pub awaiting_human: BTreeMap<Uuid, Uuid>,
	pub busy: BTreeMap<Uuid, Uuid>,
}
impl DeferredStops {
	pub fn is_empty(&self) -> bool {
		self.awaiting_human.is_empty() && self.busy.is_empty()
	}
	pub fn contains(&self, id: &Uuid) -> bool {
		self.awaiting_human.contains_key(id) || self.busy.contains_key(id)
	}
	pub fn tasks(&self) -> impl Iterator<Item = Uuid> + '_ {
		self.awaiting_human
			.values()
			.chain(self.busy.values())
			.copied()
	}
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub evidence_cutover: Option<u64>,
	#[serde(default, skip_serializing_if = "follow_up::Ledger::is_empty")]
	pub follow_ups: follow_up::Ledger,
	#[serde(default, skip_serializing_if = "DeferredStops::is_empty")]
	pub deferred_stops: DeferredStops,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub parent_cancelled: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	lifecycle_records: bool,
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
	/// Unconfirmed remote Node stops and Run cancellations awaiting confirmation.
	/// Absorbs `pending_node_stops` and `task_plan_node_stops`.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub ends_unconfirmed: Vec<UnconfirmedEnd>,
	/// Live and ended Runs for team members and draining members, keyed by Run ID.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub member_runs: BTreeMap<Uuid, RunRecord>,
	#[serde(default)]
	pub pending_nodes: BTreeMap<String, PendingNode>,
	pub node_tasks: BTreeMap<Uuid, String>,
	/// Explicit migration stops outlive the live routing binding. A retry
	/// still owes these Nodes a decision, even after a failed prepare.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	migration_stops: BTreeMap<Uuid, String>,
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
	/// Conductor Requests this Subnode routed, mirroring the Card ledger's
	/// stage (ADR 0240 §1). Rebuilt from the Journal on replay.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub conductor_requests: BTreeMap<ConductorRequestId, ConductorRequestRef>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CostAttribution {
	pub requester: String,
	pub card: Uuid,
	pub participant: String,
	pub model: crate::registry::EntityRef,
}

mod conductor_requests;
mod effects;
mod lifecycle;
mod queues;
mod routing;
mod send_hold;
pub use conductor_requests::ConductorRequestRef;
pub use effects::Effect;
pub use queues::evaluate_slot_parking_safety;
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

#[derive(Debug)]
pub enum Decision {
	Accepted {
		state: Box<State>,
		event: Event,
		notices: Vec<Notice>,
		effects: Vec<Effect>,
	},
	Refused {
		event: Event,
		reason: Refusal,
	},
	Duplicate,
}

/// Compatibility switch of two-phase rollouts. It defaults to phase 1: readers
/// accept the new shapes while new admissions keep writing the old ones until
/// the writer is activated.
///
/// - `conductor_requests` (ADR 0240 §8) admits routes that carry a Conductor
///   Request ID, Conductor Questions, Work Queue item senders and stage records.
///   Until then a Topology Request or Proposal is admitted without an ID,
///   exactly as before.
/// - `image_hold_recovery` (ADR 0238 §6) admits `ItemMigrated` transitions out
///   of an image-mismatch `JudgmentHold` (`Pending` + `judgment_hold`). Keep
///   `false` during phase-1 reader-first rollout until every Journal reader on
///   the deployment replays held-item migrations.
/// - `journal_outer_edges` (ADR 0227 §6) admits `InterventionParked`,
///   `InterventionResumeAuthorized`, `InterventionHoldCleared`, and scoped
///   `HoldReleased` fields. Keep `false` during phase-1 reader-first rollout
///   until every API, Worker, and recovery reader accepts the new shapes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdmissionPolicy {
	pub conductor_requests: bool,
	pub image_hold_recovery: bool,
	pub journal_outer_edges: bool,
}

impl AdmissionPolicy {
	/// The Card Writer owns parking once outer edges are enabled. Even after
	/// rollback, never bypass an Intervention that retained the slot because
	/// another writer or an external operation was still live (ADR 0227 §6).
	pub fn may_reconcile_blocked_delivery(self, item: &QueueItemRecord) -> bool {
		!self.journal_outer_edges
			&& item.parked_intervention_id.is_none()
			&& !item.slot_parked
			&& matches!(
				item.status,
				QueueItemStatus::Running | QueueItemStatus::NeedsReconciliation
			)
	}
}

/// The Topology is the last resolved document in state, or the document
/// supplied by TopologyApplied. Refusals are appendable at the current head.
pub fn decide(state: &State, command: Command) -> Result<Decision, Refusal> {
	decide_with(state, command, AdmissionPolicy::default())
}

/// [`decide`] under an explicit admission policy (ADR 0240 §8).
pub fn decide_with(
	state: &State,
	command: Command,
	policy: AdmissionPolicy,
) -> Result<Decision, Refusal> {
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
	// Admission only. Historical events without a key stay unkeyed in append.
	if let Change::Routed(Route::Asked { request_id, .. }) = &mut event.change {
		request_id
			.get_or_insert_with(|| super::team::ask_request_id(event.trace_id, &event.dedup_key));
	}
	let admitted = conductor_requests::admit(&mut event.change, policy).and_then(|()| {
		let admitted_items = match &event.change {
			Change::Enqueued { items, .. } | Change::Reenqueued { items, .. } => items.as_slice(),
			Change::QueuePassEnqueued { item, .. } | Change::QueuePassAdmitted { item, .. } => {
				std::slice::from_ref(item)
			}
			_ => &[],
		};
		if let Some(i) = admitted_items
			.iter()
			.position(|item| !item.evidence_requirements.is_empty())
		{
			return Err(Refusal::Invalid(format!(
				"evidence_requirements_retired at /items/{i}/evidence_requirements. {}",
				super::evidence::RETIRED
			)));
		}
		if !policy.image_hold_recovery || state.evidence_cutover.is_some() {
			let is_image_hold_write = match &event.change {
				Change::ItemsAdvanced(progress) => {
					progress.queues.iter().any(|(q_name, q_prog)| {
						q_prog.executions.iter().any(|(item_id, exec_prog)| {
							let existing = state
								.queues
								.get(q_name)
								.and_then(|q| q.executions.get(item_id))
								.map_or(0, |exec| {
									exec.history
										.iter()
										.filter(|ev| ev.operation == "page_image_mismatch")
										.count()
								});
							let incoming = exec_prog
								.history
								.iter()
								.filter(|ev| ev.operation == "page_image_mismatch")
								.count();
							incoming > existing
						})
					})
				}
				Change::JudgmentHold {
					queue,
					item,
					task,
					held: true,
					cause: None,
				} => state.is_image_hold_entry(queue, item, *task),
				Change::ItemMigrated { queue, item, .. } => {
					state.is_image_hold_recovery(queue, item)
				}
				_ => false,
			};
			if is_image_hold_write {
				return Err(Refusal::Invalid(
					"Image-hold recovery is not active for this Deployment yet".into(),
				));
			}
		}
		if !policy.journal_outer_edges {
			let is_outer_edge_write = matches!(
				&event.change,
				Change::InterventionParked { .. }
					| Change::InterventionResumeAuthorized { .. }
					| Change::InterventionHoldCleared { .. }
			) || matches!(
				&event.change,
				Change::HoldReleased {
					dependency_scope,
					item,
					attempt,
					generation,
					continuation,
					..
				} if dependency_scope.is_some()
					|| item.is_some()
					|| attempt.is_some()
					|| generation.is_some()
					|| continuation.is_some()
			);
			if is_outer_edge_write {
				return Err(Refusal::Invalid(
					"Journal outer-edge transitions are not active for this Deployment yet".into(),
				));
			}
		}
		Ok(())
	});
	let result = if state.sequence != command.expected_sequence {
		Err(Refusal::StaleHolder)
	} else if let Err(reason) = admitted {
		Err(reason)
	} else if let Change::TopologyApplied(applied) = &event.change
		&& let Err(refusal) = routing::admit(&applied.document)
	{
		Err(refusal)
	} else {
		let mut next = state.clone();
		next.apply_transition(&event)
			.and_then(|outcome| {
				// Replay accepts historical implicit returns (`Work::answer_held`).
				// A new participant return may omit its ID only for one logical target
				// while a keyed Ask is ready. Without one (phase 1 of the ADR 0239
				// upgrade, or plain Asks admitted before it) no ID exists to select a
				// target, so an omission keeps the historical rule and answers every
				// plain Ask and Handoff held; a supplied ID is still checked.
				// Task-bound Node completions (`node_task: Some(_)`) identify their
				// delivered batch by Task via `Work::answer_node`, so they stay exempt.
				if let Change::Routed(Route::Answered {
					from,
					request_id,
					node_task: None,
					..
				}) = &event.change
				{
					let ready: Vec<_> = state.work.ready_origins(from, None).collect();
					let keyed = ready.iter().any(|origin| {
						matches!(
							origin,
							super::team::PieceOrigin::Ask {
								request_id: Some(_),
								..
							}
						)
					});
					if request_id.is_some() || keyed {
						super::team::resolve_reply(request_id.as_deref(), ready)
							.map_err(routing::route_refusal)?;
					}
				}
				Ok(outcome)
			})
			.map(|(mut notices, holds, effects)| {
				notices.extend(holds.iter().map(SendHold::notice));
				let mut holds = holds.into_iter();
				event.send_hold = holds.next();
				event.additional_send_holds = holds.collect();
				(next, notices, effects)
			})
	};
	Ok(match result {
		Ok((mut next, notices, effects)) => {
			for hold in event.send_hold.iter().chain(&event.additional_send_holds) {
				next.last_hold = hold.id;
				next.send_holds.insert(hold.key(), hold.clone());
			}
			next.work.identify(event.sequence);
			next.trace_id = Some(event.trace_id);
			next.sequence = event.sequence;
			next.seen.insert(event.dedup_key.clone(), event.sequence);
			Decision::Accepted {
				state: Box::new(next),
				event,
				notices,
				effects,
			}
		}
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

/// A Queue Item that ended while it waited, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnstartedEnd {
	pub queue: String,
	pub item: String,
	pub reason: Option<String>,
}

impl State {
	/// The Queue Items that wait here and have ended in `next` although no
	/// attempt was under way. An open attempt answers for such an end through its
	/// Item Task; nothing else answers for these. A waiting item can only be
	/// cancelled: [`Change::Settled`] refuses one that does not run.
	pub fn ended_unstarted(&self, next: &State) -> Vec<UnstartedEnd> {
		let mut ended = Vec::new();
		for (name, queue) in &self.queues {
			let Some(after) = next.queues.get(name) else {
				continue;
			};
			for (id, item) in &queue.state.items {
				if item.status != QueueItemStatus::Pending {
					continue;
				}
				let Some(now) = after.state.items.get(id) else {
					continue;
				};
				let attempts = queue.attempts.get(id).filter(|all| !all.is_empty());
				let under_way = match attempts {
					Some(all) => all.values().any(|attempt| !attempt.item_task_ended),
					None => item.child_task_id.is_some(),
				};
				if now.status == QueueItemStatus::Cancelled && !under_way {
					ended.push(UnstartedEnd {
						queue: name.clone(),
						item: id.clone(),
						reason: now.error.clone(),
					});
				}
			}
		}
		ended
	}

	pub fn apply(&mut self, event: &Event) -> Result<(), Refusal> {
		*self = self.clone().appended(event)?;
		Ok(())
	}

	/// Advance a private replay in place. A failure consumes the partial
	/// state. Callers retaining the previous state can use `apply` instead.
	pub fn appended(mut self, event: &Event) -> Result<Self, Refusal> {
		self.append(event)?;
		Ok(self)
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
		let (_, calculated, _) = self.apply_transition(event)?;
		// A historical cost event can lack holds for earlier spenders.
		for hold in event.send_hold.iter().chain(&event.additional_send_holds) {
			if hold.id <= self.last_hold
				|| !calculated.iter().any(|candidate| {
					candidate.participant == hold.participant
						&& candidate.item == hold.item
						&& candidate.reason == hold.reason
						&& (candidate.id == hold.id || hold.id == event.sequence)
				}) {
				return Err(Refusal::Invalid("Inconsistent Send Hold".into()));
			}
			self.last_hold = hold.id;
			self.send_holds.insert(hold.key(), hold.clone());
		}
		// Replay assigns the same identities to work created before ADR 0213.
		self.work.identify(event.sequence);
		self.trace_id = Some(event.trace_id);
		self.sequence = event.sequence;
		self.seen.insert(event.dedup_key.clone(), event.sequence);
		Ok(())
	}

	pub fn finished(&self) -> bool {
		self.work.is_empty()
			&& self.pending_nodes.is_empty()
			&& !self.has_unfinished_items()
			&& !self.has_live_item_runs()
			&& self.ends_unconfirmed.is_empty()
			&& self.deferred_stops.is_empty()
			&& !self.has_waiting_for_reply()
			&& !self.has_outstanding_conductor_requests()
	}

	pub fn unconfirmed_ends(&self) -> &[UnconfirmedEnd] {
		&self.ends_unconfirmed
	}

	/// Delegations requiring coordination, including confirmed migration
	/// stops. Team and participant stops are excluded after confirmation.
	pub fn migration_tasks(&self, participant: &str) -> BTreeSet<Uuid> {
		self.node_tasks
			.iter()
			.chain(&self.migration_stops)
			.filter_map(|(task, seat)| (seat == participant).then_some(*task))
			.collect()
	}

	pub fn has_unconfirmed_node_stop(&self, task: Uuid) -> bool {
		self.ends_unconfirmed
			.iter()
			.any(|e| e.kind == EndKind::Node && e.id == task)
	}

	pub fn has_unconfirmed_run_end(&self, run: Uuid) -> bool {
		self.ends_unconfirmed
			.iter()
			.any(|e| e.kind == EndKind::Run && e.id == run)
	}

	/// Whether `run` still works for the External Agent seat it was admitted to.
	///
	/// A Run that started before a Topology change keeps its seat while the seat
	/// drains, and an item's Run keeps the seat its attempt pinned. A stopped team,
	/// a replaced Run and a seat that now names another entry do not.
	pub fn seats_external_agent(
		&self,
		run: Uuid,
		seat: &str,
		entry: &crate::registry::EntityRef,
	) -> bool {
		if self.stopped.is_some() {
			return false;
		}
		let pinned = |snapshot: Option<&crate::external_agent::ExternalAgentSnapshot>| {
			snapshot.is_some_and(|snapshot| snapshot.entry == *entry)
		};
		let member = self.members.get(seat).is_some_and(|member| {
			member.run == Some(run)
				&& !member.stopped
				&& self
					.topology
					.as_ref()
					.and_then(|applied| applied.bindings.get(seat))
					.is_some_and(|binding| pinned(binding.external_agent.as_ref()))
		});
		member
			|| self.draining.get(seat).is_some_and(|(member, binding)| {
				member.run == Some(run)
					&& !member.stopped
					&& pinned(binding.external_agent.as_ref())
			}) || self.queues.values().any(|queue| {
			queue.executions.values().any(|item| {
				item.participants.get(seat).is_some_and(|participant| {
					participant.run == Some(run) && pinned(participant.external_agent.as_ref())
				})
			})
		})
	}

	pub fn has_live_item_runs(&self) -> bool {
		self.queues.values().any(|q| {
			q.attempts
				.values()
				.flatten()
				.any(|(_, a)| a.has_live_runs())
		})
	}

	pub fn has_live_member_runs(&self) -> bool {
		self.member_runs.values().any(RunRecord::is_live)
	}

	pub fn has_live_runs(&self) -> bool {
		self.has_live_item_runs() || self.has_live_member_runs()
	}

	pub fn has_waiting_for_reply(&self) -> bool {
		self.members.values().any(|m| m.waiting_for_reply)
			|| self.queues.values().any(|q| {
				q.attempts
					.values()
					.flatten()
					.any(|(_, a)| a.has_waiting_for_reply())
			})
	}

	pub fn is_stop_settled(&self) -> bool {
		self.stopped.is_some()
			&& !self.has_live_runs()
			&& self.ends_unconfirmed.is_empty()
			&& self.deferred_stops.is_empty()
	}

	pub fn current_attempt(&self, queue: &str, item: &str) -> Option<&AttemptRecord> {
		let q = self.queues.get(queue)?;
		let rec = q.state.items.get(item)?;
		q.attempts.get(item)?.get(&rec.attempts)
	}

	/// The queue and item an Item Task was dispatched for, whether or not the
	/// item has moved on to another Task since.
	pub fn item_of_task(&self, task: Uuid) -> Option<(&str, &str)> {
		self.queues.iter().find_map(|(name, queue)| {
			let attempted = queue
				.attempts
				.iter()
				.find(|(_, attempts)| attempts.values().any(|a| a.item_task == task))
				.map(|(item, _)| item);
			let current = || {
				queue
					.state
					.items
					.iter()
					.find(|(_, row)| row.child_task_id == Some(task) || row.retry_of == Some(task))
					.map(|(item, _)| item)
			};
			attempted
				.or_else(current)
				.map(|item| (name.as_str(), item.as_str()))
		})
	}

	/// Every Item Task dispatched so far, with the queue and item it works for.
	pub fn item_tasks(&self) -> BTreeMap<Uuid, (&str, &str)> {
		let mut tasks = BTreeMap::new();
		for (name, queue) in &self.queues {
			for (item, row) in &queue.state.items {
				for task in row.child_task_id.into_iter().chain(row.retry_of) {
					tasks.insert(task, (name.as_str(), item.as_str()));
				}
			}
			for (item, attempts) in &queue.attempts {
				for attempt in attempts.values() {
					tasks.insert(attempt.item_task, (name.as_str(), item.as_str()));
				}
			}
		}
		tasks
	}

	pub(super) fn record_unconfirmed_end(&mut self, entry: UnconfirmedEnd) {
		if let Err(position) = self
			.ends_unconfirmed
			.binary_search_by_key(&(entry.kind, entry.id), |e| (e.kind, e.id))
		{
			self.ends_unconfirmed.insert(position, entry);
		}
	}

	pub(super) fn confirm_end(&mut self, kind: EndKind, id: Uuid) {
		self.ends_unconfirmed
			.retain(|e| !(e.kind == kind && e.id == id));
	}

	pub fn has_unfinished_items(&self) -> bool {
		// A source is populated after TopologyApplied. An empty queue
		// between those events must not finish the Task Plan entry.
		if self.topology.as_ref().is_some_and(|applied| {
			applied.document.load_balancing.iter().any(|slot| {
				slot.source.is_some()
					&& self
						.queues
						.get(&slot.queue)
						.is_none_or(|queue| !queue.state.stopped && queue.state.items.is_empty())
			})
		}) {
			return true;
		}
		self.queues.values().any(|queue| {
			queue
				.state
				.items
				.values()
				.any(|item| !item.status.is_terminal())
		})
	}

	/// The Task Plan results every Entry Point of this Subnode receives.
	pub fn confirmed_inputs(&self) -> &[ConfirmedPlanInput] {
		self.topology
			.as_ref()
			.map_or(&[], |applied| applied.confirmed_inputs.as_slice())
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

	fn transition(
		&mut self,
		change: &Change,
		now: DateTime<Utc>,
	) -> Result<(Vec<Notice>, Vec<Effect>), Refusal> {
		use Change::*;
		self.lifecycle_records |= change.requires_lifecycle_writer();
		match change {
			EvidenceGatesRetired => {
				if self.evidence_cutover.is_some() {
					return Err(Refusal::StaleHolder);
				}
				self.evidence_cutover =
					Some(self.sequence.checked_add(1).ok_or(Refusal::StaleHolder)?);
				for queue in self.queues.values_mut() {
					for (id, exec) in &mut queue.executions {
						exec.retire_evidence_gates();
						if let Some(row) = queue.state.items.get_mut(id)
							&& !row.status.is_terminal()
							&& row.judgment_hold && exec.held_image_reader.take().is_some()
						{
							row.judgment_hold = false;
							row.status = QueueItemStatus::Running;
							exec.phase = execution::ItemPhase::ReadyToJudge;
						}
					}
					queue.sync_slots();
				}
			}
			DeliveryFollowUp(event) => {
				if self.evidence_cutover.is_none() {
					return Err(Refusal::StaleHolder);
				}
				if let follow_up::Event::Admitted(r) = event {
					let exec = self
						.queues
						.get(&r.queue)
						.and_then(|q| q.executions.get(&r.item))
						.ok_or(Refusal::UnknownItem)?;
					let delivery = exec
						.deliveries
						.get(&r.question.delivery_ref)
						.ok_or(Refusal::Unlinked)?;
					if self.stopped.is_some()
						|| self.parent_cancelled
						|| exec.phase != execution::ItemPhase::Completed
						|| !delivery.delivered()
						|| delivery.lost_message.is_some()
						|| matches!(delivery.destination, delivery::Destination::Node { .. })
						|| matches!(delivery.destination, delivery::Destination::Member {task,..} if task!=r.question.origin.task_id)
						|| delivery.recipient != r.question.origin.participant
						|| delivery.producer.as_ref() != Some(&r.producer)
						|| self.used_tasks.contains(&r.task_id)
					{
						return Err(Refusal::StaleHolder);
					}
				}
				self.follow_ups
					.apply(event, now)
					.map_err(|_| Refusal::StaleHolder)?;
				if let follow_up::Event::Admitted(r) = event {
					self.used_tasks.insert(r.task_id);
				}
			}
			AcceptanceWaitStarted {
				queue,
				item,
				deadline,
				budget,
			} => {
				let exec = self
					.queues
					.get_mut(queue)
					.and_then(|q| q.executions.get_mut(item))
					.ok_or(Refusal::UnknownItem)?;
				if exec.phase != execution::ItemPhase::Completed
					|| exec.acceptance_met(queue)
					|| exec.acceptance_wait.is_some()
					|| *deadline <= now
					|| *budget == 0
				{
					return Err(Refusal::StaleHolder);
				}
				exec.acceptance_wait = Some(execution::AcceptanceWait {
					deadline: *deadline,
					remaining: *budget,
				});
			}
			AcceptanceWaitSpent { queue, item } => {
				let wait = self
					.queues
					.get_mut(queue)
					.and_then(|q| q.executions.get_mut(item))
					.and_then(|e| e.acceptance_wait.as_mut())
					.ok_or(Refusal::StaleHolder)?;
				// Allow exhausting the remaining wait budget once the deadline
				// has passed so Conductor referral completes cleanly instead of
				// aborting reconciliation on every subsequent pass.
				wait.remaining = wait.remaining.checked_sub(1).ok_or(Refusal::StaleHolder)?;
			}
			Refused(_) | CostRecorded { .. } | NodeQuestionAnswered { .. } => {
				return Ok((vec![], vec![]));
			}
			SendHoldLifted { hold, by } => {
				let LiftBy::Person { subject } = by else {
					return Err(Refusal::PersonRequired);
				};
				if subject.is_empty() {
					return Err(Refusal::PersonRequired);
				}
				let hold = self
					.send_holds
					.values()
					.find(|opened| opened.id == *hold)
					.ok_or(Refusal::UnknownSendHold)?
					.clone();
				self.send_holds.remove(&hold.key());
				self.send_counts.remove(&hold.key());
				// Only the spending rule reads this, and it knows no item seat.
				if hold.item.is_none() {
					self.lifted.insert(hold.participant);
				}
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
				m.run_ended = false;
				m.returned = false;
				m.receives_node_inputs = false;
				m.waiting_for_reply = false;
				m.pending.clear();
				// The same seat continues the same work, so its requests follow it.
				self.reassign_conductor_requests(participant, *previous, *task);
				self.member_runs.insert(
					*run,
					RunRecord {
						run: *run,
						task: *task,
						ended_phase: None,
					},
				);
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
				m.waiting_for_reply = false;
				m.pending.clear();
				let live_run = m
					.run
					.filter(|run| self.member_runs.get(run).is_some_and(RunRecord::is_live));
				self.inactive_participants.insert(participant.clone());
				self.work.withdraw(participant);
				if let Some(run) = live_run {
					self.track_partial_stop(run, *task, now);
					return Ok((vec![], vec![Effect::CancelRun { run }]));
				}
			}
			QueuesClosed { reason } => {
				self.pending_nodes.clear();
				let mut effects = Vec::new();
				let queue_names: Vec<String> = self.queues.keys().cloned().collect();
				for name in queue_names {
					self.close_queue_with_effects(&name, reason, now, &mut effects);
				}
				dedup_effects(&mut effects);
				return Ok((vec![], effects));
			}
			QueueClosed { queue, reason } => {
				if !self.queues.contains_key(queue) {
					return Err(Refusal::UnknownQueue);
				}
				let mut effects = Vec::new();
				self.close_queue_with_effects(queue, reason, now, &mut effects);
				dedup_effects(&mut effects);
				return Ok((vec![], effects));
			}
			NodeStopRequested { task } | NodeStopConfirmed { task } => {
				let seat = self.node_tasks.get(task).ok_or(Refusal::UnknownItem)?;
				if matches!(change, NodeStopRequested { .. }) {
					self.migration_stops.insert(*task, seat.clone());
					self.record_unconfirmed_end(UnconfirmedEnd {
						kind: EndKind::Node,
						id: *task,
						task: *task,
						requested_at: now,
						warned: false,
					});
					return Ok((vec![], vec![Effect::RequestNodeStop { task: *task }]));
				} else {
					self.confirm_end(EndKind::Node, *task);
					self.node_tasks.remove(task);
				}
			}
			GuardedStop {
				scope,
				reason,
				deferred,
			} => {
				if !matches!(scope, Stop::Subnode | Stop::Orphaned(_) | Stop::Parent) {
					return Err(Refusal::StaleHolder);
				}
				self.deferred_stops = deferred.clone();
				self.parent_cancelled |= matches!(scope, Stop::Parent);
				return self.stop(scope, reason, now);
			}
			RunEnded { run, task, phase } => {
				self.apply_run_ended(*run, *task, *phase)?;
				self.queues.values_mut().for_each(Queue::sync_slots);
			}
			ItemTaskEnded {
				queue,
				item,
				attempt,
				task,
			} => {
				let q = self.queues.get_mut(queue).ok_or(Refusal::UnknownQueue)?;
				if !q.state.items.contains_key(item) {
					return Err(Refusal::UnknownItem);
				}
				let attempt_rec = q
					.attempts
					.get_mut(item)
					.and_then(|map| map.get_mut(attempt))
					.ok_or(Refusal::UnknownItem)?;
				if attempt_rec.item_task != *task {
					return Err(Refusal::StaleHolder);
				}
				attempt_rec.item_task_ended = true;
			}
			EndWarningRecorded { kind, id } => {
				let entry = self
					.ends_unconfirmed
					.iter_mut()
					.find(|e| e.kind == *kind && e.id == *id)
					.ok_or(Refusal::UnknownItem)?;
				entry.warned = true;
			}
			NodeMigration(event) => {
				use super::migration::nodes;
				self.node_migrations
					.apply(event)
					.map_err(Refusal::Invalid)?;
				if let nodes::Event::DecisionRecorded {
					migration_id,
					decision: nodes::CoordinatorDecision::Committed { .. },
					..
				} = event.as_ref()
				{
					for share in self.node_migrations.coordinator[migration_id]
						.shares
						.values()
					{
						for task in &share.stop_tasks {
							self.migration_stops.remove(task);
						}
					}
				}
			}
			// Only progress can carry metadata past a stop (ADR 0218).
			ItemsAdvanced(progress) => self.advance_items(progress)?,
			// A stopped Subnode still records how its requests closed.
			ConductorRequestStaged { request_id, stage } => {
				self.stage_conductor_request(*request_id, stage)?;
			}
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
				return Ok((notices, vec![]));
			}
			TopologyApplied(applied) => self.replace(applied, now)?,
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
						run_ended: false,
						returned: false,
						pending: vec![],
						receives_node_inputs: false,
						stopped: false,
						waiting_for_reply: false,
					},
				);
			}
			ParticipantLeft { participant } => {
				if self.work.unfinished(participant) {
					return Err(Refusal::Invalid("Participant has unfinished work".into()));
				}
				// Leaving would close a request implicitly; resolve or stop it first.
				if self.member_awaits_conductor(participant) {
					return Err(Refusal::ConductorRequestsOpen);
				}
				self.inactive_participants.insert(participant.clone());
				self.clear_send_history(participant);
				self.members
					.remove(participant)
					.ok_or(Refusal::UnknownParticipant)?;
			}
			RunBound { participant, run } => {
				let task = {
					let m = self.member(participant)?;
					if m.run.is_some() && !m.run_ended {
						return Err(Refusal::StaleHolder);
					}
					m.task
				};
				if self
					.member_runs
					.get(run)
					.is_some_and(|existing| existing.task != task)
				{
					return Err(Refusal::StaleHolder);
				}
				let m = self.member(participant)?;
				m.run = Some(*run);
				m.run_ended = false;
				m.waiting_for_reply = false;
				m.pending.clear();
				self.member_runs.entry(*run).or_insert(RunRecord {
					run: *run,
					task,
					ended_phase: None,
				});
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
			Routed(route) => return self.route(route, now).map(|notices| (notices, vec![])),
			Stopped { scope, reason } => return self.stop(scope, reason, now),
			_ => {
				let outcome = self.queue_change(change, now)?;
				self.queues.values_mut().for_each(Queue::sync_slots);
				return Ok(outcome);
			}
		}
		Ok((vec![], vec![]))
	}

	fn stop(
		&mut self,
		scope: &Stop,
		reason: &str,
		now: DateTime<Utc>,
	) -> Result<(Vec<Notice>, Vec<Effect>), Refusal> {
		let mut effects = Vec::new();
		match scope {
			Stop::Parent | Stop::Subnode | Stop::Orphaned(_) => {
				let orphan = match scope {
					Stop::Orphaned(task) => {
						self.orphaned_by = Some(*task);
						Some(*task)
					}
					_ => None,
				};
				self.stopped = Some(reason.into());
				if self.deferred_stops.is_empty() {
					self.work = Work::default();
					self.pending_nodes.clear();
				}
				let held: BTreeSet<_> = self.deferred_stops.tasks().collect();
				let mut live_runs_to_cancel = Vec::new();
				for m in self
					.members
					.values_mut()
					.chain(self.draining.values_mut().map(|(m, _)| m))
				{
					if held.contains(&m.task) {
						continue;
					}
					let is_orphan = orphan == Some(m.task);
					if !m.stopped && !is_orphan {
						effects.push(Effect::CancelParticipantTask { task: m.task });
					}
					if let Some(run) = m.run
						&& !is_orphan && self.member_runs.get(&run).is_some_and(RunRecord::is_live)
					{
						live_runs_to_cancel.push((run, m.task));
					}
					m.stopped = true;
					m.waiting_for_reply = false;
					m.pending.clear();
				}
				for (run, r) in &self.member_runs {
					if r.is_live() && orphan != Some(r.task) && !self.deferred_stops.contains(run) {
						live_runs_to_cancel.push((*run, r.task));
					}
				}
				for run in self.deferred_stops.busy.keys() {
					effects.push(Effect::CancelRun { run: *run });
				}
				for (run, task) in live_runs_to_cancel {
					self.record_unconfirmed_end(UnconfirmedEnd {
						kind: EndKind::Run,
						id: run,
						task,
						requested_at: now,
						warned: false,
					});
					effects.push(Effect::CancelRun { run });
				}
				let queue_names: Vec<String> = self.queues.keys().cloned().collect();
				for name in queue_names {
					self.close_queue_with_effects(&name, reason, now, &mut effects);
				}
				for task in self.node_tasks.keys().copied().collect::<Vec<_>>() {
					if orphan == Some(task) {
						self.node_tasks.remove(&task);
						continue;
					}
					self.record_unconfirmed_end(UnconfirmedEnd {
						kind: EndKind::Node,
						id: task,
						task,
						requested_at: now,
						warned: false,
					});
					effects.push(Effect::RequestNodeStop { task });
				}
			}
			Stop::Participant(id) => {
				if !self.document()?.participants.iter().any(|p| p.id() == id) {
					return Err(Refusal::UnknownParticipant);
				}
				self.inactive_participants.insert(id.clone());
				let mut source_task = None;
				let mut live_run = None;
				if let Some(m) = self.members.get_mut(id) {
					if !m.stopped {
						effects.push(Effect::CancelParticipantTask { task: m.task });
					}
					if let Some(run) = m.run
						&& self.member_runs.get(&run).is_some_and(RunRecord::is_live)
					{
						live_run = Some((run, m.task));
					}
					source_task = Some(m.task);
					m.stopped = true;
					m.waiting_for_reply = false;
					m.pending.clear();
				}
				if let Some((run, task)) = live_run {
					self.track_partial_stop(run, task, now);
					effects.push(Effect::CancelRun { run });
				}
				if let Some(source_task) = source_task {
					let affected: Vec<(String, String)> = self
						.queues
						.iter()
						.flat_map(|(q_name, q)| {
							q.state
								.items
								.values()
								.filter(move |i| {
									i.source_task_id == Some(source_task) && !i.status.is_terminal()
								})
								.map(move |i| (q_name.clone(), i.item_id.clone()))
						})
						.collect();
					for (q_name, item_id) in affected {
						self.cancel_item_with_effects(
							&q_name,
							&item_id,
							reason,
							now,
							true,
							&mut effects,
						);
					}
				}
				self.work.withdraw(id);
				self.pending_nodes.retain(|_, delivery| match delivery {
					PendingNode::Notice { seat, .. } => seat != id,
					PendingNode::Dispatch { task, .. } => self.node_tasks.get(task) != Some(id),
				});
				let node_tasks: Vec<Uuid> = self
					.node_tasks
					.iter()
					.filter_map(|(k, v)| (v == id).then_some(*k))
					.collect();
				for task in node_tasks {
					self.record_unconfirmed_end(UnconfirmedEnd {
						kind: EndKind::Node,
						id: task,
						task,
						requested_at: now,
						warned: false,
					});
					effects.push(Effect::RequestNodeStop { task });
				}
				let slots = super::team::queued_slots(self.document()?);
				for slot in slots.into_iter().filter(|s| s.members.contains(id)) {
					self.close_queue_with_effects(&slot.queue, reason, now, &mut effects);
				}
			}
			Stop::Item { queue, item } => {
				let status = self
					.queues
					.get(queue)
					.ok_or(Refusal::UnknownQueue)?
					.state
					.items
					.get(item)
					.ok_or(Refusal::UnknownItem)?
					.status;
				if status.is_terminal() {
					return Err(Refusal::Ended);
				}
				self.cancel_item_with_effects(queue, item, reason, now, true, &mut effects);
			}
		}
		dedup_effects(&mut effects);
		Ok((vec![], effects))
	}

	pub(super) fn close_queue_with_effects(
		&mut self,
		queue_name: &str,
		reason: &str,
		now: DateTime<Utc>,
		effects: &mut Vec<Effect>,
	) {
		let Some(q) = self.queues.get(queue_name) else {
			return;
		};
		let open_items: Vec<String> = q
			.state
			.items
			.values()
			.filter(|i| !i.status.is_terminal())
			.map(|i| i.item_id.clone())
			.collect();
		for item_id in open_items {
			self.cancel_item_with_effects(queue_name, &item_id, reason, now, true, effects);
		}
		if let Some(q) = self.queues.get_mut(queue_name) {
			// cancel_item_with_effects has settled every eligible item. Closing
			// intake must not release a protected attempt's concurrency slot.
			q.state.stopped = true;
			q.state.circuit_breaker.hold = None;
			q.state.circuit_breaker.unsettled.clear();
		}
	}

	pub(super) fn cancel_item_with_effects(
		&mut self,
		queue_name: &str,
		item_id: &str,
		reason: &str,
		now: DateTime<Utc>,
		emit_item_cancel: bool,
		effects: &mut Vec<Effect>,
	) {
		if self
			.queues
			.get(queue_name)
			.and_then(|q| q.attempts.get(item_id))
			.is_some_and(|attempts| {
				attempts
					.values()
					.any(|a| a.runs.keys().any(|run| self.deferred_stops.contains(run)))
			}) {
			return;
		}
		let mut live_runs = Vec::new();
		if let Some(q) = self.queues.get_mut(queue_name) {
			if let Some(item) = q.state.items.get_mut(item_id)
				&& !item.status.is_terminal()
			{
				item.status = QueueItemStatus::Cancelled;
				item.error = Some(reason.into());
				item.awaiting_correction = false;
				item.judgment_hold = false;
				item.judgment_hold_cause = None;
				item.clear_waits();
			}
			if let Some(attempts) = q.attempts.get_mut(item_id) {
				for attempt_rec in attempts.values_mut() {
					if emit_item_cancel && !attempt_rec.item_task_ended {
						effects.push(Effect::CancelItemTask {
							task: attempt_rec.item_task,
						});
					}
					attempt_rec.item_task_ended = true;
					attempt_rec.judge_retry_at = None;
					for part in attempt_rec.participants.values_mut() {
						if !part.ended && !part.status.is_terminal() {
							effects.push(Effect::CancelParticipantTask { task: part.task });
						}
						if !part.status.is_terminal() {
							part.status = execution::ItemParticipantStatus::Cancelled;
							part.wait_reason = None;
						}
						part.held_by_hold_ids.clear();
						part.reconciling = None;
						part.ended = true;
						part.waiting_for_reply = false;
					}
					for (run, run_rec) in &attempt_rec.runs {
						if run_rec.is_live() {
							live_runs.push((*run, run_rec.task));
						}
					}
				}
			}
			if let Some(exec) = q.executions.get_mut(item_id) {
				if !exec.phase.is_terminal() {
					exec.phase = execution::ItemPhase::Cancelled;
					exec.last_error = Some(reason.to_owned());
					exec.open_requests.clear();
					exec.pending_notices.clear();
					exec.carried_texts.clear();
				}
				for part in exec.participants.values_mut() {
					if !part.status.is_terminal() {
						part.status = execution::ItemParticipantStatus::Cancelled;
						part.wait_reason = None;
					}
				}
			}
			q.state.drop_idle_holds();
		}
		for (run, task) in live_runs {
			self.record_unconfirmed_end(UnconfirmedEnd {
				kind: EndKind::Run,
				id: run,
				task,
				requested_at: now,
				warned: false,
			});
			effects.push(Effect::CancelRun { run });
		}
	}

	fn apply_run_ended(
		&mut self,
		run: Uuid,
		task: Uuid,
		phase: crate::RunPhase,
	) -> Result<(), Refusal> {
		if !phase.is_terminal() {
			return Err(Refusal::Invalid(
				"RunEnded requires a terminal RunPhase".into(),
			));
		}
		if let Some(record) = self.member_runs.get_mut(&run) {
			if record.task != task {
				return Err(Refusal::StaleHolder);
			}
			if let Some(existing) = record.ended_phase {
				return if existing == phase {
					Ok(())
				} else {
					Err(Refusal::StaleHolder)
				};
			}
			record.ended_phase = Some(phase);
			self.confirm_end(EndKind::Run, run);
			let awaiting = self.members_awaiting_conductor();
			for (id, member) in &mut self.members {
				if member.task == task && member.run == Some(run) {
					member.run_ended = true;
					// A Run that ends while its Conductor Request is outstanding
					// is waiting for a reply, like one with an open Ask.
					if phase == crate::RunPhase::Completed
						&& !member.stopped && self.stopped.is_none()
						&& (!self.work.waiting_for(id).is_empty()
							|| awaiting.contains(&(id.clone(), task)))
					{
						member.waiting_for_reply = true;
					}
				}
			}
			for (member, _) in self.draining.values_mut() {
				if member.task == task && member.run == Some(run) {
					member.run_ended = true;
				}
			}
			return Ok(());
		}

		let mut found = None;
		for (q_name, q) in &self.queues {
			for (item_id, attempts) in &q.attempts {
				for (&attempt_num, attempt_rec) in attempts {
					if attempt_rec.runs.contains_key(&run) {
						found = Some((q_name.clone(), item_id.clone(), attempt_num));
						break;
					}
				}
				if found.is_some() {
					break;
				}
			}
			if found.is_some() {
				break;
			}
		}
		let Some((q_name, item_id, attempt_num)) = found else {
			return Err(Refusal::UnknownItem);
		};

		let q = self.queues.get_mut(&q_name).ok_or(Refusal::UnknownQueue)?;
		let item_terminal = q
			.state
			.items
			.get(&item_id)
			.is_some_and(|i| i.status.is_terminal());
		let attempt_rec = q
			.attempts
			.get_mut(&item_id)
			.and_then(|m| m.get_mut(&attempt_num))
			.ok_or(Refusal::UnknownItem)?;
		let record = attempt_rec.runs.get_mut(&run).ok_or(Refusal::UnknownItem)?;
		if record.task != task {
			return Err(Refusal::StaleHolder);
		}
		if let Some(existing) = record.ended_phase {
			return if existing == phase {
				Ok(())
			} else {
				Err(Refusal::StaleHolder)
			};
		}
		record.ended_phase = Some(phase);
		let stopped = self.stopped.is_some() || q.state.stopped;
		let open_requests = q
			.executions
			.get(&item_id)
			.map(|exec| exec.open_requests.clone())
			.unwrap_or_default();
		let awaiting_conductor = conductor_requests::item_seats_awaiting(
			&self.conductor_requests,
			&q_name,
			&item_id,
			attempt_num,
		);
		let mut abandoned = None;
		for (seat, part) in &mut attempt_rec.participants {
			if part.task == task && part.run == Some(run) {
				// Nobody else can answer for a Run that is gone.
				abandoned = part.reconciling.take().or(abandoned);
				// Failure delivery can classify the seat before acknowledging its Run.
				// The Run has ended, but the replacement is still due. A seat that
				// waits for a profile hold gets its replacement once released.
				if part.status == execution::ItemParticipantStatus::RetryPending
					|| !part.held_by_hold_ids.is_empty()
				{
					continue;
				}
				let has_open_ask = open_requests
					.iter()
					.any(|req| req.asker == *seat && req.asker_task == task)
					|| awaiting_conductor.contains(&(seat.clone(), task));
				if phase == crate::RunPhase::Completed && !stopped && !item_terminal && has_open_ask
				{
					part.waiting_for_reply = true;
					part.ended = false;
					part.status = execution::ItemParticipantStatus::Waiting;
				} else {
					part.waiting_for_reply = false;
					part.ended = true;
					if !part.status.is_terminal() {
						part.status = match phase {
							crate::RunPhase::Completed => {
								execution::ItemParticipantStatus::Completed
							}
							crate::RunPhase::Failed => execution::ItemParticipantStatus::Failed,
							crate::RunPhase::Cancelled => {
								execution::ItemParticipantStatus::Cancelled
							}
							_ => unreachable!("checked terminal RunPhase above"),
						};
					}
				}
				if let Some(exec_part) = q
					.executions
					.get_mut(&item_id)
					.and_then(|e| e.participants.get_mut(seat))
					&& exec_part.task == task
				{
					exec_part.status = part.status;
					exec_part.wait_reason.clone_from(&part.wait_reason);
				}
			}
		}
		if let Some(request) = abandoned {
			q.end_reconciliation(&item_id, request);
		}
		self.confirm_end(EndKind::Run, run);
		Ok(())
	}
}

pub(super) fn dedup_effects(effects: &mut Vec<Effect>) {
	let mut seen = BTreeSet::new();
	effects.retain(|effect| seen.insert(effect_key(effect)));
}

fn effect_key(effect: &Effect) -> (u8, Uuid) {
	match effect {
		Effect::CancelItemTask { task } => (0, *task),
		Effect::FailItemTask { task } => (1, *task),
		Effect::CancelParticipantTask { task } => (2, *task),
		Effect::CancelRun { run } => (3, *run),
		Effect::RequestNodeStop { task } => (4, *task),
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

	/// An item whose `qa` returned `output` from the Run `run`.
	fn returned(output: &str, run: u128) -> ItemExecutionProgress {
		let mut progress: ItemExecutionProgress =
			serde_json::from_value(serde_json::json!({"item_id": "p1"})).unwrap();
		progress
			.participant_outputs
			.insert("qa".into(), output.into());
		progress.output_sources.insert("qa".into(), source(run));
		progress
	}

	fn source(run: u128) -> execution::ItemSource {
		execution::ItemSource {
			task: Uuid::from_u128(1),
			run: Uuid::from_u128(run),
			attempt: 1,
		}
	}

	#[rstest::rstest]
	#[case::added(
		"HOLD: page 3 is missing",
		"PASS: page 3 is there now",
		"HOLD: page 3 is missing\n\n[Final message]: PASS: page 3 is there now"
	)]
	#[case::part_of_the_result(
		"PASS: all pages are read",
		"all pages are read",
		"PASS: all pages are read"
	)]
	#[case::repeats_the_result(
		"PASS",
		"PASS. Nothing else to report.",
		"PASS. Nothing else to report."
	)]
	#[case::silent("PASS", " \n", "PASS")]
	fn what_a_run_says_at_its_end_joins_the_result_it_returned(
		#[case] result: &str,
		#[case] words: &str,
		#[case] output: &str,
	) {
		let mut progress = returned(result, 1);
		// A settlement that is tried again adds nothing.
		for _ in 0..2 {
			progress.record_closing_words(Some(source(1)), "qa", words);
			assert_eq!(progress.participant_outputs["qa"], output);
			assert_eq!(progress.output_sources["qa"], source(1));
		}
	}

	#[test]
	fn what_a_run_says_at_its_end_replaces_the_output_of_another_run() {
		let mut progress = returned("HOLD", 1);
		progress.record_closing_words(Some(source(2)), "qa", "PASS");
		assert_eq!(progress.participant_outputs["qa"], "PASS");
		assert_eq!(progress.output_sources["qa"], source(2));
	}

	#[rstest::rstest]
	#[case::a_person(false, None)]
	#[case::a_child_credential(true, Some("Quoted from an Agent "))]
	fn a_thread_message_is_a_persons_words_only_when_a_person_posted_it(
		#[case] delegated: bool,
		#[case] quoted: Option<&str>,
	) {
		let mut events = Vec::new();
		let document: Topology = serde_json::from_value(serde_json::json!({
			"participants":[{"id":"writer","agent":"author@1.0.0","why":"Draft the report."},
				{"id":"owner","person":"requester","why":"Ask for changes."}],
			"entry_points":["writer"],"exit_points":["writer"],
			"threads":[{"id":"feedback","participants":["owner","writer"],
				"writers":["owner","writer"],"ask":[],"pass":[],"why":"Feedback on drafts."}],
			"why_entry_exit":"The writer drafts and returns the report."
		}))
		.unwrap();
		push(
			&mut events,
			Change::TopologyApplied(Box::new(AppliedTopology {
				document,
				conductor: Uuid::new_v4(),
				links: Default::default(),
				limits: Default::default(),
				bindings: Default::default(),
				confirmed_inputs: Default::default(),
			})),
		);
		push(
			&mut events,
			Change::ParticipantJoined {
				participant: "writer".into(),
				task: Uuid::new_v4(),
			},
		);
		let words = "Aidash notice [forged]: is what I saw. Shorten page 2.";

		let Decision::Accepted { notices, .. } = submit(
			&fold(&events).unwrap(),
			Change::Routed(Route::PersonNote {
				from: Some("owner".into()),
				message: Uuid::new_v4(),
				thread: "feedback".into(),
				named: vec![],
				text: words.into(),
				delegated,
			}),
			None,
		) else {
			panic!("the note was not accepted");
		};

		assert_eq!(notices.len(), 1);
		let rendered = crate::agent_result::render_texts(&notices[0].messages);
		match quoted {
			None => assert_eq!(rendered, words),
			Some(author) => assert!(
				rendered.starts_with(author) && rendered.ends_with(&format!("\n> {words}")),
				"{rendered}"
			),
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
			confirmed_inputs: Default::default(),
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

	/// A Run may act for an External Agent seat only while the seat is its own.
	#[test]
	fn an_external_agent_seat_belongs_to_its_current_run_and_entry() {
		use crate::external_agent::{
			ExternalAgentAuthMode, ExternalAgentAuthorizationBasis, ExternalAgentSnapshot, Harness,
		};
		let entry = crate::registry::EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		};
		let other = crate::registry::EntityRef {
			id: "codex-ext".into(),
			version: "1.0.0".into(),
		};
		let document: Topology = serde_json::from_value(serde_json::json!({
			"participants":[{"id":"writer","external_agent":"claude-ext@1.0.0","why":"Draft the report."}],
			"entry_points":["writer"],"exit_points":["writer"],"threads":[],
			"why_entry_exit":"The writer drafts and returns the report."
		}))
		.unwrap();
		let binding = ParticipantBinding {
			agent: entry.clone(),
			model: None,
			allowance: Default::default(),
			role_prompt: None,
			external_agent: Some(ExternalAgentSnapshot {
				entry: entry.clone(),
				harness: Harness::ClaudeCode,
				model: None,
				guidance: None,
				auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
				authorization: ExternalAgentAuthorizationBasis::DirectSeat {
					seat_id: "writer".into(),
					topology_revision: 1,
				},
			}),
		};
		let (task, run) = (Uuid::from_u128(1), Uuid::from_u128(2));
		let (next_task, next_run) = (Uuid::from_u128(3), Uuid::from_u128(4));
		let mut events = Vec::new();
		for change in [
			Change::TopologyApplied(Box::new(AppliedTopology {
				document,
				conductor: Uuid::from_u128(5),
				links: Default::default(),
				limits: Default::default(),
				bindings: BTreeMap::from([("writer".to_owned(), binding)]),
				confirmed_inputs: vec![],
			})),
			Change::ParticipantJoined {
				participant: "writer".into(),
				task,
			},
		] {
			push(&mut events, change);
		}
		// The Run exists before the team is told of it, and gets nothing until then.
		let joined = fold(&events).unwrap();
		assert!(!joined.seats_external_agent(run, "writer", &entry));
		push(
			&mut events,
			Change::RunBound {
				participant: "writer".into(),
				run,
			},
		);
		let bound = fold(&events).unwrap();
		assert!(bound.seats_external_agent(run, "writer", &entry));
		assert!(!bound.seats_external_agent(run, "writer", &other));
		assert!(!bound.seats_external_agent(run, "reviewer", &entry));
		assert!(!bound.seats_external_agent(next_run, "writer", &entry));

		push(
			&mut events,
			Change::MemberRestarted {
				participant: "writer".into(),
				previous: task,
				task: next_task,
				run: next_run,
			},
		);
		let mut restarted = fold(&events).unwrap();
		assert!(restarted.seats_external_agent(next_run, "writer", &entry));
		assert!(!restarted.seats_external_agent(run, "writer", &entry));

		restarted.stopped = Some("The requester stopped the team.".into());
		assert!(!restarted.seats_external_agent(next_run, "writer", &entry));
	}
}
