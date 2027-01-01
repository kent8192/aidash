//! The builtin tools by name, what each declares about repeating a call, who may call it, and how
//! its receipt is read (#2199). A tool named here as a reading tool exists, so a misspelled or
//! removed name does not compile. Names known only at run time, such as an MCP server's or an
//! Agent Plugin's, are never written here.
#![deny(clippy::wildcard_enum_match_arm)]

use super::{ReceiptRefusal, Settles, ToolEffect, arguments, outside};
use crate::{agent_result::AgentResult, capabilities::faults, task::run::RunKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

macro_rules! builtin_tools {
	(listed { $($listed:ident = $name:literal,)+ } unlisted { $($other:ident = $other_name:literal,)+ }) => {
		/// An operation Aidash itself carries out.
		#[derive(
			Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
		)]
		pub enum BuiltinTool {
			$(#[serde(rename = $name)] $listed,)+
			$(#[serde(rename = $other_name)] $other,)+
		}

		impl BuiltinTool {
			/// Every builtin, those a Deployment has to configure included.
			pub const ALL: &[Self] = &[$(Self::$listed,)+ $(Self::$other,)+];

			pub const fn name(self) -> &'static str {
				match self {
					$(Self::$listed => $name,)+
					$(Self::$other => $other_name,)+
				}
			}

			pub fn parse(name: &str) -> Option<Self> {
				match name {
					$($name => Some(Self::$listed),)+
					$($other_name => Some(Self::$other),)+
					_ => None,
				}
			}
		}

		/// The names of the builtins every Deployment offers.
		pub const ALL_BUILTINS: &[&str] = &[$($name,)+];
	};
}

builtin_tools! {
	listed {
		// The Run's own record and what it can load.
		JournalRead = "journal_read",
		JournalSearch = "journal_search",
		JournalQuery = "journal_query",
		CapabilitySearch = "capability_search",
		CapabilityDescribe = "capability_describe",
		CapabilityLoad = "capability_load",
		SkillAssetRead = "skill_asset_read",
		// The shared Task.
		MessagePost = "message_post",
		MessageRead = "message_read",
		MessageSearch = "message_search",
		ParticipantList = "participant_list",
		PeerWait = "peer_wait",
		TaskWait = "task_wait",
		WorkClaim = "work_claim",
		WorkClaimRenew = "work_claim_renew",
		WorkClaimRelease = "work_claim_release",
		HelpRequest = "help_request",
		AgentDiscover = "agent_discover",
		SpecialistCreate = "specialist_create",
		Retire = "retire",
		ArtifactPublish = "artifact_publish",
		CandidateSubmit = "candidate_submit",
		GoalPropose = "goal_propose",
		HumanRequest = "human_request",
		ConnectionRequest = "connection_request",
		// The Workspace.
		MemoryLookup = "memory_lookup",
		PluginCheck = "plugin_check",
		DutyCreate = "duty_create",
		DutyUpdate = "duty_update",
		DutyList = "duty_list",
		CollectionCreate = "collection_create",
		CollectionRuleSet = "collection_rule_set",
		RecordQuery = "record_query",
		RecordWrite = "record_write",
		// Files, documents and programs in the Run's own Scratch Space.
		RecoveryDetails = "recovery_details",
		FileRead = "file_read",
		FileSearch = "file_search",
		FileImport = "file_import",
		FileSave = "file_save",
		FileRemove = "file_remove",
		FileCopy = "file_copy",
		ApplyPatch = "apply_patch",
		DocumentRead = "document_read",
		DocumentCreate = "document_create",
		DocumentPoll = "document_poll",
		DocumentCancel = "document_cancel",
		Shell = "shell",
		ShellPoll = "shell_poll",
		ShellCancel = "shell_cancel",
		CodeInterpreter = "code_interpreter",
		PythonPoll = "python_poll",
		PythonCancel = "python_cancel",
		ProcessList = "process_list",
		ProcessLog = "process_log",
		ProcessStop = "process_stop",
		LivePreviewStart = "live_preview_start",
		LivePreviewStop = "live_preview_stop",
		McpStdio = "mcp_stdio",
		BrowserNavigate = "browser_navigate",
		BrowserNavigateBack = "browser_navigate_back",
		BrowserSnapshot = "browser_snapshot",
		BrowserClick = "browser_click",
		BrowserType = "browser_type",
		BrowserFillForm = "browser_fill_form",
		BrowserPressKey = "browser_press_key",
		BrowserSelectOption = "browser_select_option",
		BrowserHover = "browser_hover",
		BrowserDrag = "browser_drag",
		BrowserFileUpload = "browser_file_upload",
		BrowserHandleDialog = "browser_handle_dialog",
		BrowserWaitFor = "browser_wait_for",
		BrowserTabs = "browser_tabs",
		BrowserTakeScreenshot = "browser_take_screenshot",
		BrowserClose = "browser_close",
		BrowserHandover = "browser_handover",
		// Public pages.
		OutboundGet = "outbound_get",
		ResearchFetch = "research_fetch",
	}
	// Configured per Deployment, so not every Workspace has it.
	unlisted {
		WebRequest = "web_request",
	}
}

