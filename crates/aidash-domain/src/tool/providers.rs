//! Provider-owned operation facts. Descriptors select and constrain these facts.
use super::{
	AuthorizationRequirement, Concurrency, Continuation, DisclosureBoundary, ToolAuthorization,
	ToolBehavior, ToolConfig, ToolContract, ToolEffect, ToolIdentity, ToolReach, builtin_contract,
};
use crate::{
	Error, Result,
	registry::bindings::{Narrowing, QualifiedRef, validate_alias},
	research::Operation as ResearchOperation,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
	Builtin,
	/// Acts outside Aidash from an Execution Pod; each Tenant approves it.
	Sandboxed,
	/// The stored tier of historical Research descriptors.
	Research,
	/// Executed inside a model request by its provider.
	Provider,
	Integration,
	/// A Deployment-owned operation controlled by a Tenant switch (ADR 0187).
	Preinstalled,
	Fixture,
}

impl ToolTier {
	/// Whether a built-in of this tier needs a Catalog Approval before use.
	pub fn needs_approval(self) -> bool {
		matches!(self, Self::Sandboxed | Self::Research | Self::Provider)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationLifecycle {
	pub poll: QualifiedRef,
	pub cancel: QualifiedRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
	pub registry_deployment: String,
	pub provider: String,
	pub operation: String,
	pub default_alias: String,
	pub tier: ToolTier,
	#[serde(default)]
	pub narrow: Narrowing,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub transport: Option<ToolConfig>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub lifecycle: Option<OperationLifecycle>,
}

pub fn core_provider(operation: &str) -> Option<&'static str> {
	Some(match operation {
		"workspace_read" | "workspace_observe" | "workspace_wait" | "workspace_message"
		| "workspace_search" => "core.workspace@1",
		// The Thread tools that replace the Workspace tools (#1008, ADR 0140).
		"thread_read" | "thread_observe" | "task_wait" | "task_outcome" | "thread_message"
		| "thread_search" => "core.threads@1",
		"human_request" | "connection_request" | "setting_request" => "core.human@1",
		"subnode_create"
		| "subnode_task"
		| "subnode_add_member"
		| "subnode_remove_member"
		| "delete_subnode"
		| "subnode_dissolve"
		| "subnode_message" => "core.subnodes@1",
		"task_create" | "task_delegate" | "agent_discover" | "task_assign" => "core.tasks@1",
		"skill_list" | "skill_load" | "skill_read" | "skill_asset_read" => "core.skills@1",
		"capability_search" | "capability_describe" | "capability_load" | "capability_unload" => {
			"core.exposure@1"
		}
		"file_search" | "file_read" | "apply_patch" | "attachment_copy" => "core.files@1",
		"deliverable_note" => "core.deliverables@1",
		"drive_publish" | "drive_publish_status" | "drive_search" | "drive_copy" => "core.drives@1",
		op if super::preinstalled::MemoryGroup::operation(op).is_some() => {
			super::preinstalled::MEMORY_PROVIDER
		}
		"memory_mutate"
		| "memory_recall"
		| "memory_reflect"
		| "memory_repl"
		| "memory_semantic_search" => "core.memory@1",
		"journal_search" | "journal_read" | "journal_query" => "core.journal@1",
		"document_read" | "document_create" | "document_poll" | "document_cancel" => {
			"core.documents@1"
		}
		"shell" | "shell_poll" | "shell_cancel" | "code_interpreter" | "python_poll"
		| "python_cancel" => "core.sandbox@1",
		"outbound_get" => "core.egress@1",
		super::preinstalled::WEB_REQUEST_OPERATION => super::preinstalled::WEB_REQUEST_PROVIDER,
		"file_share" => "core.sharing@1",
		"live_preview_start" | "live_preview_stop" => "core.preview@1",
		"file_save" | "file_remove" | "file_copy" => "core.scratch@1",
		"process_list" | "process_log" | "process_stop" => "core.processes@1",
		"mcp_stdio" => "core.mcp_stdio@1",
		crate::external_agent::TOOL => crate::external_agent::PROVIDER,
		// The Agent Browser's tools and its handover (ADR 0163).
		op if crate::browser::is_browser_tool(op) => crate::browser::PROVIDER,
		"duty_create" | "duty_list" | "duty_update" | "duty_delete" | "duty_notify"
		| "event_emit" | "event_cancel" => "core.duties@1",
		"collection_create" | "collection_rule_set" | "record_query" | "record_write" => {
			"core.collections@1"
		}
		op if crate::apps::APP_TOOLS.contains(&op) => "core.apps@1",
		op if super::conductor::TOOLS.contains(&op)
			|| super::conductor::LEGACY_TOOLS.contains(&op)
			|| super::conductor::TASK_PLAN_TOOLS.contains(&op)
			|| super::conductor::REQUEST_TOOLS.contains(&op)
			|| op == "queue_wave_read"
			|| op == super::conductor::BREAKER_RESUME
			|| super::conductor::DECISION_TOOLS.contains(&op) =>
		{
			"core.conductor@1"
		}
		op if super::configurator::TOOLS.contains(&op) => "core.configurator@1",
		"node_create" | "node_delete" => "core.nodes@1",
		_ => return None,
	})
}
/// Page reading, the one built-in that keeps the `research.` identifier it
/// was stored under (#987). Search, find, view, Brave and the fixture
/// provider are gone; their definition rows stay so that pinned Agent
/// versions still resolve, and they no longer bind.
pub const RESEARCH_PROVIDERS: &[(&str, &[&str], ToolTier)] =
	&[("research.page@1", &["fetch"], ToolTier::Research)];
/// The identity of page reading's contract.
pub const PAGE_READING_IDENTITY: &str = "research:fetch";
/// The version of page reading's built-in definitions since #987.
pub const PAGE_READING_VERSION: &str = "2.0.0";
/// The built-in definition a page reading Tool call approval names, so
/// Approval Rules, Run grants, observations and the dashboard treat it like a
/// Tenant's tool definition.
pub fn page_reading_target() -> crate::registry::EntityRef {
	crate::registry::EntityRef {
		id: "aidash.research.page.fetch".into(),
		version: PAGE_READING_VERSION.into(),
	}
}
pub fn research_operation(
	provider: &str,
	operation: &str,
) -> Option<(ResearchOperation, ToolTier)> {
	RESEARCH_PROVIDERS
		.iter()
		.find(|(name, operations, _)| *name == provider && operations.contains(&operation))
		.and_then(|(_, _, tier)| Some((ResearchOperation::parse(operation)?, *tier)))
}
/// The stable default Model alias of page reading.
pub fn research_alias(operation: ResearchOperation) -> &'static str {
	match operation {
		ResearchOperation::Fetch => "research_fetch",
	}
}
pub fn research_descriptor(node: &str, provider: &str, operation: &str) -> Result<ToolDescriptor> {
	let (research, tier) = research_operation(provider, operation)
		.ok_or_else(|| Error::Invalid("unknown research provider operation".into()))?;
	Ok(ToolDescriptor {
		registry_deployment: node.into(),
		provider: provider.into(),
		operation: operation.into(),
		default_alias: research_alias(research).into(),
		tier,
		narrow: Narrowing::default(),
		transport: None,
		lifecycle: None,
	})
}
/// Page reading is a read-only Preinstalled operation (ADR 0187).
pub fn research_contract(_operation: ResearchOperation) -> ToolContract {
	ToolContract {
		provider_owned: false,
		identity: ToolIdentity::Builtin(PAGE_READING_IDENTITY.into()),
		authorization: ToolAuthorization {
			flag: None,
			core: None,
			requirements: Vec::<AuthorizationRequirement>::new(),
		},
		behavior: ToolBehavior {
			connection_request: false,
			// Reading public pages leaves user resources unchanged.
			effect: ToolEffect::ReadOnly,
			fitting: None,
			continuation: Continuation::Ordinary,
			catch_up: false,
			media_pending: false,
			yields_model_media: false,
			tool_call_approval: false,
			read_only_operation: false,
			concurrency: Concurrency::Sequential,
			exposure_update: false,
			authority_change: false,
		},
		disclosure: DisclosureBoundary::External,
		// Page reading is a Research operation: never offered to a remote Run (ADR 0139).
		reach: ToolReach::Never,
	}
}
pub const DOCUMENT_TOOLS: &[&str] = &[
	"document_read",
	"document_create",
	"document_poll",
	"document_cancel",
];

