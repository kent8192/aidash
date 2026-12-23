//! Why a team or Topology tool refused a call before it took effect.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamToolRefusal {
	ExchangeThreadUnreadable {
		words: String,
	},
	RecipientMemoryUnreadable {
		words: String,
	},
	RecipientDependencyUnreadable {
		words: String,
	},
	TopologyNotApplied {
		words: String,
	},
	ConfiguratorFixed,
	PlaybooksChosen,
	SavedTeamNotSingle,
	GoalNotAgreed,
	TaskPlanActive,
	TeamStoppedUsePlan,
	MigrationWithoutTopology,
	HandoffWithoutTeam,
	WhyNotRewritten {
		words: String,
	},
	RequestOrEvidenceMissing,
	RequestMissing,
	RequestUnavailable,
	TeamWhyNotRewritten,
	TeamOfOtherConductor {
		thread: Uuid,
		revision: u64,
	},
	TeamHasEndedMember {
		thread: Uuid,
		revision: u64,
		words: String,
	},
	SimultaneousQuestions,
	NoSuccessorForAnswer,
	RecordOutsideThread {
		words: String,
	},
	RecordInCreatorThread,
	Rejected {
		words: String,
	},
	ResultUnreadable {
		message: Uuid,
		words: String,
	},
	ExternalItemUnanswerable {
		words: String,
	},
	ResultNotFromExitPoint,
	FileRecipientNotRelated,
	FileRecipientWithoutRun {
		words: String,
	},
	TeamStopped,
	AskIntoQueue,
	OutputOutsideItem,
	ReplyCannotAttach,
}

