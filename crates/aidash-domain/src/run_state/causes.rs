//! Why a Run waits now, why it last had to try again, and why it ended
//! (#1848). Each answers one question, so a retry never stands in for the
//! end of a Run and an end never hides behind the last retry.
use super::{
	OutageCadence, RecoveryState, ResumeWait, RunActivity, RunControlState, RunState, WaitingState,
};
use crate::deliverable::Completion;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The three causes a Run records in place of a single error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunCauses {
	/// What the Run waits for now. Cleared by any save that does not wait.
	#[serde(default)]
	pub current_wait: Option<CurrentWait>,
	/// The most recent failure the Run tried again after. Kept after the Run
	/// ends, beside the Terminal Cause, never in place of it.
	#[serde(default)]
	pub last_transient_error: Option<TransientError>,
	/// Why the Run ended, decided once from its final completion, its
	/// cancellation or a failure that ends it.
	#[serde(default)]
	pub terminal_cause: Option<TerminalCause>,
	/// Calls that are not replay-safe and did not record their outcome
	/// before the Run stopped or moved on (#1195). They may have partly
	/// happened. Not a cause of a wait or an end, so kept beside them.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub unrecorded_calls: Vec<UnrecordedCall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrecordedCall {
	pub tool: String,
	/// The Run thought again past the call instead of stopping.
	pub moved_on: bool,
}

/// What a Run waits for, with the sentence the Run's own readers see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CurrentWait {
	pub kind: WaitKind,
	/// Shown to callers that may read the Run, like the error it replaces.
	pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
	/// The database was busy or unreachable.
	Database,
	/// Another step held the Run's execution state.
	ExecutionState,
	/// Room for the Task's Pod.
	PodCapacity,
	/// A model provider asked the Run to slow down or failed for a moment.
	Provider,
	/// A Tool endpoint asked the Run to try later.
	ToolEndpoint,
	/// Every Decider Route was unavailable.
	Decider,
	/// Another Node did not answer.
	Node,
	/// The semantic context service.
	Semantic,
	/// A service the Run depends on, shared with other Runs.
	Service,
	/// A Budget at its Hard Limit.
	Budget,
	/// A plan's usage limit.
	PlanAllowance,
	/// A person: a pause, a question or a decision.
	Person,
	/// The Node's identity status, which the Run resumes from by itself.
	IdentityStatus,
	/// The Account that started the Run is suspended (ADR 0132).
	AccountSuspended,
	/// Delivering the Run's failure to its Task.
	Delivery,
	/// The Card Writer has yet to end the Run and settle the work it held
	/// (Settle Wait, ADR 0222). No worker runs the Run meanwhile.
	Settle,
}

/// The fixed code of a failure the Run tried again after. The API shows
/// only the code: the failure's text can name things a reader of the Run
/// may not see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TransientError {
	Database,
	ExecutionState,
	Provider,
	ProviderThrottle,
	ToolEndpoint,
	Decider,
	Node,
	Service,
	Semantic,
	PodCapacity,
	Delivery,
}

/// Why a Run ended, and the Completion Message that says so when there is one.
/// An end no Completion Message describes keeps its own words instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TerminalCause {
	pub kind: TerminalKind,
	/// The Completion Message, read under its own checks. Lists and other
	/// Nodes see the kind only.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub message: Option<Uuid>,
	/// What ended the Run, in words no Completion Message holds: the failure
	/// Aidash or the database met, or the reason the Agent declared before
	/// its completion was saved. Run details show it under their read
	/// checks; lists and other Nodes never do.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	/// The boundary the failure came from, kept typed so the settlement can
	/// tell whether the same Goal may run again (#1736). Lists and other Nodes
	/// never see it here.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub failure: Option<crate::settlement::BoundaryFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
	/// The Agent declared it could not reach the goal.
	CouldNot,
	/// The Decider judged the goal impossible.
	GoalImpossible,
	/// Aidash ended the Run as failed.
	HarnessFailure,
	/// A person stopped the Run at a Budget's Hard Limit.
	BudgetStop,
	Cancelled,
	/// The Run's work was left with no one allowed to finish it.
	OrphanedWork,
	/// Settling the Run's Card kept failing.
	SettleFailed,
	/// A database failure that waiting could not fix.
	DatabaseError,
}

/// The pause reason of a Run that waits for its identity status.
pub const IDENTITY_STATUS_UNAVAILABLE: &str = "identity status unavailable";
/// The pause reason of a Run whose Account is suspended.
pub const ACCOUNT_SUSPENDED: &str = "account_suspended";

