//! Persisted Run state that older workers cannot read is gated by capability.
//!
//! A worker declares the [`PersistedCapability`] values its build understands.
//! The state a Run persists computes which of them it needs, and `encode` stores
//! that requirement in the `pending` envelope beside the state so Run leasing can
//! filter without decoding. Decoding recomputes it as a consistency check.
use super::{RecoveryState, ResumeState, RunState, ToolCallState, WaitingState};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// A persisted-state feature whose absence makes a worker unable to load the state.
///
/// To add one, follow `docs/operations/worker-activation.md`.
#[derive(
	Debug,
	Clone,
	Copy,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PersistedCapability {
	/// Waits for a placement lock survive worker turnover.
	PlacementWait,
	/// `ToolCallState` carries the end of an admitted Tool Batch.
	ToolBatchState,
	/// `RecoveryState` remembers steps that ran with Degraded context (ADR 0059).
	DegradedContext,
	/// A logical MCP call retains its continuation and input checkpoint.
	McpCallState,
	/// A sent MCP round keeps its identity while a live callback waits.
	McpSentRound,
	/// Authentication waits retain the unexecuted call and once-per-resource history.
	ConnectionWait,
	/// A Run can suspend on a durable operation or thread event.
	EventWait,
	/// An ascending wait page is still being drained.
	WaitContinuation,
	/// A saved completion names the Unassigned Tasks it abandons (#772).
	UnassignedAbandonment,
	/// Early abandonments must survive waits and worker recovery (#818).
	EarlyUnassignedAbandonment,
	/// A Run can suspend while an external service is unavailable.
	OutageWait,
	/// An outage retains its spent short retries across wake-ups.
	OutageRetryState,
	/// An external delegation waits for a subscription reset or new input.
	ExternalAgentAllowanceWait,
	/// A Run waits for the Card Writer to settle held Card work (ADR 0227 §1).
	SettleWait,
	/// A Participant waits on a Conductor Request, or the Conductor counts
	/// refused turn ends over open ones (ADR 0240).
	ConductorRequests,
	/// A Run can wait for a hold the Profile Coordinator owns (ADR 0252 §6).
	ProfileHoldWait,
	/// A provider saw this Run's Skill source envelopes without their integrity
	/// pins (#2014), so a Worker that renders them pinned must not resume it.
	PublicSkillRendering,
	/// A Run waits for Completion Review or carries feedback from a
	/// completed review or failed verification (ADR 0271).
	CompletionReviewWait,
	/// Reconcile a billed main attempt before another dispatch.
	MainInference,
}
impl PersistedCapability {
	pub const ALL: &'static [Self] = &[
		Self::PlacementWait,
		Self::ToolBatchState,
		Self::DegradedContext,
		Self::McpCallState,
		Self::McpSentRound,
		Self::ConnectionWait,
		Self::EventWait,
		Self::WaitContinuation,
		Self::UnassignedAbandonment,
		Self::EarlyUnassignedAbandonment,
		Self::OutageWait,
		Self::OutageRetryState,
		Self::ExternalAgentAllowanceWait,
		Self::SettleWait,
		Self::ConductorRequests,
		Self::ProfileHoldWait,
		Self::PublicSkillRendering,
		Self::CompletionReviewWait,
		Self::MainInference,
	];

	/// What this build can load. A worker only leases Runs whose state needs a subset.
	pub fn supported() -> &'static [Self] {
		Self::ALL
	}
	pub fn name(self) -> &'static str {
		match self {
			Self::PlacementWait => "placement_wait",
			Self::ToolBatchState => "tool_batch_state",
			Self::DegradedContext => "degraded_context",
			Self::McpCallState => "mcp_call_state",
			Self::McpSentRound => "mcp_sent_round",
			Self::ConnectionWait => "connection_wait",
			Self::WaitContinuation => "wait_continuation",
			Self::EventWait => "event_wait",
			Self::UnassignedAbandonment => "unassigned_abandonment",
			Self::EarlyUnassignedAbandonment => "early_unassigned_abandonment",
			Self::OutageWait => "outage_wait",
			Self::OutageRetryState => "outage_retry_state",
			Self::ExternalAgentAllowanceWait => "external_agent_allowance_wait",
			Self::SettleWait => "settle_wait",
			Self::ConductorRequests => "conductor_requests",
			Self::ProfileHoldWait => "profile_hold_wait",
			Self::PublicSkillRendering => "public_skill_rendering",
			Self::CompletionReviewWait => "completion_review_wait",
			Self::MainInference => "main_inference",
		}
	}
}
impl std::fmt::Display for PersistedCapability {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.name())
	}
}

