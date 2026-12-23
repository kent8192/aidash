//! Which disposition a Run attempt or Queue Item ended with, read from the
//! causes its Run recorded (ADR 0253 Section 2, #1736, #1848).

use super::{
	failure::{
		ApplicationFailureCode, BoundaryFailure, BudgetFailureCode, DatabaseFailureCode,
		FoldFailureCode,
	},
	record::{
		AdoptedVerdictRef, CancelReason, NonEmptyReason, QueueItemDisposition, RunDisposition,
	},
};
use crate::{
	Error, Result, RunPhase,
	deliverable::Completion,
	goal::OutcomeDeclaration,
	run_state::{RunCauses, TerminalKind},
};

/// Everything the end of an attempt is judged by.
#[derive(Debug, Clone, Default)]
pub struct AttemptEvidence<'a> {
	pub causes: Option<&'a RunCauses>,
	pub completion: Option<&'a Completion>,
	pub declared: Option<&'a OutcomeDeclaration>,
	/// The verdict the settlement transaction read as adopted.
	pub adopted: Option<AdoptedVerdictRef>,
	/// Why the attempt was cancelled, when the caller knows more than that it was.
	pub cancelled: Option<CancelReason>,
	/// Set when settling the Card found the work with no one to finish it.
	pub orphaned: Option<&'a str>,
	/// The Home predates Federation v3: it adopted the verdict but returned no
	/// identity for it, so this Node can quote the verdict but not refer to it.
	pub unidentified_verdict: bool,
	/// The Fold of a completed Queue Item left conflicts behind.
	pub fold_conflict: bool,
}

fn words(candidates: [Option<&str>; 3], otherwise: &str) -> Result<NonEmptyReason> {
	const LIMIT: usize = 2_000;
	candidates
		.into_iter()
		.flatten()
		.find(|text| !text.trim().is_empty())
		.map_or_else(
			|| NonEmptyReason::parse(otherwise),
			|text| NonEmptyReason::parse(text.trim().chars().take(LIMIT).collect::<String>()),
		)
}