impl CurrentWait {
	/// The wait a pause for `reason` records. Two reasons are resumed by
	/// Aidash itself and are told apart by their kind, never by their text.
	pub fn paused(reason: &str) -> Self {
		let kind = match reason {
			IDENTITY_STATUS_UNAVAILABLE => WaitKind::IdentityStatus,
			ACCOUNT_SUSPENDED => WaitKind::AccountSuspended,
			_ => WaitKind::Person,
		};
		Self {
			kind,
			detail: reason.to_owned(),
		}
	}
}

impl TerminalCause {
	pub fn new(kind: TerminalKind) -> Self {
		Self {
			kind,
			message: None,
			detail: None,
			failure: None,
		}
	}

	/// A failure that ended the Run, with what went wrong.
	pub fn failed(kind: TerminalKind, detail: impl Into<String>) -> Self {
		Self {
			detail: Some(detail.into()),
			..Self::new(kind)
		}
	}

	/// The same cause, naming the boundary its failure came from. Readers of a
	/// Run see its causes, so every refusal is recorded alike and the reason
	/// for it stays in the logs (ADR 0120).
	pub fn from_boundary(self, failure: crate::settlement::BoundaryFailure) -> Self {
		use crate::settlement::{BoundaryFailure, ForbiddenReason};
		Self {
			failure: Some(match failure {
				BoundaryFailure::Authority(_) => {
					BoundaryFailure::Authority(ForbiddenReason::PolicyDenied)
				}
				other => other,
			}),
			..self
		}
	}

	/// The cause the Agent's own declaration of `could_not` sets, before any
	/// completion is saved, so a later failure or cancel cannot replace it
	/// (#1848).
	pub fn declared(declaration: Option<&crate::goal::OutcomeDeclaration>) -> Option<Self> {
		let declaration = declaration
			.filter(|declared| declared.outcome == crate::goal::TaskOutcome::CouldNot)?;
		Some(Self {
			detail: declaration.reason.clone(),
			..Self::new(TerminalKind::CouldNot)
		})
	}

	/// The cause a final completion carries, if it ends the Run as failed.
	/// A declaration of `could_not` wins over a later judgment, and Aidash's
	/// own failure over both, as `Completion::failed` orders them.
	pub fn of_completion(completion: &Completion) -> Option<Self> {
		use crate::goal::TaskOutcome;
		use crate::goal::Verdict;
		let kind = if completion.harness_failure.is_some() {
			TerminalKind::HarnessFailure
		} else if completion.outcome == Some(TaskOutcome::CouldNot) {
			TerminalKind::CouldNot
		} else if completion
			.verdict
			.as_ref()
			.is_some_and(|judgment| judgment.verdict == Verdict::Impossible)
		{
			TerminalKind::GoalImpossible
		} else {
			return None;
		};
		Some(Self {
			message: Some(completion.message_id),
			..Self::new(kind)
		})
	}
}

