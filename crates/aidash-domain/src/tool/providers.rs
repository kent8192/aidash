//! Descriptors pin a provider, its restrictions and lifecycle companions.
use super::{
	BuiltinTool, Settles, ToolConfig, ToolContract, ToolEffect, ToolIdentity, builtin_contract,
};
use crate::{
	Error, Result,
	registry::bindings::{Narrowing, QualifiedRef, validate_alias},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
	Builtin,
	Sandboxed,
	Provider,
	Integration,
	Preinstalled,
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
	use BuiltinTool::*;
	Some(match BuiltinTool::parse(operation)? {
		JournalRead | JournalSearch | JournalQuery => "core.journal@1",
		CapabilitySearch | CapabilityDescribe | CapabilityLoad => "core.exposure@1",
		SkillAssetRead => "core.skills@1",
		MessagePost | MessageRead | MessageSearch => "core.messages@1",
		PeerWait | ParticipantList | TaskWait | WorkClaim | WorkClaimRenew | WorkClaimRelease
		| HelpRequest | AgentDiscover | SpecialistCreate | Retire | ArtifactPublish
		| CandidateSubmit | GoalPropose => "core.tasks@1",
		HumanRequest | ConnectionRequest => "core.human@1",
		MemoryLookup => "core.memory@1",
		PluginCheck => "core.plugins@1",
		DutyCreate | DutyUpdate | DutyList => "core.duties@1",
		CollectionCreate | CollectionRuleSet | RecordQuery | RecordWrite => "core.collections@1",
		FileRead | FileSearch | FileImport => "core.files@1",
		RecoveryDetails | FileSave | FileRemove | FileCopy => "core.scratch@1",
		ApplyPatch => "core.files@1",
		DocumentRead | DocumentCreate | DocumentPoll | DocumentCancel => "core.documents@1",
		Shell | ShellPoll | ShellCancel | CodeInterpreter | PythonPoll | PythonCancel => {
			"core.sandbox@1"
		}
		ProcessList | ProcessLog | ProcessStop => "core.processes@1",
		LivePreviewStart | LivePreviewStop => "core.preview@1",
		McpStdio => "core.mcp_stdio@1",
		BrowserNavigate
		| BrowserNavigateBack
		| BrowserSnapshot
		| BrowserClick
		| BrowserType
		| BrowserFillForm
		| BrowserPressKey
		| BrowserSelectOption
		| BrowserHover
		| BrowserDrag
		| BrowserFileUpload
		| BrowserHandleDialog
		| BrowserWaitFor
		| BrowserTabs
		| BrowserTakeScreenshot
		| BrowserClose
		| BrowserHandover => crate::browser::PROVIDER,
		OutboundGet => "core.egress@1",
		ResearchFetch => "core.research@1",
		WebRequest => "core.web_request@1",
	})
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
				| "file_import"
				| "file_save"
				| "file_remove"
				| "file_copy"
				| "process_list"
				| "process_log"
				| "process_stop"
				| "mcp_stdio"
		)
}
pub fn tier(operation: &str) -> Option<ToolTier> {
	let tool = BuiltinTool::parse(operation)?;
	Some(if tool.preinstalled() {
		ToolTier::Preinstalled
	} else if requires_runner(operation) {
		ToolTier::Sandboxed
	} else {
		ToolTier::Builtin
	})
}
pub fn core_descriptor(operation: &str) -> Result<ToolDescriptor> {
	let provider = core_provider(operation)
		.ok_or_else(|| Error::Invalid("unknown provider operation".into()))?;
	let companions = match operation {
		"shell" => Some(("shell_poll", "shell_cancel")),
		"code_interpreter" => Some(("python_poll", "python_cancel")),
		"document_read" | "document_create" => Some(("document_poll", "document_cancel")),
		_ => None,
	};
	Ok(ToolDescriptor {
		provider: provider.into(),
		operation: operation.into(),
		default_alias: operation.into(),
		tier: tier(operation).expect("declared core operation"),
		narrow: Narrowing::default(),
		transport: None,
		lifecycle: companions.map(|(poll, cancel)| OperationLifecycle {
			poll: QualifiedRef::builtin(poll),
			cancel: QualifiedRef::builtin(cancel),
		}),
	})
}