impl ToolCallState {
	/// The one place a change that adds fields older workers reject declares the
	/// capability those fields need.
	fn required_capabilities(&self) -> impl IntoIterator<Item = PersistedCapability> {
		// A persisted Tool Batch end (#119) is rejected by workers built before it.
		self.batch_end
			.map(|_| PersistedCapability::ToolBatchState)
			.into_iter()
			.chain(
				self.connection
					.as_ref()
					.map(|_| PersistedCapability::ConnectionWait),
			)
			.chain(self.mcp.as_ref().map(|_| PersistedCapability::McpCallState))
			.chain(
				self.wait_result
					.as_ref()
					.map(|_| PersistedCapability::EventWait),
			)
			.chain(
				(!self.abandoning.is_empty()).then_some(PersistedCapability::UnassignedAbandonment),
			)
			.chain(
				self.mcp
					.as_ref()
					.and_then(|checkpoint| checkpoint.sent.as_ref())
					.map(|_| PersistedCapability::McpSentRound),
			)
	}
}
impl RecoveryState {
	fn required_capabilities(&self) -> impl IntoIterator<Item = PersistedCapability> {
		// Degraded context (#234) is rejected by workers built before it. It is
		// omitted while empty, so a Run that never degraded needs nothing.
		self.outage
			.as_ref()
			.map(|_| PersistedCapability::OutageWait)
			.into_iter()
			.chain(
				self.outage
					.as_ref()
					.filter(|outage| outage.short_retries_exhausted)
					.map(|_| PersistedCapability::OutageRetryState),
			)
			.chain(
				self.wait_continuation
					.as_ref()
					.map(|_| PersistedCapability::WaitContinuation),
			)
			.chain(
				self.placement
					.as_ref()
					.map(|_| PersistedCapability::PlacementWait),
			)
			.chain((!self.degraded.is_empty()).then_some(PersistedCapability::DegradedContext))
			.chain(
				self.thread_event_cursor
					.map(|_| PersistedCapability::EventWait),
			)
			.chain(
				self.remote_task_fingerprint
					.as_ref()
					.map(|_| PersistedCapability::EventWait),
			)
			.chain(
				(!self.early_abandoned_tasks.is_empty())
					.then_some(PersistedCapability::EarlyUnassignedAbandonment),
			)
			.chain(
				(!self.connection_waited.is_empty()
					|| self.connection_wait.is_some()
					|| !self.connection_refusals.is_empty())
				.then_some(PersistedCapability::ConnectionWait),
			)
			.chain(
				(self.conductor_request.is_some() || self.conductor_refusals.is_some())
					.then_some(PersistedCapability::ConductorRequests),
			)
			.chain(
				self.completion_feedback
					.then_some(PersistedCapability::CompletionReviewWait),
			)
			.chain(
				self.main_inference
					.is_some()
					.then_some(PersistedCapability::MainInference),
			)
			.chain(
				self.public_skill_rendering
					.then_some(PersistedCapability::PublicSkillRendering),
			)
	}
}
impl RunState {
	/// Every `ToolCallState` a suspended or running state continues from.
	pub(super) fn tool_states(&self) -> Option<&ToolCallState> {
		match self {
			Self::ToolCall(s) => Some(s),
			Self::Waiting(wait) => match wait.as_ref() {
				WaitingState::Operation { resume, .. }
				| WaitingState::Approval { resume, .. }
				| WaitingState::ExternalAgentAllowance { resume, .. }
				| WaitingState::ProfileHold { resume, .. }
				| WaitingState::Reconciliation { resume, .. } => Some(resume),
				WaitingState::Timer {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Outage {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::TaskWait {
					resume: ResumeState::ToolCall(s),
					..
				}
				| WaitingState::Human {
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
				} => Some(s),
				_ => None,
			},
			_ => None,
		}
	}
}

/// The capability names a persisted state needs, kept as wire strings so a name
/// written by a newer build stays representable (and unmet) on an older one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct StateRequirements(Vec<String>);
impl StateRequirements {
	/// Derived from the state itself, so it cannot drift from what is saved.
	pub fn of(state: &RunState, recovery: &RecoveryState) -> Self {
		let needed: BTreeSet<PersistedCapability> = state
			.tool_states()
			.into_iter()
			.flat_map(ToolCallState::required_capabilities)
			.chain(recovery.required_capabilities())
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { .. })).then_some(PersistedCapability::OutageWait))
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::ExternalAgentAllowance { .. })).then_some(PersistedCapability::ExternalAgentAllowanceWait))
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Settle { .. })).then_some(PersistedCapability::SettleWait))
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::CompletionReview { .. })).then_some(PersistedCapability::CompletionReviewWait))
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::ProfileHold { .. })).then_some(PersistedCapability::ProfileHoldWait))
			.chain(matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Operation { .. } | WaitingState::TaskWait { .. })).then_some(PersistedCapability::EventWait))
			.collect();
		Self(needed.into_iter().map(|c| c.name().to_owned()).collect())
	}
	/// Reads only the stored requirement of a `pending` envelope; the state is not decoded.
	pub fn from_pending(pending: &Value) -> crate::Result<Self> {
		match pending.get("requires") {
			None => Ok(Self::default()),
			Some(value) => {
				let mut names: Vec<String> = serde_json::from_value(value.clone())
					.map_err(|_| crate::Error::Invalid("invalid capability requirement".into()))?;
				names.sort();
				names.dedup();
				Ok(Self(names))
			}
		}
	}
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
	pub fn names(&self) -> &[String] {
		&self.0
	}
	/// Every name here is also in `stored`.
	pub fn covered_by(&self, stored: &Self) -> bool {
		self.0.iter().all(|name| stored.0.contains(name))
	}
	/// Requirements the given worker capabilities do not cover.
	pub fn unmet(&self, supported: &[PersistedCapability]) -> Vec<String> {
		self.0
			.iter()
			.filter(|name| !supported.iter().any(|c| c.name() == name.as_str()))
			.cloned()
			.collect()
	}
}

/// Why a Run that no worker currently holds is not being claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum LeaseWait {
	/// Only a worker that understands these capabilities may claim the Run.
	CapableWorker { capabilities: Vec<String> },
}

/// A serde failure that means the writer knew a field or variant this build does not.
pub(super) fn is_unknown_shape(error: &serde_json::Error) -> bool {
	let message = error.to_string();
	error.is_data()
		&& (message.starts_with("unknown field") || message.starts_with("unknown variant"))
}
