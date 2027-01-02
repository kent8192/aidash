//! What a tool does, in so few words that calls of any harness can be counted by them.
use crate::text::text_enum;
use crate::tool::BuiltinTool;

text_enum! {
	/// The words of ACP, and one for what concerns the other participants.
	pub enum ToolKind {
		Read => "read",
		Edit => "edit",
		Delete => "delete",
		Move => "move",
		Search => "search",
		Execute => "execute",
		Think => "think",
		Fetch => "fetch",
		SwitchMode => "switch_mode",
		Coordination => "coordination",
		Other => "other",
	}
}

impl ToolKind {
	/// `told` is what a harness says about its own `tool`.
	pub fn of(told: Option<&str>, tool: &str) -> Self {
		told.and_then(|kind| kind.parse().ok())
			.or_else(|| BuiltinTool::parse(tool).map(Self::from))
			.unwrap_or(Self::Other)
	}
}

impl From<BuiltinTool> for ToolKind {
	fn from(tool: BuiltinTool) -> Self {
		use BuiltinTool as Tool;
		match tool {
			Tool::RecoveryDetails
			| Tool::FileRead
			| Tool::FileImport
			| Tool::DocumentRead
			| Tool::SkillAssetRead => Self::Read,
			Tool::FileSave | Tool::FileCopy | Tool::ApplyPatch | Tool::DocumentCreate => Self::Edit,
			Tool::FileRemove => Self::Delete,
			Tool::FileSearch | Tool::MessageSearch | Tool::MemoryLookup | Tool::RecordQuery => {
				Self::Search
			}
			Tool::Shell | Tool::CodeInterpreter => Self::Execute,
			Tool::WebRequest | Tool::OutboundGet | Tool::ResearchFetch => Self::Fetch,
			Tool::MessagePost
			| Tool::MessageRead
			| Tool::PeerWait
			| Tool::ParticipantList
			| Tool::TaskWait
			| Tool::WorkClaim
			| Tool::WorkClaimRenew
			| Tool::WorkClaimRelease
			| Tool::HelpRequest
			| Tool::AgentDiscover
			| Tool::SpecialistCreate
			| Tool::Retire
			| Tool::ArtifactPublish
			| Tool::CandidateSubmit
			| Tool::GoalPropose
			| Tool::HumanRequest => Self::Coordination,
			_ => Self::Other,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::told_by_a_harness(Some("execute"), "Bash", ToolKind::Execute)]
	#[case::own_tool(None, "apply_patch", ToolKind::Edit)]
	#[case::shared_task(None, "work_claim", ToolKind::Coordination)]
	#[case::word_of_no_protocol(Some("juggle"), "shell", ToolKind::Execute)]
	#[case::unknown(None, "somebody_elses", ToolKind::Other)]
	fn calls_of_any_harness_count_by_the_same_words(
		#[case] told: Option<&str>,
		#[case] tool: &str,
		#[case] expected: ToolKind,
	) {
		assert_eq!(ToolKind::of(told, tool), expected);
	}
}
