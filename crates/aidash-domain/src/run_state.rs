//! Current execution format. Only the storage codec handles unvalidated JSON.
use super::{Run, RunPhase};
use crate::{
	Error, Result,
	media::ModelMedia,
	provider::{ModelResponse, ToolCall},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
mod capability;
mod causes;
pub use causes::{
	ACCOUNT_SUSPENDED, CurrentWait, IDENTITY_STATUS_UNAVAILABLE, RunCauses, TerminalCause,
	TerminalKind, TransientError, UnrecordedCall, WaitKind,
};
pub mod contracts;
pub use contracts::{
	ActivationTrigger, AutoRecovery, EndingState, ExecutionLifecycle, HandoffBlock, HandoffContext,
	HandoffReadiness, InputAdmission, InputDeferral, InputRefusal, ProgressContext,
	ProgressContract, SchedulingContract, SettlementContract, TerminalOutcome,
	failure_delivery_immediate,
};
pub mod host_retry;
pub mod machine;
pub use machine::{
	CardHandoffRequest, ControlEffect, EventPayload, InferenceCloseEffect, InterventionEffect,
	LeaseEffect, OutageWaitRequest, RetryKind, RunEffects, RunEvent, RunEventKind, RunSlot,
	RunTransition, StepObservation, TaskWaitCause, TaskWaitEntry, keep_safety_stop, next,
};
mod placement;
pub use placement::PlacementWait;
mod reads;
mod row;
mod summary;
#[cfg(test)]
mod tests;
mod wake;
pub use capability::{LeaseWait, PersistedCapability, StateRequirements};
pub use reads::RunReadsBlock;
pub use row::{RawRun, ResumeUpdate, ResumeWait, RunInspection, RunMetadata};
pub use summary::RunSummary;
pub use wake::{WakeKind, WakeSchedule, wake_schedule};

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionCallState {
	#[serde(default)]
	pub cause: Option<crate::agent_plugin::ConnectionCause>,
	#[serde(default)]
	pub resolved: bool,
	pub attempt: u32,
	pub waited_millis: u64,
	pub refused: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionRefusal {
	pub cause: crate::agent_plugin::ConnectionCause,
	pub tool: String,
	pub scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionWait {
	pub request_id: Uuid,
	pub resource: String,
	pub started_at: DateTime<Utc>,
	pub answer_by: DateTime<Utc>,
	/// The builtin's result is recorded only once the person answers.
	pub call: Option<ToolCall>,
	pub key: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, schemars::JsonSchema)]

pub struct StateVersion(u32);
impl Default for StateVersion {
	fn default() -> Self {
		Self(1)
	}
}
impl<'de> Deserialize<'de> for StateVersion {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
		match u32::deserialize(d)? {
			1 => Ok(Self(1)),
			_ => Err(serde::de::Error::custom("unsupported run state version")),
		}
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadyState {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThinkingState {
	// The aliases decode `pending` saved before the Workspace became the
	// Thread (#1008); nothing rewrote stored Runs.
	#[serde(alias = "force_workspace_read_compaction")]
	pub force_thread_read_compaction: bool,
	#[serde(alias = "deferred_workspace_read")]
	pub deferred_thread_read: Option<Box<DeferredRead>>,
	pub deferred_skill_read: Option<Box<DeferredRead>>,
	#[serde(alias = "deferred_workspace_observation")]
	pub deferred_thread_observation: Option<Box<DeferredRead>>,
	pub selected_media: Vec<ModelMedia>,
	pub media_intake_through_seq: Option<i64>,
	pub deferred_run_message_reads: Vec<Uuid>,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeferredRead {
	pub message: String,
	pub call: ToolCall,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadPlan {
	pub step: i32,
	pub cursor: usize,
	pub call: ToolCall,
	#[serde(deserialize_with = "super::required_json")]
	pub result: Value,
}
/// The answer a Run executing for another Node received from that Node's
/// human request, for the exact call it was asked about.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeApproval {
	pub key: String,
	pub call: ToolCall,
	pub approved: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCallState {
	/// When the call at the cursor first waited, so its result can say how long it did.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub waiting_since: Option<DateTime<Utc>>,
	/// A woken wait's result, awaiting delivery at this cursor.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_result: Option<Value>,
	/// Authentication refusals are known not to have executed. A new attempt gets a new journal key.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub connection: Option<ConnectionCallState>,
	pub response: ModelResponse,
	pub response_epoch: i64,
	pub cursor: usize,
	pub included_input_seq: i64,
	pub request_window: usize,
	pub request_tokens: usize,
	pub finalizing: bool,
	/// The Unassigned Tasks this completion abandons. Saved with `finalizing`
	/// because the outcome is chosen by then: a cancel settles exactly it (#772).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub abandoning: Vec<crate::unassigned::UnassignedTask>,
	pub media_inferred_seq_before_response: i64,
	pub observed_input_seq_before_response: i64,
	/// First delivery in this response. Anchored selections replay from history after a correction.
	pub inferred_selected_media: Vec<ModelMedia>,
	pub deferred_selected_media: Vec<ModelMedia>,
	pub selected_media: Vec<ModelMedia>,
	pub deferred_human_media: bool,
	pub media_inferred_through_seq: Option<i64>,
	pub media_intake_through_seq: i64,
	pub required_run_message_reads: Vec<Uuid>,
	pub references_read_at_inference: bool,
	pub run_message_catchup: bool,
	pub run_message_summary_end_seq: i64,
	pub run_message_summary_limit: usize,
	pub deferred_reads: ThinkingState,
	/// Saved as `workspace_read_plan` before #1008.
	#[serde(alias = "workspace_read_plan")]
	pub thread_read_plan: Option<ReadPlan>,
	pub skill_read_plan: Option<ReadPlan>,
	pub workspace_observation_plan: Option<ReadPlan>,
	/// Only a Run executing for another Node: Home's answer to the call at `cursor`.
	pub home_approval: Option<HomeApproval>,
	/// The capability approval the call at `cursor` waited for. The call runs
	/// again under it; `advance` clears it with the cursor.
	pub approval: Option<Uuid>,
	/// End of the admitted Tool Batch `[cursor, batch_end)`. Present only from
	/// batch admission until adoption, so a restart resumes exactly those calls.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub batch_end: Option<usize>,
	/// Progress of the logical MCP call at this cursor, never a tool result.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mcp: Option<crate::agent_plugin::interaction::CallCheckpoint>,
}
impl ToolCallState {
	/// Move to the call at `cursor`, leaving the approvals of earlier calls behind.
	pub fn advance(&mut self, cursor: usize) {
		self.wait_result = None;
		self.waiting_since = None;
		self.cursor = cursor;
		self.home_approval = None;
		self.approval = None;
		self.mcp = None;
		self.connection = None;
	}
	pub fn selected_media(&self) -> Vec<ModelMedia> {
		self.deferred_selected_media
			.iter()
			.chain(&self.selected_media)
			.cloned()
			.collect()
	}
	pub fn stale(
		&self,
		context: &mut crate::context::Context,
		observed: &mut i64,
	) -> ThinkingState {
		context.media_inferred_seq = self.media_inferred_seq_before_response;
		*observed = self.observed_input_seq_before_response;
		// A fresh read can select the same immutable bytes at a new history
		// position. Only the latest matching Tool read can still be pending.
		let latest_read = |selection: &ModelMedia| {
			context.history.iter().rev().find_map(|entry| {
				let crate::context::ContextEvent::Tool {
					media: Some(reference),
					..
				} = &entry.event
				else {
					return None;
				};
				reference
					.selection
					.same_source(selection)
					.then_some(entry.seq)
			})
		};
		// Only legacy deliveries without an anchor need explicit replay.
		let legacy = self
			.inferred_selected_media
			.iter()
			.filter(|item| latest_read(item).is_none());
		let pending = self
			.deferred_selected_media
			.iter()
			.chain(&self.selected_media)
			.filter(|item| {
				latest_read(item).is_none_or(|seq| {
					!context
						.media_replay
						.omitted
						.iter()
						.any(|(key, _)| key.seq == seq)
				})
			});
		let mut selected_media = Vec::new();
		for value in legacy.chain(pending) {
			if !selected_media.contains(value) {
				selected_media.push(value.clone());
			}
		}
		ThinkingState {
			selected_media,
			media_intake_through_seq: Some(self.media_intake_through_seq),
			deferred_run_message_reads: self.required_run_message_reads.clone(),
			..Default::default()
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(
	tag = "phase",
	content = "data",
	rename_all = "SCREAMING_SNAKE_CASE",
	deny_unknown_fields
)]
pub enum ResumeState {
	Ready(ReadyState),
	Thinking(ThinkingState),
	ToolCall(Box<ToolCallState>),
}
impl ResumeState {
	/// A tool may have been issued before a team notice was read. Neither
	/// form of team wait can move behind the Run's observed cursor.
	pub fn wait_input_cursor(&self, observed: i64, team_wait: bool) -> i64 {
		match self {
			Self::ToolCall(state) if team_wait => state.included_input_seq.max(observed),
			Self::ToolCall(state) => state.included_input_seq,
			_ => observed,
		}
	}
	pub fn into_state(self) -> RunState {
		match self {
			Self::Ready(s) => RunState::Ready(s),
			Self::Thinking(s) => RunState::Thinking(s),
			Self::ToolCall(s) => RunState::ToolCall(s),
		}
	}
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, schemars::JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureTarget {
	Failed,
	QueueLimit,
	Cancelled,
}
impl FailureTarget {
	pub fn reason(self) -> Option<&'static str> {
		match self {
			Self::QueueLimit => Some(crate::capabilities::sessions::QUEUE_LIMIT),
			Self::Failed | Self::Cancelled => None,
		}
	}

	pub fn task_status(self) -> super::TaskStatus {
		match self {
			Self::Failed | Self::QueueLimit => super::TaskStatus::Failed,
			Self::Cancelled => super::TaskStatus::Cancelled,
		}
	}
	pub fn into_state(self) -> RunState {
		match self {
			Self::Failed | Self::QueueLimit => RunState::Failed(TerminalState {}),
			Self::Cancelled => RunState::Cancelled(TerminalState {}),
		}
	}
}
/// Where the approval a Run waits for is decided.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalRef {
	/// A capability approval record on this Node (tool call, outbound).
	Capability { approval_id: Uuid },
	/// A Run executing for another Node asks that Node through a human request.
	Home {
		request_id: Uuid,
		key: String,
		call: ToolCall,
		expires_at: DateTime<Utc>,
	},
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum WaitingState {
	/// A service is unavailable; the same step will be retried after waking.
	Outage {
		service: String,
		started_at: DateTime<Utc>,
		wake_at: DateTime<Utc>,
		cadence: OutageCadence,
		/// What the dependency reported, including the asked owner when one was.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		cause: Option<String>,
		/// The manager or operator the representative asked for help.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		asked: Option<String>,
		/// The shared dependency outage row (`dependency_outages.id`) when coordinated.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		outage_id: Option<String>,
		resume: ResumeState,
	},
	/// A Run waits in `task_wait` for its Tasks, input, or a ceiling (#1008).
	/// Saved with the reason `workspace` before #1008.
	#[serde(alias = "workspace")]
	TaskWait {
		wake_at: DateTime<Utc>,
		cursor: i64,
		resume: ResumeState,
	},
	/// An accepted command is rechecked when it settles or its ceiling arrives.
	Operation {
		operation_id: Uuid,
		wake_at: DateTime<Utc>,
		resume: Box<ToolCallState>,
	},
	/// The original exchange is complete. A reset time or newer input lets
	/// the Run consider what to do with its receipt.
	ExternalAgentAllowance {
		resets_at: Option<DateTime<Utc>>,
		resume: Box<ToolCallState>,
	},
	/// The turn in `resume` was proven never sent and waits for a hold the
	/// Profile Coordinator owns (ADR 0252 §6). No timer ends it: the Run wakes
	/// when its own subscription to this hold generation is resolved.
	ProfileHold {
		hold_id: Uuid,
		hold_generation: u64,
		hold: crate::external_agent::ProfileHoldKind,
		resume: Box<ToolCallState>,
	},
	Dependencies {
		wake_at: DateTime<Utc>,
		resume: ReadyState,
	},
	Timer {
		wake_at: DateTime<Utc>,
		resume: ResumeState,
	},
	Human {
		request_id: Uuid,
		/// When the Run continues without an answer: a model's question of a
		/// person who set an Answer Deadline. Every other request waits for
		/// its answer.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		answer_by: Option<DateTime<Utc>>,
		resume: ResumeState,
	},
	/// Waiting for an approval of the call at `resume`'s cursor, which then runs.
	Approval {
		approval: ApprovalRef,
		resume: Box<ToolCallState>,
	},
	Reconciliation {
		request_id: Uuid,
		key: String,
		resume: Box<ToolCallState>,
	},
	/// Waiting for the Card Writer to settle held Card work and end the Run
	/// (ADR 0222, ADR 0227 §1). Preserves `resume` so handback restores execution.
	Settle {
		request_id: Uuid,
		resume: ResumeState,
	},
	/// Waiting for an authorized person's Completion Review decision before
	/// committing the Fold into Space Base and publishing Drive deliverables
	/// (ADR 0271). Never auto-approved or expired by Answer Deadlines.
	CompletionReview {
		review_id: Uuid,
		resume: ResumeState,
	},
	FailureDelivery {
		target: FailureTarget,
		wake_at: DateTime<Utc>,
		last_delivery_error: Option<String>,
	},
}
impl WaitingState {
	/// Whether entering this wait ends the Agent's Stint (#1009, ADR 0141): the
	/// Agent cannot move the Task forward itself, so it sleeps until a person,
	/// an outside result, a child Task, a command, its own timer or a service
	/// that answers again (an Outage Wait) wakes it. A wait for a failure to be
	/// delivered is the worker's own retry and keeps the Stint open. The database records Stints from the same rule.
	pub fn ends_stint(&self) -> bool {
		!matches!(self, Self::FailureDelivery { .. } | Self::Settle { .. })
	}

	/// The persisted name of this wait, which a Stint records as why it ended.
	pub fn reason(&self) -> &'static str {
		match self {
			Self::Outage { .. } => "outage",
			Self::TaskWait { .. } => "task_wait",
			Self::Operation { .. } => "operation",
			Self::ExternalAgentAllowance { .. } => "external_agent_allowance",
			Self::ProfileHold { .. } => "profile_hold",
			Self::Dependencies { .. } => "dependencies",
			Self::Timer { .. } => "timer",
			Self::Human { .. } => "human",
			Self::Approval { .. } => "approval",
			Self::Reconciliation { .. } => "reconciliation",
			Self::Settle { .. } => "settle",
			Self::CompletionReview { .. } => "completion_review",
			Self::FailureDelivery { .. } => "failure_delivery",
		}
	}

	/// What a Run in this wait goes on with when the Card Writer hands its end
	/// back (ADR 0227 §1). A worker ends an External Agent seat straight from the
	/// wait that woke it (ADR 0252), so the row still holds that wait.
	///
	/// The saved turn is enough for every one of them: the seat finds its
	/// Operation again, and with it the same hold or the same reconciliation
	/// request, which keeps the person's answer.
	fn before_settle(self) -> Result<ResumeState> {
		match self {
			Self::Outage { resume, .. }
			| Self::TaskWait { resume, .. }
			| Self::Timer { resume, .. }
			| Self::Human { resume, .. }
			| Self::CompletionReview { resume, .. } => Ok(resume),
			Self::Dependencies { resume, .. } => Ok(ResumeState::Ready(resume)),
			Self::Operation { resume, .. }
			| Self::ExternalAgentAllowance { resume, .. }
			| Self::ProfileHold { resume, .. }
			| Self::Reconciliation { resume, .. } => Ok(ResumeState::ToolCall(resume)),
			// A call that waits for approval has not ended, and the last two are
			// ends already.
			Self::Approval { .. } | Self::Settle { .. } | Self::FailureDelivery { .. } => {
				Err(Error::Invalid(format!(
					"a Run in the {} wait cannot enter Settle Wait",
					self.reason()
				)))
			}
		}
	}

	pub fn settle_request_id(&self) -> Option<Uuid> {
		match self {
			Self::Settle { request_id, .. } => Some(*request_id),
			_ => None,
		}
	}

	pub fn deadline(&self) -> Option<DateTime<Utc>> {
		match self {
			Self::Outage { wake_at, .. }
			| Self::TaskWait { wake_at, .. }
			| Self::Operation { wake_at, .. }
			| Self::Dependencies { wake_at, .. }
			| Self::Timer { wake_at, .. }
			| Self::FailureDelivery { wake_at, .. } => Some(*wake_at),
			Self::ExternalAgentAllowance { resets_at, .. } => *resets_at,
			Self::Human { answer_by, .. } => *answer_by,
			Self::Approval {
				approval: ApprovalRef::Home { expires_at, .. },
				..
			} => Some(*expires_at),
			_ => None,
		}
	}
	pub fn request_id(&self) -> Option<Uuid> {
		match self {
			Self::Human { request_id, .. }
			| Self::Approval {
				approval: ApprovalRef::Home { request_id, .. },
				..
			}
			| Self::Reconciliation { request_id, .. } => Some(*request_id),
			_ => None,
		}
	}
}
/// Dashboard service name for semantic context Outage Waits.
pub const SEMANTIC_CONTEXT_OUTAGE: &str = "Semantic context";

/// How long an Outage Wait lasts before it becomes a pause only a person can
/// lift (ADR 0129).
pub const OUTAGE_BOUND: chrono::Duration = chrono::Duration::hours(24);

/// Retry interval for an external service or a plan allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutageCadence {
	Service,
	PlanAllowance,
	/// A Budget at its Hard Limit set to sleep (#1012): rechecked every hour
	/// until the window resets or a person raises the limit, with no deadline.
	Budget,
}

impl OutageCadence {
	/// Map a shared dependency kind and outage reason to its ADR 0184 cadence.
	pub fn for_dependency(_kind: &str, reason: &str) -> Self {
		if reason == "plan_allowance" {
			Self::PlanAllowance
		} else {
			Self::Service
		}
	}

	/// Base safety-net interval in seconds for this cadence and dependency kind.
	pub fn safety_net_seconds(self, service: &str) -> i64 {
		match self {
			Self::PlanAllowance | Self::Budget => 3600,
			Self::Service if matches!(service, "Execution Pod" | "Runner") => 30,
			Self::Service => 300,
		}
	}

	/// Safety-net wake time with ±20% jitter, bounded by the 24-hour Outage Bound.
	pub fn safety_net_wake(
		self,
		service: &str,
		started_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Option<DateTime<Utc>> {
		if let Self::Budget = self {
			return Some(now + chrono::Duration::hours(1));
		}
		let deadline = started_at + OUTAGE_BOUND;
		if now >= deadline {
			return None;
		}
		let seconds = self.safety_net_seconds(service);
		let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
		Some((now + chrono::Duration::milliseconds(seconds * permille)).min(deadline))
	}

	/// The deadline is fixed from the first failed attempt, including lease retries.
	pub fn next_wake(self, started_at: DateTime<Utc>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
		if let Self::Budget = self {
			return Some(now + chrono::Duration::hours(1));
		}
		let deadline = started_at + OUTAGE_BOUND;
		if now >= deadline {
			return None;
		}
		let interval = match self {
			Self::Service => chrono::Duration::minutes(5),
			Self::PlanAllowance => chrono::Duration::hours(1),
			Self::Budget => unreachable!("a Budget wait has no deadline"),
		};
		Some((now + interval).min(deadline))
	}
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TerminalState {}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(
	tag = "phase",
	content = "data",
	rename_all = "SCREAMING_SNAKE_CASE",
	deny_unknown_fields
)]
pub enum RunState {
	Ready(ReadyState),
	Thinking(ThinkingState),
	ToolCall(Box<ToolCallState>),
	Waiting(Box<WaitingState>),
	Completed(TerminalState),
	Failed(TerminalState),
	Cancelled(TerminalState),
}
impl Default for RunState {
	fn default() -> Self {
		Self::Ready(ReadyState {})
	}
}
impl RunState {
	pub fn phase(&self) -> RunPhase {
		match self {
			Self::Ready(_) => RunPhase::Ready,
			Self::Thinking(_) => RunPhase::Thinking,
			Self::ToolCall(_) => RunPhase::ToolCall,
			Self::Waiting(_) => RunPhase::Waiting,
			Self::Completed(_) => RunPhase::Completed,
			Self::Failed(_) => RunPhase::Failed,
			Self::Cancelled(_) => RunPhase::Cancelled,
		}
	}
	pub fn settle_wait(&self) -> Option<(Uuid, &ResumeState)> {
		match self {
			Self::Waiting(s) => match s.as_ref() {
				WaitingState::Settle { request_id, resume } => Some((*request_id, resume)),
				_ => None,
			},
			_ => None,
		}
	}
	pub fn failure_delivery(&self) -> bool {
		matches!(self, Self::Waiting(s) if matches!(**s, WaitingState::FailureDelivery{..}))
	}
	pub fn tool(&self) -> Result<&ToolCallState> {
		match self {
			Self::ToolCall(s) => Ok(s),
			_ => Err(Error::Invalid("expected ToolCall state".into())),
		}
	}
	pub fn tool_mut(&mut self) -> Result<&mut ToolCallState> {
		match self {
			Self::ToolCall(s) => Ok(s),
			_ => Err(Error::Invalid("expected ToolCall state".into())),
		}
	}
	/// The ToolCall whose response ends the Run: the current one, or the one its
	/// Settle Wait keeps for the Card Writer. `None` when the Run ends from any
	/// other state.
	pub fn ending_tool(&self) -> Option<&ToolCallState> {
		match self {
			Self::ToolCall(s) => Some(s),
			Self::Waiting(wait) => match wait.as_ref() {
				WaitingState::CompletionReview {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Settle {
					resume: ResumeState::ToolCall(s),
					..
				} => Some(s),
				_ => None,
			},
			_ => None,
		}
	}
	pub fn ending_tool_mut(&mut self) -> Option<&mut ToolCallState> {
		match self {
			Self::ToolCall(s) => Some(s),
			Self::Waiting(wait) => match wait.as_mut() {
				WaitingState::CompletionReview {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Settle {
					resume: ResumeState::ToolCall(s),
					..
				} => Some(s),
				_ => None,
			},
			_ => None,
		}
	}
	/// The state Settle Wait keeps. Unlike [`Self::resume`], it also takes the
	/// waits a Run can end from.
	pub(crate) fn before_settle(self) -> Result<ResumeState> {
		match self {
			Self::Waiting(wait) => wait.before_settle(),
			state => state.resume(),
		}
	}
	pub fn resume(self) -> Result<ResumeState> {
		match self {
			Self::Ready(s) => Ok(ResumeState::Ready(s)),
			Self::Thinking(s) => Ok(ResumeState::Thinking(s)),
			Self::ToolCall(s) => Ok(ResumeState::ToolCall(s)),
			_ => Err(Error::Invalid("state cannot be suspended".into())),
		}
	}
	pub fn validate(&self) -> Result<()> {
		let check = |s: &ToolCallState| {
			if s.cursor > s.response.tool_calls.len()
				|| s.response_epoch < 0
				|| s.included_input_seq < 0
			{
				Err(Error::Invalid("invalid ToolCall progress".into()))
			} else {
				Ok(())
			}
		};
		self.tool_states().map_or(Ok(()), check)
	}
}
/// Maximum consecutive Lease Recoveries before a Crash Loop Failure (#604),
/// widened from 3 to 5 (#1009), unless the Tenant sets a limit within
/// [`LEASE_RECOVERY_LIMITS`].
pub const LEASE_RECOVERY_LIMIT: u32 = 5;
/// The longest a Run may wait in one `workspace_wait`: 30 days, since its
/// Stint sleeps meanwhile (#1009, #1011 decision B).
pub const MAX_WAIT_SECONDS: u64 = 30 * 86_400;
/// The Lease Recovery limits a Tenant may set (#1009).
pub const LEASE_RECOVERY_LIMITS: std::ops::RangeInclusive<u32> = 1..=20;

/// Polling cadence of a Run waiting on its Home. Persisted with the wait so
/// releasing the worker or restarting the receiver does not restart the cadence.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct HomePollBackoff(u8);

impl HomePollBackoff {
	pub fn delay(self) -> chrono::Duration {
		chrono::Duration::seconds((2_i64 << self.0.min(4)).min(30))
	}

	pub fn observe(&mut self, changed: bool) {
		self.0 = if changed {
			0
		} else {
			self.0.saturating_add(1).min(4)
		};
	}

	fn is_initial(&self) -> bool {
		self.0 == 0
	}
}

/// A retry pause is actionable by a person who passes the Run's ordinary
/// Resume authorization. Recording this resolver grants no authority.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextRetryResolver {
	AuthorizedResume,
}

/// Private detail of the open context retry Intervention. Resume clears this
/// marker but preserves the rejected request history and pinned retry limit.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextRetryIntervention {
	pub id: Uuid,
	pub resolver: ContextRetryResolver,
	pub rejection_class: String,
	/// Includes the first rejection, before any retry was used.
	pub attempts_used: usize,
	pub retry_limit: u8,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoveryState {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub failure_delivery_budget: Option<Box<host_retry::Budget>>,
	/// The main attempt and input watermark durably admitted before provider I/O.
	/// The response save consumes this marker together with acceptance.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub main_inference: Option<(Uuid, i64)>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_continuation: Option<crate::WaitContinuation>,
	/// Only an Egress hard limit stops background traffic during a pause.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub egress_budget_paused: bool,
	/// Set when a Work Queue item surrenders its capacity slot on `JudgmentHold`
	/// so neither activation nor an ordinary Run `Resume` can restart this Run
	/// without going through item readmission / migration (ADR 0238 acceptance #8).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub queue_hold_fenced: bool,
	/// No change to the Run phase or its admitted Queue slot.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub placement: Option<PlacementWait>,
	/// The Stint whose layer reconciliation and notices were saved with this Run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_layer_stint: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub repeated_refusal: Option<RepeatedRefusal>,
	#[serde(default, skip_serializing_if = "HomePollBackoff::is_initial")]
	pub home_poll: HomePollBackoff,
	/// Start of the current external-service outage, retained across wake-ups.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub outage: Option<OutageTracking>,
	/// Last thread event delivered to this Run; `workspace_event_cursor`
	/// before #1008.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		alias = "workspace_event_cursor"
	)]
	pub thread_event_cursor: Option<i64>,
	/// The single Entry Point Task whose return may wake this Conductor.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub handoff_task: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub team_wait: bool,
	/// The Conductor Request this Participant waits on (ADR 0240 §2). Its Task
	/// Wait resumes only once the reply reached this Run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub conductor_request: Option<crate::conductor_request::ConductorRequestGate>,
	/// The Conductor's consecutive refused turn ends over the same open
	/// Conductor Requests (ADR 0240 §6).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub conductor_refusals: Option<crate::conductor_request::ConductorRefusals>,
	/// The Conductor was told once that Task Plan Tasks have not started. A tool call
	/// resets it; a second tool-less turn end then reaches the Goal judge.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub plan_not_started_told: bool,
	/// A provider saw this Run's Skill source envelopes without their integrity pins
	/// (#2014). Kept for the rest of the Run, so a Worker that renders them pinned
	/// never resumes it (ADR 0203 rollback boundary).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub public_skill_rendering: bool,
	/// The history contains ADR 0271 Goal feedback. Older Workers cannot
	/// decode those notices, even after the Run leaves its review wait.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub completion_feedback: bool,
	/// A new delivery or movement of held work starts a new notice count.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub held_work_revision: Option<u64>,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub held_work_notices: u32,
	/// The active team's Task failures also wake its Conductor.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub team_tasks: Vec<uuid::Uuid>,
	/// Fingerprint of remote terminal child Tasks observed before inference.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub remote_task_fingerprint: Option<String>,
	/// Transport-proven, still-unsatisfied refusals. Tool result JSON never populates these.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub connection_refusals: Vec<ConnectionRefusal>,
	/// Survives context compaction and prevents repeated failure deferrals.
	#[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
	pub connection_waited: std::collections::BTreeSet<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub connection_wait: Option<ConnectionWait>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub semantic_reason: Option<crate::semantic::Failure>,
	/// Typed context-recovery reason for a paused Run; cleared on resume.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub context_reason: Option<crate::context::recovery::Failure>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub context_retry_intervention: Option<ContextRetryIntervention>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary_exhaustion: Option<crate::context::recovery::SummaryExhaustion>,
	/// One person-authorized dispatch, fenced by the consumption count.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub manual_summary: Option<crate::context::recovery::SummaryExhaustion>,
	/// End of a whole-turn prefix after a truncated summary.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary_retry_through: Option<u64>,
	/// The common Account suspension that paused this Run.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub account_suspension_epoch: Option<u64>,
	/// The tool call an Authority Pause stopped, when a person may decline it (#763). Cleared on
	/// resume; people never read it, only whether they may decline.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub paused_call: Option<PausedCall>,
	/// Unassigned Tasks this attempt abandoned before it could finish, as people
	/// see them on the Run. The Home's own rows decide what the settlement and
	/// the published answer name (#1952).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub early_abandoned_tasks: Vec<crate::unassigned::UnassignedTask>,
	/// Calls a person declined, kept until the worker has answered them. Separate from
	/// `paused_call`: an earlier sibling of a Tool Batch can pause the Run again first.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub declined_calls: Vec<DeclinedCall>,
	/// Refusals a person declined for the rest of this Run.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub standing_declines: Vec<StandingDecline>,
	pub retry: Option<RetryState>,
	// A claim after a lost lease sets it to at least 1, which isolates the
	// step; each Isolated Step adds one when it acquires the gate, so a claim
	// that only waited for isolation is not charged (#604).
	/// Consecutive Lease Recoveries of the current step.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub lease_recoveries: u32,
	/// How many times a person resumed this Run from a pause. A decision
	/// commits to it, so a resume starts a new decision while a
	/// recovered lease continues the same one (#108).
	#[serde(default, skip_serializing_if = "is_zero")]
	pub decision_cycle: u32,
	/// Outage retries of the current step's decision after every
	/// Decider Route failed. A decision commits to it, so each retry asks the
	/// Routes again; it is reset once the step saves anything else (ADR 0066).
	#[serde(default, skip_serializing_if = "is_zero")]
	pub decider_retry: u32,
	/// Retries of the current step after another Node did not answer a check
	/// (#751). A retry asks again, so it is reset once the step saves anything
	/// else.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub node_retry: u32,
	/// Steps that ran with Degraded context (ADR 0059). Kept across resumes.
	#[serde(
		default,
		skip_serializing_if = "crate::semantic::degraded::DegradedContext::is_empty"
	)]
	pub degraded: crate::semantic::degraded::DegradedContext,
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutageTracking {
	pub service: String,
	pub started_at: DateTime<Utc>,
	/// A semantic or service outage has entered its long retry cadence.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub short_retries_exhausted: bool,
}
/// The call an Authority Pause stopped, recorded only when it certainly did not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PausedCall {
	pub key: String,
	pub index: usize,
	pub replay_safe: bool,
	pub tool: String,
	pub kind: crate::tool::RefusalKind,
	/// Exact input at the authority check; absent on pauses saved by older workers.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub tool_call: Option<crate::tool::RefusedToolCall>,
	/// The tool and the sides that lack it, when a Federation tool list stopped the call
	/// (ADR 0139). The people who hold those lists answer from it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub ask: Option<crate::federation::tool_lists::ToolAsk>,
}
/// What a person is offered to decline: the call by its key, the tool, and the kind of refusal.
/// Never the action, the subject or the receiver's own sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclinableCall {
	pub call: String,
	pub tool: String,
	pub kind: crate::tool::RefusalKind,
	/// The key the Home's Federation Tool Request lacks, set only when the pause asks the Home.
	/// The Home learns nothing about what the receiving Node's lists hold.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub home_list_key: Option<String>,
}
impl PausedCall {
	pub fn declinable(&self) -> DeclinableCall {
		DeclinableCall {
			call: self.key.clone(),
			tool: self.tool.clone(),
			kind: self.kind,
			home_list_key: self
				.ask
				.as_ref()
				.filter(|ask| ask.lacking.home)
				.map(|ask| ask.key.clone()),
		}
	}
}
/// A decision scoped to this Run, matched only after the same refusal occurs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StandingDecline {
	pub tool: String,
	pub kind: crate::tool::RefusalKind,
	/// The subject on this Node, or `home` for a decision from the Run's Home.
	pub by: String,
}
/// A call a person declined; the worker answers it with the kind's fixed sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclinedCall {
	pub key: String,
	pub kind: crate::tool::RefusalKind,
}
fn is_zero(value: &u32) -> bool {
	*value == 0
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepeatedRefusal {
	pub digest: String,
	pub count: u8,
}

impl RecoveryState {
	/// A team and a pending handoff share one event cursor. Both must be
	/// visible before it advances. An empty team still watches Duty events.
	pub fn watched_tasks(&self) -> Option<std::borrow::Cow<'_, [Uuid]>> {
		use std::borrow::Cow;
		if !self.team_wait {
			return self
				.handoff_task
				.as_ref()
				.map(|id| Cow::Borrowed(std::slice::from_ref(id)));
		}
		let mut tasks = Cow::Borrowed(self.team_tasks.as_slice());
		if let Some(child) = self.handoff_task
			&& !tasks.contains(&child)
		{
			tasks.to_mut().push(child);
		}
		Some(tasks)
	}

	/// Observe a refusal classified by the tool adapter, before projecting it into model output.
	pub fn record_agent_refusal(
		&mut self,
		name: &str,
		arguments: &serde_json::Value,
		reason: &str,
	) -> u8 {
		let digest = crate::registry::rules::digest(&serde_json::json!([name, arguments, reason]));
		let count = self
			.repeated_refusal
			.as_ref()
			.filter(|old| old.digest == digest)
			.map_or(1, |old| old.count.saturating_add(1));
		self.repeated_refusal = Some(RepeatedRefusal { digest, count });
		count
	}

	/// What people read of a Run's recovery: the call it paused on and the calls declined are
	/// offered separately, only to someone who may use them.
	pub fn hide_declines(mut self) -> Self {
		self.repeated_refusal = None;
		self.paused_call = None;
		self.declined_calls.clear();
		self.standing_declines.clear();
		self
	}
	pub fn semantic_outage_retries_exhausted(&self) -> bool {
		self.outage.as_ref().is_some_and(|outage| {
			outage.service == SEMANTIC_CONTEXT_OUTAGE && outage.short_retries_exhausted
		})
	}

	/// Whether this attempt may degrade an unavailable thread slot: it is
	/// the last one of the bounded outage retry, or an earlier step of the Run
	/// already degraded and no retrieval has succeeded since (ADR 0059).
	///
	/// A `pending` memory replay keeps the retry count, so after the last
	/// outage retry it is still the last one: it must not spend a sixth.
	pub fn degrades_on_outage(&self) -> bool {
		self.degraded.outage
			|| (matches!(
				self.semantic_reason,
				Some(crate::semantic::Failure::Unavailable | crate::semantic::Failure::Pending)
			) && (self.semantic_outage_retries_exhausted()
				|| self
					.retry
					.as_ref()
					.is_some_and(|retry| retry.count >= crate::semantic::OUTAGE_RETRIES)))
	}
}
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RetryState {
	pub count: u32,
	pub at: DateTime<Utc>,
	/// Consecutive retries spent waiting for the database. Each one waits
	/// longer, up to 30 seconds (#1847). Any other retry starts again at zero.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub waits: u32,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct PendingState {
	/// Owned by Tenant Deletion through restore, independent of diagnostics.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	tenant_deletion: Option<Uuid>,
	state_version: StateVersion,
	#[serde(deserialize_with = "super::required_json")]
	data: Value,
	recovery: RecoveryState,
	/// Absent unless the state needs capabilities, so legacy envelopes are unchanged.
	#[serde(default, skip_serializing_if = "StateRequirements::is_empty")]
	requires: StateRequirements,
}
pub fn encode(state: &RunState, recovery: &RecoveryState) -> Result<Value> {
	state.validate()?;
	let data = match state {
		RunState::Ready(s) => serde_json::to_value(s)?,
		RunState::Thinking(s) => serde_json::to_value(s)?,
		RunState::ToolCall(s) => serde_json::to_value(s)?,
		RunState::Waiting(s) => serde_json::to_value(s)?,
		RunState::Completed(s) | RunState::Failed(s) | RunState::Cancelled(s) => {
			serde_json::to_value(s)?
		}
	};
	Ok(serde_json::to_value(PendingState {
		tenant_deletion: None,
		state_version: StateVersion::default(),
		data,
		recovery: recovery.clone(),
		requires: StateRequirements::of(state, recovery),
	})?)
}
pub fn decode(phase: RunPhase, pending: Value) -> Result<(RunState, RecoveryState)> {
	let (state, recovery, _) = decode_with_deletion(phase, pending)?;
	Ok((state, recovery))
}

/// Decode the Tenant Deletion owner alongside the worker continuation.
pub fn decode_with_deletion(
	phase: RunPhase,
	mut pending: Value,
) -> Result<(RunState, RecoveryState, Option<Uuid>)> {
	// Older persisted Runs carry a boolean instead of the recovery counter.
	if let Some(recovery) = pending.get_mut("recovery").and_then(Value::as_object_mut)
		&& let Some(Value::Bool(recovered)) = recovery.get("lease_recovered")
	{
		let recovered = *recovered;
		recovery.remove("lease_recovered");
		if recovered {
			recovery.entry("lease_recoveries").or_insert(Value::from(1));
		}
	}
	// A newer writer may bump the version without declaring a capability; its state
	// is intact, so this is a capability gap rather than damage to the Run.
	if let Some(version) = pending
		.get("state_version")
		.and_then(Value::as_u64)
		.filter(|version| *version > u64::from(StateVersion::default().0))
	{
		return Err(Error::UnsupportedState(format!(
			"run state version {version}"
		)));
	}
	let pending: PendingState = serde_json::from_value(pending).map_err(|error| {
		if capability::is_unknown_shape(&error) {
			Error::UnsupportedState(error.to_string())
		} else {
			Error::Invalid("invalid pending envelope or state version".into())
		}
	})?;
	let unmet = pending.requires.unmet(PersistedCapability::supported());
	if !unmet.is_empty() {
		return Err(Error::UnsupportedState(format!(
			"needs capabilities {}",
			unmet.join(", ")
		)));
	}
	let data = pending.data;
	let state = (|| -> std::result::Result<RunState, serde_json::Error> {
		Ok(match phase {
			RunPhase::Ready => RunState::Ready(serde_json::from_value(data)?),
			RunPhase::Thinking => RunState::Thinking(serde_json::from_value(data)?),
			RunPhase::ToolCall => RunState::ToolCall(serde_json::from_value(data)?),
			RunPhase::Waiting => RunState::Waiting(serde_json::from_value(data)?),
			RunPhase::Completed => RunState::Completed(serde_json::from_value(data)?),
			RunPhase::Failed => RunState::Failed(serde_json::from_value(data)?),
			RunPhase::Cancelled => RunState::Cancelled(serde_json::from_value(data)?),
		})
	})()
	.map_err(|error| {
		// A field or variant this build lacks was written by a newer build; that is
		// a capability gap, not damage to the Run.
		if capability::is_unknown_shape(&error) {
			Error::UnsupportedState(error.to_string())
		} else {
			Error::Invalid("invalid phase payload".into())
		}
	})?;
	state.validate()?;
	// A stored requirement may exceed what this build derives (it only keeps older
	// workers away), but one that falls short would let them claim unreadable state.
	// Records written before the requirement existed are not accepted: Aidash has
	// no deployment yet, so there is no persisted state to carry forward.
	if !StateRequirements::of(&state, &pending.recovery).covered_by(&pending.requires) {
		return Err(Error::Invalid(
			"stored capability requirement does not cover the state".into(),
		));
	}
	Ok((state, pending.recovery, pending.tenant_deletion))
}
impl Run {
	/// Whether the Run's Home is its own executing Node in `deployment`.
	pub fn is_local(&self, deployment: &str) -> bool {
		crate::nodes::is_home(&self.home_node, deployment, self.node.as_str())
	}

	/// The subject of the Run's agent on its executing Node in `deployment`.
	pub fn executor_subject(&self, deployment: &str) -> String {
		crate::entities::agent_subject(
			&format!("{deployment}/{}", self.node),
			&self.agent_id,
			&self.agent_version,
		)
	}

	/// Native admission persists this context in the same transaction as Run
	/// insertion. An existing graph can only be reused byte-for-byte.
	pub fn bind(&mut self, snapshot: crate::registry::bindings::BindingSnapshot) -> Result<()> {
		snapshot.validate()?;
		if snapshot.remote == self.is_local(&snapshot.agent.registry_deployment)
			|| snapshot.agent.id != self.agent_id
			|| snapshot.agent.version != self.agent_version
		{
			return Err(Error::Invalid(
				"Binding snapshot belongs to a different Agent".into(),
			));
		}
		if let Some(saved) = &self.context.binding_snapshot {
			return if **saved == snapshot {
				Ok(())
			} else {
				Err(Error::Conflict("Run Bindings are immutable".into()))
			};
		}
		if self.step != 0 || !matches!(self.state, RunState::Ready(_)) {
			return Err(Error::Conflict(
				"Bindings must be admitted before Run activation".into(),
			));
		}
		self.context.install_binding(snapshot);
		Ok(())
	}
	pub fn phase(&self) -> RunPhase {
		self.state.phase()
	}
	pub fn included_input_seq(&self) -> i64 {
		match &self.state {
			RunState::ToolCall(s) => s.included_input_seq,
			RunState::Waiting(wait) => match wait.as_ref() {
				WaitingState::Approval { resume, .. }
				| WaitingState::ExternalAgentAllowance { resume, .. }
				| WaitingState::ProfileHold { resume, .. }
				| WaitingState::Reconciliation { resume, .. } => resume.included_input_seq,
				WaitingState::Human {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Timer {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Outage {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Settle {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::CompletionReview {
					resume: ResumeState::ToolCall(s),
					..
				} => s.included_input_seq,
				_ => self.observed_input_seq,
			},
			_ => self.observed_input_seq,
		}
	}
	pub fn stored_pending(&self) -> Result<Value> {
		encode(&self.state, &self.recovery)
	}
	pub fn suspend(&mut self, wait: impl FnOnce(ResumeState) -> WaitingState) -> Result<()> {
		let resume = self.state.clone().resume()?;
		self.state = RunState::Waiting(Box::new(wait(resume)));
		Ok(())
	}
}

impl Run {
	/// Name why the Run ended from its final completion, or `otherwise` when
	/// the completion does not end it as failed (#1848). A cause settled
	/// earlier stays.
	pub fn end_from_completion(&mut self, otherwise: Option<TerminalKind>) {
		let cause = self
			.context
			.final_completion
			.as_deref()
			.and_then(TerminalCause::of_completion)
			.or(otherwise.map(TerminalCause::new));
		match cause {
			Some(cause) => self.causes.end(cause),
			None => self.causes.current_wait = None,
		}
	}

	/// Receiver cleanup changes only the cancelled disposition. A cause an
	/// earlier declaration settled stays (#1848).
	pub fn cancelled_delivery(&self) -> Self {
		let mut cancelled = self.clone();
		cancelled.state = RunState::Cancelled(TerminalState {});
		cancelled
			.causes
			.end(TerminalCause::new(TerminalKind::Cancelled));
		cancelled
	}
}

pub mod persistence;
pub mod resolver;
pub use resolver::{
	ActivationWatchKind, AllowanceWait, HumanWaitKind, IdentityAutoRecoveryKind, PauseOwner,
	RunActivity, RunControlState, TimerWaitKind, WaitResolver, WaitResolverSummary,
};
