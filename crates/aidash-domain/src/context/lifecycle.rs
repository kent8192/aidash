//! Context Journal retention is independent of the Run's lossy projection.
use crate::task::TaskStatus;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
	Active,
	Closed,
	Archived,
	Expired,
	Erased,
}

impl JournalState {
	pub fn expired(self) -> bool {
		matches!(self, Self::Expired | Self::Erased)
	}

	/// Erasure can preempt normal retention. It never restores access.
	pub fn can_transition_to(self, next: Self) -> bool {
		use JournalState::*;
		matches!(
			(self, next),
			(Active, Closed | Erased)
				| (Closed, Archived | Expired | Erased)
				| (Archived, Expired | Erased)
				| (Expired, Erased)
		)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionOutcome {
	Pending,
	NotApplicable,
	Partial,
	CompleteEmpty,
	Complete,
	UnextractedExpired,
}

impl ExtractionOutcome {
	pub fn initial(status: TaskStatus, dreaming: bool) -> Self {
		if dreaming && !status.is_open() {
			Self::Pending
		} else {
			Self::NotApplicable
		}
	}
}

/// Workspace execution setting. Optional archives may fall back to expiration
/// only at the hard deadline. Mandatory ones must keep retrying.
#[derive(
	Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveMode {
	#[default]
	Disabled,
	Optional,
	Mandatory,
}

impl ExtractionOutcome {
	pub fn after_grace(self, hard_deadline: bool) -> Option<Self> {
		match self {
			Self::Pending | Self::Partial => hard_deadline.then_some(Self::UnextractedExpired),
			other => Some(other),
		}
	}
}

impl ArchiveMode {
	pub fn may_expire_without_archive(self, hard_deadline: bool) -> bool {
		self == Self::Disabled || (self == Self::Optional && hard_deadline)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn journal_lifecycle_hard_deadline_never_overrides_mandatory_archive() {
		for hard in [false, true] {
			assert!(!ArchiveMode::Mandatory.may_expire_without_archive(hard));
			assert_eq!(ArchiveMode::Optional.may_expire_without_archive(hard), hard);
			assert!(ArchiveMode::Disabled.may_expire_without_archive(hard));
			use ExtractionOutcome::*;
			for outcome in [Pending, Partial] {
				assert_eq!(
					outcome.after_grace(hard),
					hard.then_some(UnextractedExpired)
				);
			}
			for outcome in [NotApplicable, CompleteEmpty, Complete] {
				assert_eq!(outcome.after_grace(hard), Some(outcome));
			}
		}
	}

	#[test]
	fn journal_lifecycle_never_restores_removed_events() {
		use JournalState::*;
		for (from, allowed) in [
			(Active, vec![Closed, Erased]),
			(Closed, vec![Archived, Expired, Erased]),
			(Archived, vec![Expired, Erased]),
			(Expired, vec![Erased]),
			(Erased, vec![]),
		] {
			for to in [Active, Closed, Archived, Expired, Erased] {
				assert_eq!(from.can_transition_to(to), allowed.contains(&to));
			}
		}
	}

	#[test]
	fn journal_lifecycle_distinguishes_ineligible_extraction() {
		use ExtractionOutcome::*;
		for phase in [
			TaskStatus::Completed,
			TaskStatus::Failed,
			TaskStatus::Stopped,
		] {
			assert_eq!(ExtractionOutcome::initial(phase, true), Pending);
			assert_eq!(ExtractionOutcome::initial(phase, false), NotApplicable);
		}
		for phase in [TaskStatus::Active, TaskStatus::WaitingForHuman] {
			assert_eq!(ExtractionOutcome::initial(phase, true), NotApplicable);
		}
	}
}
