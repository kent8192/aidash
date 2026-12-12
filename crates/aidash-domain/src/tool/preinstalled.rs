//! Deployment-provided tools whose work reaches an external service (ADR 0187).
use super::{
	ToolContract, ToolEffect, ToolIdentity, provider_tools,
	providers::{ToolDescriptor, ToolTier},
};
use serde_json::Value;

pub const WEB_REQUEST_ID: &str = "aidash.web_request";
pub const WEB_REQUEST_OPERATION: &str = "web_request";
pub const WEB_REQUEST_PROVIDER: &str = "core.web_request@1";

/// Only a positive MCP server annotation establishes a read.
pub fn mcp_effect(read_only_hint: Option<bool>) -> ToolEffect {
	if read_only_hint == Some(true) {
		ToolEffect::ReadOnly
	} else {
		ToolEffect::Unsafe
	}
}

/// HTTP methods are case-sensitive.
pub fn web_request_effect(method: &str) -> ToolEffect {
	match method {
		"GET" | "HEAD" => ToolEffect::ReadOnly,
		_ => ToolEffect::Unsafe,
	}
}

impl ToolContract {
	pub fn is_web_request(&self) -> bool {
		matches!(&self.identity, ToolIdentity::Descriptor(reference) if reference.id == WEB_REQUEST_ID)
	}

	/// Binding snapshots pin the full Web request capability. Approval and
	/// replay use the effect of the exact method in the call.
	pub fn for_call(mut self, arguments: &Value) -> Self {
		if self.is_web_request() {
			self.behavior.effect = web_request_effect(arguments["method"].as_str().unwrap_or(""));
			self.behavior.tool_call_approval = self.behavior.effect != ToolEffect::ReadOnly;
		}
		self
	}
}

impl ToolDescriptor {
	/// The older tier values are still part of immutable Registry records.
	/// Classify those operations by provider identity so pinned revisions, too,
	/// follow the Tenant switch and the current approval policy.
	pub fn is_preinstalled(&self) -> bool {
		self.tier == ToolTier::Preinstalled
			|| matches!(
				(self.provider.as_str(), self.operation.as_str()),
				("core.egress@1", "outbound_get") | ("research.page@1", "fetch")
			) || provider_tools::declaration(&self.provider)
			.is_some_and(|tool| tool.alias == self.operation)
	}

	/// Static effect where one definition exposes exactly one kind of operation.
	pub fn preinstalled_effect(&self) -> Option<ToolEffect> {
		if !self.is_preinstalled() || self.provider == WEB_REQUEST_PROVIDER {
			return None;
		}
		Some(match (self.provider.as_str(), self.operation.as_str()) {
			("core.egress@1", "outbound_get") | ("research.page@1", "fetch") => {
				ToolEffect::ReadOnly
			}
			_ if provider_tools::declaration(&self.provider)
				.is_some_and(provider_tools::Declaration::is_read_only) =>
			{
				ToolEffect::ReadOnly
			}
			_ => mcp_effect(match &self.transport {
				// Only release-owned descriptors may use this tier. The MCP
				// seeder records the server's readOnlyHint in this replay field.
				Some(super::ToolConfig::Mcp { replay, .. }) => Some(replay == "read_only"),
				_ => None,
			}),
		})
	}
}
