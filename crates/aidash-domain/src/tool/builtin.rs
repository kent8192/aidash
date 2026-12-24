//! The builtin tools by name, what each declares about repeating a call, and how its receipt
//! is read (#2199). A tool named here as a reading tool exists, so a misspelled or removed
//! name does not compile. Names known only at run time, such as an MCP server's or an Agent
//! Plugin's, are never written here.
#![deny(clippy::wildcard_enum_match_arm)]

use super::{ReceiptRefusal, Settles, ToolEffect, outside};
use crate::{agent_result::AgentResult, capabilities::faults, coordination};
use serde_json::Value;

macro_rules! builtin_tools {
	(listed { $($listed:ident = $name:literal,)+ } unlisted { $($other:ident = $other_name:literal,)+ }) => {
		/// An operation [`builtin_contract`](super::builtin_contract) knows.
		#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
		pub enum BuiltinTool {
			$($listed,)+
			$($other,)+
		}

		impl BuiltinTool {
			pub const fn name(self) -> &'static str {
				match self {
					$(Self::$listed => $name,)+
					$(Self::$other => $other_name,)+
				}
			}

			/// The tool under its current name. A former Workspace name is not one: see
			/// [`thread_tools::current`](super::thread_tools::current).
			pub fn parse(name: &str) -> Option<Self> {
				match name {
					$($name => Some(Self::$listed),)+
					$($other_name => Some(Self::$other),)+
					_ => None,
				}
			}
		}

		/// Every builtin `builtin_contract` knows under its current name; `builtin_reach` has
		/// no default. The Workspace tools saved Agents pin
		/// ([`crate::tool::thread_tools::WORKSPACE_TOOLS`]) are known too, with their Thread
		/// tool's contract and Reach (#1008).
		pub const ALL_BUILTINS: &[&str] = &[$($name,)+];
	};
}

builtin_tools! {
	listed {
		JournalRead = "journal_read",
		JournalSearch = "journal_search",
		JournalQuery = "journal_query",
		CapabilitySearch = "capability_search",
		CapabilityDescribe = "capability_describe",
		CapabilityLoad = "capability_load",
		CapabilityUnload = "capability_unload",
		TaskWait = "task_wait",
		TaskOutcome = "task_outcome",
		TaskCreate = "task_create",
		TaskAssign = "task_assign",
		DeliverableNote = "deliverable_note",
		ThreadMessage = "thread_message",
		ThreadRead = "thread_read",
		ThreadObserve = "thread_observe",
		ThreadSearch = "thread_search",
		MemoryList = "memory_list",
		MemoryGrep = "memory_grep",
		MemoryRead = "memory_read",
		MemoryAmend = "memory_amend",
		FileShare = "file_share",
		AttachmentCopy = "attachment_copy",
		SkillRead = "skill_read",
		SkillAssetRead = "skill_asset_read",
		FileRead = "file_read",
		FileSearch = "file_search",
		DriveSearch = "drive_search",
		DriveCopy = "drive_copy",
		DrivePublish = "drive_publish",
		DrivePublishStatus = "drive_publish_status",
		SubnodeCreate = "subnode_create",
		SubnodeTask = "subnode_task",
		SubnodeAddMember = "subnode_add_member",
		SubnodeRemoveMember = "subnode_remove_member",
		SubnodeDissolve = "subnode_dissolve",
		DeleteSubnode = "delete_subnode",
		SubnodeMessage = "subnode_message",
		HumanRequest = "human_request",
		ConnectionRequest = "connection_request",
		SettingRequest = "setting_request",
		OutboundGet = "outbound_get",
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
		ApplyPatch = "apply_patch",
		FileSave = "file_save",
		FileRemove = "file_remove",
		FileCopy = "file_copy",
		ProcessList = "process_list",
		ProcessLog = "process_log",
		ProcessStop = "process_stop",
		LivePreviewStart = "live_preview_start",
		LivePreviewStop = "live_preview_stop",
		AgentDiscover = "agent_discover",
		TaskDelegate = "task_delegate",
		SkillList = "skill_list",
		SkillLoad = "skill_load",
		McpStdio = "mcp_stdio",
		DutyCreate = "duty_create",
		DutyUpdate = "duty_update",
		DutyDelete = "duty_delete",
		DutyList = "duty_list",
		DutyNotify = "duty_notify",
		EventEmit = "event_emit",
		EventCancel = "event_cancel",
		CollectionCreate = "collection_create",
		CollectionRuleSet = "collection_rule_set",
		RecordQuery = "record_query",
		RecordWrite = "record_write",
		NodeCreate = "node_create",
		NodeDelete = "node_delete",
		AidashApi = "aidash_api",
		GoalPropose = "goal_propose",
		TopologySearch = "topology_search",
		PlaybookSearch = "playbook_search",
		PlaybookRead = "playbook_read",
		PlaybookDraft = "playbook_draft",
		TopologyCheck = "topology_check",
		TopologyApply = "topology_apply",
		TaskPlanRead = "task_plan_read",
		TaskPlanApply = "task_plan_apply",
		TaskPlanConfirm = "task_plan_confirm",
		TaskPlanReject = "task_plan_reject",
		TaskPlanObserve = "task_plan_observe",
		TeamStop = "team_stop",
		RequestReply = "request_reply",
		QueueResume = "queue_resume",
		TaintConfirm = "taint_confirm",
		TaintWaive = "taint_waive",
		PilotDecide = "pilot_decide",
		Ask = "ask",
		Pass = "pass",
		WorkReturn = "work_return",
		WriteNote = "write_note",
		TopologyRequest = "topology_request",
		ConductorAsk = "conductor_ask",
		QueueEnqueue = "queue_enqueue",
		QueueDeliveryRead = "queue_delivery_read",
		QueueDeliveryDecide = "queue_delivery_decide",
		QueueWaveRead = "queue_wave_read",
		ReportInvalidInput = "report_invalid_input",
		WorkHandoff = "work_handoff",
		AidashApiCatalog = "aidash_api_catalog",
		TenantOverview = "tenant_overview",
		ScratchSpaceConfigure = "scratch_space_configure",
		NodeUpdate = "node_update",
		MemberInvite = "member_invite",
		MemberSetGroups = "member_set_groups",
		RegistryCreate = "registry_create",
		CatalogApprove = "catalog_approve",
		CatalogReviewApprove = "catalog_review_approve",
		ProviderBindingSet = "provider_binding_set",
		BudgetSet = "budget_set",
		ApprovalModeSet = "approval_mode_set",
		ApprovalRuleSet = "approval_rule_set",
		TenantInstructionsSet = "tenant_instructions_set",
		DataProtectionSet = "data_protection_set",
		TenantSecretSet = "tenant_secret_set",
		StintStart = "stint_start",
		MarketplaceInstall = "marketplace_install",
		McpServerAdd = "mcp_server_add",
		ToolAdd = "tool_add",
		AgentPluginAdd = "agent_plugin_add",
		SkillAdd = "skill_add",
		ReferenceUpload = "reference_upload",
		DutyTemplateInstall = "duty_template_install",
		AgentCreate = "agent_create",
		GenerationPolicySet = "generation_policy_set",
		NodeRegistration = "node_registration",
		AppFind = "app_find",
		AppRequest = "app_request",
		AppPlace = "app_place",
		AppScaffold = "app_scaffold",
		AppValidate = "app_validate",
		AppRegister = "app_register",
		ExternalAgentDelegate = "external_agent_delegate",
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
	}
	// Configured per deployment, so it is not offered as a builtin of every Node.
	unlisted {
		WebRequest = "web_request",
	}
}

