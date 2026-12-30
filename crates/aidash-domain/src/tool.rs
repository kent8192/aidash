//! The tools an Agent can call: Aidash's own by name, and those outside Aidash by how they are
//! reached, with what each declares about repeating a call.
use crate::consent::{ConnectionScope, WorkspaceConnection};
use crate::ids::ConnectionId;
use crate::text::text_enum;
use crate::workspace::Workspace;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod arguments;
pub mod builtin;
pub mod concurrency;
pub mod contract;
pub mod knowledge_refusal;
pub mod outside;
pub mod preinstalled;
pub mod provider_tools;
pub mod providers;
pub mod receipts;
pub mod refusal;
pub mod script;

pub use arguments::ArgumentRefusal;
pub use builtin::{ALL_BUILTINS, BuiltinTool, builtin_result};
pub use concurrency::Concurrency;
pub use contract::*;
pub use knowledge_refusal::{
	KnowledgeRefusal, Settlement, failed_cell_printed, is_failed_cell, is_knowledge_tool,
};
pub use outside::OutsideRefusal;
pub use refusal::{AdmissionRefusal, ReceiptRefusal};

text_enum! {
	/// What a saved definition says about repeating a call. A person saved it, so this is the
	/// Tenant's word about the service and never the service's own.
	pub enum Replay {
		ReadOnly => "read_only",
		Idempotent => "idempotent",
		Unsafe => "unsafe",
	}
}

impl Replay {
	pub const fn is_read_only(self) -> bool {
		matches!(self, Self::ReadOnly)
	}

	/// A missing answer to an external change needs a verifiable receipt.
	pub const fn effect(self) -> ToolEffect {
		match self {
			Self::ReadOnly => ToolEffect::ReadOnly,
			Self::Idempotent => ToolEffect::Idempotent(Settles::Receipt),
			Self::Unsafe => ToolEffect::Unsafe(Settles::Receipt),
		}
	}
}

/// How a tool that is not Aidash's own is reached. It names no account and no secret: those belong
/// to the Connection a call goes through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolConfig {
	Http {
		endpoint: String,
		replay: Replay,
	},
	Mcp {
		endpoint: String,
		tool_name: String,
		replay: Replay,
		/// The digest of the input schema this was saved against. `replay` speaks of no other.
		schema_digest: String,
		/// Where the server takes the key that makes a repeated call one call.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		idempotency_argument: Option<String>,
	},
	/// A versioned program that runs in an Execution Pod with JSON in and out (#1657).
	Script(script::ScriptToolConfig),
}

impl ToolConfig {
	pub const fn replay(&self) -> Replay {
		match self {
			Self::Http { replay, .. } | Self::Mcp { replay, .. } => *replay,
			Self::Script(script) => script.replay,
		}
	}

	pub fn validate(&self) -> Result<()> {
		match self {
			Self::Http { endpoint, .. } => {
				crate::workspace_secrets::endpoint_host(endpoint)?;
			}
			Self::Mcp {
				endpoint,
				tool_name,
				replay,
				schema_digest,
				idempotency_argument,
			} => {
				crate::workspace_secrets::endpoint_host(endpoint)?;
				if tool_name.trim().is_empty()
					|| !crate::registry::rules::valid_digest(schema_digest)
				{
					return Err(Error::Invalid(
						"an MCP tool names the server's tool and the digest of its input schema"
							.into(),
					));
				}
				if *replay == Replay::Idempotent
					&& idempotency_argument
						.as_ref()
						.is_none_or(|argument| argument.trim().is_empty())
				{
					return Err(Error::Invalid(
						"idempotent MCP tools require an idempotency_argument supported by the server"
							.into(),
					));
				}
			}
			Self::Script(script) => script.validate()?,
		}
		Ok(())
	}
}

/// The Connection a call goes through: the `named` one, or the only one that covers the call. One
/// that `workspace` may not use is not there for it. Aidash never picks one account of several
/// (ADR 0286).
pub fn connection_for<'a>(
	workspace: &Workspace,
	named: Option<ConnectionId>,
	connections: &'a [ConnectionScope],
	destination: &str,
	operation: &str,
) -> std::result::Result<WorkspaceConnection<'a>, OutsideRefusal> {
	let mut fitting = connections
		.iter()
		.filter_map(|connection| connection.for_workspace(workspace).ok())
		.filter(|connection| {
			let scope = connection.scope();
			match named {
				// Whether it may carry the call is for consent to say, with its own reason.
				Some(id) => scope.connection_id == id,
				None => {
					scope.revoked_at.is_none()
						&& scope.destinations.contains(destination)
						&& scope.operations.contains(operation)
				}
			}
		});
	match (fitting.next(), fitting.next()) {
		(Some(connection), None) => Ok(connection),
		(None, _) => Err(OutsideRefusal::ConnectionRequired {
			resource: Some(destination.to_owned()),
		}),
		(Some(_), Some(_)) => Err(OutsideRefusal::ConnectionAmbiguous),
	}
}

#[cfg(test)]
mod tests;