impl ToolDescriptor {
	pub fn validate(&self) -> Result<()> {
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
			if lifecycle.poll == lifecycle.cancel {
				return Err(Error::Invalid(
					"invalid operation lifecycle identities".into(),
				));
			}
		}
		Ok(())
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
		"memory_lookup" => (false, &[], &["limit"]),
		"file_search" => (false, &["scope"], &["limit"]),
		"file_read" => (false, &["file_id", "representation"], &["max_bytes"]),
		_ => (false, &[], &[]),
	};
	if narrow.provider_tool.is_some()
		&& !super::provider_tools::TOOLS
			.iter()
			.any(|t| t.alias == operation)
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

pub fn reserved_aliases() -> BTreeSet<&'static str> {
	BuiltinTool::ALL.iter().map(|tool| tool.name()).collect()
}

impl ToolDescriptor {
	/// A stored descriptor carries no observation of a live MCP server.
	pub fn declared_contract(&self, identity: QualifiedRef) -> Result<ToolContract> {
		self.contract_for(identity, None)
	}

	pub fn contract_for(
		&self,
		identity: QualifiedRef,
		listed: Option<&crate::agent_plugin::ListedTool>,
	) -> Result<ToolContract> {
		self.validate()?;
		identity.validate()?;
		let incompatible =
			|| Error::Invalid("incompatible tool provider, operation or lifecycle".into());
		let mut contract = if self.provider.starts_with("core.") {
			let expected = core_descriptor(&self.operation)?;
			if expected.provider != self.provider
				|| self.tier != expected.tier
				|| self.transport.is_some()
				|| self.lifecycle.is_some() != expected.lifecycle.is_some()
				|| (self.operation == "memory_lookup" && self.default_alias != self.operation)
			{
				return Err(incompatible());
			}
			builtin_contract(&self.operation).ok_or_else(incompatible)?
		} else if let Some(tool) = super::provider_tools::declaration(&self.provider) {
			if self.tier != ToolTier::Provider
				|| self.operation != tool.alias
				|| self.transport.is_some()
				|| self.lifecycle.is_some()
				|| self.narrow != Narrowing::default()
			{
				return Err(incompatible());
			}
			let effect = if tool.is_read_only() {
				ToolEffect::ReadOnly
			} else {
				ToolEffect::Unsafe(Settles::Receipt)
			};
			let mut contract =
				ToolContract::outside(ToolIdentity::Descriptor(identity.clone()), effect);
			contract.provider_owned = true;
			contract
		} else {
			let transport = self.transport.as_ref().ok_or_else(incompatible)?;
			transport.validate()?;
			let provider = match transport {
				ToolConfig::Http { .. } => "integration.http@1",
				ToolConfig::Mcp { .. } => "integration.mcp@1",
				ToolConfig::Script(_) => "integration.script@1",
			};
			if self.provider != provider
				|| self.tier != ToolTier::Integration
				|| self.operation != "invoke"
				|| self.lifecycle.is_some()
			{
				return Err(incompatible());
			}
			let mut contract = ToolContract::outside(
				ToolIdentity::Descriptor(identity.clone()),
				transport.effect(listed),
			);
			if let ToolConfig::Script(script) = transport {
				contract.external = script.is_external();
			}
			contract
		};
		validate_restrictions(&self.operation, &self.narrow)?;
		validate_concurrency(&contract, &self.narrow)?;
		contract.behavior.concurrency = contract
			.behavior
			.concurrency
			.narrowed(self.narrow.concurrency);
		contract.identity = ToolIdentity::Descriptor(identity);
		Ok(contract)
	}
}

#[cfg(test)]
mod tests;
