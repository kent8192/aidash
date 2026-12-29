//! Thin settings for existing native resource adapters. Execution availability
//! comes from exact Provider operations, not the adapter's convenience fields.
use super::{AgentConfig, bindings::*};
use crate::{Result, tool::providers::ToolDescriptor};
use sources::{NativeContext, NativeSource, OnUnavailable};

impl AgentConfig {
	pub fn required_model(&self) -> Result<&super::EntityRef> {
		self.model
			.as_ref()
			.ok_or_else(|| crate::Error::Invalid("task_model_required".into()))
	}
	/// The model a Run of the Agent `id@version` calls: none for Script Runner,
	/// and required for every other Agent.
	pub fn run_model(&self, id: &str, version: &str) -> Result<Option<&super::EntityRef>> {
		if self.model.is_none() && builtin_agents::runs_without_model(id, version) {
			return Ok(None);
		}
		self.required_model().map(Some)
	}
	pub fn definition(&self) -> AgentBindings {
		AgentBindings {
			model: self.model.clone(),
			reference_embedding: self.reference_embedding.clone(),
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
			memory: input
				.bindings
				.iter()
				.find(|b| b.kind == BindingKind::Memory)
				.map(|b| b.target.local()),
			sources: vec![],
			conversation_memory: false,
			semantic_memory: false,
			thread_context: false,
			thread_degrades: false,
			bindings: input.bindings,
			remove_default: input.remove_default,
			model: input.model,
			reference_embedding: input.reference_embedding,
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
			reference_attachments: vec![],
			knowledge_digest: None,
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
	/// Callers must use this view when invoking native source/resource adapters.
	/// Every source declaration and operation was admitted with this exact Run.
	pub fn from_snapshot(snapshot: &BindingSnapshot) -> Result<Self> {
		Self::context_settings(snapshot, false)
	}
	/// Automatic context excludes OnDemand providers before any private read.
	/// Keep the primary provider identity for its Home-issued bank binding;
	/// the memory owner separately decides whether that bank contributes.
	pub fn automatic_context(snapshot: &BindingSnapshot) -> Result<Self> {
		Self::context_settings(snapshot, true)
	}
	fn context_settings(snapshot: &BindingSnapshot, automatic: bool) -> Result<Self> {
		snapshot.validate()?;
		let definition = snapshot
			.definitions
			.iter()
			.find(|d| d.identity == snapshot.agent)
			.expect("validated Agent closure");
		let input: AgentBindings =
			AgentBindings::from_stored(definition.definition.config.clone())?;
		let mut result = Self::from_definition(input);
		if let Some(selection) = &snapshot.task_model {
			result.model = Some(selection.model.clone());
		}
		result.core_capabilities = Default::default();

		result.skills.clear();
		result.operations.clear();
		result.memory = None;
		result.sources.clear();
		let mut thread_policies = vec![];
		for binding in &snapshot.bindings {
			if binding.excluded_reason.is_some() {
				continue;
			}
			match binding.definition.kind.as_str() {
				"tool" => {
					let descriptor: ToolDescriptor =
						serde_json::from_value(binding.definition.config.clone())?;
					if descriptor.transport.is_none() {
						result.operation(&descriptor.operation);
					}
					result.tools.push(binding.identity.local());
				}
				"skill" => result.skills.push(binding.identity.local()),
				"memory" | "source" => {
					let on_demand = automatic
						&& binding
							.definition
							.config
							.get("context_source")
							.and_then(|config| {
								serde_json::from_value::<crate::context::source::SourceDeclaration>(
									config.clone(),
								)
								.ok()
							})
							.is_some_and(|source| {
								matches!(source.pin, crate::context::source::PinPolicy::OnDemand)
							});
					if binding.definition.config.get("schema_version").is_none() {
						if memory_provider(&binding.definition.kind, &binding.definition.config) {
							if result.memory.replace(binding.identity.local()).is_some() {
								return Err(crate::Error::Invalid(
									"Agent requires one primary memory provider".into(),
								));
							}
							if binding.identity.id != super::bindings::memory_defaults::MEMORY_ID {
								result.conversation_memory |= !on_demand;
								result.semantic_memory |= !on_demand;
							}
						} else if !on_demand {
							result.sources.push(binding.identity.local());
							if automatic {
								result.semantic_memory = true;
							}
						}
						continue;
					}
					let context: NativeContext =
						serde_json::from_value(binding.definition.config.clone())?;
					if on_demand {
						continue;
					}
					match context.source {
						NativeSource::WorkspaceObservation {} => {}
						NativeSource::ConversationMemory {} => result.conversation_memory = true,
						NativeSource::SemanticMemory {} => result.semantic_memory = true,
						NativeSource::WorkspaceRetrieval { on_unavailable } => {
							result.thread_context = true;
							thread_policies.push(on_unavailable);
						}
						NativeSource::PrivateReferences { digest } => {
							result.knowledge_digest = Some(digest)
						}
						NativeSource::ReferenceAttachments { references } => {
							result.reference_attachments.extend(references)
						}
						NativeSource::SkillAttachments { attachments } => {
							result.core_capabilities.skills = true;
							result.skill_attachments.extend(attachments)
						}
						NativeSource::SkillRoots { roots } => {
							result.core_capabilities.skills = true;
							result.skill_roots.extend(roots)
						}
					}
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
		// The thread slot degrades only when every source feeding it opted in.
		// Semantic memory without a native provider also reads the Thread
		// index and cannot opt in, so it keeps the slot fail-closed (ADR 0059).
		result.thread_degrades = !thread_policies.is_empty()
			&& thread_policies
				.iter()
				.all(|policy| *policy == OnUnavailable::Degrade)
			&& !(result.semantic_memory
				&& result
					.memory
					.as_ref()
					.is_none_or(|memory| memory.id == super::bindings::memory_defaults::MEMORY_ID));
		crate::capabilities::references::validate_config(&result)?;
		crate::capabilities::skills::validate_config(&result)?;
		Ok(result)
	}
	fn operation(&mut self, name: &str) {
		let name = crate::tool::thread_tools::current(name);
		self.operations.insert(name.to_owned());
		match name {
			"file_search" | "file_read" | "document_read" | "document_create" | "document_poll"
			| "document_cancel" => self.core_capabilities.files = true,
			"shell" | "shell_poll" | "shell_cancel" => self.core_capabilities.shell = true,
			"code_interpreter" | "python_poll" | "python_cancel" => {
				self.core_capabilities.python = true
			}
			"apply_patch" => self.core_capabilities.patch = true,
			"file_share" => self.core_capabilities.sharing = true,
			"outbound_get" => self.core_capabilities.outbound = true,
			crate::external_agent::TOOL => self.core_capabilities.external_agent = true,
			_ => {}
		}
	}
	pub fn needs_context_authority(&self) -> bool {
		// Mounted files need area authority. Memory, thread and private Source
		// reads retain their own resource authority without requiring a local area.
		self.core_capabilities.enabled()
	}
	/// The resolved Exposure policy; retired or omitted policies fail.
	pub fn exposure_policy(&self) -> Result<crate::exposure::ExposurePolicy> {
		crate::registry::execution_exposure(self.exposure).map_err(crate::Error::ExposureRetired)
	}
	pub fn permits_builtin(&self, name: &str) -> bool {
		self.exposure_policy().is_ok_and(|policy| {
			policy.required_tools().contains(&name)
				|| policy.default_tools().contains(&name)
					&& !self.remove_default.iter().any(|n| n == name)
		})
	}
}

impl BindingSnapshot {
	pub fn operation(&self, name: &str) -> Result<&ResolvedBinding> {
		self.bindings
			.iter()
			.find(|binding| {
				binding.excluded_reason.is_none()
					&& binding.definition.kind == "tool"
					&& serde_json::from_value::<ToolDescriptor>(binding.definition.config.clone())
						// A Thread tool or the Workspace tool it replaces (#1008).
						.is_ok_and(|descriptor| {
							crate::tool::thread_tools::is(&descriptor.operation, name)
						})
			})
			.ok_or_else(|| crate::Error::Invalid(format!("Run has no bound operation: {name}")))
	}
}
