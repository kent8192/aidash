//! Why a Task Plan or Playbook tool refused a call before it took effect.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanRefusal {
	TaskStillActive { words: String },
	ObservationOwed { words: String },
	UnresolvedTaint { count: usize },
	ProposalNotUnderReview,
	ProposalNotOpen,
	ResultOfUnstartedTask,
	ResultNotPublishedByProducer,
	ProducerStopping,
	ApprovalRequired { words: String },
	ResultRequired { words: String },
	NoPlaybooks,
	OmissionNotPending,
	EndedWithoutObservation { words: String },
	NothingToWaitOn,
	OpenConductorRequests { words: String },
	StoredChangeDiffers { proposal: Uuid },
	OwnTeamRunning,
	NotEligibleForMigration { words: String },
	NotStarted { words: String },
	DocumentInvalid { words: String },
	NoPlaybookTaskCanStart,
	NotApplied { words: String },
	ObservationStopNotOwnDuty,
	NoPlaybookDraft,
	PlaybookDraftUnread,
}

impl Explain for PlanRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::TaskStillActive { words } => quoting(
				agent_code!("plan_task_still_active"),
				statement!("The Task quoted here is still active in the committed plan."),
				MaySucceed,
				words,
			),
			Self::ObservationOwed { words } => quoting(
				agent_code!("plan_task_owes_observation"),
				statement!("The Task quoted here still needs its declared Duty observation."),
				MaySucceed,
				words,
			),
			Self::UnresolvedTaint { count } => plain(
				agent_code!("plan_unresolved_taint"),
				statement!(
					"Completing the parent Task is blocked by {count} unresolved confirmed Deliverable Taints.",
					count = *count
				),
				MaySucceed,
			),
			Self::ProposalNotUnderReview => plain(
				agent_code!("proposal_not_under_review"),
				statement!("This proposal is not under review."),
				FailsAgain,
			),
			Self::ProposalNotOpen => plain(
				agent_code!("proposal_not_open"),
				statement!("This Task Plan proposal is no longer open."),
				FailsAgain,
			),
			Self::ResultOfUnstartedTask => plain(
				agent_code!("result_of_unstarted_task"),
				statement!("The result belongs to a Task that has not started."),
				MaySucceed,
			),
			Self::ResultNotPublishedByProducer => plain(
				agent_code!("result_not_published_by_producer"),
				statement!("The result was not published by the producing Task."),
				FailsAgain,
			),
			Self::ProducerStopping => plain(
				agent_code!("producer_stopping_or_retired"),
				statement!("The producing Task is stopping or retired."),
				FailsAgain,
			),
			Self::ApprovalRequired { words } => quoting(
				agent_code!("plan_approval_required"),
				statement!(
					"A Task requires a current approval on this Card; both are quoted here."
				),
				MaySucceed,
				words,
			),
			Self::ResultRequired { words } => quoting(
				agent_code!("plan_result_required"),
				statement!(
					"A Task requires a confirmed result that it does not have; the Task, the result and its producer are quoted here."
				),
				MaySucceed,
				words,
			),
			Self::NoPlaybooks => plain(
				agent_code!("thread_has_no_playbooks"),
				statement!("This Thread has no Playbooks."),
				FailsAgain,
			),
			Self::OmissionNotPending => plain(
				agent_code!("playbook_omission_not_pending"),
				statement!("Only pending Playbook Tasks may be omitted."),
				FailsAgain,
			),
			Self::EndedWithoutObservation { words } => quoting(
				agent_code!("plan_task_ended_without_observation"),
				statement!(
					"The Task quoted here ended without starting its declared Duty observation."
				),
				FailsAgain,
				words,
			),
			Self::NothingToWaitOn => plain(
				agent_code!("plan_nothing_to_wait_on"),
				statement!("There is no active work or Duty observation to wait on."),
				FailsAgain,
			),
			Self::OpenConductorRequests { words } => quoting(
				agent_code!("plan_open_conductor_requests"),
				statement!("Open Conductor Requests block this call; they are quoted here."),
				MaySucceed,
				words,
			),
			Self::StoredChangeDiffers { proposal } => plain(
				agent_code!("plan_change_differs_from_proposal"),
				statement!(
					"Proposal {proposal} is applied as it was written, and this change differs from it. task_plan_reject rejects it.",
					proposal = *proposal
				),
				FailsAgain,
			),
			Self::OwnTeamRunning => plain(
				agent_code!("plan_own_team_running"),
				statement!(
					"This Thread's own team is still running, so no Task starts. team_stop stops it; its work can also be added to the Task Plan."
				),
				MaySucceed,
			),
			Self::NotEligibleForMigration { words } => quoting(
				agent_code!("plan_task_not_eligible_for_migration"),
				statement!("The Task quoted here is not eligible for migration."),
				FailsAgain,
				words,
			),
			Self::NotStarted { words } => quoting(
				agent_code!("plan_task_not_started"),
				statement!("The Task quoted here has not started, so it has no work to migrate."),
				MaySucceed,
				words,
			),
			Self::DocumentInvalid { words } => quoting(
				agent_code!("task_plan_invalid"),
				statement!("The Task Plan did not pass its checks; the findings are quoted here."),
				FailsAgain,
				words,
			),
			Self::NoPlaybookTaskCanStart => plain(
				agent_code!("playbook_no_task_can_start"),
				statement!("No Task in this Playbook can start."),
				MaySucceed,
			),
			Self::NotApplied { words } => quoting(
				agent_code!("task_plan_not_applied"),
				statement!(
					"The Task Plan was not applied; the result of applying it is quoted here."
				),
				Unknown,
				words,
			),
			Self::ObservationStopNotOwnDuty => plain(
				agent_code!("observation_stop_not_own_duty"),
				statement!(
					"Only a Duty created by this Task Plan may stop when its observations end."
				),
				FailsAgain,
			),
			Self::NoPlaybookDraft => plain(
				agent_code!("no_playbook_draft"),
				statement!("No Playbook draft is pending."),
				FailsAgain,
			),
			Self::PlaybookDraftUnread => plain(
				agent_code!("playbook_draft_unread"),
				statement!("The latest Playbook draft request is not yet read."),
				MaySucceed,
			),
		}
	}
}