impl Explain for TeamToolRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::ExchangeThreadUnreadable { words } => quoting(
				agent_code!("handoff_exchange_thread_unreadable"),
				statement!(
					"The work was not handed over: the recipient, quoted here, cannot read the exchange Thread."
				),
				FailsAgain,
				words,
			),
			Self::RecipientMemoryUnreadable { words } => quoting(
				agent_code!("handoff_memory_unreadable"),
				statement!(
					"The work was not handed over: the recipient cannot read a Built-in Memory fact that a member Run recalled, both quoted here. That member Run keeps the fact for as long as it lasts."
				),
				FailsAgain,
				words,
			),
			Self::RecipientDependencyUnreadable { words } => quoting(
				agent_code!("handoff_dependency_unreadable"),
				statement!(
					"The work was not handed over: the recipient cannot read something the work depends on; both are quoted here."
				),
				FailsAgain,
				words,
			),
			Self::TopologyNotApplied { words } => quoting(
				agent_code!("topology_not_applied"),
				statement!(
					"The Topology was not applied; the result of applying it is quoted here."
				),
				Unknown,
				words,
			),
			Self::ConfiguratorFixed => plain(
				agent_code!("configurator_topology_fixed"),
				statement!("The Tenant Configurator has a fixed Topology."),
				FailsAgain,
			),
			Self::PlaybooksChosen => plain(
				agent_code!("playbooks_already_chosen"),
				statement!("The requester already chose this Thread's Playbooks."),
				FailsAgain,
			),
			Self::SavedTeamNotSingle => plain(
				agent_code!("saved_team_not_one_topology"),
				statement!("A saved team describes a single Topology."),
				FailsAgain,
			),
			Self::GoalNotAgreed => plain(
				agent_code!("goal_not_agreed"),
				statement!("The Goal is not yet agreed with the requester."),
				MaySucceed,
			),
			Self::TaskPlanActive => plain(
				agent_code!("task_plan_has_active_tasks"),
				statement!(
					"The Task Plan has active Tasks, so this work belongs in the Task Plan."
				),
				FailsAgain,
			),
			Self::TeamStoppedUsePlan => plain(
				agent_code!("team_stopped"),
				statement!(
					"This Thread's team was stopped. Further work is planned with task_plan_apply."
				),
				FailsAgain,
			),
			Self::MigrationWithoutTopology => plain(
				agent_code!("migration_without_topology"),
				statement!("No initial Topology is applied, so there is nothing to migrate."),
				FailsAgain,
			),
			Self::HandoffWithoutTeam => plain(
				agent_code!("handoff_without_team"),
				statement!("No team is created, so there is nothing to hand work over to."),
				FailsAgain,
			),
			Self::WhyNotRewritten { words } => quoting(
				agent_code!("why_not_rewritten"),
				statement!("The why of the entry quoted here changed without a new text."),
				FailsAgain,
				words,
			),
			Self::RequestOrEvidenceMissing => plain(
				agent_code!("change_without_request_or_evidence"),
				statement!(
					"The change names neither the Topology Request message behind it nor a migration with new evidence."
				),
				FailsAgain,
			),
			Self::RequestMissing => plain(
				agent_code!("change_without_request"),
				statement!("The change does not name the Topology Request message behind it."),
				FailsAgain,
			),
			Self::RequestUnavailable => plain(
				agent_code!("topology_request_unavailable"),
				statement!("The Topology Request is not available in this Card."),
				FailsAgain,
			),
			Self::TeamWhyNotRewritten => plain(
				agent_code!("team_why_not_rewritten"),
				statement!("The team changed without a new why."),
				FailsAgain,
			),
			Self::TeamOfOtherConductor { thread, revision } => plain(
				agent_code!("team_of_other_conductor"),
				statement!(
					"The team on Thread {thread} belongs to another Conductor Run. Its current document is revision {revision}; applying it again lets work be handed over.",
					thread = *thread,
					revision = *revision
				),
				FailsAgain,
			),
			Self::TeamHasEndedMember {
				thread,
				revision,
				words,
			} => quoting(
				agent_code!("team_has_ended_member"),
				statement!(
					"The team placed directly on Thread {thread} has an ended member, quoted here. Its current document is revision {revision}; applying it again lets work be handed over. Task Plan entries are separate and start with task_plan_apply.",
					thread = *thread,
					revision = *revision
				),
				FailsAgain,
				words,
			),
			Self::SimultaneousQuestions => plain(
				agent_code!("handoff_simultaneous_questions"),
				statement!(
					"More than one human question is pending, so the work is not handed over until they are resolved."
				),
				MaySucceed,
			),
			Self::NoSuccessorForAnswer => plain(
				agent_code!("handoff_no_successor_for_answer"),
				statement!("No successor can receive the pending human answer yet."),
				MaySucceed,
			),
			Self::RecordOutsideThread { words } => quoting(
				agent_code!("record_outside_thread"),
				statement!(
					"The record quoted here is not in the Thread this call reads. A thread_id of a Subnode this Run created, or of a member of its Task Plan, reads another Thread."
				),
				FailsAgain,
				words,
			),
			Self::RecordInCreatorThread => plain(
				agent_code!("record_in_creator_thread"),
				statement!(
					"That record is in the Thread of the Agent that created this Subnode, which members cannot read. The creator can put what a member needs in the Task or the Subnode Workspace."
				),
				FailsAgain,
			),
			Self::Rejected { words } => quoting(
				agent_code!("team_action_refused"),
				statement!("The team did not accept the action; the reason is quoted here."),
				Unknown,
				words,
			),
			Self::ResultUnreadable { message, words } => quoting(
				agent_code!("entry_result_unreadable"),
				statement!(
					"An Entry Point, quoted here, cannot read the confirmed result {message}.",
					message = *message
				),
				FailsAgain,
				words,
			),
			Self::ExternalItemUnanswerable { words } => quoting(
				agent_code!("external_item_request_unavailable"),
				statement!(
					"The request in the Work Queue item cannot be answered; the reason is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::ResultNotFromExitPoint => plain(
				agent_code!("result_not_from_exit_point"),
				statement!("Only a planned Task's Exit Point can confirm a result."),
				FailsAgain,
			),
			Self::FileRecipientNotRelated => plain(
				agent_code!("file_recipient_not_related"),
				statement!(
					"Files are exchanged only with a local recipient on a declared relationship."
				),
				FailsAgain,
			),
			Self::FileRecipientWithoutRun { words } => quoting(
				agent_code!("file_recipient_without_run"),
				statement!("The file recipient, quoted here, has no local Run."),
				MaySucceed,
				words,
			),
			Self::TeamStopped => plain(
				agent_code!("team_has_stopped"),
				statement!("This team has stopped."),
				FailsAgain,
			),
			Self::AskIntoQueue => plain(
				agent_code!("ask_into_work_queue"),
				statement!(
					"An ask does not cross into a Work Queue from outside; pass and queue_enqueue do."
				),
				FailsAgain,
			),
			Self::OutputOutsideItem => plain(
				agent_code!("queue_output_outside_item"),
				statement!("Work Queue outputs are written in the item's assigned directory."),
				FailsAgain,
			),
			Self::ReplyCannotAttach => plain(
				agent_code!("reply_cannot_attach_files"),
				statement!(
					"Only a Thread writer can attach files to this reply. A reply without files is accepted."
				),
				FailsAgain,
			),
		}
	}
}

