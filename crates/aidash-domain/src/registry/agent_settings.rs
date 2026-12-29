//! Thin settings for existing native resource adapters. Execution availability
//! comes from exact Provider operations, not the adapter's convenience fields.
use super::{AgentConfig, bindings::*};
use crate::{
	Result,
	tool::providers::{ToolDescriptor, core_provider},
};

impl AgentConfig {
	pub fn required_model(&self) -> Result<&super::EntityRef> {
		self.model
			.as_ref()
			.ok_or_else(|| crate::Error::Invalid("the Agent requires a model".into()))
	}
	pub fn definition(&self) -> AgentBindings {
		AgentBindings {
			model: self.model.clone(),
			instructions: self.instructions.clone(),
			bindings: self.bindings.clone(),
			remove_default: self.remove_default.clone(),
			exposure: self.exposure,
			projection_version: self.projection_version,
			harness_contract: self.harness_contract,
			prompt_cache: self.prompt_cache,
			prompt_cache_ttl: self.prompt_cache_ttl,
			agent_plugins: self.agent_plugins.clone(),
			agent_plugin_settings: self.agent_plugin_settings.clone(),
		}
	}
	pub fn from_definition(input: AgentBindings) -> Self {
		let policy = crate::exposure::ExposurePolicy::latest();
		let mut result = Self {
			bindings: input.bindings,
			remove_default: input.remove_default,
			model: input.model,
			instructions: input.instructions,
			exposure: input.exposure,
			projection_version: input.projection_version,
			harness_contract: input.harness_contract,
			prompt_cache: input.prompt_cache,
			prompt_cache_ttl: input.prompt_cache_ttl,
			agent_plugins: input.agent_plugins,
			agent_plugin_settings: input.agent_plugin_settings,
			core_capabilities: Default::default(),
			skill_attachments: vec![],
			skill_roots: vec![],
			tools: vec![],
			operations: Default::default(),
			skills: vec![],
		};
		for name in policy
			.required_tools()
			.into_iter()
			.chain(policy.default_tools())
		{
			if !result.remove_default.iter().any(|removed| removed == name) {
				result.operation(name);
			}
		}
		result.skills = result
			.bindings
			.iter()
			.filter(|b| b.kind == BindingKind::Skill)
			.map(|b| b.target.local())
			.collect();
		result
	}
	/// Project the operations and Skills of this Run from its validated snapshot.
	pub fn from_snapshot(snapshot: &BindingSnapshot) -> Result<Self> {
		snapshot.validate()?;
		let definition = snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
			.expect("validated Agent closure");
		let input: AgentBindings =
			AgentBindings::from_stored(definition.definition.config.clone())?;
		let mut result = Self::from_definition(input);
		result.core_capabilities = Default::default();

		result.skills.clear();
		result.operations.clear();
		for binding in &snapshot.bindings {
			if binding.excluded_reason.is_some() {
				continue;
			}
			match binding.definition.kind.as_str() {
				"tool" => {
					let descriptor: ToolDescriptor =
						serde_json::from_value(binding.definition.config.clone())?;
					if descriptor.transport.is_none()
						&& core_provider(&descriptor.operation)
							== Some(descriptor.provider.as_str())
					{
						result.operation(&descriptor.operation);
					}
					result.tools.push(binding.identity.local());
				}
				"skill" => {
					result.skills.push(binding.identity.local());
					result.core_capabilities.skills = true;
				}
				_ => {}
			}
		}
		for plugin in &snapshot.agent_plugins {
			result.core_capabilities.skills |= !plugin.skills.is_empty();
			result
				.skill_attachments
				.extend(plugin.skills.iter().cloned());
		}
		crate::capabilities::skills::validate_config(&result)?;
		Ok(result)
	}
	fn operation(&mut self, name: &str) {
		use crate::tool::{CorePermission, builtin_contract};
		self.operations.insert(name.to_owned());
		match builtin_contract(name).and_then(|contract| contract.core) {
			Some(CorePermission::Files) => self.core_capabilities.files = true,
			Some(CorePermission::Shell) => self.core_capabilities.shell = true,
			Some(CorePermission::Python) => self.core_capabilities.python = true,
			Some(CorePermission::Patch) => self.core_capabilities.patch = true,
			Some(CorePermission::Outbound) => self.core_capabilities.outbound = true,
			// The default asset reader gives no access until Skills are attached.
			Some(CorePermission::Skills) | None => {}
		}
	}
	/// The resolved Exposure policy; retired or omitted policies fail.
	pub fn exposure_policy(&self) -> Result<crate::exposure::ExposurePolicy> {
		crate::registry::execution_exposure(self.exposure).map_err(crate::Error::ExposureRetired)
	}
	pub fn permits_builtin(&self, name: &str) -> bool {
		self.exposure_policy().is_ok() && self.operations.contains(name)
	}
}

impl BindingSnapshot {
	/// Resolve a builtin by its provider and operation, regardless of its local alias.
	pub fn operation(&self, name: &str) -> Result<&ResolvedBinding> {
		self.bindings
			.iter()
			.find(|binding| {
				binding.excluded_reason.is_none()
					&& binding.definition.kind == "tool"
					&& serde_json::from_value::<ToolDescriptor>(binding.definition.config.clone())
						.is_ok_and(|descriptor| {
							descriptor.operation == name
								&& descriptor.transport.is_none()
								&& core_provider(name) == Some(descriptor.provider.as_str())
						})
			})
			.ok_or_else(|| crate::Error::Invalid(format!("Run has no bound operation: {name}")))
	}
}
