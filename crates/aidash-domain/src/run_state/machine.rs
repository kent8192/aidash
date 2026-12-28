//! Canonical Run execution state machine (ADR 0226 §1, ADR 0227 §1).
//!
//! [`RunSlot`] holds the authoritative execution state of one Run. [`next`] is
//! the pure transition function: it accepts a slot, a typed [`RunEvent`], and
//! the current timestamp as data, and returns the updated slot alongside
//! explicit typed [`RunEffects`]. Persisted event names are formatted one-way
//! from [`RunEventKind::as_str`]; no code parses event-name strings back into
//! lifecycle decisions.
use super::{
	ConnectionWait, FailureTarget, OutageCadence, OutageTracking, RecoveryState, ResumeState,
	RetryState, RunCauses, RunState, TerminalCause, TerminalKind, TerminalState, TransientError,
	WaitKind, WaitingState,
};
use crate::{
	ControlSource, Error, Result, Run, RunControl, RunControlAction,
	context::recovery::InputRejection, intervention,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Typed Run lifecycle event. Persisted event names are formatted one-way via
/// [`Self::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RunEventKind {
	Started,
	Thinking,
	ModelCompleted,
	ToolRecorded,
	RepeatPaused,
	/// The Root Conductor left the same Conductor Requests undecided at two
	/// turn ends in a row (ADR 0240 §6).
	ConductorRequestsStalled,
	/// A Participant gated on its Conductor Request parks until the reply
	/// reaches it (ADR 0240 §2).
	WaitingForConductor,
	/// The Card Writer refused a Conductor's turn-end wait or completion; the
	/// Run thinks again with the refusal as Goal feedback (ADR 0240 §6).
	ConductorWaitRefused,
	MessageReceived,
	MessageReadRequired,
	MessageSummaryRequired,
	MessageSummarized,
	MediaObservationRequired,
	MediaDeferred,
	IndependentReadingRequired,
	ContextOverflow,
	ProviderInputTooLarge,
	BrokerRequestBodyTooLarge,
	ContextOffloaded,
	ContextSummaryIneffective,
	ContextCompacted,
	ContextSummaryRevoked,
	ExposureFallback,
	AnswerInvalid,
	GoalCheckpoint,
	GoalChanged,
	GoalNotYet,
	GoalWaiting,
	HeldWorkNotice,
	PlanNotStartedTold,
	PlaybookReasonsRequired,
	UnassignedTasksTold,
	UnassignedTasksAbandoned,
	ApprovedByAuto,
	ReadDeferred,
	SkillReadDeferred,
	JournalReadDeferred,
	DescriptionDeferred,
	SearchDeferred,
	ObservationDeferred,
	SourcesObserved,
	SemanticDegraded,
	SemanticRecovered,
	SkillRenderingPinned,
	PluginToolsPinned,
	McpCheckpoint,
	MemoryNotice,
	MemoryRecallPinned,
	Waiting,
	WaitingForHandoff,
	WaitingForTeam,
	WaitingForThread,
	WaitingForOperation,
	WaitingForApproval,
	WaitingForToolApproval,
	/// A delegation used up the allowance of its account. The save that starts
	/// this wait makes the Run share the account's outage (ADR 0252).
	WaitingForExternalAgentAllowance,
	/// A direct External Agent seat fixed its next turn before its job is
	/// admitted (ADR 0252 §3).
	ExternalAgentTurnPrepared,
	/// The seat waits for a hold of its account (ADR 0252 §6).
	WaitingForProfileHold,
	/// A person has to say what became of the seat's last prompt.
	WaitingForReconciliation,
	/// The answer is known and the seat's item has no queue slot yet.
	WaitingForQueueSlot,
	/// The team holds the seat's answer back for now.
	WaitingToSend,
	/// The seat waits out a provider's back-off.
	WaitingForExternalAgentRetry,
	ConnectionWaiting,
	ConnectionRefused,
	McpWaiting,
	SettleWaiting,
	WaitingForCompletionReview,
	FoldVerificationReconcile,
	FoldVerificationFailed,
	Resumed,
	OutageResumed,
	Recovered,
	Retrying,
	SemanticRetrying,
	DeciderRetrying,
	NodeRetrying,
	OutageWaiting,
	FailurePending,
	FailureDeferredForConnection,
	AuthorizationBlocked,
	BudgetExhausted,
	MediaRouteBlocked,
	ServiceUnavailable,
	PlanAllowanceExhausted,
	ThrottleExhausted,
	NodeUnreachable,
	SemanticBlocked,
	ContextBlocked,
	Completed,
	Failed,
	Cancelled,
	Reconciled,
}

