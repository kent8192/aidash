//! Context Journal retention is independent of the Run's lossy projection.
use crate::RunPhase;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
	pub fn initial(phase: RunPhase, dreaming: bool) -> Self {
		if dreaming && phase != RunPhase::Cancelled {
			Self::Pending
		} else {
			Self::NotApplicable
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
		for phase in [RunPhase::Completed, RunPhase::Failed] {
			assert_eq!(ExtractionOutcome::initial(phase, true), Pending);
			assert_eq!(ExtractionOutcome::initial(phase, false), NotApplicable);
		}
		assert_eq!(
			ExtractionOutcome::initial(RunPhase::Cancelled, true),
			NotApplicable
		);
	}
}
