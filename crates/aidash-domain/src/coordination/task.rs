//! Why a Task or delegation tool refused a call, or could not settle it.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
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
	/// The target Node acted, or may have, and a later step failed. `task` is the Task the
	/// call was delegating, where the tool knows it.
	DelegationUnrecorded {
		task: Option<Uuid>,
		words: String,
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
		}
	}
}

impl TaskRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Task(self).refused()
	}
}