/// The operation kind that owns this command's poll and cancellation records.
pub fn lifecycle_stem(operation: &str) -> &'static str {
	match operation {
		"shell" => "shell",
		"document_read" | "document_create" => "document",
		_ => "python",
	}
}

pub fn requires_runner(operation: &str) -> bool {
	crate::browser::is_browser_tool(operation)
		|| DOCUMENT_TOOLS.contains(&operation)
		|| matches!(
			operation,
			"shell"
				| "shell_poll"
				| "shell_cancel"
				| "code_interpreter"
				| "python_poll"
				| "python_cancel"
				| "live_preview_start"
				| "live_preview_stop"
				| "drive_publish"
				| "file_save"
				| "file_remove"
				| "file_copy"
				| "process_list"
				| "process_log"
				| "process_stop"
				| "mcp_stdio"
				| crate::external_agent::TOOL
		)
}
pub fn tier(operation: &str) -> Option<ToolTier> {
	core_provider(operation)?;
	if operation == super::preinstalled::WEB_REQUEST_OPERATION
		|| super::preinstalled::MemoryGroup::operation(operation).is_some()
	{
		return Some(ToolTier::Preinstalled);
	}
	Some(
		if crate::browser::is_browser_tool(operation)
			|| DOCUMENT_TOOLS.contains(&operation)
			|| matches!(
				operation,
				"shell"
					| "shell_poll" | "shell_cancel"
					| "code_interpreter"
					| "python_poll" | "python_cancel"
					| "outbound_get"
					| "apply_patch" | "file_share"
					| "live_preview_start"
					| "live_preview_stop"
					| "drive_publish"
					| "drive_publish_status"
					| "file_save" | "file_remove"
					| "file_copy" | "process_list"
					| "process_log" | "process_stop"
					| "mcp_stdio" | crate::external_agent::TOOL
			) {
			ToolTier::Sandboxed
		} else {
			ToolTier::Builtin
		},
	)
}
pub fn core_descriptor(node: &str, operation: &str) -> Result<ToolDescriptor> {
	let provider = core_provider(operation)
		.ok_or_else(|| Error::Invalid("unknown provider operation".into()))?;
	let companions = match operation {
		"shell" => Some(("shell_poll", "shell_cancel")),
		"code_interpreter" => Some(("python_poll", "python_cancel")),
		"document_read" | "document_create" => Some(("document_poll", "document_cancel")),
		_ => None,
	};
	Ok(ToolDescriptor {
		registry_deployment: node.into(),
		provider: provider.into(),
		operation: operation.into(),
		default_alias: operation.into(),
		tier: tier(operation).expect("declared core operation"),
		narrow: Narrowing::default(),
		transport: None,
		lifecycle: companions.map(|(poll, cancel)| OperationLifecycle {
			poll: QualifiedRef::builtin(node, poll),
			cancel: QualifiedRef::builtin(node, cancel),
		}),
	})
}