impl TeamToolRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::TeamTool(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::exchange_thread_unreadable(
		TeamToolRefusal::ExchangeThreadUnreadable { words: "w".into() },
		"handoff_exchange_thread_unreadable",
		"The work was not handed over: the recipient, quoted here, cannot read the exchange Thread."
	)]
	#[case::recipient_memory_unreadable(
		TeamToolRefusal::RecipientMemoryUnreadable { words: "w".into() },
		"handoff_memory_unreadable",
		"The work was not handed over: the recipient cannot read a Built-in Memory fact that a member Run recalled, both quoted here. That member Run keeps the fact for as long as it lasts."
	)]
	#[case::recipient_dependency_unreadable(
		TeamToolRefusal::RecipientDependencyUnreadable { words: "w".into() },
		"handoff_dependency_unreadable",
		"The work was not handed over: the recipient cannot read something the work depends on; both are quoted here."
	)]
	#[case::topology_not_applied(
		TeamToolRefusal::TopologyNotApplied { words: "w".into() },
		"topology_not_applied",
		"The Topology was not applied; the result of applying it is quoted here."
	)]
	#[case::configurator_fixed(
		TeamToolRefusal::ConfiguratorFixed,
		"configurator_topology_fixed",
		"The Tenant Configurator has a fixed Topology."
	)]
	#[case::playbooks_chosen(
		TeamToolRefusal::PlaybooksChosen,
		"playbooks_already_chosen",
		"The requester already chose this Thread's Playbooks."
	)]
	#[case::saved_team_not_single(
		TeamToolRefusal::SavedTeamNotSingle,
		"saved_team_not_one_topology",
		"A saved team describes a single Topology."
	)]
	#[case::goal_not_agreed(
		TeamToolRefusal::GoalNotAgreed,
		"goal_not_agreed",
		"The Goal is not yet agreed with the requester."
	)]
	#[case::task_plan_active(
		TeamToolRefusal::TaskPlanActive,
		"task_plan_has_active_tasks",
		"The Task Plan has active Tasks, so this work belongs in the Task Plan."
	)]
	#[case::team_stopped_use_plan(
		TeamToolRefusal::TeamStoppedUsePlan,
		"team_stopped",
		"This Thread's team was stopped. Further work is planned with task_plan_apply."
	)]
	#[case::migration_without_topology(
		TeamToolRefusal::MigrationWithoutTopology,
		"migration_without_topology",
		"No initial Topology is applied, so there is nothing to migrate."
	)]
	#[case::handoff_without_team(
		TeamToolRefusal::HandoffWithoutTeam,
		"handoff_without_team",
		"No team is created, so there is nothing to hand work over to."
	)]
	#[case::why_not_rewritten(
		TeamToolRefusal::WhyNotRewritten { words: "w".into() },
		"why_not_rewritten",
		"The why of the entry quoted here changed without a new text."
	)]
	#[case::request_or_evidence_missing(
		TeamToolRefusal::RequestOrEvidenceMissing,
		"change_without_request_or_evidence",
		"The change names neither the Topology Request message behind it nor a migration with new evidence."
	)]
	#[case::request_missing(
		TeamToolRefusal::RequestMissing,
		"change_without_request",
		"The change does not name the Topology Request message behind it."
	)]
	#[case::request_unavailable(
		TeamToolRefusal::RequestUnavailable,
		"topology_request_unavailable",
		"The Topology Request is not available in this Card."
	)]
	#[case::team_why_not_rewritten(
		TeamToolRefusal::TeamWhyNotRewritten,
		"team_why_not_rewritten",
		"The team changed without a new why."
	)]
	#[case::team_of_other_conductor(
		TeamToolRefusal::TeamOfOtherConductor { thread: Uuid::nil(), revision: 1 },
		"team_of_other_conductor",
		"The team on Thread 00000000-0000-0000-0000-000000000000 belongs to another Conductor Run. Its current document is revision 1; applying it again lets work be handed over."
	)]
	#[case::team_has_ended_member(
		TeamToolRefusal::TeamHasEndedMember { thread: Uuid::nil(), revision: 1, words: "w".into() },
		"team_has_ended_member",
		"The team placed directly on Thread 00000000-0000-0000-0000-000000000000 has an ended member, quoted here. Its current document is revision 1; applying it again lets work be handed over. Task Plan entries are separate and start with task_plan_apply."
	)]
	#[case::simultaneous_questions(
		TeamToolRefusal::SimultaneousQuestions,
		"handoff_simultaneous_questions",
		"More than one human question is pending, so the work is not handed over until they are resolved."
	)]
	#[case::no_successor_for_answer(
		TeamToolRefusal::NoSuccessorForAnswer,
		"handoff_no_successor_for_answer",
		"No successor can receive the pending human answer yet."
	)]
	#[case::record_outside_thread(
		TeamToolRefusal::RecordOutsideThread { words: "w".into() },
		"record_outside_thread",
		"The record quoted here is not in the Thread this call reads. A thread_id of a Subnode this Run created, or of a member of its Task Plan, reads another Thread."
	)]
	#[case::record_in_creator_thread(
		TeamToolRefusal::RecordInCreatorThread,
		"record_in_creator_thread",
		"That record is in the Thread of the Agent that created this Subnode, which members cannot read. The creator can put what a member needs in the Task or the Subnode Workspace."
	)]
	#[case::rejected(
		TeamToolRefusal::Rejected { words: "w".into() },
		"team_action_refused",
		"The team did not accept the action; the reason is quoted here."
	)]
	#[case::result_unreadable(
		TeamToolRefusal::ResultUnreadable { message: Uuid::nil(), words: "w".into() },
		"entry_result_unreadable",
		"An Entry Point, quoted here, cannot read the confirmed result 00000000-0000-0000-0000-000000000000."
	)]
	#[case::external_item_unanswerable(
		TeamToolRefusal::ExternalItemUnanswerable { words: "w".into() },
		"external_item_request_unavailable",
		"The request in the Work Queue item cannot be answered; the reason is quoted here."
	)]
	#[case::result_not_from_exit_point(
		TeamToolRefusal::ResultNotFromExitPoint,
		"result_not_from_exit_point",
		"Only a planned Task's Exit Point can confirm a result."
	)]
	#[case::file_recipient_not_related(
		TeamToolRefusal::FileRecipientNotRelated,
		"file_recipient_not_related",
		"Files are exchanged only with a local recipient on a declared relationship."
	)]
	#[case::file_recipient_without_run(
		TeamToolRefusal::FileRecipientWithoutRun { words: "w".into() },
		"file_recipient_without_run",
		"The file recipient, quoted here, has no local Run."
	)]
	#[case::team_stopped(
		TeamToolRefusal::TeamStopped,
		"team_has_stopped",
		"This team has stopped."
	)]
	#[case::ask_into_queue(
		TeamToolRefusal::AskIntoQueue,
		"ask_into_work_queue",
		"An ask does not cross into a Work Queue from outside; pass and queue_enqueue do."
	)]
	#[case::output_outside_item(
		TeamToolRefusal::OutputOutsideItem,
		"queue_output_outside_item",
		"Work Queue outputs are written in the item's assigned directory."
	)]
	#[case::reply_cannot_attach(
		TeamToolRefusal::ReplyCannotAttach,
		"reply_cannot_attach_files",
		"Only a Thread writer can attach files to this reply. A reply without files is accepted."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: TeamToolRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
