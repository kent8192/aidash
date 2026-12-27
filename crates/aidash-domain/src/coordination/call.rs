//! Why the arguments of a tool call were not accepted.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallRefusal {
	RequestIdNotOpen,
	SubnodeIdInvalid,
	AgentReferenceInvalid,
	MembersNotArray,
	MemberReferenceInvalid,
	NodeAddressInvalid,
	DutyNotifySameNode,
	/// `words` are the parser's.
	ArgumentsNotDecoded {
		words: String,
	},
	TaskIdInvalid,
	SearchNeedsOneQuery,
	SearchImageNotAttachment,
	NodeIdMissing,
	TargetNodeDenied,
	GenerationPolicyMissing,
	GoalNotText,
	GoalMissing,
	DescriptionForUnlistedFile {
		words: String,
	},
	BrowserHandedByHandover,
	ParticipantOrUncertainCall,
	UnknownTool,
	ThreadIdInvalid,
	DepartureReasonsNotObject,
	DepartureReasonLength {
		words: String,
	},
	DepartureReasonMissing,
	FilesOnlyForLocalWork,
	FilePathsNotDistinct,
	GoalRequired,
	PlaybooksNotReferences,
	TooManyPlaybooks,
	StopUnexplained,
	WorkQueueNameMissing,
	NodeQuestionInvalid {
		words: String,
	},
	NoTopologyToAskFrom,
	RejectionUnexplained,
	PlanChangeMissing,
	PlanChangeTooLarge,
	ResolvesWithoutChange,
	WaitConditionMissing,
	LedgerNotAccepted {
		words: String,
	},
	NotARequestIdList {
		words: String,
	},
	NotARequestId {
		words: String,
	},
	FieldEmpty {
		words: String,
	},
	DispositionNotKnown {
		words: String,
	},
	DispositionWithoutItem {
		words: String,
	},
	ReplyWithoutRequestId,
	RequestsNotSupported {
		words: String,
	},
	DispositionsOutsideApply,
	ResolvesNotChange,
	DispositionNotListed {
		words: String,
	},
	DispositionsNotMap,
	CompletionAttachmentsUnavailable,
	ReasonMissing,
	NoRecordedInput,
	InputNotExactlyOne {
		words: String,
	},
	DisputeIdMissing,
	ConsumerNotNamed,
	ItemTeamAmbiguous,
	UsesUnreadable {
		words: String,
	},
	UsesEmpty,
	InputNotTakenNow {
		words: String,
	},
	TaintReachesNoInput {
		words: String,
	},
	ConfirmedResultMissing,
	QuestionTaskMissing,
	LoopChoiceInvalid,
	FinalNotBoolean,
	WaveNotAccepted {
		words: String,
	},
	MessageMissing,
	RecipientMissing,
	NoItemsToEnqueue,
	ItemsOrSource,
	NoScratchFilesForSource,
	SpaceBaseDigestInvalid,
	GlobInvalid,
	SourceUnreadable {
		words: String,
	},
	GlobMatchesNothing {
		words: String,
	},
	ManifestNotFound {
		words: String,
	},
	ManifestTooLarge,
	ManifestNotArray,
	ManifestEmpty,
	SourceListsTooManyFiles {
		limit: u64,
	},
	AuthorityRevoked,
	ParticipantReplaced,
	SubnodeEnded,
	ProducerUnidentifiable,
	CrossNodeUnsupported,
	FollowUpBudgetExhausted,
	FollowUpDeadlineExceeded,
	FollowUpNestedForbidden,
	FollowUpDuplicateRefusal,
	FollowUpCapacityWait,
	DeliveryRefMissing,
	DecisionVersionMissing,
	DeliveryDecisionInvalid,
	WaveNotNamed,
	PilotNotAccepted {
		words: String,
	},
	PilotChoiceMissing,
	PilotTeamMissing,
	PilotEpochMissing,
}