impl ToolDescriptor {
	pub fn validate(&self) -> Result<()> {
		crate::nodes::DeploymentId::parse(&self.registry_deployment)?;
		validate_alias(&self.default_alias)?;
		if self.provider.is_empty() || self.operation.is_empty() {
			return Err(Error::Invalid(
				"descriptor requires a versioned provider and operation".into(),
			));
		}
		self.narrow.intersect(&Narrowing::default())?;
		if let Some(lifecycle) = &self.lifecycle {
			lifecycle.poll.validate()?;
			lifecycle.cancel.validate()?;
			if lifecycle.poll == lifecycle.cancel
				|| lifecycle.poll.registry_deployment != self.registry_deployment
				|| lifecycle.cancel.registry_deployment != self.registry_deployment
			{
				return Err(Error::Invalid(
					"invalid operation lifecycle identities".into(),
				));
			}
		}
		Ok(())
	}
	/// Runtime provider admission additionally verifies deployment and source ownership.
	pub fn declared_contract(&self, identity: QualifiedRef) -> Result<ToolContract> {
		self.validate()?;
		if identity.registry_deployment != self.registry_deployment {
			return Err(Error::Invalid(
				"descriptor registering Node does not match its qualified identity".into(),
			));
		}
		let mut contract = if self.provider.starts_with("core.") {
			if core_provider(&self.operation) != Some(self.provider.as_str())
				|| tier(&self.operation) != Some(self.tier)
				|| (super::preinstalled::MemoryGroup::operation(&self.operation).is_some()
					&& self.default_alias != self.operation)
				|| self.transport.is_some()
			{
				return Err(Error::Invalid(
					"unknown or incompatible core provider operation".into(),
				));
			}
			let expected = core_descriptor(&self.registry_deployment, &self.operation)?;
			// Installation assigns new descriptor IDs. The resolver verifies the
			// referenced companions' provider and operation, rather than names.
			if self.lifecycle.is_some() != expected.lifecycle.is_some() {
				return Err(Error::Invalid(
					"lifecycle must come from its provider operation".into(),
				));
			}
			let mut contract =
				builtin_contract(&self.operation).expect("declared provider operation");
			if self.operation == "workspace_read"
				&& identity.id == "aidash.workspace_read"
				&& matches!(identity.version.as_str(), "1.0.0" | "1.0.1")
			{
				contract.behavior.yields_model_media = false;
			}
			// Availability is resolved by Bindings, independently of target-resource authority.
			contract.authorization.flag = None;
			contract.authorization.core = None;
			contract
		} else if let Some(tool) = super::provider_tools::declaration(&self.provider) {
			if self.tier != ToolTier::Provider
				|| self.operation != tool.alias
				|| self.transport.is_some()
				|| self.lifecycle.is_some()
				|| self.narrow != Narrowing::default()
			{
				return Err(Error::Invalid(
					"incompatible Provider tool descriptor".into(),
				));
			}
			let mut contract = research_contract(ResearchOperation::Fetch);
			contract.identity = ToolIdentity::Builtin(tool.id.into());
			contract.provider_owned = true;
			if !tool.is_read_only() {
				contract.behavior.effect = ToolEffect::Unsafe;
				contract.behavior.tool_call_approval = true;
			}
			contract
		} else if self.provider.starts_with("research.") {
			let (operation, tier) = research_operation(&self.provider, &self.operation)
				.ok_or_else(|| Error::Invalid("unknown research provider operation".into()))?;
			if tier != self.tier || self.transport.is_some() || self.lifecycle.is_some() {
				return Err(Error::Invalid(
					"incompatible research provider descriptor".into(),
				));
			}
			research_contract(operation)
		} else {
			if !matches!(self.tier, ToolTier::Integration | ToolTier::Preinstalled)
				|| self.lifecycle.is_some()
			{
				return Err(Error::Invalid(
					"integration descriptor cannot declare system tier or lifecycle".into(),
				));
			}
			let transport = self.transport.as_ref().ok_or_else(|| {
				Error::Invalid("integration requires transport configuration".into())
			})?;
			let compatible = match transport {
				ToolConfig::Http { .. } => {
					self.provider == "integration.http@1" && self.operation == "invoke"
				}
				ToolConfig::Mcp { .. } => {
					self.provider == "integration.mcp@1" && self.operation == "invoke"
				}
				ToolConfig::Agent { .. } => {
					self.tier == ToolTier::Integration
						&& self.provider == "integration.agent@1"
						&& self.operation == "invoke"
				}
				ToolConfig::Script { .. } => {
					self.tier == ToolTier::Integration
						&& self.provider == "integration.script@1"
						&& self.operation == "invoke"
				}
				ToolConfig::Native { .. } => false,
			};
			if !compatible {
				return Err(Error::Invalid(
					"unknown or incompatible integration provider".into(),
				));
			}
			let mut contract = ToolContract::registry(identity.local(), transport);
			if self.tier == ToolTier::Preinstalled && !matches!(transport, ToolConfig::Mcp { .. }) {
				contract.behavior.effect = ToolEffect::Unsafe;
				contract.behavior.tool_call_approval = true;
				contract.behavior.read_only_operation = false;
			}
			contract
		};
		validate_restrictions(&self.operation, &self.narrow)?;
		validate_concurrency(&contract, &self.narrow)?;
		contract.identity = ToolIdentity::Descriptor(identity);
		Ok(contract)
	}
}

