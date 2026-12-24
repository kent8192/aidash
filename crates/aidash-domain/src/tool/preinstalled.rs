//! Deployment-provided tools under Tenant control (ADR 0187).
use super::{
	Settles, ToolContract, ToolEffect, ToolIdentity, provider_tools,
	providers::{ToolDescriptor, ToolTier},
};
use serde_json::Value;

pub const WEB_REQUEST_ID: &str = "aidash.web_request";
pub const WEB_REQUEST_OPERATION: &str = "web_request";
pub const WEB_REQUEST_PROVIDER: &str = "core.web_request@1";

pub const MEMORY_LOOKUP_ID: &str = "aidash.memory_lookup";
pub const MEMORY_EDIT_ID: &str = "aidash.memory_edit";
pub const MEMORY_LOOKUP: &[&str] = &["memory_list", "memory_grep", "memory_read"];
pub const MEMORY_AMEND: &str = "memory_amend";
pub const MEMORY_PROVIDER: &str = "core.memory@1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preinstalled {
	External,
	Internal(MemoryGroup),
}

/// The Tenant switch, independent of a model alias or descriptor version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryGroup {
	Lookup,
	Edit,
}

impl MemoryGroup {
	pub const ALL: [Self; 2] = [Self::Lookup, Self::Edit];

	pub fn id(self) -> &'static str {
		match self {
			Self::Lookup => MEMORY_LOOKUP_ID,
			Self::Edit => MEMORY_EDIT_ID,
		}
	}

	/// The name that `remove_default` uses for the whole group.
	pub fn name(self) -> &'static str {
		match self {
			Self::Lookup => "memory_lookup",
			Self::Edit => "memory_edit",
		}
	}

	pub fn operations(self) -> &'static [&'static str] {
		match self {
			Self::Lookup => MEMORY_LOOKUP,
			Self::Edit => &[MEMORY_AMEND],
		}
	}

	pub fn operation(operation: &str) -> Option<Self> {
		Self::ALL
			.into_iter()
			.find(|group| group.operations().contains(&operation))
	}

	/// Saved Agents use operation names. Tenant settings use Registry IDs.
	pub fn switch(name: &str) -> Option<Self> {
		let op = name.strip_prefix("aidash.").unwrap_or(name);
		match op {
			"memory_lookup" => Some(Self::Lookup),
			"memory_edit" => Some(Self::Edit),
			_ => Self::operation(op),
		}
	}

	/// Resolve a Tenant switch or operation name to its Internal Preinstalled
	/// Memory group (legacy Hindsight adapters are retired under ADR 0241/0242).
	pub fn for_tool(name: &str) -> Option<Self> {
		Self::switch(name)
	}

	/// Lookup gates L0 and optional semantic search. Edit never gates Dreaming.
	pub fn disabled(self, tenant: &[String], remove_default: &[String]) -> bool {
		tenant
			.iter()
			.chain(remove_default)
			.any(|name| Self::for_tool(name) == Some(self))
	}
}

/// Check an exact Registry identity, never an Agent-supplied alias.
pub fn disabled(id: &str, tenant: &[String]) -> bool {
	tenant.iter().any(|name| name == id)
		|| id.starts_with("aidash.")
			&& MemoryGroup::for_tool(id).is_some_and(|group| group.disabled(tenant, &[]))
}

/// Only a positive MCP server annotation establishes a read.
pub fn mcp_effect(read_only_hint: Option<bool>) -> ToolEffect {
	if read_only_hint == Some(true) {
		ToolEffect::ReadOnly
	} else {
		ToolEffect::Unsafe(Settles::Person)
	}
}

/// HTTP methods are case-sensitive.
pub fn web_request_effect(method: &str) -> ToolEffect {
	match method {
		"GET" | "HEAD" => ToolEffect::ReadOnly,
		_ => ToolEffect::Unsafe(Settles::Person),
	}
}

impl ToolContract {
	pub fn is_web_request(&self) -> bool {
		matches!(&self.identity, ToolIdentity::Descriptor(reference) if reference.id == WEB_REQUEST_ID)
	}

