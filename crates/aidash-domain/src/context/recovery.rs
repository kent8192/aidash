//! Typed context-recovery outcomes and the per-Run overflow allowance.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Why a Run paused instead of sending or acting on a provider request.
/// Each reason is final for its step; none of them is retried as transport.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error,
)]
#[schemars(rename = "ContextRecoveryFailure")]
#[serde(rename_all = "snake_case")]
pub enum Failure {
	#[error("The source selection Decider is unavailable")]
	SourceSelectionUnavailable,
	#[error("Source candidate disclosure is forbidden")]
	SourceSelectionForbidden,
	#[error("The exact source selection Decider is not approved")]
	SourceSelectionUnapproved,
	#[error("The source selection Decider call allowance is exhausted")]
	SourceSelectionCallsExhausted,
	#[error(
		"Mandatory context cannot fit the model window; reduce instructions, tools or pinned context"
	)]
	ContextUnreducible,
	#[error("The Decider is not approved")]
	DeciderUnapproved,
	#[error("The Decider call allowance is exhausted")]
	DeciderCallsExhausted,
	#[error("The Decider is unavailable")]
	DeciderUnavailable,
	#[error("The context Summary Stage is unavailable or not approved for this Run")]
	SummaryUnavailable,
	#[error("The Summary Allowance is exhausted")]
	SummaryAllowanceExhausted,
	#[error("The context summary was invalid or did not reduce the context")]
	SummaryInvalid,
	#[error("The provider still reported a context overflow after bounded recovery")]
	OverflowRetriesExhausted,
	#[error("The provider truncated its output; no tool call from it was dispatched")]
	OutputTruncated,
	#[error("The provider refused the request")]
	Refused,
}

impl Failure {
	pub const TASK_INTERVENTIONS: &[&str] = &["context_unreducible", "context_retry_exhausted"];
	/// Stable event and metric label.
	pub fn label(self) -> &'static str {
		match self {
			Self::SourceSelectionUnavailable => "source_selection_unavailable",
			Self::SourceSelectionForbidden => "source_selection_forbidden",
			Self::SourceSelectionUnapproved => "source_selection_unapproved",
			Self::SourceSelectionCallsExhausted => "source_selection_calls_exhausted",
			Self::ContextUnreducible => "context_unreducible",
			Self::DeciderUnapproved => "decider_unapproved",
			Self::DeciderCallsExhausted => "decider_calls_exhausted",
			Self::DeciderUnavailable => "decider_unavailable",
			Self::SummaryUnavailable => "summary_unavailable",
			Self::SummaryAllowanceExhausted => "summary_allowance_exhausted",
			Self::SummaryInvalid => "summary_invalid",
			Self::OverflowRetriesExhausted => "overflow_retries_exhausted",
			Self::OutputTruncated => "output_truncated",
			Self::Refused => "refused",
		}
	}
}

/// Only a confirmed default renews on accepted ordinary inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SummaryScope {
	UntilAccepted,
	Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryAllowance {
	pub scope: SummaryScope,
	pub limit: u32,
}

/// A snapshot of a single pause. A manual grant admits only the next dispatch
/// at precisely this consumption count, even across worker replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SummaryExhaustion {
	pub pause_id: uuid::Uuid,
	pub scope: SummaryScope,
	pub used: u64,
	pub limit: u32,
	pub last_reduction_tokens: Option<u64>,
	pub needed_tokens: u64,
}

impl SummaryAllowance {
	pub fn permits(self, used: u64, grant: Option<SummaryExhaustion>) -> bool {
		used < u64::from(self.limit)
			|| (self.scope == SummaryScope::UntilAccepted
				&& grant.is_some_and(|g| {
					g.scope == self.scope && g.limit == self.limit && g.used == used
				}))
	}
}

/// Internal recovery data. Only the content-free diagnostics cross the control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryBlock {
	pub details: SummaryExhaustion,
	pub retry_through: Option<u64>,
}

/// Per-Run state that bounds Context Overflow recovery. The effective window
/// shrink persists for the Run because its model binding is pinned; the
/// consecutive-overflow count resets after an accepted inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ContextRecoveryState")]
#[serde(deny_unknown_fields)]
pub struct RecoveryState {
	/// Effective window as thousandths of the configured request window.
	pub window_permille: u16,
	pub overflow_attempts: u8,
	/// Estimated request size of the last overflowing request.
	pub overflow_request_tokens: Option<u64>,
}