/// Registry configuration may lower a provider's Concurrency safety, never raise it.
pub fn validate_concurrency(contract: &ToolContract, narrow: &Narrowing) -> Result<()> {
	if narrow
		.concurrency
		.is_some_and(|claim| claim > contract.behavior.concurrency)
	{
		return Err(Error::Invalid(
			"Tool configuration claims more concurrency safety than its provider".into(),
		));
	}
	Ok(())
}

/// Supported argument restrictions are provider declarations, not arbitrary JSON overlays.
pub fn validate_restrictions(operation: &str, narrow: &Narrowing) -> Result<()> {
	let (hosts, scopes, limits): (bool, &[&str], &[&str]) = match operation {
		"outbound_get" => (true, &[], &[]),
		"workspace_read" | "thread_read" => (false, &["kind", "id"], &["max_chars"]),
		"workspace_observe" | "thread_observe" => (false, &[], &["limit"]),
		op if super::preinstalled::MEMORY_LOOKUP.contains(&op) => (false, &["scope"], &[]),
		"file_search" => (false, &["scope"], &["limit"]),
		"file_read" => (false, &["file_id", "representation"], &["max_bytes"]),
		"file_share" => (
			false,
			&[
				"/recipient/node_id",
				"/recipient/agent_id",
				"/recipient/agent_version",
				"/recipient/thread_id",
			],
			&[],
		),
		"skill_read" => (false, &["skill_id", "path"], &["max_chars"]),
		_ => (false, &[], &[]),
	};
	if narrow.provider_tool.is_some()
		&& !super::provider_tools::TOOLS
			.iter()
			.any(|t| t.alias == operation)
		|| narrow.decision.is_some()
		|| !hosts && narrow.allowed_hosts.is_some()
		|| narrow
			.scope
			.keys()
			.any(|key| !scopes.contains(&key.as_str()))
		|| narrow
			.limits
			.keys()
			.any(|key| !limits.contains(&key.as_str()))
		|| narrow.allowed_hosts.as_ref().is_some_and(|hosts| {
			hosts
				.iter()
				.any(|host| host.is_empty() || host.contains('/') || host.contains(':'))
		}) {
		return Err(Error::Invalid(
			"provider does not support the submitted restriction".into(),
		));
	}
	narrow.intersect(&Narrowing::default())?;
	Ok(())
}