impl Explain for CallRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::FailsAgain;
		match self {
			Self::RequestIdNotOpen => plain(
				agent_code!("request_id_not_open"),
				statement!("request_id does not identify an open request."),
				FailsAgain,
			),
			Self::SubnodeIdInvalid => plain(
				agent_code!("subnode_id_invalid"),
				statement!("The Subnode id is not valid."),
				FailsAgain,
			),
			Self::AgentReferenceInvalid => plain(
				agent_code!("agent_reference_invalid"),
				statement!("agent does not have the form id, id@latest or id@version."),
				FailsAgain,
			),
			Self::MembersNotArray => plain(
				agent_code!("members_not_array"),
				statement!("members is not an array."),
				FailsAgain,
			),
			Self::MemberReferenceInvalid => plain(
				agent_code!("member_reference_invalid"),
				statement!("A member does not have the form id, id@latest or id@version."),
				FailsAgain,
			),
			Self::NodeAddressInvalid => plain(
				agent_code!("node_address_invalid"),
				statement!("node is not a Node address."),
				FailsAgain,
			),
			Self::DutyNotifySameNode => plain(
				agent_code!("duty_notify_same_node"),
				statement!("node_id names the sending Node. duty_notify requires another Node."),
				FailsAgain,
			),
			Self::ArgumentsNotDecoded { words } => Explanation::new(
				agent_code!("arguments_not_decoded"),
				statement!(
					"The arguments of the call could not be read; the reason is quoted here."
				),
				FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::InputDecoder, words)),
			Self::SearchNeedsOneQuery => plain(
				agent_code!("search_needs_one_query"),
				statement!(
					"The call gives either both or neither of a text query and an image query."
				),
				FailsAgain,
			),
			Self::SearchImageNotAttachment => plain(
				agent_code!("search_image_not_attachment"),
				statement!("The image does not name a selected Thread Attachment."),
				FailsAgain,
			),
			Self::NodeIdMissing => plain(
				agent_code!("node_id_missing"),
				statement!("The call names no target Node."),
				FailsAgain,
			),
			Self::TargetNodeDenied => plain(
				agent_code!("target_node_denied"),
				statement!("Policy denies federation.execute on the target Node."),
				FailsAgain,
			),
			Self::GenerationPolicyMissing => plain(
				agent_code!("generation_policy_missing"),
				statement!("The call names no generation policy."),
				FailsAgain,
			),
			Self::TaskIdInvalid => plain(
				agent_code!("task_id_invalid"),
				statement!("The Task id is not valid."),
				FailsAgain,
			),
			Self::GoalNotText => plain(
				agent_code!("goal_not_text"),
				statement!("Goal is not text."),
				FailsAgain,
			),
			Self::GoalMissing => plain(
				agent_code!("goal_missing"),
				statement!(
					"A call without a delegation target carries a Goal, and this one has none."
				),
				FailsAgain,
			),
			Self::DescriptionForUnlistedFile { words } => quoting(
				agent_code!("description_for_unlisted_file"),
				statement!("image_descriptions names a path, quoted here, which is not in files."),
				FailsAgain,
				words,
			),
			Self::BrowserHandedByHandover => plain(
				agent_code!("browser_handed_by_handover"),
				statement!("browser_handover is what hands the browser to a person."),
				FailsAgain,
			),
			Self::ParticipantOrUncertainCall => plain(
				agent_code!("participant_or_uncertain_call"),
				statement!(
					"The call names neither a participant nor an uncertain_call, or names both."
				),
				FailsAgain,
			),
			Self::UnknownTool => plain(
				agent_code!("unknown_tool"),
				statement!("The tool is not known here."),
				FailsAgain,
			),
			Self::ThreadIdInvalid => plain(
				agent_code!("thread_id_invalid"),
				statement!("The Thread id is not valid."),
				FailsAgain,
			),
			Self::DepartureReasonsNotObject => plain(
				agent_code!("departure_reasons_not_object"),
				statement!("departure_reasons is not an object."),
				FailsAgain,
			),
			Self::DepartureReasonLength { words } => quoting(
				agent_code!("departure_reason_length"),
				statement!("A departure reason has 1 to 500 characters; the entry is quoted here."),
				FailsAgain,
				words,
			),
			Self::DepartureReasonMissing => plain(
				agent_code!("departure_reason_missing"),
				statement!(
					"departure_reasons.left_as_written (1 to 500 characters) states why the plan of a Thread running as written changes, and it is missing."
				),
				FailsAgain,
			),
			Self::FilesOnlyForLocalWork => plain(
				agent_code!("files_only_for_local_work"),
				statement!("Files are attached only to local team work."),
				FailsAgain,
			),
			Self::FilePathsNotDistinct => plain(
				agent_code!("file_paths_not_distinct"),
				statement!("The file paths are empty or not distinct."),
				FailsAgain,
			),
			Self::GoalRequired => plain(
				agent_code!("goal_required"),
				statement!("The call has no Goal."),
				FailsAgain,
			),
			Self::PlaybooksNotReferences => plain(
				agent_code!("playbooks_not_references"),
				statement!("playbooks is not a list of references."),
				FailsAgain,
			),
			Self::TooManyPlaybooks => plain(
				agent_code!("too_many_playbooks"),
				statement!("A Thread uses at most three Playbooks."),
				FailsAgain,
			),
			Self::StopUnexplained => plain(
				agent_code!("stop_unexplained"),
				statement!("The call does not explain the stop."),
				FailsAgain,
			),
			Self::WorkQueueNameMissing => plain(
				agent_code!("work_queue_name_missing"),
				statement!("The call has no Work Queue name."),
				FailsAgain,
			),
			Self::NodeQuestionInvalid { words } => quoting(
				agent_code!("node_question_invalid"),
				statement!(
					"A question field is not a nonzero UUID of an open Node question; the field is quoted here. An ordinary handoff has no question."
				),
				FailsAgain,
				words,
			),
			Self::NoTopologyToAskFrom => plain(
				agent_code!("no_topology_to_ask_from"),
				statement!(
					"No Topology is applied, so there is no participant to ask. Omitting the participant field sends the question to the requester."
				),
				FailsAgain,
			),
			Self::RejectionUnexplained => plain(
				agent_code!("rejection_unexplained"),
				statement!(
					"The call does not say why the proposal is rejected, which its proposer reads."
				),
				FailsAgain,
			),
			Self::PlanChangeMissing => plain(
				agent_code!("plan_change_missing"),
				statement!("The call has no Task Plan change."),
				FailsAgain,
			),
			Self::PlanChangeTooLarge => plain(
				agent_code!("plan_change_too_large"),
				statement!("The Task Plan change exceeds 256 KiB."),
				FailsAgain,
			),
			Self::ResolvesWithoutChange => plain(
				agent_code!("resolves_without_change"),
				statement!("resolves names what a change settles, and this call changes nothing."),
				FailsAgain,
			),
			Self::WaitConditionMissing => plain(
				agent_code!("wait_condition_missing"),
				statement!(
					"The call lacks a wait condition with a bounded object of exact payload matches."
				),
				FailsAgain,
			),
			Self::LedgerNotAccepted { words } => quoting(
				agent_code!("ledger_not_accepted"),
				statement!(
					"The Conductor Request ledger did not accept the call; the reason is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::NotARequestIdList { words } => quoting(
				agent_code!("not_a_request_id_list"),
				statement!("A field, quoted here, is not a list of Conductor Request IDs."),
				FailsAgain,
				words,
			),
			Self::NotARequestId { words } => quoting(
				agent_code!("not_a_request_id"),
				statement!("A value, quoted here with its field, is not a Conductor Request ID."),
				FailsAgain,
				words,
			),
			Self::FieldEmpty { words } => quoting(
				agent_code!("field_empty"),
				statement!("A field, quoted here, is not a non-empty string."),
				FailsAgain,
				words,
			),
			Self::DispositionNotKnown { words } => quoting(
				agent_code!("disposition_not_known"),
				statement!(
					"A disposition is neither continue_item nor migrate_item; the request is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::DispositionWithoutItem { words } => quoting(
				agent_code!("disposition_without_item"),
				statement!(
					"The request quoted here is not from a Work Queue item, so it takes no disposition."
				),
				FailsAgain,
				words,
			),
			Self::ReplyWithoutRequestId => plain(
				agent_code!("reply_without_request_id"),
				statement!("The reply names no request_id."),
				FailsAgain,
			),
			Self::RequestsNotSupported { words } => quoting(
				agent_code!("requests_not_supported"),
				statement!("Conductor Requests are not supported here; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::DispositionsOutsideApply => plain(
				agent_code!("dispositions_outside_apply"),
				statement!(
					"dispositions belong to topology_apply, where they settle Work Queue item requests."
				),
				FailsAgain,
			),
			Self::ResolvesNotChange => plain(
				agent_code!("resolves_not_change"),
				statement!(
					"resolves lists the Conductor Requests a change resolves; a change that resolves none has no resolves."
				),
				FailsAgain,
			),
			Self::DispositionNotListed { words } => quoting(
				agent_code!("disposition_not_listed"),
				statement!(
					"dispositions names a request, quoted here, which resolves does not list."
				),
				FailsAgain,
				words,
			),
			Self::DispositionsNotMap => plain(
				agent_code!("dispositions_not_map"),
				statement!(
					"dispositions does not map Conductor Request IDs to continue_item or migrate_item."
				),
				FailsAgain,
			),
			Self::CompletionAttachmentsUnavailable => plain(
				agent_code!("completion_attachments_unavailable"),
				statement!("Completion Message attachments are not available."),
				FailsAgain,
			),
			Self::ReasonMissing => plain(
				agent_code!("reason_missing"),
				statement!("The call gives no reason."),
				FailsAgain,
			),
			Self::NoRecordedInput => plain(
				agent_code!("no_recorded_input"),
				statement!("No recorded input was handed to this Task."),
				FailsAgain,
			),
			Self::InputNotExactlyOne { words } => quoting(
				agent_code!("input_not_exactly_one"),
				statement!(
					"The call does not name exactly one of this Task's inputs; they are quoted here."
				),
				FailsAgain,
				words,
			),
			Self::DisputeIdMissing => plain(
				agent_code!("dispute_id_missing"),
				statement!("The call has no dispute_id of the report."),
				FailsAgain,
			),
			Self::ConsumerNotNamed => plain(
				agent_code!("consumer_not_named"),
				statement!(
					"The call does not name the consumer: task, or queue with item. complete_parent takes neither."
				),
				FailsAgain,
			),
			Self::ItemTeamAmbiguous => plain(
				agent_code!("item_team_ambiguous"),
				statement!("Several teams have this Work Queue item, and the call names no task."),
				FailsAgain,
			),
			Self::UsesUnreadable { words } => quoting(
				agent_code!("uses_unreadable"),
				statement!("uses was not accepted; the decoder is quoted here."),
				FailsAgain,
				words,
			),
			Self::UsesEmpty => plain(
				agent_code!("uses_empty"),
				statement!("uses names no use."),
				FailsAgain,
			),
			Self::InputNotTakenNow { words } => quoting(
				agent_code!("input_not_taken_now"),
				statement!("The consumer quoted here does not take in this pinned_input now."),
				FailsAgain,
				words,
			),
			Self::TaintReachesNoInput { words } => quoting(
				agent_code!("taint_reaches_no_input"),
				statement!(
					"The Taint quoted here reaches no current input of the consumer. pinned_input names work that has not started."
				),
				FailsAgain,
				words,
			),
			Self::ConfirmedResultMissing => plain(
				agent_code!("confirmed_result_missing"),
				statement!("The call does not name the result to confirm."),
				FailsAgain,
			),
			Self::QuestionTaskMissing => plain(
				agent_code!("question_task_missing"),
				statement!("question.task does not name the Node Task."),
				FailsAgain,
			),
			Self::LoopChoiceInvalid => plain(
				agent_code!("loop_choice_invalid"),
				statement!("loop is neither \"continue\" nor \"break\"."),
				FailsAgain,
			),
			Self::FinalNotBoolean => plain(
				agent_code!("final_not_boolean"),
				statement!("final is not a boolean."),
				FailsAgain,
			),
			Self::WaveNotAccepted { words } => quoting(
				agent_code!("wave_not_accepted"),
				statement!("The wave was not accepted; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::MessageMissing => plain(
				agent_code!("message_missing"),
				statement!("The call has no non-empty message."),
				FailsAgain,
			),
			Self::RecipientMissing => plain(
				agent_code!("recipient_missing"),
				statement!("The call has no target recipient."),
				FailsAgain,
			),
			Self::NoItemsToEnqueue => plain(
				agent_code!("no_items_to_enqueue"),
				statement!("There is no item to enqueue."),
				FailsAgain,
			),
			Self::ItemsOrSource => plain(
				agent_code!("items_or_source"),
				statement!("queue_enqueue has neither items nor source, or has both."),
				FailsAgain,
			),
			Self::NoScratchFilesForSource => plain(
				agent_code!("no_scratch_files_for_source"),
				statement!("No Scratch Space files exist for this Work Queue source."),
				FailsAgain,
			),
			Self::SpaceBaseDigestInvalid => plain(
				agent_code!("space_base_digest_invalid"),
				statement!("The Space Base digest is not valid."),
				FailsAgain,
			),
			Self::GlobInvalid => plain(
				agent_code!("glob_invalid"),
				statement!("The Work Queue glob pattern is not valid."),
				FailsAgain,
			),
			Self::SourceUnreadable { words } => quoting(
				agent_code!("source_unreadable"),
				statement!("The Work Queue source was not read; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::GlobMatchesNothing { words } => quoting(
				agent_code!("glob_matches_nothing"),
				statement!("No Scratch Space files matched the Work Queue glob quoted here."),
				FailsAgain,
				words,
			),
			Self::ManifestNotFound { words } => quoting(
				agent_code!("manifest_not_found"),
				statement!("The Work Queue manifest quoted here is not in the Scratch Space."),
				FailsAgain,
				words,
			),
			Self::ManifestTooLarge => plain(
				agent_code!("manifest_too_large"),
				statement!("The Work Queue manifest exceeds the 1 MiB limit."),
				FailsAgain,
			),
			Self::ManifestNotArray => plain(
				agent_code!("manifest_not_array"),
				statement!(
					"The Work Queue manifest is neither a JSON array nor an object with items."
				),
				FailsAgain,
			),
			Self::ManifestEmpty => plain(
				agent_code!("manifest_empty"),
				statement!("The Work Queue manifest contains no items."),
				FailsAgain,
			),
			Self::SourceListsTooManyFiles { limit } => plain(
				agent_code!("source_lists_too_many_files"),
				statement!(
					"The Scratch Space has more than {limit} files, so a glob source cannot list them. A manifest file can name the items.",
					limit = *limit
				),
				FailsAgain,
			),
			Self::AuthorityRevoked => plain(
				agent_code!("authority_revoked"),
				statement!("The caller lacks current authority for this operation."),
				FailsAgain,
			),
			Self::ParticipantReplaced => plain(
				agent_code!("participant_replaced"),
				statement!("The delivering Participant binding has changed."),
				FailsAgain,
			),
			Self::SubnodeEnded => plain(
				agent_code!("subnode_ended"),
				statement!("The Subnode has ended."),
				FailsAgain,
			),
			Self::ProducerUnidentifiable => plain(
				agent_code!("producer_unidentifiable"),
				statement!("The delivering Exit and binding cannot be identified uniquely."),
				FailsAgain,
			),
			Self::CrossNodeUnsupported => plain(
				agent_code!("cross_node_unsupported"),
				statement!("Delivery questions must remain on the same Node."),
				FailsAgain,
			),
			Self::FollowUpBudgetExhausted => plain(
				agent_code!("follow_up_budget_exhausted"),
				statement!("This result lineage has used both questions."),
				FailsAgain,
			),
			Self::FollowUpDeadlineExceeded => plain(
				agent_code!("follow_up_deadline_exceeded"),
				statement!("The deadline for this result lineage has passed."),
				FailsAgain,
			),
			Self::FollowUpNestedForbidden => plain(
				agent_code!("follow_up_nested_forbidden"),
				statement!("A Delivery Follow-up Task cannot start another one."),
				FailsAgain,
			),
			Self::FollowUpDuplicateRefusal => plain(
				agent_code!("follow_up_duplicate_refusal"),
				statement!("The condition preventing this request is unchanged."),
				FailsAgain,
			),
			Self::FollowUpCapacityWait => plain(
				agent_code!("follow_up_capacity_wait"),
				statement!("The queue or Deliverable has no available follow-up capacity."),
				SameCall::MaySucceed,
			),
			Self::DeliveryRefMissing => plain(
				agent_code!("delivery_ref_missing"),
				statement!("The call has no delivery_ref from the notice."),
				FailsAgain,
			),
			Self::DecisionVersionMissing => plain(
				agent_code!("decision_version_missing"),
				statement!("The call has no current decision version."),
				FailsAgain,
			),
			Self::DeliveryDecisionInvalid => plain(
				agent_code!("delivery_decision_invalid"),
				statement!("The delivery decision or reason is not valid."),
				FailsAgain,
			),
			Self::WaveNotNamed => plain(
				agent_code!("wave_not_named"),
				statement!("The call does not name the queue and its host-assigned wave ID."),
				FailsAgain,
			),
			Self::PilotNotAccepted { words } => quoting(
				agent_code!("pilot_not_accepted"),
				statement!("The pilot decision was not accepted; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::PilotChoiceMissing => plain(
				agent_code!("pilot_choice_missing"),
				statement!("The call chooses neither retry nor waive."),
				FailsAgain,
			),
			Self::PilotTeamMissing => plain(
				agent_code!("pilot_team_missing"),
				statement!("The call does not name the team that the notice gives."),
				FailsAgain,
			),
			Self::PilotEpochMissing => plain(
				agent_code!("pilot_epoch_missing"),
				statement!("The call does not name the epoch of the gate it decides about."),
				FailsAgain,
			),
		}
	}
}

impl CallRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Call(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::request_id_not_open(
		CallRefusal::RequestIdNotOpen,
		"request_id_not_open",
		"request_id does not identify an open request."
	)]
	#[case::subnode_id_invalid(
		CallRefusal::SubnodeIdInvalid,
		"subnode_id_invalid",
		"The Subnode id is not valid."
	)]
	#[case::agent_reference_invalid(
		CallRefusal::AgentReferenceInvalid,
		"agent_reference_invalid",
		"agent does not have the form id, id@latest or id@version."
	)]
	#[case::members_not_array(
		CallRefusal::MembersNotArray,
		"members_not_array",
		"members is not an array."
	)]
	#[case::member_reference_invalid(
		CallRefusal::MemberReferenceInvalid,
		"member_reference_invalid",
		"A member does not have the form id, id@latest or id@version."
	)]
	#[case::node_address_invalid(
		CallRefusal::NodeAddressInvalid,
		"node_address_invalid",
		"node is not a Node address."
	)]
	#[case::duty_notify_same_node(
		CallRefusal::DutyNotifySameNode,
		"duty_notify_same_node",
		"node_id names the sending Node. duty_notify requires another Node."
	)]
	#[case::arguments_not_decoded(
		CallRefusal::ArgumentsNotDecoded { words: "w".into() },
		"arguments_not_decoded",
		"The arguments of the call could not be read; the reason is quoted here."
	)]
	#[case::search_needs_one_query(
		CallRefusal::SearchNeedsOneQuery,
		"search_needs_one_query",
		"The call gives either both or neither of a text query and an image query."
	)]
	#[case::search_image_not_attachment(
		CallRefusal::SearchImageNotAttachment,
		"search_image_not_attachment",
		"The image does not name a selected Thread Attachment."
	)]
	#[case::node_id_missing(
		CallRefusal::NodeIdMissing,
		"node_id_missing",
		"The call names no target Node."
	)]
	#[case::target_node_denied(
		CallRefusal::TargetNodeDenied,
		"target_node_denied",
		"Policy denies federation.execute on the target Node."
	)]
	#[case::generation_policy_missing(
		CallRefusal::GenerationPolicyMissing,
		"generation_policy_missing",
		"The call names no generation policy."
	)]
	#[case::task_id_invalid(
		CallRefusal::TaskIdInvalid,
		"task_id_invalid",
		"The Task id is not valid."
	)]
	#[case::goal_not_text(CallRefusal::GoalNotText, "goal_not_text", "Goal is not text.")]
	#[case::goal_missing(
		CallRefusal::GoalMissing,
		"goal_missing",
		"A call without a delegation target carries a Goal, and this one has none."
	)]
	#[case::description_for_unlisted_file(
		CallRefusal::DescriptionForUnlistedFile { words: "w".into() },
		"description_for_unlisted_file",
		"image_descriptions names a path, quoted here, which is not in files."
	)]
	#[case::browser_handed_by_handover(
		CallRefusal::BrowserHandedByHandover,
		"browser_handed_by_handover",
		"browser_handover is what hands the browser to a person."
	)]
	#[case::participant_or_uncertain_call(
		CallRefusal::ParticipantOrUncertainCall,
		"participant_or_uncertain_call",
		"The call names neither a participant nor an uncertain_call, or names both."
	)]
	#[case::unknown_tool(
		CallRefusal::UnknownTool,
		"unknown_tool",
		"The tool is not known here."
	)]
	#[case::thread_id_invalid(
		CallRefusal::ThreadIdInvalid,
		"thread_id_invalid",
		"The Thread id is not valid."
	)]
	#[case::departure_reasons_not_object(
		CallRefusal::DepartureReasonsNotObject,
		"departure_reasons_not_object",
		"departure_reasons is not an object."
	)]
	#[case::departure_reason_length(
		CallRefusal::DepartureReasonLength { words: "w".into() },
		"departure_reason_length",
		"A departure reason has 1 to 500 characters; the entry is quoted here."
	)]
	#[case::departure_reason_missing(
		CallRefusal::DepartureReasonMissing,
		"departure_reason_missing",
		"departure_reasons.left_as_written (1 to 500 characters) states why the plan of a Thread running as written changes, and it is missing."
	)]
	#[case::files_only_for_local_work(
		CallRefusal::FilesOnlyForLocalWork,
		"files_only_for_local_work",
		"Files are attached only to local team work."
	)]
	#[case::file_paths_not_distinct(
		CallRefusal::FilePathsNotDistinct,
		"file_paths_not_distinct",
		"The file paths are empty or not distinct."
	)]
	#[case::goal_required(CallRefusal::GoalRequired, "goal_required", "The call has no Goal.")]
	#[case::playbooks_not_references(
		CallRefusal::PlaybooksNotReferences,
		"playbooks_not_references",
		"playbooks is not a list of references."
	)]
	#[case::too_many_playbooks(
		CallRefusal::TooManyPlaybooks,
		"too_many_playbooks",
		"A Thread uses at most three Playbooks."
	)]
	#[case::stop_unexplained(
		CallRefusal::StopUnexplained,
		"stop_unexplained",
		"The call does not explain the stop."
	)]
	#[case::work_queue_name_missing(
		CallRefusal::WorkQueueNameMissing,
		"work_queue_name_missing",
		"The call has no Work Queue name."
	)]
	#[case::node_question_invalid(
		CallRefusal::NodeQuestionInvalid { words: "w".into() },
		"node_question_invalid",
		"A question field is not a nonzero UUID of an open Node question; the field is quoted here. An ordinary handoff has no question."
	)]
	#[case::no_topology_to_ask_from(
		CallRefusal::NoTopologyToAskFrom,
		"no_topology_to_ask_from",
		"No Topology is applied, so there is no participant to ask. Omitting the participant field sends the question to the requester."
	)]
	#[case::rejection_unexplained(
		CallRefusal::RejectionUnexplained,
		"rejection_unexplained",
		"The call does not say why the proposal is rejected, which its proposer reads."
	)]
	#[case::plan_change_missing(
		CallRefusal::PlanChangeMissing,
		"plan_change_missing",
		"The call has no Task Plan change."
	)]
	#[case::plan_change_too_large(
		CallRefusal::PlanChangeTooLarge,
		"plan_change_too_large",
		"The Task Plan change exceeds 256 KiB."
	)]
	#[case::resolves_without_change(
		CallRefusal::ResolvesWithoutChange,
		"resolves_without_change",
		"resolves names what a change settles, and this call changes nothing."
	)]
	#[case::wait_condition_missing(
		CallRefusal::WaitConditionMissing,
		"wait_condition_missing",
		"The call lacks a wait condition with a bounded object of exact payload matches."
	)]
	#[case::ledger_not_accepted(
		CallRefusal::LedgerNotAccepted { words: "w".into() },
		"ledger_not_accepted",
		"The Conductor Request ledger did not accept the call; the reason is quoted here."
	)]
	#[case::not_a_request_id_list(
		CallRefusal::NotARequestIdList { words: "w".into() },
		"not_a_request_id_list",
		"A field, quoted here, is not a list of Conductor Request IDs."
	)]
	#[case::not_a_request_id(
		CallRefusal::NotARequestId { words: "w".into() },
		"not_a_request_id",
		"A value, quoted here with its field, is not a Conductor Request ID."
	)]
	#[case::field_empty(
		CallRefusal::FieldEmpty { words: "w".into() },
		"field_empty",
		"A field, quoted here, is not a non-empty string."
	)]
	#[case::disposition_not_known(
		CallRefusal::DispositionNotKnown { words: "w".into() },
		"disposition_not_known",
		"A disposition is neither continue_item nor migrate_item; the request is quoted here."
	)]
	#[case::disposition_without_item(
		CallRefusal::DispositionWithoutItem { words: "w".into() },
		"disposition_without_item",
		"The request quoted here is not from a Work Queue item, so it takes no disposition."
	)]
	#[case::reply_without_request_id(
		CallRefusal::ReplyWithoutRequestId,
		"reply_without_request_id",
		"The reply names no request_id."
	)]
	#[case::requests_not_supported(
		CallRefusal::RequestsNotSupported { words: "w".into() },
		"requests_not_supported",
		"Conductor Requests are not supported here; the reason is quoted here."
	)]
	#[case::dispositions_outside_apply(
		CallRefusal::DispositionsOutsideApply,
		"dispositions_outside_apply",
		"dispositions belong to topology_apply, where they settle Work Queue item requests."
	)]
	#[case::resolves_not_change(
		CallRefusal::ResolvesNotChange,
		"resolves_not_change",
		"resolves lists the Conductor Requests a change resolves; a change that resolves none has no resolves."
	)]
	#[case::disposition_not_listed(
		CallRefusal::DispositionNotListed { words: "w".into() },
		"disposition_not_listed",
		"dispositions names a request, quoted here, which resolves does not list."
	)]
	#[case::dispositions_not_map(
		CallRefusal::DispositionsNotMap,
		"dispositions_not_map",
		"dispositions does not map Conductor Request IDs to continue_item or migrate_item."
	)]
	#[case::completion_attachments_unavailable(
		CallRefusal::CompletionAttachmentsUnavailable,
		"completion_attachments_unavailable",
		"Completion Message attachments are not available."
	)]
	#[case::reason_missing(
		CallRefusal::ReasonMissing,
		"reason_missing",
		"The call gives no reason."
	)]
	#[case::no_recorded_input(
		CallRefusal::NoRecordedInput,
		"no_recorded_input",
		"No recorded input was handed to this Task."
	)]
	#[case::input_not_exactly_one(
		CallRefusal::InputNotExactlyOne { words: "w".into() },
		"input_not_exactly_one",
		"The call does not name exactly one of this Task's inputs; they are quoted here."
	)]
	#[case::dispute_id_missing(
		CallRefusal::DisputeIdMissing,
		"dispute_id_missing",
		"The call has no dispute_id of the report."
	)]
	#[case::consumer_not_named(
		CallRefusal::ConsumerNotNamed,
		"consumer_not_named",
		"The call does not name the consumer: task, or queue with item. complete_parent takes neither."
	)]
	#[case::item_team_ambiguous(
		CallRefusal::ItemTeamAmbiguous,
		"item_team_ambiguous",
		"Several teams have this Work Queue item, and the call names no task."
	)]
	#[case::uses_unreadable(
		CallRefusal::UsesUnreadable { words: "w".into() },
		"uses_unreadable",
		"uses was not accepted; the decoder is quoted here."
	)]
	#[case::uses_empty(CallRefusal::UsesEmpty, "uses_empty", "uses names no use.")]
	#[case::input_not_taken_now(
		CallRefusal::InputNotTakenNow { words: "w".into() },
		"input_not_taken_now",
		"The consumer quoted here does not take in this pinned_input now."
	)]
	#[case::taint_reaches_no_input(
		CallRefusal::TaintReachesNoInput { words: "w".into() },
		"taint_reaches_no_input",
		"The Taint quoted here reaches no current input of the consumer. pinned_input names work that has not started."
	)]
	#[case::confirmed_result_missing(
		CallRefusal::ConfirmedResultMissing,
		"confirmed_result_missing",
		"The call does not name the result to confirm."
	)]
	#[case::question_task_missing(
		CallRefusal::QuestionTaskMissing,
		"question_task_missing",
		"question.task does not name the Node Task."
	)]
	#[case::loop_choice_invalid(
		CallRefusal::LoopChoiceInvalid,
		"loop_choice_invalid",
		"loop is neither \"continue\" nor \"break\"."
	)]
	#[case::final_not_boolean(
		CallRefusal::FinalNotBoolean,
		"final_not_boolean",
		"final is not a boolean."
	)]
	#[case::wave_not_accepted(
		CallRefusal::WaveNotAccepted { words: "w".into() },
		"wave_not_accepted",
		"The wave was not accepted; the reason is quoted here."
	)]
	#[case::message_missing(
		CallRefusal::MessageMissing,
		"message_missing",
		"The call has no non-empty message."
	)]
	#[case::recipient_missing(
		CallRefusal::RecipientMissing,
		"recipient_missing",
		"The call has no target recipient."
	)]
	#[case::no_items_to_enqueue(
		CallRefusal::NoItemsToEnqueue,
		"no_items_to_enqueue",
		"There is no item to enqueue."
	)]
	#[case::items_or_source(
		CallRefusal::ItemsOrSource,
		"items_or_source",
		"queue_enqueue has neither items nor source, or has both."
	)]
	#[case::no_scratch_files_for_source(
		CallRefusal::NoScratchFilesForSource,
		"no_scratch_files_for_source",
		"No Scratch Space files exist for this Work Queue source."
	)]
	#[case::space_base_digest_invalid(
		CallRefusal::SpaceBaseDigestInvalid,
		"space_base_digest_invalid",
		"The Space Base digest is not valid."
	)]
	#[case::glob_invalid(
		CallRefusal::GlobInvalid,
		"glob_invalid",
		"The Work Queue glob pattern is not valid."
	)]
	#[case::source_unreadable(
		CallRefusal::SourceUnreadable { words: "w".into() },
		"source_unreadable",
		"The Work Queue source was not read; the reason is quoted here."
	)]
	#[case::glob_matches_nothing(
		CallRefusal::GlobMatchesNothing { words: "w".into() },
		"glob_matches_nothing",
		"No Scratch Space files matched the Work Queue glob quoted here."
	)]
	#[case::manifest_not_found(
		CallRefusal::ManifestNotFound { words: "w".into() },
		"manifest_not_found",
		"The Work Queue manifest quoted here is not in the Scratch Space."
	)]
	#[case::manifest_too_large(
		CallRefusal::ManifestTooLarge,
		"manifest_too_large",
		"The Work Queue manifest exceeds the 1 MiB limit."
	)]
	#[case::manifest_not_array(
		CallRefusal::ManifestNotArray,
		"manifest_not_array",
		"The Work Queue manifest is neither a JSON array nor an object with items."
	)]
	#[case::manifest_empty(
		CallRefusal::ManifestEmpty,
		"manifest_empty",
		"The Work Queue manifest contains no items."
	)]
	#[case::source_lists_too_many_files(
		CallRefusal::SourceListsTooManyFiles { limit: 5 },
		"source_lists_too_many_files",
		"The Scratch Space has more than 5 files, so a glob source cannot list them. A manifest file can name the items."
	)]
	#[case::delivery_ref_missing(
		CallRefusal::DeliveryRefMissing,
		"delivery_ref_missing",
		"The call has no delivery_ref from the notice."
	)]
	#[case::decision_version_missing(
		CallRefusal::DecisionVersionMissing,
		"decision_version_missing",
		"The call has no current decision version."
	)]
	#[case::delivery_decision_invalid(
		CallRefusal::DeliveryDecisionInvalid,
		"delivery_decision_invalid",
		"The delivery decision or reason is not valid."
	)]
	#[case::wave_not_named(
		CallRefusal::WaveNotNamed,
		"wave_not_named",
		"The call does not name the queue and its host-assigned wave ID."
	)]
	#[case::pilot_not_accepted(
		CallRefusal::PilotNotAccepted { words: "w".into() },
		"pilot_not_accepted",
		"The pilot decision was not accepted; the reason is quoted here."
	)]
	#[case::pilot_choice_missing(
		CallRefusal::PilotChoiceMissing,
		"pilot_choice_missing",
		"The call chooses neither retry nor waive."
	)]
	#[case::pilot_team_missing(
		CallRefusal::PilotTeamMissing,
		"pilot_team_missing",
		"The call does not name the team that the notice gives."
	)]
	#[case::pilot_epoch_missing(
		CallRefusal::PilotEpochMissing,
		"pilot_epoch_missing",
		"The call does not name the epoch of the gate it decides about."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: CallRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
