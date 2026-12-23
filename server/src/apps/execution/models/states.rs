//! Finite domain states shared by business rules and persistence.

use reinhardt::ModelEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum HumanRequestKind {
	#[default]
	#[model_enum(value = "QUESTION")]
	#[serde(rename = "QUESTION")]
	Question,
	#[model_enum(value = "APPROVAL_REQUIRED")]
	#[serde(rename = "APPROVAL_REQUIRED")]
	ApprovalRequired,
	#[model_enum(value = "CONFIRMATION")]
	#[serde(rename = "CONFIRMATION")]
	Confirmation,
	#[model_enum(value = "INFORMATION_REQUEST")]
	#[serde(rename = "INFORMATION_REQUEST")]
	InformationRequest,
	#[model_enum(value = "MCP_ELICITATION")]
	#[serde(rename = "MCP_ELICITATION")]
	McpElicitation,
	#[model_enum(value = "MCP_CONNECTION")]
	#[serde(rename = "MCP_CONNECTION")]
	McpConnection,
	#[model_enum(value = "SETTING_REQUEST")]
	#[serde(rename = "SETTING_REQUEST")]
	SettingRequest,
	#[model_enum(value = "BROWSER_HANDOVER")]
	#[serde(rename = "BROWSER_HANDOVER")]
	BrowserHandover,
	#[model_enum(value = "EXTERNAL_AGENT_SIGN_IN")]
	#[serde(rename = "EXTERNAL_AGENT_SIGN_IN")]
	ExternalAgentSignIn,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum InvocationStatus {
	#[default]
	#[model_enum(value = "STARTED")]
	#[serde(rename = "STARTED")]
	Started,
	#[model_enum(value = "COMPLETED")]
	#[serde(rename = "COMPLETED")]
	Completed,
	#[model_enum(value = "UNCERTAIN")]
	#[serde(rename = "UNCERTAIN")]
	Uncertain,
	/// A replay-safe call refused by an authority check that paused the Run (#754).
	#[model_enum(value = "REFUSED")]
	#[serde(rename = "REFUSED")]
	Refused,
	/// A call whose Run ended or moved on before its outcome was recorded (#1195).
	#[model_enum(value = "UNRECORDED")]
	#[serde(rename = "UNRECORDED")]
	Unrecorded,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum RunControl {
	#[default]
	#[model_enum(value = "ACTIVE")]
	#[serde(rename = "ACTIVE")]
	Active,
	#[model_enum(value = "PAUSED")]
	#[serde(rename = "PAUSED")]
	Paused,
	#[model_enum(value = "CANCELLED")]
	#[serde(rename = "CANCELLED")]
	Cancelled,
}

/// Persistence form of the domain's `ControlSource`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum ControlSource {
	#[default]
	#[model_enum(value = "tenant")]
	#[serde(rename = "tenant")]
	Tenant,
	#[model_enum(value = "deployment_administrator")]
	#[serde(rename = "deployment_administrator")]
	DeploymentAdministrator,
	#[model_enum(value = "system")]
	#[serde(rename = "system")]
	System,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum RunPhase {
	#[default]
	#[model_enum(value = "READY")]
	#[serde(rename = "READY")]
	Ready,
	#[model_enum(value = "THINKING")]
	#[serde(rename = "THINKING")]
	Thinking,
	#[model_enum(value = "TOOL_CALL")]
	#[serde(rename = "TOOL_CALL")]
	ToolCall,
	#[model_enum(value = "WAITING")]
	#[serde(rename = "WAITING")]
	Waiting,
	#[model_enum(value = "COMPLETED")]
	#[serde(rename = "COMPLETED")]
	Completed,
	#[model_enum(value = "FAILED")]
	#[serde(rename = "FAILED")]
	Failed,
	#[model_enum(value = "CANCELLED")]
	#[serde(rename = "CANCELLED")]
	Cancelled,
}