impl std::fmt::Display for BuiltinTool {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.name())
	}
}

impl BuiltinTool {
	/// Whether the same call may be repeated safely, and who can settle an outcome Aidash does not
	/// know. Every tool is listed, with no default. Aidash's own record is always asked first
	/// (ADR 0258).
	pub const fn effect(self) -> ToolEffect {
		match self {
			Self::JournalRead
			| Self::JournalSearch
			| Self::JournalQuery
			| Self::CapabilitySearch
			| Self::CapabilityDescribe
			| Self::SkillAssetRead
			| Self::MessageRead
			| Self::MessageSearch
			| Self::TaskWait
			| Self::ParticipantList
			| Self::AgentDiscover
			| Self::MemoryLookup
			| Self::DutyList
			| Self::RecordQuery
			| Self::RecoveryDetails
			| Self::FileRead
			| Self::FileSearch
			| Self::ProcessList
			| Self::ProcessLog
			| Self::BrowserSnapshot
			| Self::BrowserWaitFor
			| Self::BrowserTakeScreenshot
			| Self::OutboundGet
			| Self::ResearchFetch => ToolEffect::ReadOnly,
			Self::CapabilityLoad
			| Self::MessagePost
			| Self::PeerWait
			| Self::WorkClaim
			| Self::WorkClaimRenew
			| Self::WorkClaimRelease
			| Self::HelpRequest
			| Self::SpecialistCreate
			| Self::Retire
			| Self::ArtifactPublish
			| Self::CandidateSubmit
			| Self::GoalPropose
			| Self::HumanRequest
			| Self::ConnectionRequest
			| Self::PluginCheck
			| Self::DocumentPoll
			| Self::ShellPoll
			| Self::PythonPoll
			| Self::BrowserHandover => ToolEffect::Idempotent(Settles::Record),
			Self::FileImport
			| Self::ApplyPatch
			| Self::FileSave
			| Self::FileRemove
			| Self::FileCopy => ToolEffect::Idempotent(Settles::Reading(Self::FileRead)),
			Self::DocumentRead | Self::DocumentCreate | Self::DocumentCancel => {
				ToolEffect::Idempotent(Settles::Reading(Self::DocumentPoll))
			}
			Self::Shell | Self::ShellCancel => {
				ToolEffect::Idempotent(Settles::Reading(Self::ShellPoll))
			}
			Self::CodeInterpreter | Self::PythonCancel => {
				ToolEffect::Idempotent(Settles::Reading(Self::PythonPoll))
			}
			Self::ProcessStop => ToolEffect::Idempotent(Settles::Reading(Self::ProcessList)),
			Self::LivePreviewStart
			| Self::LivePreviewStop
			| Self::McpStdio
			| Self::CollectionRuleSet
			| Self::WebRequest => ToolEffect::Unsafe(Settles::Receipt),
			Self::DutyCreate | Self::DutyUpdate => {
				ToolEffect::Unsafe(Settles::Reading(Self::DutyList))
			}
			Self::CollectionCreate | Self::RecordWrite => {
				ToolEffect::Unsafe(Settles::Reading(Self::RecordQuery))
			}
			Self::BrowserNavigate
			| Self::BrowserNavigateBack
			| Self::BrowserClick
			| Self::BrowserType
			| Self::BrowserFillForm
			| Self::BrowserPressKey
			| Self::BrowserSelectOption
			| Self::BrowserHover
			| Self::BrowserDrag
			| Self::BrowserFileUpload
			| Self::BrowserHandleDialog
			| Self::BrowserTabs
			| Self::BrowserClose => ToolEffect::Unsafe(Settles::Receipt),
		}
	}