impl BuiltinTool {
	/// Whether the same call may be repeated safely, and who can settle an outcome Aidash
	/// does not know. Every tool is listed, with no default. Aidash's own record is always
	/// asked first (ADR 0258).
	pub const fn effect(self) -> ToolEffect {
		match self {
			Self::JournalRead
			| Self::JournalSearch
			| Self::JournalQuery
			| Self::CapabilitySearch
			| Self::CapabilityDescribe
			| Self::TaskWait
			| Self::ThreadRead
			| Self::ThreadObserve
			| Self::ThreadSearch
			| Self::MemoryList
			| Self::MemoryGrep
			| Self::MemoryRead
			| Self::SkillRead
			| Self::SkillAssetRead
			| Self::FileRead
			| Self::FileSearch
			| Self::DriveSearch
			| Self::DrivePublishStatus
			| Self::OutboundGet
			| Self::ProcessList
			| Self::ProcessLog
			| Self::AgentDiscover
			| Self::SkillList
			| Self::SkillLoad
			| Self::DutyList
			| Self::RecordQuery
			| Self::TopologySearch
			| Self::PlaybookSearch
			| Self::PlaybookRead
			| Self::TopologyCheck
			| Self::TaskPlanRead
			| Self::QueueDeliveryRead
			| Self::QueueWaveRead
			| Self::AidashApiCatalog
			| Self::TenantOverview
			| Self::AppFind
			| Self::AppScaffold
			| Self::AppValidate
			| Self::BrowserSnapshot
			| Self::BrowserWaitFor
			| Self::BrowserTakeScreenshot => ToolEffect::ReadOnly,
			Self::CapabilityLoad
			| Self::CapabilityUnload
			| Self::TaskOutcome
			| Self::TaskCreate
			| Self::TaskAssign
			| Self::DeliverableNote
			| Self::ThreadMessage
			| Self::MemoryAmend
			| Self::FileShare
			| Self::SubnodeCreate
			| Self::SubnodeTask
			| Self::SubnodeAddMember
			| Self::SubnodeRemoveMember
			| Self::SubnodeDissolve
			| Self::DeleteSubnode
			| Self::SubnodeMessage
			| Self::HumanRequest
			| Self::ConnectionRequest
			| Self::SettingRequest
			| Self::DocumentPoll
			| Self::ShellPoll
			| Self::PythonPoll
			| Self::TaskDelegate
			| Self::PlaybookDraft
			| Self::TaskPlanApply
			| Self::TaskPlanConfirm
			| Self::TaskPlanReject
			| Self::TaskPlanObserve
			| Self::TeamStop
			| Self::RequestReply
			| Self::QueueResume
			| Self::TaintConfirm
			| Self::TaintWaive
			| Self::PilotDecide
			| Self::Ask
			| Self::Pass
			| Self::WorkReturn
			| Self::WriteNote
			| Self::TopologyRequest
			| Self::ConductorAsk
			| Self::QueueEnqueue
			| Self::QueueDeliveryDecide
			| Self::ReportInvalidInput
			| Self::WorkHandoff
			| Self::ExternalAgentDelegate
			| Self::BrowserHandover => ToolEffect::Idempotent(Settles::Record),
			Self::AttachmentCopy
			| Self::DriveCopy
			| Self::ApplyPatch
			| Self::FileSave
			| Self::FileRemove
			| Self::FileCopy => ToolEffect::Idempotent(Settles::Reading(BuiltinTool::FileRead)),
			Self::DrivePublish => {
				ToolEffect::Idempotent(Settles::Reading(BuiltinTool::DrivePublishStatus))
			}
			Self::DocumentRead | Self::DocumentCreate | Self::DocumentCancel => {
				ToolEffect::Idempotent(Settles::Reading(BuiltinTool::DocumentPoll))
			}
			Self::Shell | Self::ShellCancel => {
				ToolEffect::Idempotent(Settles::Reading(BuiltinTool::ShellPoll))
			}
			Self::CodeInterpreter | Self::PythonCancel => {
				ToolEffect::Idempotent(Settles::Reading(BuiltinTool::PythonPoll))
			}
			Self::ProcessStop => ToolEffect::Idempotent(Settles::Reading(BuiltinTool::ProcessList)),
			Self::LivePreviewStart
			| Self::LivePreviewStop
			| Self::McpStdio
			| Self::DutyNotify
			| Self::EventEmit
			| Self::EventCancel
			| Self::CollectionRuleSet
			| Self::NodeCreate
			| Self::NodeDelete
			// `app_find` shows neither an Approval Request nor a Placement.
			| Self::AppRequest
			| Self::AppPlace
			| Self::WebRequest => ToolEffect::Unsafe(Settles::Person),
			Self::AppRegister => ToolEffect::Unsafe(Settles::Reading(BuiltinTool::AppFind)),
			Self::DutyCreate | Self::DutyUpdate | Self::DutyDelete => {
				ToolEffect::Unsafe(Settles::Reading(BuiltinTool::DutyList))
			}
			Self::CollectionCreate | Self::RecordWrite => {
				ToolEffect::Unsafe(Settles::Reading(BuiltinTool::RecordQuery))
			}
			Self::AidashApi
			| Self::ScratchSpaceConfigure
			| Self::NodeUpdate
			| Self::MemberInvite
			| Self::MemberSetGroups
			| Self::RegistryCreate
			| Self::CatalogApprove
			| Self::CatalogReviewApprove
			| Self::ProviderBindingSet
			| Self::BudgetSet
			| Self::ApprovalModeSet
			| Self::ApprovalRuleSet
			| Self::TenantInstructionsSet
			| Self::DataProtectionSet
			| Self::TenantSecretSet
			| Self::StintStart
			| Self::MarketplaceInstall
			| Self::McpServerAdd
			| Self::ToolAdd
			| Self::AgentPluginAdd
			| Self::SkillAdd
			| Self::ReferenceUpload
			| Self::DutyTemplateInstall
			| Self::AgentCreate
			| Self::GenerationPolicySet
			| Self::NodeRegistration => ToolEffect::Unsafe(Settles::Reading(BuiltinTool::TenantOverview)),
			Self::GoalPropose | Self::TopologyApply => ToolEffect::Unsafe(Settles::Record),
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
			| Self::BrowserClose => ToolEffect::Unsafe(Settles::Reading(BuiltinTool::BrowserSnapshot)),
		}
	}
}

/// The result an Agent reads for a receipt of one of Aidash's own tools.
///
/// Every refusal and failure of these tools names its case. A receipt that reports an error
/// and names none is a defect: it stops a debug build, and otherwise reads as
/// [`UNNAMED`](coordination::UNNAMED), never as a success.
pub fn builtin_result(tool: &str, receipt: Value, replay_safe: bool) -> AgentResult {
	if faults::covers(tool) {
		return faults::result_of(tool, receipt, replay_safe);
	}
	if let Some(result) = ReceiptRefusal::result(&receipt) {
		return result;
	}
	match tool {
		"outbound_get" => outside::outbound::result(receipt),
		crate::external_agent::TOOL => outside::external_agent::result(receipt),
		_ => {
			let result = coordination::unnamed(tool, receipt, replay_safe);
			debug_assert!(
				result
					.explanation()
					.is_none_or(|error| error.code() != coordination::UNNAMED),
				"{tool} reports an error that names no case"
			);
			result
		}
	}
}

#[cfg(test)]
mod tests;