impl RunCauses {
	/// A worker pause replaced the displayed reason, while a human stop left
	/// the previous wait intact. Rebuild only the released diagnostic, after
	/// applying retry resets, using the same precedence as RunActivity.
	pub(super) fn resumed_wait(
		&self,
		state: &RunState,
		recovery: &RecoveryState,
		source: crate::ControlSource,
		egress: bool,
	) -> ResumeWait {
		let Some(current) = &self.current_wait else {
			return ResumeWait::Keep;
		};
		let activity = RunActivity::derive(state, recovery, RunControlState::Active, None);
		if !matches!(activity, RunActivity::Suspended(_)) {
			return ResumeWait::Clear;
		}
		match current.kind {
			WaitKind::Person
				if source == crate::ControlSource::System || activity.waits_on_system() => {}
			WaitKind::IdentityStatus | WaitKind::AccountSuspended => {}
			WaitKind::Budget if egress => {}
			_ => return ResumeWait::Keep,
		}
		let (kind, detail) = if let RunState::Waiting(wait) = state {
			match wait.as_ref() {
				WaitingState::FailureDelivery { .. } => {
					(WaitKind::Delivery, "Waiting to deliver the Run failure")
				}
				WaitingState::Settle { .. } => (WaitKind::Settle, "Waiting for settlement"),
				WaitingState::Human { .. } | WaitingState::Reconciliation { .. } => {
					(WaitKind::Person, "Waiting for an answer")
				}
				WaitingState::Approval { .. } => (WaitKind::Person, "Waiting for approval"),
				WaitingState::Timer { .. } => (WaitKind::Service, "Waiting for a timer"),
				WaitingState::ExternalAgentAllowance { .. }
				| WaitingState::Outage {
					cadence: OutageCadence::PlanAllowance,
					..
				} => (WaitKind::PlanAllowance, "Waiting for plan allowance"),
				WaitingState::Outage {
					cadence: OutageCadence::Budget,
					..
				} => (WaitKind::Budget, "Waiting for budget"),
				WaitingState::Outage { .. }
				| WaitingState::Dependencies { .. }
				| WaitingState::ProfileHold { .. } => (WaitKind::Service, "Waiting for a dependency"),
				WaitingState::TaskWait { .. } | WaitingState::Operation { .. } => {
					(WaitKind::ExecutionState, "Waiting for execution progress")
				}
			}
		} else if recovery.placement.is_some() {
			(WaitKind::PodCapacity, "Waiting for placement capacity")
		} else {
			let kind = match self.last_transient_error {
				Some(TransientError::Provider | TransientError::ProviderThrottle) => {
					WaitKind::Provider
				}
				Some(TransientError::Database) => WaitKind::Database,
				Some(TransientError::PodCapacity) => WaitKind::PodCapacity,
				Some(TransientError::ToolEndpoint) => WaitKind::ToolEndpoint,
				Some(TransientError::Decider) => WaitKind::Decider,
				Some(TransientError::Node) => WaitKind::Node,
				Some(TransientError::Service) => WaitKind::Service,
				Some(TransientError::Semantic) => WaitKind::Semantic,
				Some(TransientError::Delivery) => WaitKind::Delivery,
				Some(TransientError::ExecutionState) | None => WaitKind::ExecutionState,
			};
			(kind, "Waiting for the scheduled retry")
		};
		ResumeWait::Restore(CurrentWait {
			kind,
			detail: detail.into(),
		})
	}

	/// What a list of Runs shows: the Terminal Cause's kind, without its
	/// Completion Message.
	pub fn listed(&self) -> Self {
		Self {
			terminal_cause: self
				.terminal_cause
				.as_ref()
				.map(|cause| TerminalCause::new(cause.kind)),
			..self.clone()
		}
	}

	/// What another Node may see: as [`Self::listed`], with `sentence` in
	/// place of the wait's own text and no tool names.
	pub fn redact(&self, sentence: &str) -> Self {
		let mut listed = self.listed();
		if let Some(wait) = &mut listed.current_wait {
			wait.detail = sentence.to_owned();
		}
		listed.unrecorded_calls.clear();
		listed
	}

	/// The same causes without their texts, for a Run whose journal is erased.
	/// The kinds, the Completion Message and the typed failure hold none.
	pub fn erase(&mut self) {
		if let Some(wait) = &mut self.current_wait {
			wait.detail = "[erased]".into();
		}
		if let Some(cause) = &mut self.terminal_cause {
			cause.detail = None;
		}
		self.unrecorded_calls.clear();
	}

	/// Why the Run waits now, in its own words.
	pub fn wait_detail(&self) -> Option<&str> {
		self.current_wait.as_ref().map(|wait| wait.detail.as_str())
	}

	/// Why the Run ended, if it has.
	pub fn ended_by(&self) -> Option<TerminalKind> {
		self.terminal_cause.as_ref().map(|cause| cause.kind)
	}

	/// What the Run says about itself in words: why it waits, else what
	/// ended it.
	pub fn explanation(&self) -> Option<&str> {
		self.wait_detail().or(self.end_detail())
	}

	/// The words that ended the Run when no Completion Message holds them:
	/// what failed, or the reason a could_not declared before its
	/// completion was saved.
	pub fn end_detail(&self) -> Option<&str> {
		self.terminal_cause.as_ref()?.detail.as_deref()
	}

	/// Record a wait and the failure that caused it.
	pub fn wait(
		&mut self,
		kind: WaitKind,
		detail: impl Into<String>,
		error: Option<TransientError>,
	) {
		self.current_wait = Some(CurrentWait {
			kind,
			detail: detail.into(),
		});
		if error.is_some() {
			self.last_transient_error = error;
		}
	}

	/// End the Run for `cause`, unless an earlier cause already ended it: a
	/// `could_not` declared first stays the cause of a later cancel (#1848).
	pub fn end(&mut self, cause: TerminalCause) {
		self.current_wait = None;
		if self.terminal_cause.is_none() {
			self.terminal_cause = Some(cause);
		}
	}
}

#[cfg(test)]
mod tests;