	/// Binding snapshots pin the full Web request capability. Approval and
	/// replay use the effect of the exact method in the call.
	pub fn for_call(mut self, arguments: &Value) -> Self {
		let memory_edit = match &self.identity {
			ToolIdentity::Builtin(name) => name == "builtin:memory_amend",
			ToolIdentity::Descriptor(r) => r.id == "aidash.memory_amend",
			_ => false,
		};
		if memory_edit && arguments["operation"] == "propose_verification" {
			self.behavior.continuation = super::Continuation::Human;
		}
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
	pub fn preinstalled(&self) -> Option<Preinstalled> {
		if self.provider == MEMORY_PROVIDER
			&& let Some(group) = MemoryGroup::operation(&self.operation)
		{
			return Some(Preinstalled::Internal(group));
		}
		(self.tier == ToolTier::Preinstalled
			|| matches!(
				(self.provider.as_str(), self.operation.as_str()),
				("core.egress@1", "outbound_get") | ("research.page@1", "fetch")
			) || provider_tools::declaration(&self.provider)
			.is_some_and(|tool| tool.alias == self.operation))
		.then_some(Preinstalled::External)
	}

	pub fn is_preinstalled(&self) -> bool {
		self.preinstalled().is_some()
	}

	/// Static effect where one definition exposes exactly one kind of operation.
	pub fn preinstalled_effect(&self) -> Option<ToolEffect> {
		match self.preinstalled()? {
			Preinstalled::Internal(MemoryGroup::Lookup) => return Some(ToolEffect::ReadOnly),
			Preinstalled::Internal(MemoryGroup::Edit) => {
				return Some(ToolEffect::Idempotent(Settles::Record));
			}
			Preinstalled::External if self.provider == WEB_REQUEST_PROVIDER => return None,
			Preinstalled::External => {}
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		exposure::ExposurePolicy,
		registry::bindings::{Narrowing, QualifiedRef},
		tool::{
			concurrency::{ReadCeilings, ResourceClaim, batchable, core_call},
			conductor,
			providers::core_descriptor,
		},
	};
	use serde_json::json;

	#[test]
	fn preinstalled_memory_does_not_inherit_mcp_effects_or_connection_replay() {
		let node = "aidash://node-a";
		assert_eq!(
			core_descriptor(node, "outbound_get")
				.unwrap()
				.preinstalled(),
			Some(Preinstalled::External)
		);
		assert_eq!(mcp_effect(None), ToolEffect::Unsafe(Settles::Person));
		for operation in ["memory_list", "memory_grep", "memory_read", "memory_amend"] {
			let lookup = operation != "memory_amend";
			let descriptor = core_descriptor(node, operation).unwrap();
			let contract = descriptor
				.declared_contract(QualifiedRef::builtin(node, operation))
				.unwrap();
			let expected = if lookup {
				ToolEffect::ReadOnly
			} else {
				ToolEffect::Idempotent(Settles::Record)
			};
			assert_eq!(descriptor.preinstalled_effect(), Some(expected));
			assert_eq!(contract.behavior.effect, expected);
			assert!(!contract.behavior.tenant_tool_call());
			assert!(!contract.behavior.connection_request);
			assert!(ExposurePolicy::Legacy.admit_tool(&descriptor).is_err());
			assert!(
				ExposurePolicy::Deferred(Default::default())
					.admit_tool(&descriptor)
					.is_ok()
			);
			assert_eq!(
				conductor::permits_tool(conductor::ID, conductor::VERSION, &descriptor, &contract),
				lookup
			);
			assert!(batchable(&contract.behavior));
			if lookup {
				let mut narrow = Narrowing::default();
				conductor::restrict_memory(conductor::ID, operation, &mut narrow).unwrap();
				for scope in ["tenant", "node", "personal"] {
					assert_eq!(
						narrow.apply(&mut json!({"scope":scope})).is_ok(),
						scope != "personal"
					);
				}
				let call = core_call(
					operation,
					&json!({"scope":"tenant","query":"a","path":"a"}),
					ReadCeilings {
						read_bytes: 100,
						search_bytes: 200,
					},
				)
				.unwrap();
				assert!(!call.conflicts(&call));
			}
		}
	}

	#[test]
	fn preinstalled_memory_claims_serialize_only_the_same_document() {
		let call = core_call(
			"memory_amend",
			&json!({"scope":"tenant","path":"topic"}),
			ReadCeilings {
				read_bytes: 100,
				search_bytes: 200,
			},
		)
		.unwrap();
		assert_eq!(call.claims.len(), 1);
		let write = &call.claims[0];
		assert_eq!(
			write.access,
			crate::tool::concurrency::ResourceAccess::Exclusive
		);
		assert!(write.conflicts(&ResourceClaim::memory_amend("tenant", "topic")));
		assert!(!write.conflicts(&ResourceClaim::memory_amend("node", "topic")));
		assert!(!write.conflicts(&ResourceClaim::memory_amend("tenant", "other")));
	}
}