impl Default for RecoveryState {
	fn default() -> Self {
		Self {
			window_permille: 1000,
			overflow_attempts: 0,
			overflow_request_tokens: None,
		}
	}
}

impl RecoveryState {
	pub fn is_initial(&self) -> bool {
		*self == Self::default()
	}

	pub fn effective_window(&self, window: usize) -> usize {
		window.saturating_mul(usize::from(self.window_permille)) / 1000
	}

	/// Record a proven overflow and shrink the effective window. Returns false
	/// when the allowance is spent or the overflowing request did not shrink
	/// since the previous overflow, so recovery must pause instead of looping.
	pub fn overflowed(&mut self, request_tokens: u64, retries: u8, shrink_permille: u16) -> bool {
		if self.overflow_attempts >= retries
			|| self
				.overflow_request_tokens
				.is_some_and(|previous| request_tokens >= previous)
		{
			return false;
		}
		self.overflow_attempts += 1;
		self.overflow_request_tokens = Some(request_tokens);
		self.window_permille =
			(u32::from(self.window_permille) * u32::from(shrink_permille) / 1000) as u16;
		true
	}

	/// An accepted inference ends the current overflow episode.
	pub fn inference_accepted(&mut self) {
		self.overflow_attempts = 0;
		self.overflow_request_tokens = None;
	}
}

/// Pipeline stage that produced a Compaction Attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionStage")]
#[serde(rename_all = "snake_case")]
pub enum Stage {
	Prune,
	Summary,
}

impl Stage {
	pub fn label(self) -> &'static str {
		match self {
			Self::Prune => "prune",
			Self::Summary => "summary",
		}
	}
}

/// A Compaction Attempt recorded before provider I/O.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionAttempt")]
#[serde(deny_unknown_fields)]
pub struct Attempt {
	pub id: uuid::Uuid,
	pub run_id: uuid::Uuid,
	pub stage: Stage,
	pub policy_version: String,
	/// Exact provider pin, `id@version#definition-digest`.
	pub provider: String,
	pub source_from_seq: u64,
	pub source_through_seq: u64,
	pub base_revision: i64,
	pub observed_input_seq: i64,
	pub before_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionOutcome")]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Adopted,
	/// Valid, but the complete request still does not fit.
	Insufficient,
	/// Provider unavailable or the stage is not approved for this Run.
	Unavailable,
	/// Malformed, empty, dropped items, oversized or not reducing.
	Invalid,
	/// Authority changed before adoption.
	Unauthorized,
	/// Interrupted before settlement, found by a later attempt or lease recovery.
	Abandoned,
}

impl Outcome {
	pub fn label(self) -> &'static str {
		match self {
			Self::Adopted => "applied",
			Self::Insufficient => "insufficient",
			Self::Unavailable => "unavailable",
			Self::Invalid => "invalid",
			Self::Unauthorized => "unauthorized",
			Self::Abandoned => "abandoned",
		}
	}
}

/// How an Attempt ended. Only `Adopted` changes the saved Context Projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionSettlement")]
#[serde(deny_unknown_fields)]
pub struct Settlement {
	pub outcome: Outcome,
	/// Short machine label for invalid candidates, such as `dropped_item`.
	pub reason: Option<String>,
	pub candidate_digest: Option<String>,
	pub after_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn overflow_allowance_is_finite_and_requires_reduction() {
		let mut state = RecoveryState::default();
		assert!(state.overflowed(10_000, 2, 750));
		assert_eq!(state.effective_window(1000), 750);
		// A retry whose request did not shrink cannot consume another attempt.
		assert!(!state.overflowed(10_000, 2, 750));
		assert!(state.overflowed(7_000, 2, 750));
		assert_eq!(state.effective_window(1000), 562);
		assert!(!state.overflowed(5_000, 2, 750));
		state.inference_accepted();
		assert_eq!(state.effective_window(1000), 562);
		assert!(state.overflowed(5_000, 2, 750));
	}

	#[test]
	fn prune_only_policy_never_retries_overflow() {
		let mut state = RecoveryState::default();
		assert!(!state.overflowed(10_000, 0, 750));
		assert!(state.is_initial());
	}
}
