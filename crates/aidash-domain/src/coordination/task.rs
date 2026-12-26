//! Why a Task or delegation tool refused a call, or could not settle it.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::federation::execution::{self, ReceiverRefusal, ToolListSide};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRefusal {
	/// A missing Task and a hidden one read the same.
	NotVisible,
	/// A Task the Run created itself, which it may hear the reason of (#1058). `words` name it.
	OwnTaskUnreadable {
		task: Uuid,
		words: String,
	},
	/// An earlier attempt of the same call left a Task under another origin.
	OriginDiffers,
	DelegationTargetNotMember,
	/// Inside a Subnode, only existing members take its Tasks.
	NoMemberMatches,
	DelegatedUnderOtherAuthority,
	RemoteGoalPinned,
	/// The target Node acted, or may have, and a later step failed. `task` is the Task the
	/// call was delegating, where the tool knows it.
	DelegationUnrecorded {
		task: Option<Uuid>,
		words: String,
	},
	/// Another Node's delegation was refused before that Node admitted anything.
	TargetRefused(execution::Refusal),
	/// The call to another Node failed without an answer that settles it, so that Node
	/// may or may not have admitted `task`.
	AdmissionUnanswered {
		task: Uuid,
	},
}

impl Explain for TaskRefusal {
	fn explain(&self) -> Explanation {
		match self {
			Self::NotVisible => crate::forbidden::not_found(),
			Self::OwnTaskUnreadable { task, words } => Explanation::new(
				agent_code!("own_task_unreadable"),
				statement!(
					"Task {task} was created by this Run, but the Run may not read it; the check is quoted here.",
					task = *task
				),
				SameCall::FailsAgain,
			)
			.quoting(Quote::new(QuoteAuthor::Node, words.clone())),
			Self::OriginDiffers => Explanation::new(
				agent_code!("task_origin_differs"),
				statement!(
					"A Task from an earlier attempt of this call has another origin, so it cannot be reused. A new call makes a new Task."
				),
				SameCall::FailsAgain,
			),
			Self::DelegationTargetNotMember => Explanation::new(
				agent_code!("delegation_target_not_member"),
				statement!("The delegation target is not a member of this Subnode."),
				SameCall::FailsAgain,
			),
			Self::NoMemberMatches => Explanation::new(
				agent_code!("no_subnode_member_matches"),
				statement!("No Subnode member matches this Task."),
				SameCall::FailsAgain,
			),
			Self::DelegatedUnderOtherAuthority => Explanation::new(
				agent_code!("delegated_under_other_authority"),
				statement!("The Task was already delegated under a different authority."),
				SameCall::FailsAgain,
			),
			Self::RemoteGoalPinned => Explanation::new(
				agent_code!("remote_goal_pinned"),
				statement!(
					"Changing this Goal would invalidate the active Remote Grant. The Task is unchanged."
				),
				SameCall::FailsAgain,
			),
			Self::DelegationUnrecorded { task, words } => Explanation::new(
				agent_code!("delegation_unrecorded"),
				match task {
					Some(task) => statement!(
						"A step after the target Node acted failed, so Task {task} may be delegated there; the cause is quoted here.",
						task = *task
					),
					None => statement!(
						"A step after the target Node acted failed, so the Task may be delegated there; the cause is quoted here."
					),
				},
				SameCall::Unknown,
			)
			.quoting(Quote::new(QuoteAuthor::Node, words.clone())),
			Self::TargetRefused(reason) => target_refused(reason),
			Self::AdmissionUnanswered { task } => Explanation::new(
				agent_code!("admission_unanswered"),
				statement!(
					"The call to the target Node got no answer, so Task {task} may or may not be admitted there.",
					task = *task
				),
				SameCall::Unknown,
			),
		}
	}
}

fn target_refused(reason: &execution::Refusal) -> Explanation {
	use execution::Refusal::*;
	let fails = |code, message| Explanation::new(code, message, SameCall::FailsAgain);
	let named = |tool: &str| Quote::new(QuoteAuthor::Node, tool.to_owned());
	match reason {
		CatalogApproval => fails(
			agent_code!("target_catalog_approval"),
			statement!(
				"The target Node has no Catalog Approval for the Agent or its dependencies."
			),
		),
		Policy => fails(
			agent_code!("target_policy_denied"),
			statement!(
				"The target Node's policy denies federation.execute or an execution dependency."
			),
		),
		PolicyAsk => fails(
			agent_code!("target_policy_ask"),
			statement!("The target Node requires authority approval for execution."),
		),
		NodeUseDenied => fails(
			agent_code!("target_node_use_denied"),
			statement!("The target Node's policy denies node.use."),
		),
		NodeUseAsk => fails(
			agent_code!("target_node_use_ask"),
			statement!("The target Node requires authority approval for node.use."),
		),
		// One wire value covers a Node without a route and a Node that does not answer.
		NodeUnreachable => Explanation::new(
			agent_code!("target_node_unreachable"),
			statement!("The target Node is unreachable. Nothing was delegated."),
			SameCall::Unknown,
		),
		InvalidExecutor => fails(
			agent_code!("target_executor_invalid"),
			statement!("The target Agent subject has an incompatible type."),
		),
		SubnodeDelegation => fails(
			agent_code!("subnode_delegation"),
			statement!("Subnode members can delegate Tasks only to members of their own Subnode."),
		),
		InstallationInactive => fails(
			agent_code!("target_installation_inactive"),
			statement!("The target Node has no active installation of the Agent."),
		),
		ExecutorMismatch => fails(
			agent_code!("target_executor_mismatch"),
			statement!("The target Node's Agent does not match the one the Task asked for."),
		),
		DefinitionChanged => Explanation::new(
			agent_code!("target_definition_changed"),
			statement!(
				"A dependency of the Agent changed on the target Node since it was inspected."
			),
			SameCall::MaySucceed,
		),
		ReceiverRefused(ReceiverRefusal::ToolNeverRemote { tool }) => {
			let explanation = fails(
				agent_code!("target_tool_never_remote"),
				statement!("The Agent uses a tool that the receiving Node cannot run remotely."),
			);
			match tool {
				Some(tool) => explanation.quoting(named(tool.as_str())),
				None => explanation,
			}
		}
		ReceiverRefused(ReceiverRefusal::RequiredToolNotListed { tool, side }) => fails(
			agent_code!("target_required_tool_not_listed"),
			match side {
				ToolListSide::Home => statement!(
					"A tool the Agent needs, named here, is not in the Home's Federation Tool Request."
				),
				ToolListSide::Receiver => statement!(
					"A tool the Agent needs, named here, is not in the receiving Node's Federation Tool Allowance."
				),
			},
		)
		.quoting(named(tool.as_str())),
		ReceiverRefused(ReceiverRefusal::BindingInvalid) => fails(
			agent_code!("target_binding_invalid"),
			statement!("The receiving Node did not accept the Agent's configuration."),
		),
		ReceiverRefused(ReceiverRefusal::Unclassified) => Explanation::new(
			agent_code!("target_refused"),
			statement!("The receiving Node refused without a reason."),
			SameCall::Unknown,
		),
	}
}

impl TaskRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Task(self).refused()
	}
}