impl AttemptEvidence<'_> {
	fn verdict_required(&self) -> Result<AdoptedVerdictRef> {
		self.adopted.clone().ok_or_else(|| {
			Error::Conflict("An impossible Goal settles only with its adopted verdict".into())
		})
	}

	fn could_not(&self) -> Result<NonEmptyReason> {
		words(
			[
				self.completion.and_then(|c| c.outcome_reason.as_deref()),
				self.causes.and_then(RunCauses::end_detail),
				self.declared.and_then(|d| d.reason.as_deref()),
			],
			"The Agent declared that it could not reach the goal.",
		)
	}

	/// The kind that ended the attempt. A completion speaks for itself; the
	/// Run's causes decide where none was saved. They also say which technical
	/// failure a failed completion had, but what the Agent declared before that
	/// failure is not how the attempt ended.
	fn kind(&self) -> Option<TerminalKind> {
		use crate::run_state::TerminalCause;
		let caused = self.causes.and_then(RunCauses::ended_by);
		match self.completion.and_then(TerminalCause::of_completion) {
			Some(TerminalCause {
				kind: TerminalKind::HarnessFailure,
				..
			}) => caused
				.filter(|kind| *kind != TerminalKind::CouldNot)
				.or(Some(TerminalKind::HarnessFailure)),
			Some(cause) => Some(cause.kind),
			None => {
				caused.or_else(|| TerminalCause::declared(self.declared).map(|cause| cause.kind))
			}
		}
	}

	/// The recorded failure. An end without one is unclassified, which needs a
	/// person: a guessed outage would let the same work start again by itself.
	fn failure(&self, kind: Option<TerminalKind>) -> BoundaryFailure {
		let recorded = self
			.causes
			.and_then(|causes| causes.terminal_cause.as_ref())
			.and_then(|cause| cause.failure.clone());
		recorded.unwrap_or(match kind {
			Some(TerminalKind::SettleFailed) => {
				BoundaryFailure::Application(ApplicationFailureCode::SettlementFailed)
			}
			Some(TerminalKind::DatabaseError) => {
				BoundaryFailure::Database(DatabaseFailureCode::InvariantViolation)
			}
			_ => BoundaryFailure::Application(ApplicationFailureCode::Unclassified),
		})
	}

	/// The disposition of a Run attempt that ends in `phase`.
	pub fn run(&self, phase: RunPhase) -> Result<RunDisposition> {
		if let Some(reason) = self.orphaned {
			return Ok(RunDisposition::OrphanedWork {
				reason: words(
					[Some(reason), None, None],
					"The work lost everybody who could finish it.",
				)?,
			});
		}
		match phase {
			RunPhase::Completed => Ok(RunDisposition::Completed {
				verdict_ref: self.adopted.clone(),
			}),
			RunPhase::Cancelled => Ok(RunDisposition::Cancelled {
				reason: self
					.cancelled
					.clone()
					.unwrap_or(CancelReason::RequesterCancelled),
			}),
			RunPhase::Failed => {
				let kind = self.kind();
				Ok(match kind {
					Some(TerminalKind::CouldNot) => RunDisposition::CouldNot {
						reason: self.could_not()?,
					},
					Some(TerminalKind::GoalImpossible)
						if self.adopted.is_none() && self.unidentified_verdict =>
					{
						RunDisposition::CouldNot {
							reason: words(
								[
									self.completion
										.and_then(|c| c.verdict.as_ref())
										.map(|judgment| judgment.reason.as_str()),
									self.causes.and_then(RunCauses::end_detail),
									None,
								],
								"The Home judged the goal impossible.",
							)?,
						}
					}
					Some(TerminalKind::GoalImpossible) => RunDisposition::GoalImpossible {
						verdict_ref: self.verdict_required()?,
					},
					Some(TerminalKind::BudgetStop) => RunDisposition::BudgetStop,
					Some(TerminalKind::OrphanedWork) => RunDisposition::OrphanedWork {
						reason: words(
							[
								self.causes.and_then(RunCauses::end_detail),
								self.completion.and_then(|c| c.outcome_reason.as_deref()),
								None,
							],
							"The work lost everybody who could finish it.",
						)?,
					},
					Some(
						TerminalKind::HarnessFailure
						| TerminalKind::Cancelled
						| TerminalKind::SettleFailed
						| TerminalKind::DatabaseError,
					)
					| None => match self.failure(kind) {
						BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached) => {
							RunDisposition::BudgetStop
						}
						failure => RunDisposition::Failed { failure },
					},
				})
			}
			RunPhase::Ready | RunPhase::Thinking | RunPhase::ToolCall | RunPhase::Waiting => Err(
				Error::Invalid("Only a terminal Run attempt can be settled".into()),
			),
		}
	}

	/// The disposition of a Queue Item whose own attempt ends in `phase`. An
	/// item has no Budget and no Card of its own, so those ends are failures.
	pub fn queue_item(&self, phase: RunPhase) -> Result<QueueItemDisposition> {
		Ok(match self.run(phase)? {
			RunDisposition::Completed { .. } if self.fold_conflict => {
				QueueItemDisposition::Failed {
					failure: BoundaryFailure::Fold(FoldFailureCode::Conflict),
				}
			}
			RunDisposition::Completed { verdict_ref } => {
				QueueItemDisposition::Completed { verdict_ref }
			}
			RunDisposition::CouldNot { reason } => QueueItemDisposition::CouldNot { reason },
			RunDisposition::GoalImpossible { verdict_ref } => {
				QueueItemDisposition::GoalImpossible { verdict_ref }
			}
			RunDisposition::Cancelled { reason } => QueueItemDisposition::Cancelled { reason },
			RunDisposition::BudgetStop => QueueItemDisposition::Failed {
				failure: BoundaryFailure::Budget(BudgetFailureCode::HardLimitReached),
			},
			RunDisposition::OrphanedWork { .. } => QueueItemDisposition::Failed {
				failure: BoundaryFailure::Application(ApplicationFailureCode::SettlementFailed),
			},
			RunDisposition::Failed { failure } => QueueItemDisposition::Failed { failure },
		})
	}
}