/// Never let a default reference disguise an explicit request at receiver admission.
pub fn remote_exclusion(
	origin: crate::registry::bindings::BindingOrigin,
	contract: &ToolContract,
) -> Result<Option<String>> {
	// Listable Reaches stay candidates; whether a call may run is decided per call.
	if contract.reach != ToolReach::Never {
		return Ok(None);
	}
	if origin == crate::registry::bindings::BindingOrigin::Default {
		Ok(Some(
			"provider contract is ineligible for remote execution".into(),
		))
	} else {
		Err(Error::Invalid(
			"explicit, required or support capability is unavailable remotely".into(),
		))
	}
}

/// Why a Run excludes a memory builtin: the Agent binds no memory provider,
/// so every call would be refused and no change of authority could lift it.
pub fn memory_exclusion(
	origin: crate::registry::bindings::BindingOrigin,
	operation: &str,
	memory_provider: bool,
) -> Result<Option<String>> {
	use crate::registry::bindings::{EXPLICIT_MEMORY_TOOLS, MEMORY_TOOLS};
	if memory_provider
		|| !(MEMORY_TOOLS.contains(&operation) || EXPLICIT_MEMORY_TOOLS.contains(&operation))
	{
		Ok(None)
	} else if origin == crate::registry::bindings::BindingOrigin::Default {
		Ok(Some("memory tools need a memory provider".into()))
	} else {
		Err(Error::Invalid(
			"memory tools require a memory provider".into(),
		))
	}
}

pub fn reserved_aliases() -> BTreeSet<&'static str> {
	crate::registry::bindings::REQUIRED_TOOLS
		.iter()
		.chain(crate::registry::bindings::DEFAULT_TOOLS)
		.chain(crate::registry::bindings::EXPOSURE_TOOLS)
		.chain(DOCUMENT_TOOLS)
		.chain(super::preinstalled::MEMORY_LOOKUP)
		.chain([&super::preinstalled::MEMORY_AMEND])
		.copied()
		.chain([
			crate::registry::bindings::SKILL_ASSET_READ,
			"shell",
			"shell_poll",
			"shell_cancel",
			"code_interpreter",
			"python_poll",
			"python_cancel",
			"outbound_get",
			super::preinstalled::WEB_REQUEST_OPERATION,
			"apply_patch",
			"file_share",
			"task_assign",
		])
		.collect()
}

#[cfg(test)]
mod tests;