impl PlanRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Plan(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::task_still_active(
		PlanRefusal::TaskStillActive { words: "w".into() },
		"plan_task_still_active",
		"The Task quoted here is still active in the committed plan."
	)]
	#[case::observation_owed(
		PlanRefusal::ObservationOwed { words: "w".into() },
		"plan_task_owes_observation",
		"The Task quoted here still needs its declared Duty observation."
	)]
	#[case::unresolved_taint(
		PlanRefusal::UnresolvedTaint { count: 1 },
		"plan_unresolved_taint",
		"Completing the parent Task is blocked by 1 unresolved confirmed Deliverable Taints."
	)]
	#[case::proposal_not_under_review(
		PlanRefusal::ProposalNotUnderReview,
		"proposal_not_under_review",
		"This proposal is not under review."
	)]
	#[case::proposal_not_open(
		PlanRefusal::ProposalNotOpen,
		"proposal_not_open",
		"This Task Plan proposal is no longer open."
	)]
	#[case::result_of_unstarted_task(
		PlanRefusal::ResultOfUnstartedTask,
		"result_of_unstarted_task",
		"The result belongs to a Task that has not started."
	)]
	#[case::result_not_published_by_producer(
		PlanRefusal::ResultNotPublishedByProducer,
		"result_not_published_by_producer",
		"The result was not published by the producing Task."
	)]
	#[case::producer_stopping(
		PlanRefusal::ProducerStopping,
		"producer_stopping_or_retired",
		"The producing Task is stopping or retired."
	)]
	#[case::approval_required(
		PlanRefusal::ApprovalRequired { words: "w".into() },
		"plan_approval_required",
		"A Task requires a current approval on this Card; both are quoted here."
	)]
	#[case::result_required(
		PlanRefusal::ResultRequired { words: "w".into() },
		"plan_result_required",
		"A Task requires a confirmed result that it does not have; the Task, the result and its producer are quoted here."
	)]
	#[case::no_playbooks(
		PlanRefusal::NoPlaybooks,
		"thread_has_no_playbooks",
		"This Thread has no Playbooks."
	)]
	#[case::omission_not_pending(
		PlanRefusal::OmissionNotPending,
		"playbook_omission_not_pending",
		"Only pending Playbook Tasks may be omitted."
	)]
	#[case::ended_without_observation(
		PlanRefusal::EndedWithoutObservation { words: "w".into() },
		"plan_task_ended_without_observation",
		"The Task quoted here ended without starting its declared Duty observation."
	)]
	#[case::nothing_to_wait_on(
		PlanRefusal::NothingToWaitOn,
		"plan_nothing_to_wait_on",
		"There is no active work or Duty observation to wait on."
	)]
	#[case::open_conductor_requests(
		PlanRefusal::OpenConductorRequests { words: "w".into() },
		"plan_open_conductor_requests",
		"Open Conductor Requests block this call; they are quoted here."
	)]
	#[case::stored_change_differs(
		PlanRefusal::StoredChangeDiffers { proposal: Uuid::nil() },
		"plan_change_differs_from_proposal",
		"Proposal 00000000-0000-0000-0000-000000000000 is applied as it was written, and this change differs from it. task_plan_reject rejects it."
	)]
	#[case::own_team_running(
		PlanRefusal::OwnTeamRunning,
		"plan_own_team_running",
		"This Thread's own team is still running, so no Task starts. team_stop stops it; its work can also be added to the Task Plan."
	)]
	#[case::not_eligible_for_migration(
		PlanRefusal::NotEligibleForMigration { words: "w".into() },
		"plan_task_not_eligible_for_migration",
		"The Task quoted here is not eligible for migration."
	)]
	#[case::not_started(
		PlanRefusal::NotStarted { words: "w".into() },
		"plan_task_not_started",
		"The Task quoted here has not started, so it has no work to migrate."
	)]
	#[case::document_invalid(
		PlanRefusal::DocumentInvalid { words: "w".into() },
		"task_plan_invalid",
		"The Task Plan did not pass its checks; the findings are quoted here."
	)]
	#[case::no_playbook_task_can_start(
		PlanRefusal::NoPlaybookTaskCanStart,
		"playbook_no_task_can_start",
		"No Task in this Playbook can start."
	)]
	#[case::not_applied(
		PlanRefusal::NotApplied { words: "w".into() },
		"task_plan_not_applied",
		"The Task Plan was not applied; the result of applying it is quoted here."
	)]
	#[case::observation_stop_not_own_duty(
		PlanRefusal::ObservationStopNotOwnDuty,
		"observation_stop_not_own_duty",
		"Only a Duty created by this Task Plan may stop when its observations end."
	)]
	#[case::no_playbook_draft(
		PlanRefusal::NoPlaybookDraft,
		"no_playbook_draft",
		"No Playbook draft is pending."
	)]
	#[case::playbook_draft_unread(
		PlanRefusal::PlaybookDraftUnread,
		"playbook_draft_unread",
		"The latest Playbook draft request is not yet read."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: PlanRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
