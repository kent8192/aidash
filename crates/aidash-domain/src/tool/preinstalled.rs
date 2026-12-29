//! Only a Workspace declaration can designate an MCP read.
use super::{BuiltinTool, Settles, ToolConfig, ToolContract, ToolEffect};
use crate::agent_plugin::{ListedTool, schema_digest};
use serde_json::Value;

impl BuiltinTool {
	pub const fn preinstalled(self) -> bool {
		matches!(
			self,
			Self::WebRequest | Self::OutboundGet | Self::ResearchFetch | Self::MemoryLookup
		)
	}
}

impl ToolConfig {
	pub fn effect(&self, listed: Option<&ListedTool>) -> ToolEffect {
		if let Self::Mcp {
			tool_name,
			schema_digest: expected,
			..
		} = self && !listed.is_some_and(|live| {
			live.name == *tool_name && schema_digest(&live.input_schema) == *expected
		}) {
			return ToolEffect::Unsafe(Settles::Receipt);
		}
		self.replay().effect()
	}
}

impl ToolContract {
	/// New private data still needs exact consent even for GET.
	pub fn for_call(mut self, arguments: &Value) -> Self {
		if self.builtin == Some(BuiltinTool::WebRequest) {
			self.behavior.effect = match arguments["method"].as_str() {
				Some("GET" | "HEAD") => ToolEffect::ReadOnly,
				_ => ToolEffect::Unsafe(Settles::Receipt),
			};
		}
		self
	}
}