impl RunEventKind {
	/// One-way formatting to the persisted event log name.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Started => "execution.started",
			Self::Thinking => "execution.thinking",
			Self::ModelCompleted => "model.completed",
			Self::ToolRecorded => "execution.tool_recorded",
			Self::RepeatPaused => "execution.repeat_paused",
			Self::ConductorRequestsStalled => "execution.conductor_requests_stalled",
			Self::WaitingForConductor => "execution.waiting_for_conductor",
			Self::ConductorWaitRefused => "execution.conductor_wait_refused",
			Self::MessageReceived => "execution.message_received",
			Self::MessageReadRequired => "execution.message_read_required",
			Self::MessageSummaryRequired => "execution.message_summary_required",
			Self::MessageSummarized => "execution.message_summarized",
			Self::MediaObservationRequired => "execution.media_observation_required",
			Self::MediaDeferred => "execution.media_deferred",
			Self::IndependentReadingRequired => "execution.independent_reading_required",
			Self::ContextOverflow => "execution.context_overflow",
			Self::ProviderInputTooLarge => "execution.provider_input_too_large",
			Self::BrokerRequestBodyTooLarge => "execution.broker_request_body_too_large",
			Self::ContextOffloaded => "context.offloaded",
			Self::ContextSummaryIneffective => "context.summary_ineffective",
			Self::ContextCompacted => "context.compacted",
			Self::ContextSummaryRevoked => "context.summary_revoked",
			Self::ExposureFallback => "exposure.fallback",
			Self::AnswerInvalid => "execution.answer_invalid",
			Self::GoalCheckpoint => "execution.goal_checkpoint",
			Self::GoalChanged => "execution.goal_changed",
			Self::GoalNotYet => "execution.goal_not_yet",
			Self::GoalWaiting => "execution.goal_waiting",
			Self::HeldWorkNotice => "execution.held_work_notice",
			Self::PlanNotStartedTold => "execution.plan_not_started_told",
			Self::PlaybookReasonsRequired => "execution.playbook_reasons_required",
			Self::UnassignedTasksTold => "execution.unassigned_tasks_told",
			Self::UnassignedTasksAbandoned => "execution.unassigned_tasks_abandoned",
			Self::ApprovedByAuto => "execution.approved_by_auto",
			Self::ReadDeferred => "execution.read_deferred",
			Self::SkillReadDeferred => "execution.skill_read_deferred",
			Self::JournalReadDeferred => "execution.journal_read_deferred",
			Self::DescriptionDeferred => "execution.description_deferred",
			Self::SearchDeferred => "execution.search_deferred",
			Self::ObservationDeferred => "execution.observation_deferred",
			Self::SourcesObserved => "execution.sources_observed",
			Self::SemanticDegraded => "execution.semantic_degraded",
			Self::SemanticRecovered => "execution.semantic_recovered",
			Self::SkillRenderingPinned => "execution.skill_rendering_pinned",
			Self::PluginToolsPinned => "execution.plugin_tools_pinned",
			Self::McpCheckpoint => "execution.mcp_checkpoint",
			Self::MemoryNotice => "execution.memory_notice",
			Self::MemoryRecallPinned => "execution.memory_recall_pinned",
			Self::Waiting => "execution.waiting",
			Self::WaitingForHandoff => "execution.waiting_for_handoff",
			Self::WaitingForTeam => "execution.waiting_for_team",
			Self::WaitingForThread => "execution.waiting_for_thread",
			Self::WaitingForOperation => "execution.waiting_for_operation",
			Self::WaitingForApproval => "execution.waiting_for_approval",
			Self::WaitingForToolApproval => "execution.waiting_for_tool_approval",
			Self::WaitingForExternalAgentAllowance => {
				"execution.waiting_for_external_agent_allowance"
			}
			Self::ExternalAgentTurnPrepared => "execution.external_agent_turn_prepared",
			Self::WaitingForProfileHold => "execution.waiting_for_profile_hold",
			Self::WaitingForReconciliation => "execution.waiting_for_reconciliation",
			Self::WaitingForQueueSlot => "execution.waiting_for_queue_slot",
			Self::WaitingToSend => "execution.waiting_to_send",
			Self::WaitingForExternalAgentRetry => "execution.waiting_for_external_agent_retry",
			Self::ConnectionWaiting => "execution.connection_waiting",
			Self::ConnectionRefused => "execution.connection_refused",
			Self::McpWaiting => "execution.mcp_waiting",
			Self::SettleWaiting => "execution.settle_waiting",
			Self::WaitingForCompletionReview => "execution.waiting_for_completion_review",
			Self::FoldVerificationReconcile => "execution.fold_verification_reconcile",
			Self::FoldVerificationFailed => "execution.fold_verification_failed",
			Self::Resumed => "execution.resumed",
			Self::OutageResumed => "execution.outage_resumed",
			Self::Recovered => "execution.recovered",
			Self::Retrying => "execution.retrying",
			Self::SemanticRetrying => "execution.semantic_retrying",
			Self::DeciderRetrying => "execution.decider_retrying",
			Self::NodeRetrying => "execution.node_retrying",
			Self::OutageWaiting => "execution.outage_waiting",
			Self::FailurePending => "execution.failure_pending",
			Self::FailureDeferredForConnection => "execution.failure_deferred_for_connection",
			Self::AuthorizationBlocked => "execution.authorization_blocked",
			Self::BudgetExhausted => "execution.budget_exhausted",
			Self::MediaRouteBlocked => "execution.media_route_blocked",
			Self::ServiceUnavailable => "execution.service_unavailable",
			Self::PlanAllowanceExhausted => "execution.plan_allowance_exhausted",
			Self::ThrottleExhausted => "execution.throttle_exhausted",
			Self::NodeUnreachable => "execution.node_unreachable",
			Self::SemanticBlocked => "execution.semantic_blocked",
			Self::ContextBlocked => "execution.context_blocked",
			Self::Completed => "execution.completed",
			Self::Failed => "execution.failed",
			Self::Cancelled => "execution.cancelled",
			Self::Reconciled => "execution.reconciled",
		}
	}

	/// The event of a step whose input was refused; the next step shrinks it.
	pub const fn input_rejected(cause: InputRejection) -> Self {
		match cause {
			InputRejection::ContextOverflow => Self::ContextOverflow,
			InputRejection::ProviderInputTooLarge => Self::ProviderInputTooLarge,
			InputRejection::BrokerRequestBodyTooLarge => Self::BrokerRequestBodyTooLarge,
		}
	}

	/// Checkpoints that continue the same step and keep its worker lease.
	pub const fn retains_lease(self) -> bool {
		matches!(
			self,
			Self::SourcesObserved
				| Self::SemanticDegraded
				| Self::SemanticRecovered
				| Self::SkillRenderingPinned
				| Self::PluginToolsPinned
				| Self::GoalCheckpoint
				| Self::McpCheckpoint
				| Self::MemoryNotice
				| Self::MemoryRecallPinned
				| Self::UnassignedTasksAbandoned
				| Self::ContextSummaryRevoked
		)
	}

	const fn is_retrying(self) -> bool {
		matches!(
			self,
			Self::Retrying
				| Self::SemanticRetrying
				| Self::DeciderRetrying
				| Self::NodeRetrying
				| Self::OutageWaiting
				| Self::OutageResumed
				| Self::FailurePending
		)
	}

	const fn keeps_current_wait(self) -> bool {
		matches!(
			self,
			Self::Retrying
				| Self::SemanticRetrying
				| Self::DeciderRetrying
				| Self::NodeRetrying
				| Self::OutageWaiting
				| Self::FailurePending
				| Self::RepeatPaused
				| Self::ConductorRequestsStalled
				| Self::FoldVerificationFailed
				| Self::FailureDeferredForConnection
				| Self::SettleWaiting
		)
	}

	const fn keeps_decider_retry(self) -> bool {
		matches!(
			self,
			Self::DeciderRetrying | Self::OutageWaiting | Self::OutageResumed
		)
	}

	const fn keeps_node_retry(self) -> bool {
		matches!(
			self,
			Self::NodeRetrying | Self::OutageWaiting | Self::OutageResumed
		)
	}

	const fn is_pause_event(self) -> bool {
		matches!(
			self,
			Self::RepeatPaused
				| Self::ConductorRequestsStalled
				| Self::FoldVerificationFailed
				| Self::AuthorizationBlocked
				| Self::BudgetExhausted
				| Self::MediaRouteBlocked
				| Self::ServiceUnavailable
				| Self::PlanAllowanceExhausted
				| Self::ThrottleExhausted
				| Self::NodeUnreachable
				| Self::SemanticBlocked
				| Self::ContextBlocked
		)
	}
}

impl std::fmt::Display for RunEventKind {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

/// Canonical execution state of one Run owned by the domain state machine.
#[derive(Debug, Clone)]
pub struct RunSlot {
	pub state: RunState,
	pub recovery: RecoveryState,
	pub control: RunControl,
	pub control_revision: i64,
	pub control_source: ControlSource,
	/// Strictly diagnostic and derived from transitions; never read to gate decisions.
	pub causes: RunCauses,
	/// Owned by Tenant Deletion through restore (ADR 0060).
	pub tenant_deletion: Option<Uuid>,
	/// Currently open Intervention kind, when loaded by the caller or tracked in model checks.
	pub active_intervention: Option<intervention::Kind>,
	pub step: i32,
	pub observed_input_seq: i64,
	pub lease_owner: Option<Uuid>,
}

impl RunSlot {
	pub fn from_run(run: &Run) -> Self {
		Self {
			state: run.state.clone(),
			recovery: run.recovery.clone(),
			control: run.control,
			control_revision: run.control_revision,
			control_source: run.control_source,
			causes: run.causes.clone(),
			tenant_deletion: None,
			active_intervention: None,
			step: run.step,
			observed_input_seq: run.observed_input_seq,
			lease_owner: run.lease_owner,
		}
	}