	/// Whether a Run of `kind` gets the tool at all, whatever its Agent version binds.
	///
	/// A Goal judge examines what was submitted: it reads, and it runs checks in its own Scratch
	/// Space. With anything that reaches the others or the outside it would become a participant of
	/// what it judges (ADR 0288). A Dreaming Run's notes are its result, so it calls nothing.
	pub const fn available_to(self, kind: RunKind) -> bool {
		match kind {
			RunKind::Participant => true,
			RunKind::Dreaming => false,
			RunKind::GoalJudge => match self {
				Self::JournalRead
				| Self::JournalSearch
				| Self::JournalQuery
				| Self::CapabilitySearch
				| Self::CapabilityDescribe
				| Self::CapabilityLoad
				| Self::SkillAssetRead
				| Self::MessageRead
				| Self::MessageSearch
				| Self::MemoryLookup
				| Self::PluginCheck
				| Self::RecordQuery
				| Self::RecoveryDetails
				| Self::FileRead
				| Self::FileSearch
				| Self::FileImport
				| Self::FileSave
				| Self::FileRemove
				| Self::FileCopy
				| Self::ApplyPatch
				| Self::DocumentRead
				| Self::DocumentCreate
				| Self::DocumentPoll
				| Self::DocumentCancel
				| Self::Shell
				| Self::ShellPoll
				| Self::ShellCancel
				| Self::CodeInterpreter
				| Self::PythonPoll
				| Self::PythonCancel
				| Self::ProcessList
				| Self::ProcessLog
				| Self::ProcessStop
				| Self::OutboundGet
				| Self::ResearchFetch => true,
				Self::MessagePost
				| Self::ParticipantList
				| Self::PeerWait
				| Self::TaskWait
				| Self::WorkClaim
				| Self::WorkClaimRenew
				| Self::WorkClaimRelease
				| Self::HelpRequest
				| Self::AgentDiscover
				| Self::SpecialistCreate
				| Self::Retire
				| Self::ArtifactPublish
				| Self::CandidateSubmit
				| Self::GoalPropose
				| Self::HumanRequest
				| Self::ConnectionRequest
				| Self::DutyCreate
				| Self::DutyUpdate
				| Self::DutyList
				| Self::CollectionCreate
				| Self::CollectionRuleSet
				| Self::RecordWrite
				| Self::LivePreviewStart
				| Self::LivePreviewStop
				| Self::McpStdio
				| Self::BrowserNavigate
				| Self::BrowserNavigateBack
				| Self::BrowserSnapshot
				| Self::BrowserClick
				| Self::BrowserType
				| Self::BrowserFillForm
				| Self::BrowserPressKey
				| Self::BrowserSelectOption
				| Self::BrowserHover
				| Self::BrowserDrag
				| Self::BrowserFileUpload
				| Self::BrowserHandleDialog
				| Self::BrowserWaitFor
				| Self::BrowserTabs
				| Self::BrowserTakeScreenshot
				| Self::BrowserClose
				| Self::BrowserHandover
				| Self::WebRequest => false,
			},
		}
	}
}

/// The result an Agent reads for a receipt of one of Aidash's own tools.
///
/// Every refusal and failure of these tools names its case. A receipt that reports an error and
/// names none is a defect: it stops a debug build, and otherwise reads as
/// [`UNNAMED`](arguments::UNNAMED), never as a success.
pub fn builtin_result(tool: &str, receipt: Value, replay_safe: bool) -> AgentResult {
	if let Some(tool) = BuiltinTool::parse(tool).filter(|tool| faults::covers(*tool)) {
		return faults::result_of(tool, receipt, replay_safe);
	}
	if let Some(result) = ReceiptRefusal::result(&receipt) {
		return result;
	}
	if tool == BuiltinTool::OutboundGet.name() {
		return outside::outbound::result(receipt);
	}
	let result = arguments::unnamed(receipt, replay_safe);
	debug_assert!(
		result
			.explanation()
			.is_none_or(|error| error.code() != arguments::UNNAMED),
		"{tool} reports an error that names no case"
	);
	result
}

#[cfg(test)]
mod tests;