	pub fn apply_to_run(&self, run: &mut Run) {
		run.state = self.state.clone();
		run.recovery = self.recovery.clone();
		run.control = self.control;
		run.control_revision = self.control_revision;
		run.control_source = self.control_source;
		run.causes = self.causes.clone();
		run.step = self.step;
		run.observed_input_seq = self.observed_input_seq;
		run.lease_owner = self.lease_owner;
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseEffect {
	Keep,
	Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlEffect {
	Unchanged,
	Change {
		to: RunControl,
		source: ControlSource,
		/// When true, the SQL fence requires `control = 'ACTIVE'`.
		require_active: bool,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterventionEffect {
	Keep,
	Open {
		kind: intervention::Kind,
		detail: String,
	},
	Resolve,
	Supersede {
		kind: intervention::Kind,
		detail: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardHandoffRequest {
	Settle {
		request_id: Uuid,
		task_id: Uuid,
		card_id: Uuid,
	},
	Intervention {
		change: intervention::State,
		kind: Option<intervention::Kind>,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferenceCloseEffect {
	Keep,
	Accepted,
	Orphaned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventPayload {
	None,
	SemanticDegraded,
	PluginToolsPinned,
}

/// Explicit typed effects returned by [`next`]. Persistence adapters execute
/// these effects without inspecting event-name strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunEffects {
	pub lease: LeaseEffect,
	pub clear_retry: bool,
	pub clear_decider_retry: bool,
	pub clear_node_retry: bool,
	pub clear_outage: bool,
	pub clear_lease_recoveries_and_placement: bool,
	pub clear_current_wait: bool,
	pub control: ControlEffect,
	pub intervention: InterventionEffect,
	pub card_handoffs: Vec<CardHandoffRequest>,
	pub require_fresh_input: bool,
	pub allow_cancelled: bool,
	pub close_unrecorded_invocations: bool,
	pub inference_close: InferenceCloseEffect,
	pub detach_outages: bool,
	pub close_terminal_resources: bool,
	pub cancel_subnodes: bool,
	pub event_payload: EventPayload,
	pub event_kind: RunEventKind,
}

impl RunEffects {
	fn base(event_kind: RunEventKind) -> Self {
		let retain_lease = event_kind.retains_lease();
		let retrying = event_kind.is_retrying();
		Self {
			lease: if retain_lease {
				LeaseEffect::Keep
			} else {
				LeaseEffect::Release
			},
			clear_retry: !retrying || event_kind == RunEventKind::OutageResumed,
			clear_decider_retry: !event_kind.keeps_decider_retry(),
			clear_node_retry: !event_kind.keeps_node_retry(),
			clear_outage: !retrying && !retain_lease,
			clear_lease_recoveries_and_placement: !retain_lease,
			clear_current_wait: !event_kind.keeps_current_wait(),
			control: ControlEffect::Unchanged,
			intervention: InterventionEffect::Keep,
			card_handoffs: Vec::new(),
			require_fresh_input: event_kind == RunEventKind::ModelCompleted,
			allow_cancelled: event_kind != RunEventKind::ModelCompleted,
			close_unrecorded_invocations: event_kind == RunEventKind::FailureDeferredForConnection,
			inference_close: if event_kind == RunEventKind::ModelCompleted {
				InferenceCloseEffect::Accepted
			} else {
				InferenceCloseEffect::Keep
			},
			detach_outages: false,
			close_terminal_resources: false,
			cancel_subnodes: false,
			event_payload: match event_kind {
				RunEventKind::SemanticDegraded => EventPayload::SemanticDegraded,
				RunEventKind::PluginToolsPinned => EventPayload::PluginToolsPinned,
				_ => EventPayload::None,
			},
			event_kind,
		}
	}
}

/// Output of the pure transition function [`next`].
#[derive(Debug, Clone)]
pub struct RunTransition {
	pub slot: RunSlot,
	pub effects: RunEffects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
	Generic,
	Semantic,
	Decider,
	Node,
}

impl RetryKind {
	pub const fn event_kind(self) -> RunEventKind {
		match self {
			Self::Generic => RunEventKind::Retrying,
			Self::Semantic => RunEventKind::SemanticRetrying,
			Self::Decider => RunEventKind::DeciderRetrying,
			Self::Node => RunEventKind::NodeRetrying,
		}
	}
}

#[derive(Debug, Clone)]
pub struct OutageWaitRequest {
	pub service: String,
	pub cadence: OutageCadence,
	pub started_at: Option<DateTime<Utc>>,
	pub short_retries_exhausted: bool,
	pub cause: Option<String>,
	pub asked: Option<String>,
	/// The shared Outage the Run joined, when one coordinates its retries.
	pub outage_id: Option<String>,
	pub wait_kind: Option<WaitKind>,
	pub wait_detail: Option<String>,
	pub transient: Option<TransientError>,
	pub decider_retry_increment: bool,
}

/// Observations reported by `aidash-harness` when executing a step (ADR 0226 §3).
/// The harness reports what it observed; [`next`] owns the transition decision.
#[derive(Debug, Clone)]
pub enum StepObservation {
	/// A tool call returned the exact same fixable error three times.
	RepeatRefusalLimit { tool: String, detail: String },
	/// The Root Conductor's turn end was refused twice for the same open
	/// Conductor Requests (ADR 0240 §6): open a Run-owned Intervention.
	ConductorRequestsUnresolved { detail: String },
	/// The step observed a recoverable wait that suspends the current state.
	WaitOnOutage(OutageWaitRequest),
	/// The step observed a retryable condition with a scheduled wake time.
	RetryScheduled {
		retry_kind: RetryKind,
		count: u32,
		at: DateTime<Utc>,
		waits: u32,
		wait_kind: WaitKind,
		detail: String,
		transient: Option<TransientError>,
		semantic_reason: Option<crate::semantic::Failure>,
		decider_retry: Option<u32>,
		node_retry: Option<u32>,
		track_outage_service: Option<String>,
	},
	/// The step observed an unrecoverable condition that pauses the Run.
	PauseRequested {
		kind: intervention::Kind,
		event_kind: RunEventKind,
		source: ControlSource,
		detail: String,
		identity_refresh_scheduled: bool,
		account_suspension_epoch: Option<u64>,
		semantic_reason: Option<crate::semantic::Failure>,
		context_reason: Option<crate::context::recovery::Failure>,
	},
	/// The step deferred a terminal failure to collect OAuth/connection consent.
	FailureDeferredForConnection {
		request_id: Uuid,
		resource: String,
		started_at: DateTime<Utc>,
		answer_by: DateTime<Utc>,
		key: String,
		detail: String,
	},
	/// The step observed an unrecoverable failure (or cancellation) to deliver.
	FailureDeliveryEntered {
		target: FailureTarget,
		wake_at: DateTime<Utc>,
		declared_cause: Option<TerminalCause>,
		ending_cause: TerminalCause,
		detail: String,
	},
}

/// Refusals spend the saved outcome's budget. Transport outages never spend
/// or reset that budget, even if delivery moves between worker paths.
#[derive(Debug, Clone)]
pub enum DeliveryFailure {
	Transient(String),
	Refused(String),
}

/// Typed events accepted by [`next`].
#[derive(Debug, Clone)]
pub enum RunEvent {
	/// Commit an updated worker step / checkpoint identified by `kind`.
	StepSaved { kind: RunEventKind },
	/// Process a typed observation emitted by the harness or recovery loop.
	Observed(StepObservation),
	/// Apply a Run Control command (pause / resume / cancel).
	ControlApplied {
		action: RunControlAction,
		source: ControlSource,
		detail: Option<String>,
	},
	/// Hand off completion to the Card Writer (ADR 0222, ADR 0227 §1).
	EnterSettle {
		request_id: Uuid,
		task_id: Uuid,
		card_id: Uuid,
	},
	/// Restore the pre-settle execution state when the Card Writer hands back.
	HandBackSettle { request_id: Uuid },
	/// Commit the terminal outcome of a Run in Settle Wait.
	CompleteSettle {
		request_id: Uuid,
		failed: bool,
		terminal_cause: Option<TerminalCause>,
	},
	/// Complete or retry Failure Delivery.
	FinishFailureDelivery(std::result::Result<crate::TaskStatus, DeliveryFailure>),
	/// Restore a Run from `WaitingState::Outage` to its saved `ResumeState`.
	OutageWake,
	/// Suspend the Run in a Task Wait (`WaitingState::TaskWait`). The only way
	/// the harness enters one.
	EnterTaskWait(TaskWaitEntry),
}

/// A Task Wait the harness observed the Run must enter.
#[derive(Debug, Clone)]
pub struct TaskWaitEntry {
	pub wake_at: DateTime<Utc>,
	/// The Thread event cursor the wait reads from.
	pub cursor: i64,
	pub resume: ResumeState,
	pub cause: TaskWaitCause,
}

/// Why the Run enters a Task Wait. Each cause is saved under its own event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskWaitCause {
	/// A parent answered while its children still run, and waits for them.
	HeldForChildren,
	/// A Conductor answered the person while its hand-over or team is out,
	/// and sleeps again (#1271 decision 16, #1384).
	ConductorAnswered,
	/// The Conductor's Task Plan still has work running: it waits on
	/// `wait_tasks` and its team instead of being judged (#1418).
	TaskPlanRunning { wait_tasks: Vec<Uuid> },
	/// A tool result suspends the Run on Thread activity: `task_wait`, a
	/// team or hand-over receipt, or an independent reader awaiting peers.
	ThreadActivity,
	/// A wake found the team still out: keep waiting on it.
	TeamStillOut,
	/// A wake found the hand-over still out: keep waiting on it.
	HandoffStillOut,
	/// A wake found nothing new before the wait's deadline.
	NothingChanged,
	/// A parent's children can still change: wait again without a model call.
	ChildrenStillRunning,
	/// A wake read one page of Thread events and more remain.
	NextPage,
	/// A Participant gated on its Conductor Request has no delivered reply
	/// yet: park again without a model call (ADR 0240 §2).
	AwaitingConductor,
}

impl TaskWaitCause {
	pub const fn event_kind(&self) -> RunEventKind {
		match self {
			Self::HeldForChildren => RunEventKind::Waiting,
			Self::ConductorAnswered | Self::HandoffStillOut => RunEventKind::WaitingForHandoff,
			Self::TaskPlanRunning { .. } | Self::TeamStillOut => RunEventKind::WaitingForTeam,
			Self::ThreadActivity | Self::NothingChanged | Self::ChildrenStillRunning => {
				RunEventKind::WaitingForThread
			}
			Self::NextPage => RunEventKind::Resumed,
			Self::AwaitingConductor => RunEventKind::WaitingForConductor,
		}
	}
}

#[cfg(test)]
mod tests;

/// Pure transition function owning all Run execution state transitions.
pub fn next(mut slot: RunSlot, event: RunEvent, now: DateTime<Utc>) -> Result<RunTransition> {
	match event {
		RunEvent::StepSaved { kind } => apply_step_saved(slot, kind),
		RunEvent::Observed(observation) => apply_observation(slot, observation, now),
		RunEvent::ControlApplied {
			action,
			source,
			detail,
		} => apply_control(slot, action, source, detail),
		RunEvent::EnterSettle {
			request_id,
			task_id,
			card_id,
		} => apply_enter_settle(slot, request_id, task_id, card_id),
		RunEvent::HandBackSettle { request_id } => apply_hand_back_settle(slot, request_id),
		RunEvent::CompleteSettle {
			request_id,
			failed,
			terminal_cause,
		} => apply_complete_settle(slot, request_id, failed, terminal_cause),
		RunEvent::FinishFailureDelivery(result) => apply_finish_failure_delivery(slot, result, now),
		RunEvent::OutageWake => {
			ensure_non_terminal(&slot)?;
			let RunState::Waiting(wait) = &slot.state else {
				return Err(Error::Conflict("expected outage wait".into()));
			};
			let WaitingState::Outage {
				service,
				started_at,
				cadence,
				resume,
				..
			} = wait.as_ref()
			else {
				return Err(Error::Conflict("expected outage wait".into()));
			};
			if *cadence == OutageCadence::Service
				&& service != "Decider"
				&& !service.starts_with("Node ")
			{
				slot.recovery.outage = Some(OutageTracking {
					service: service.clone(),
					started_at: *started_at,
					short_retries_exhausted: true,
				});
			}
			slot.state = resume.clone().into_state();
			apply_step_saved(slot, RunEventKind::OutageResumed)
		}
		RunEvent::EnterTaskWait(entry) => apply_enter_task_wait(slot, entry),
	}
}

fn apply_enter_task_wait(mut slot: RunSlot, entry: TaskWaitEntry) -> Result<RunTransition> {
	ensure_non_terminal(&slot)?;
	let TaskWaitEntry {
		wake_at,
		cursor,
		resume,
		cause,
	} = entry;
	let kind = cause.event_kind();
	if let TaskWaitCause::TaskPlanRunning { wait_tasks } = cause {
		slot.recovery.team_wait = true;
		slot.recovery.team_tasks = wait_tasks;
	}
	slot.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at,
		cursor,
		resume,
	}));
	apply_step_saved(slot, kind)
}

/// Evaluate an outage wait against its 24-hour bound without mutating `slot`
/// when exhausted. Returns `Ok(None)` when the caller must pause instead.
pub fn next_outage_wait(
	mut slot: RunSlot,
	req: OutageWaitRequest,
	now: DateTime<Utc>,
) -> Result<Option<RunTransition>> {
	ensure_non_terminal(&slot)?;
	if slot.control == RunControl::Cancelled {
		return Err(Error::Conflict(
			"cancelled Run cannot enter an outage wait".into(),
		));
	}
	let started_at = match req.started_at {
		Some(started_at) => started_at,
		None => track_outage(&mut slot, &req.service, now),
	};
	if req.cadence.next_wake(started_at, now).is_none() {
		return Ok(None);
	}
	if req.started_at.is_none()
		&& let Some(outage) = slot.recovery.outage.as_mut()
		&& outage.service == req.service
	{
		outage.short_retries_exhausted = req.short_retries_exhausted;
	}
	let req = OutageWaitRequest {
		started_at: Some(started_at),
		..req
	};
	next(
		slot,
		RunEvent::Observed(StepObservation::WaitOnOutage(req)),
		now,
	)
	.map(Some)
}

fn ensure_non_terminal(slot: &RunSlot) -> Result<()> {
	if slot.state.phase().is_terminal() {
		return Err(Error::Conflict("terminal Run cannot transition".into()));
	}
	Ok(())
}

fn apply_clearing_and_effects(slot: &mut RunSlot, effects: &mut RunEffects) {
	if effects.clear_retry {
		slot.recovery.retry = None;
	}
	if effects.clear_decider_retry {
		slot.recovery.decider_retry = 0;
	}
	if effects.clear_node_retry {
		slot.recovery.node_retry = 0;
	}
	if effects.clear_outage {
		if slot.recovery.outage.is_some() {
			slot.recovery.semantic_reason = None;
			slot.recovery.context_reason = None;
		}
		slot.recovery.outage = None;
	}
	if effects.clear_lease_recoveries_and_placement {
		slot.recovery.lease_recoveries = 0;
		slot.recovery.placement = None;
	}
	if effects.lease == LeaseEffect::Release {
		slot.lease_owner = None;
	}
	if effects.clear_current_wait {
		slot.causes.current_wait = None;
	}
	if slot.state.phase().is_terminal() {
		effects.close_terminal_resources = true;
		effects.detach_outages = true;
		effects.cancel_subnodes = slot.state.phase() == crate::RunPhase::Cancelled;
		if effects.inference_close == InferenceCloseEffect::Keep {
			effects.inference_close = InferenceCloseEffect::Orphaned;
		}
	}
}

fn intervention_transition(
	slot: &mut RunSlot,
	decision: intervention::Recovery,
	detail: String,
) -> (InterventionEffect, Vec<CardHandoffRequest>) {
	if slot.tenant_deletion.is_some() {
		// ADR 0060: Tenant Deletion owns progress during grace period.
		return (InterventionEffect::Keep, Vec::new());
	}
	let mut handoffs = Vec::new();
	let effect = match (slot.active_intervention, decision) {
		(None, intervention::Recovery::Automatic) => InterventionEffect::Keep,
		(Some(_), intervention::Recovery::Automatic) => {
			slot.active_intervention = None;
			handoffs.push(CardHandoffRequest::Intervention {
				change: intervention::State::Resolved,
				kind: None,
			});
			InterventionEffect::Resolve
		}
		(None, intervention::Recovery::NeedsDecision(kind)) => {
			slot.active_intervention = Some(kind);
			handoffs.push(CardHandoffRequest::Intervention {
				change: intervention::State::Open,
				kind: Some(kind),
			});
			InterventionEffect::Open { kind, detail }
		}
		(Some(old), intervention::Recovery::NeedsDecision(kind)) if old == kind => {
			InterventionEffect::Keep
		}
		(Some(_), intervention::Recovery::NeedsDecision(kind)) => {
			slot.active_intervention = Some(kind);
			handoffs.push(CardHandoffRequest::Intervention {
				change: intervention::State::Superseded,
				kind: None,
			});
			handoffs.push(CardHandoffRequest::Intervention {
				change: intervention::State::Open,
				kind: Some(kind),
			});
			InterventionEffect::Supersede { kind, detail }
		}
	};
	(effect, handoffs)
}

fn apply_step_saved(mut slot: RunSlot, kind: RunEventKind) -> Result<RunTransition> {
	let mut effects = RunEffects::base(kind);
	if kind == RunEventKind::MessageReceived && matches!(slot.state, RunState::Thinking(_)) {
		effects.close_unrecorded_invocations = true;
	}
	if kind == RunEventKind::RepeatPaused {
		return apply_repeat_pause(slot);
	}
	if kind == RunEventKind::ConductorRequestsStalled {
		return apply_system_pause(
			slot,
			RunEventKind::ConductorRequestsStalled,
			intervention::Kind::ConductorRequestsUnresolved,
			"Conductor Requests are still undecided after two refused turn ends.",
		);
	}
	if kind == RunEventKind::FoldVerificationFailed {
		return apply_system_pause(
			slot,
			kind,
			intervention::Kind::FoldVerificationFailed,
			"Fold Verification failed after two reconciliation Stints.",
		);
	}
	if kind.is_pause_event() {
		// A step save carries no owner, so it could only make a Pause that
		// nobody can lift (ADR 0226, typed resolver §1).
		return Err(Error::Invalid(format!(
			"{kind} pauses a Run and must name its owner through PauseRequested"
		)));
	}
	apply_clearing_and_effects(&mut slot, &mut effects);
	if slot.state.phase().is_terminal() || slot.control == RunControl::Active {
		let decision = if slot.state.phase().is_terminal() {
			intervention::Recovery::Automatic
		} else {
			intervention::Recovery::waiting(&slot.state)
		};
		let (intervention, handoffs) = intervention_transition(&mut slot, decision, String::new());
		effects.intervention = intervention;
		effects.card_handoffs.extend(handoffs);
	}
	Ok(RunTransition { slot, effects })
}

fn apply_repeat_pause(slot: RunSlot) -> Result<RunTransition> {
	apply_system_pause(
		slot,
		RunEventKind::RepeatPaused,
		intervention::Kind::RepeatPause,
		"Repeat Pause: identical tool refusal repeated three times.",
	)
}

/// Pause the Run and open a Run-owned Intervention of `kind`, keeping a
/// stronger existing protection.
fn apply_system_pause(
	mut slot: RunSlot,
	event: RunEventKind,
	kind: intervention::Kind,
	fallback: &str,
) -> Result<RunTransition> {
	ensure_non_terminal(&slot)?;
	if slot.control == RunControl::Cancelled {
		return Err(Error::Conflict("cannot pause a cancelled Run".into()));
	}
	let detail = slot
		.causes
		.current_wait
		.as_ref()
		.map(|wait| wait.detail.clone())
		.unwrap_or_else(|| fallback.into());
	let mut effects = RunEffects::base(event);
	let keep_existing_protection = slot.control == RunControl::Paused
		&& protection_rank(slot.control_source, slot.active_intervention) > 1;
	if !keep_existing_protection {
		slot.control = RunControl::Paused;
		slot.control_source = ControlSource::System;
		slot.control_revision = slot.control_revision.saturating_add(1);
		effects.control = ControlEffect::Change {
			to: RunControl::Paused,
			source: ControlSource::System,
			require_active: true,
		};
		let (intervention, handoffs) = intervention_transition(
			&mut slot,
			intervention::Recovery::NeedsDecision(kind),
			detail,
		);
		effects.intervention = intervention;
		effects.card_handoffs.extend(handoffs);
	}
	effects.detach_outages = true;
	effects.inference_close = InferenceCloseEffect::Orphaned;
	apply_clearing_and_effects(&mut slot, &mut effects);
	Ok(RunTransition { slot, effects })
}

fn track_outage(slot: &mut RunSlot, service: &str, now: DateTime<Utc>) -> DateTime<Utc> {
	if let RunState::Waiting(wait) = &slot.state
		&& let WaitingState::Outage {
			service: waiting_for,
			started_at,
			cadence: OutageCadence::Service,
			..
		} = wait.as_ref()
		&& waiting_for == service
		&& service != "Decider"
		&& !service.starts_with("Node ")
	{
		slot.recovery.outage = Some(OutageTracking {
			service: service.into(),
			started_at: *started_at,
			short_retries_exhausted: true,
		});
	}
	let outage = &mut slot.recovery.outage;
	if outage
		.as_ref()
		.is_none_or(|existing| existing.service != service)
	{
		*outage = Some(OutageTracking {
			service: service.into(),
			started_at: now,
			short_retries_exhausted: false,
		});
	}
	outage.as_ref().expect("outage just recorded").started_at
}

fn apply_observation(
	mut slot: RunSlot,
	observation: StepObservation,
	now: DateTime<Utc>,
) -> Result<RunTransition> {
	ensure_non_terminal(&slot)?;
	match observation {
		StepObservation::RepeatRefusalLimit { tool, detail } => {
			if slot.control == RunControl::Cancelled {
				return Err(Error::Conflict("cannot pause a cancelled Run".into()));
			}
			let _ = tool;
			slot.causes.wait(WaitKind::Person, detail, None);
			apply_repeat_pause(slot)
		}
		StepObservation::ConductorRequestsUnresolved { detail } => {
			slot.causes.wait(WaitKind::Person, detail, None);
			apply_system_pause(
				slot,
				RunEventKind::ConductorRequestsStalled,
				intervention::Kind::ConductorRequestsUnresolved,
				"Conductor Requests are still undecided after two refused turn ends.",
			)
		}
		StepObservation::WaitOnOutage(req) => {
			if slot.control == RunControl::Cancelled {
				return Err(Error::Conflict(
					"cancelled Run cannot enter an outage wait".into(),
				));
			}
			if req.decider_retry_increment {
				slot.recovery.decider_retry = slot.recovery.decider_retry.saturating_add(1);
			}
			let started_at = match req.started_at {
				Some(started_at) => started_at,
				None => track_outage(&mut slot, &req.service, now),
			};
			let Some(wake_at) = req.cadence.next_wake(started_at, now) else {
				return Err(Error::Conflict("outage bound exhausted".into()));
			};
			if req.started_at.is_none()
				&& let Some(outage) = slot.recovery.outage.as_mut()
			{
				outage.short_retries_exhausted = req.short_retries_exhausted;
			}
			if let (Some(wait_kind), Some(wait_detail)) = (req.wait_kind, req.wait_detail) {
				slot.causes.wait(wait_kind, wait_detail, req.transient);
			}
			slot.recovery.retry = None;
			match &mut slot.state {
				RunState::Waiting(wait) => {
					if let WaitingState::Outage {
						service,
						started_at: since,
						wake_at: next_wake,
						cadence,
						cause,
						asked,
						outage_id,
						..
					} = wait.as_mut()
					{
						*service = req.service;
						*since = started_at;
						*next_wake = wake_at;
						*cadence = req.cadence;
						*cause = req.cause;
						*asked = req.asked;
						*outage_id = req.outage_id;
					} else {
						// Activation wakes a non-outage wait no earlier than its retry.
						slot.recovery.retry = Some(RetryState {
							count: 0,
							at: wake_at,
							waits: 0,
						});
					}
				}
				_ => {
					let resume = slot.state.clone().resume()?;
					slot.state = RunState::Waiting(Box::new(WaitingState::Outage {
						service: req.service,
						started_at,
						wake_at,
						cadence: req.cadence,
						cause: req.cause,
						asked: req.asked,
						outage_id: req.outage_id,
						resume,
					}));
				}
			}
			let mut effects = RunEffects::base(RunEventKind::OutageWaiting);
			// Retaining `recovery.retry` when keeping a non-Outage wait is intentional.
			effects.clear_retry = false;
			apply_clearing_and_effects(&mut slot, &mut effects);
			Ok(RunTransition { slot, effects })
		}
		StepObservation::RetryScheduled {
			retry_kind,
			count,
			at,
			waits,
			wait_kind,
			detail,
			transient,
			semantic_reason,
			decider_retry,
			node_retry,
			track_outage_service,
		} => {
			let publishing = retry_kind == RetryKind::Generic
				&& slot.state.tool().is_ok_and(|tool| tool.finalizing);
			if slot.state.failure_delivery() {
				return Err(Error::Conflict(
					"Failure delivery requires its Attempt retry budget".into(),
				));
			}
			if slot.control == RunControl::Cancelled && !publishing {
				return Err(Error::Conflict(
					"cancelled Run cannot schedule a step retry".into(),
				));
			}
			if let Some(service) = track_outage_service {
				track_outage(&mut slot, &service, now);
			}
			if let Some(reason) = semantic_reason {
				slot.recovery.semantic_reason = Some(reason);
			}
			if let Some(retries) = decider_retry {
				slot.recovery.decider_retry = retries;
			}
			if let Some(retries) = node_retry {
				slot.recovery.node_retry = retries;
			}
			slot.recovery.retry = Some(RetryState { count, at, waits });
			slot.causes.wait(wait_kind, detail, transient);
			let mut effects = RunEffects::base(retry_kind.event_kind());
			apply_clearing_and_effects(&mut slot, &mut effects);
			Ok(RunTransition { slot, effects })
		}
		StepObservation::PauseRequested {
			kind,
			event_kind,
			source,
			detail,
			identity_refresh_scheduled,
			account_suspension_epoch,
			semantic_reason,
			context_reason,
		} => {
			if slot.control == RunControl::Cancelled {
				// Cancel always dominates a pause request.
				let mut effects = RunEffects::base(event_kind);
				effects.control = ControlEffect::Unchanged;
				effects.lease = LeaseEffect::Release;
				apply_clearing_and_effects(&mut slot, &mut effects);
				return Ok(RunTransition { slot, effects });
			}
			// Never downgrade a Deployment Administrator Safety Stop via a lower-priority pause.
			let keep_existing_protection = slot.control == RunControl::Paused
				&& protection_rank(slot.control_source, slot.active_intervention)
					> protection_rank(source, Some(kind));
			if let Some(reason) = semantic_reason {
				slot.recovery.semantic_reason = Some(reason);
			}
			if let Some(reason) = context_reason {
				slot.recovery.context_reason = Some(reason);
			}
			if let Some(epoch) = account_suspension_epoch {
				slot.recovery.account_suspension_epoch = Some(epoch);
			}
			let mut effects = RunEffects::base(event_kind);
			// A pause overlays the same pending state as the locked control writer.
			effects.clear_current_wait = false;
			effects.clear_retry = event_kind == RunEventKind::NodeUnreachable;
			effects.clear_lease_recoveries_and_placement = false;
			if !keep_existing_protection {
				slot.causes.wait(WaitKind::Person, detail.clone(), None);
				if slot.control != RunControl::Paused || slot.control_source != source {
					slot.control = RunControl::Paused;
					slot.control_source = source;
					slot.control_revision = slot.control_revision.saturating_add(1);
				}
				effects.control = ControlEffect::Change {
					to: RunControl::Paused,
					source,
					require_active: source == ControlSource::System,
				};
				let recovery = match kind {
					intervention::Kind::IdentityStatusUnavailable => {
						intervention::Recovery::identity(kind, identity_refresh_scheduled)
					}
					intervention::Kind::AccountSuspended => {
						intervention::Recovery::identity(kind, false)
					}
					_ => intervention::Recovery::NeedsDecision(kind),
				};
				let (intervention, handoffs) = intervention_transition(&mut slot, recovery, detail);
				effects.intervention = intervention;
				effects.card_handoffs.extend(handoffs);
			}
			effects.detach_outages = true;
			effects.inference_close = InferenceCloseEffect::Orphaned;
			apply_clearing_and_effects(&mut slot, &mut effects);
			Ok(RunTransition { slot, effects })
		}
		StepObservation::FailureDeferredForConnection {
			request_id,
			resource,
			started_at,
			answer_by,
			key,
			detail,
		} => {
			if slot.control == RunControl::Cancelled {
				return Err(Error::Conflict(
					"cancelled Run cannot defer failure for connection".into(),
				));
			}
			slot.recovery.connection_waited.insert(resource.clone());
			slot.recovery.connection_wait = Some(ConnectionWait {
				request_id,
				resource,
				started_at,
				answer_by,
				call: None,
				key,
			});
			slot.state = RunState::Waiting(Box::new(WaitingState::Human {
				request_id,
				answer_by: Some(answer_by),
				resume: ResumeState::Thinking(Default::default()),
			}));
			slot.causes.wait(WaitKind::Person, detail, None);
			let mut effects = RunEffects::base(RunEventKind::FailureDeferredForConnection);
			effects.close_unrecorded_invocations = true;
			apply_clearing_and_effects(&mut slot, &mut effects);
			Ok(RunTransition { slot, effects })
		}
		StepObservation::FailureDeliveryEntered {
			target,
			wake_at,
			declared_cause,
			ending_cause,
			detail,
		} => {
			slot.state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target,
				wake_at,
				last_delivery_error: None,
			}));
			// A could_not declared before this failure stays the Terminal Cause.
			if let Some(declared) = declared_cause {
				slot.causes.end(declared);
			}
			slot.causes.end(ending_cause);
			slot.causes.wait(WaitKind::Delivery, detail, None);
			let mut effects = RunEffects::base(RunEventKind::FailurePending);
			apply_clearing_and_effects(&mut slot, &mut effects);
			Ok(RunTransition { slot, effects })
		}
	}
}

/// The strongest [`protection_rank`]: a Deployment Administrator's stop.
const SAFETY_STOP_RANK: u8 = 3;

fn protection_rank(source: ControlSource, kind: Option<intervention::Kind>) -> u8 {
	match (source, kind) {
		(ControlSource::DeploymentAdministrator, _) | (_, Some(intervention::Kind::SafetyStop)) => {
			SAFETY_STOP_RANK
		}
		(_, Some(intervention::Kind::BudgetStop)) => 2,
		(ControlSource::Tenant, _) | (_, Some(intervention::Kind::ManualPause)) => 2,
		_ => 1,
	}
}

/// ADR 0101: an administrator only pauses or cancels, and only fresh Tenant
/// authority lifts a Safety Stop. The state machine and the persisted control
/// write share this rule; the write calls it with the Run's row locked.
pub fn keep_safety_stop(
	control: RunControl,
	control_source: ControlSource,
	active_intervention: Option<intervention::Kind>,
	action: RunControlAction,
	source: ControlSource,
) -> Result<()> {
	if action == RunControlAction::Resume && source == ControlSource::DeploymentAdministrator {
		return Err(Error::Conflict(
			"a Deployment Administrator cannot resume a Run".into(),
		));
	}
	if control != RunControl::Paused
		|| protection_rank(control_source, active_intervention) != SAFETY_STOP_RANK
	{
		return Ok(());
	}
	match (action, source) {
		(RunControlAction::Resume, ControlSource::Tenant)
		| (RunControlAction::Pause, ControlSource::DeploymentAdministrator)
		| (RunControlAction::Cancel, _) => Ok(()),
		(RunControlAction::Resume, _) => Err(Error::Conflict(
			"system recovery cannot resume a Safety Stop".into(),
		)),
		// A weaker Pause would hide the Safety Stop from the next Resume.
		(RunControlAction::Pause, _) => Err(Error::Conflict(
			"a weaker pause cannot replace a Safety Stop".into(),
		)),
	}
}

fn apply_control(
	mut slot: RunSlot,
	action: RunControlAction,
	source: ControlSource,
	detail: Option<String>,
) -> Result<RunTransition> {
	ensure_non_terminal(&slot)?;
	if slot.control == RunControl::Cancelled {
		return Err(Error::Conflict(
			"run is terminal or cancellation is already requested".into(),
		));
	}
	keep_safety_stop(
		slot.control,
		slot.control_source,
		slot.active_intervention,
		action,
		source,
	)?;
	let resuming = action == RunControlAction::Resume && slot.control == RunControl::Paused;
	let released = if resuming {
		slot.recovery.release_pause(&slot.state, &slot.causes)
	} else {
		Default::default()
	};
	let to = action.control();
	slot.control = to;
	slot.control_source = source;
	slot.control_revision = slot.control_revision.saturating_add(1);
	let detail_text = detail.unwrap_or_default();
	let decision = match action {
		RunControlAction::Pause => intervention::Recovery::NeedsDecision(match source {
			ControlSource::DeploymentAdministrator => intervention::Kind::SafetyStop,
			ControlSource::Tenant => intervention::Kind::ManualPause,
			ControlSource::System => intervention::Kind::BudgetStop,
		}),
		RunControlAction::Resume => {
			match &released.wait {
				super::ResumeWait::Keep => {}
				super::ResumeWait::Clear => slot.causes.current_wait = None,
				super::ResumeWait::Restore(wait) => slot.causes.current_wait = Some(wait.clone()),
			}
			intervention::Recovery::waiting(&slot.state)
		}
		RunControlAction::Cancel => {
			slot.causes.end(TerminalCause::new(TerminalKind::Cancelled));
			intervention::Recovery::Automatic
		}
	};
	let (intervention, handoffs) = intervention_transition(&mut slot, decision, detail_text);
	let event_kind = match action {
		RunControlAction::Pause => RunEventKind::AuthorizationBlocked,
		RunControlAction::Resume => RunEventKind::Resumed,
		RunControlAction::Cancel => RunEventKind::Cancelled,
	};
	let effects = RunEffects {
		lease: LeaseEffect::Keep,
		clear_retry: resuming && slot.recovery.retry.is_none(),
		clear_decider_retry: false,
		clear_node_retry: false,
		clear_outage: resuming,
		clear_lease_recoveries_and_placement: false,
		clear_current_wait: released.wait == super::ResumeWait::Clear,
		control: ControlEffect::Change {
			to,
			source,
			require_active: false,
		},
		intervention,
		card_handoffs: handoffs,
		require_fresh_input: false,
		allow_cancelled: true,
		close_unrecorded_invocations: false,
		inference_close: if action == RunControlAction::Cancel {
			InferenceCloseEffect::Orphaned
		} else {
			InferenceCloseEffect::Keep
		},
		detach_outages: action != RunControlAction::Resume,
		close_terminal_resources: false,
		cancel_subnodes: action == RunControlAction::Cancel,
		event_payload: EventPayload::None,
		event_kind,
	};
	Ok(RunTransition { slot, effects })
}

fn apply_enter_settle(
	mut slot: RunSlot,
	request_id: Uuid,
	task_id: Uuid,
	card_id: Uuid,
) -> Result<RunTransition> {
	ensure_non_terminal(&slot)?;
	if slot.control == RunControl::Cancelled {
		return Err(Error::Conflict(
			"the Run was cancelled before it ended".into(),
		));
	}
	let resume = slot.state.clone().before_settle()?;
	slot.state = RunState::Waiting(Box::new(WaitingState::Settle { request_id, resume }));
	slot.causes.wait(
		WaitKind::Settle,
		"Waiting for its Card to settle the work it held",
		None,
	);
	let mut effects = RunEffects::base(RunEventKind::SettleWaiting);
	effects.card_handoffs.push(CardHandoffRequest::Settle {
		request_id,
		task_id,
		card_id,
	});
	apply_clearing_and_effects(&mut slot, &mut effects);
	Ok(RunTransition { slot, effects })
}

fn apply_hand_back_settle(mut slot: RunSlot, request_id: Uuid) -> Result<RunTransition> {
	let RunState::Waiting(wait) = slot.state else {
		return Err(Error::Conflict("Run is not in Settle Wait".into()));
	};
	let WaitingState::Settle {
		request_id: current_id,
		resume,
	} = *wait
	else {
		return Err(Error::Conflict("Run is not in Settle Wait".into()));
	};
	if current_id != request_id {
		return Err(Error::Conflict("Settle Wait request_id mismatch".into()));
	}
	slot.state = resume.into_state();
	slot.causes.current_wait = None;
	// The cause belonged to the completion this hand-back dropped. A Run that
	// was cancelled meanwhile keeps a cause of its own. Without one, the end of
	// the Run records what the Agent declared, or the cancel.
	let cancelled = slot.control == RunControl::Cancelled;
	slot.causes.terminal_cause = slot
		.causes
		.terminal_cause
		.take()
		.filter(|cause| cancelled && cause.message.is_none());
	let mut effects = RunEffects::base(RunEventKind::Resumed);
	apply_clearing_and_effects(&mut slot, &mut effects);
	Ok(RunTransition { slot, effects })
}

fn apply_complete_settle(
	mut slot: RunSlot,
	request_id: Uuid,
	failed: bool,
	terminal_cause: Option<TerminalCause>,
) -> Result<RunTransition> {
	let RunState::Waiting(wait) = &slot.state else {
		return Err(Error::Conflict("Run is not in Settle Wait".into()));
	};
	let WaitingState::Settle {
		request_id: current_id,
		..
	} = wait.as_ref()
	else {
		return Err(Error::Conflict("Run is not in Settle Wait".into()));
	};
	if *current_id != request_id {
		return Err(Error::Conflict("Settle Wait request_id mismatch".into()));
	}
	slot.state = if failed {
		RunState::Failed(TerminalState {})
	} else {
		RunState::Completed(TerminalState {})
	};
	// Preserves any earlier declared Terminal Cause (e.g. `could_not`) and
	// leaves normal successful completions without a failure cause.
	if let Some(cause) = terminal_cause {
		slot.causes.end(cause);
	}
	let event_kind = if failed {
		RunEventKind::Failed
	} else {
		RunEventKind::Completed
	};
	let mut effects = RunEffects::base(event_kind);
	apply_clearing_and_effects(&mut slot, &mut effects);
	let (intervention, handoffs) =
		intervention_transition(&mut slot, intervention::Recovery::Automatic, String::new());
	effects.intervention = intervention;
	effects.card_handoffs.extend(handoffs);
	Ok(RunTransition { slot, effects })
}

fn apply_finish_failure_delivery(
	mut slot: RunSlot,
	result: std::result::Result<crate::TaskStatus, DeliveryFailure>,
	now: DateTime<Utc>,
) -> Result<RunTransition> {
	let status = match result {
		Ok(status) => status,
		Err(failure) => {
			let RunState::Waiting(wait) = &mut slot.state else {
				return Err(Error::Conflict("expected FailureDelivery wait".into()));
			};
			let WaitingState::FailureDelivery {
				target,
				wake_at,
				last_delivery_error,
			} = wait.as_mut()
			else {
				return Err(Error::Conflict("expected FailureDelivery wait".into()));
			};
			let deadline = slot
				.recovery
				.failure_delivery_budget
				.as_ref()
				.map(|b| b.deadline);
			let (message, transient, blocked) = match failure {
				DeliveryFailure::Transient(error) => {
					let exhausted = match slot.recovery.failure_delivery_budget.as_mut() {
						Some(b) => {
							if b.stopped || now >= b.deadline || b.attempts >= b.ceiling {
								b.stopped = true;
								true
							} else {
								b.attempts = b.attempts.saturating_add(1);
								false
							}
						}
						None => false,
					};
					(error, Some(TransientError::Delivery), exhausted)
				}
				DeliveryFailure::Refused(error) => {
					// One immutable delivery per Run. Do not key on changing
					// diagnostics, worker generations or unrelated Card traffic.
					let count = slot.recovery.record_agent_refusal(
						"failure_delivery",
						&serde_json::json!(target),
						"refused",
					);
					let expired = slot
						.recovery
						.failure_delivery_budget
						.as_ref()
						.is_some_and(|b| b.stopped || now >= b.deadline);
					let blocked = count >= 3 || expired;
					if blocked && let Some(b) = slot.recovery.failure_delivery_budget.as_mut() {
						b.stopped = true;
					}
					(error, None, blocked)
				}
			};
			let detail: String = message.chars().take(512).collect();
			*last_delivery_error = Some(detail.clone());
			let next_wake = now + chrono::Duration::seconds(5);
			*wake_at = deadline.map_or(next_wake, |limit| next_wake.min(limit));
			if blocked && slot.control == RunControl::Active {
				*wake_at = now;
				slot.causes.wait(
					WaitKind::Person,
					format!(
						"Failure delivery was refused or reached its retry limit. Check the Home Task and current team assignment, then Resume to deliver the saved outcome. {detail}"
					),
					None,
				);
				return apply_repeat_pause(slot);
			}
			// Cancellation cannot be resumed. Leave a slow Home reconciliation
			// timer so a late acknowledgement can still settle this Run.
			if blocked && slot.control == RunControl::Cancelled {
				*wake_at = now + chrono::Duration::hours(1);
				slot.causes.wait(
					WaitKind::Delivery,
					format!("Failure delivery blocked. Check the Home Task and team assignment. Rechecking hourly. {detail}"),
					None,
				);
			} else if slot.control != RunControl::Paused {
				slot.causes.wait(WaitKind::Delivery, detail, transient);
			}
			let mut effects = RunEffects::base(RunEventKind::FailurePending);
			apply_clearing_and_effects(&mut slot, &mut effects);
			return Ok(RunTransition { slot, effects });
		}
	};
	if !slot.state.failure_delivery() {
		return Err(Error::Conflict("expected FailureDelivery wait".into()));
	}
	if let Some(budget) = slot.recovery.failure_delivery_budget.as_mut() {
		budget.stopped = true;
	}
	let event_kind = match status {
		crate::TaskStatus::Completed => {
			slot.causes.terminal_cause = None;
			slot.state = RunState::Completed(TerminalState {});
			slot.causes.current_wait = None;
			RunEventKind::Completed
		}
		crate::TaskStatus::Failed => {
			slot.state = RunState::Failed(TerminalState {});
			slot.causes.current_wait = None;
			RunEventKind::Failed
		}
		crate::TaskStatus::Cancelled | crate::TaskStatus::Abandoned => {
			slot.state = RunState::Cancelled(TerminalState {});
			slot.causes.current_wait = None;
			RunEventKind::Cancelled
		}
		_ => {
			return Err(Error::Invalid(
				"terminal delivery returned an executable task".into(),
			));
		}
	};
	slot.recovery.repeated_refusal = None;
	let mut effects = RunEffects::base(event_kind);
	apply_clearing_and_effects(&mut slot, &mut effects);
	let (intervention, handoffs) =
		intervention_transition(&mut slot, intervention::Recovery::Automatic, String::new());
	effects.intervention = intervention;
	effects.card_handoffs.extend(handoffs);
	Ok(RunTransition { slot, effects })
}
