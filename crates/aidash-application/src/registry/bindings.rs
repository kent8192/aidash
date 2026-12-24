//! Resolve a complete capability closure before Run activation, never a partial tool set.
use crate::{
	Error, Result,
	ports::bindings::{BindingCatalog, ProviderCatalog},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	agent_plugin::{AgentPluginRef, PinnedAgentPlugin},
	registry::{Entry, bindings::*},
	tool::providers::{
		ToolDescriptor, remote_exclusion, reserved_aliases, validate_concurrency,
		validate_restrictions,
	},
};
use std::collections::{BTreeMap, BTreeSet};
pub mod catalog;
pub mod private;

/// Pins the Skills of each plugin copy the Agent takes in. A copy that is missing, or that no
/// longer matches what the definition recorded, refuses the Run; nothing is refetched.
async fn pin_agent_plugins(
	catalog: &mut dyn BindingCatalog,
	config: &AgentBindings,
	remote: bool,
) -> Result<Vec<PinnedAgentPlugin>> {
	// #554 has personal-auth proxies ready; remote plugin content, hooks and stdio still require a separate admission contract.
	if remote && !config.agent_plugins.is_empty() {
		return Err(Error::Invalid(
			"Agent Plugins are unavailable remotely".into(),
		));
	}
	let mut pinned = Vec::with_capacity(config.agent_plugins.len());
	for reference in &config.agent_plugins {
		let stored = catalog
			.agent_plugin(&reference.digest)
			.await?
			.ok_or_else(|| Error::Invalid(format!("AGENT_PLUGIN_MISSING: {}", reference.name)))?;
		if stored.plugin.digest != reference.digest
			|| AgentPluginRef::of(&stored.plugin, &stored.source) != *reference
		{
			return Err(Error::Conflict(format!(
				"AGENT_PLUGIN_CHANGED: {}",
				reference.name
			)));
		}
		pinned.push(PinnedAgentPlugin {
			digest: reference.digest.clone(),
			skills: stored
				.plugin
				.skills
				.iter()
				.map(|skill| skill.attachment(&reference.digest, &stored.source))
				.collect(),
		});
	}
	Ok(pinned)
}

/// Resolve explicit Decider hooks before committing the immutable normalized graph.
/// Metadata is rebuilt from catalog documents, never accepted from the caller.
pub async fn normalize_agent(
	catalog: &mut dyn BindingCatalog,
	entry: &mut Entry,
	node: &str,
) -> Result<()> {
	if entry.kind != "agent" {
		return Ok(entry.normalize_agent(node)?);
	}
	let config: AgentBindings = serde_json::from_value(entry.config.clone())
		.map_err(|error| Error::Invalid(format!("invalid Agent config: {error}")))?;
	let mut hooks = BTreeSet::new();
	for binding in config
		.bindings
		.iter()
		.filter(|binding| binding.kind == BindingKind::Decider)
	{
		if binding.target.registry_deployment != node {
			return Err(Error::Invalid(
				"Decider requires an execution-node Binding".into(),
			));
		}
		let definition = catalog.definition(&binding.target).await?;
		if definition.kind != "decider"
			|| definition.id != binding.target.id
			|| definition.version != binding.target.version
		{
			return Err(Error::Invalid(
				"Decider Binding requires its exact definition".into(),
			));
		}
		let decider: aidash_domain::decision::DeciderConfig =
			serde_json::from_value(definition.config)?;
		decider.validate()?;
		if !hooks.insert(decider.hook) {
			return Err(Error::Invalid(
				"an Agent must bind at most one Decider per hook".into(),
			));
		}
	}
	if entry.binding_normalization.is_some() {
		entry.normalized_bindings(node)?;
	} else {
		entry.normalize_agent(node)?;
	}
	Ok(())
}

struct Pending {
	normalized: NormalizedBinding,
	ancestry: BTreeSet<QualifiedRef>,
	lifecycle: Option<(String, String)>,
}
pub async fn resolve(
	catalog: &mut dyn BindingCatalog,
	providers: &dyn ProviderCatalog,
	agent: QualifiedRef,
	agent_definition: &Entry,
	remote: bool,
) -> Result<BindingSnapshot> {
	resolve_with_model(catalog, providers, agent, agent_definition, remote, None).await
}
pub async fn resolve_with_model(
	catalog: &mut dyn BindingCatalog,
	providers: &dyn ProviderCatalog,
	agent: QualifiedRef,
	agent_definition: &Entry,
	remote: bool,
	task_model: Option<&aidash_domain::TaskModel>,
) -> Result<BindingSnapshot> {
	if agent_definition.id != agent.id
		|| agent_definition.version != agent.version
		|| agent_definition.kind != "agent"
	{
		return Err(Error::Invalid(
			"Agent admission received a different definition".into(),
		));
	}
	let config: AgentBindings = serde_json::from_value(agent_definition.config.clone())?;
	let agent_plugins = pin_agent_plugins(catalog, &config, remote).await?;
	if let Some(installation) = &agent_definition.installation {
		catalog.installation(installation).await?;
	}
	let agent_definition_original_normalization = agent_definition.binding_normalization.clone();
	let stored_agent_definition = agent_definition.clone();
	let mut agent_definition = agent_definition.clone();
	normalize_agent(catalog, &mut agent_definition, &agent.registry_deployment).await?;
	if agent_definition.binding_normalization != agent_definition_original_normalization {
		// Unnormalized drafts are allowed; persisted metadata must remain immutable.
		if agent_definition_original_normalization.is_some() {
			return Err(Error::Invalid(
				"Agent normalization differs from its exact Decider definitions".into(),
			));
		}
	}
	let conductor = agent.id == super::system::conductor::ID;
	let mut normalized = agent_definition.normalized_bindings(&agent.registry_deployment)?;
	if conductor {
		normalized.retain(|item| item.binding.kind != BindingKind::Memory);
	}
	let mut definitions = BTreeMap::new();
	for binding in builtin_skills::bindings(&config, &agent.registry_deployment) {
		let target = &binding.binding.target;
		match catalog.definition(target).await {
			Ok(entry) => {
				definitions.insert(target.clone(), entry);
				normalized.push(binding);
			}
			Err(crate::Error::NotFound(_)) => {}
			Err(error) => return Err(error),
		}
	}
	// New defaults follow provider installation without rewriting saved Agents.
	for binding in config.internal_memory_defaults(&agent) {
		let target = &binding.binding.target;
		let entry = match catalog.definition(target).await {
			Ok(entry) => entry,
			Err(Error::NotFound(_)) => continue,
			Err(error) => return Err(error),
		};
		let descriptor = serde_json::from_value(entry.config.clone())?;
		match providers.implementation(&descriptor) {
			Err(Error::Invalid(reason)) if reason.starts_with("PROVIDER_UNAVAILABLE:") => continue,
			result => {
				result?;
			}
		}
		definitions.insert(target.clone(), entry);
		normalized.push(binding);
	}
	let overrides = NormalizedBinding::member_overrides(&normalized);
	let mut pending: Vec<_> = normalized
		.into_iter()
		.map(|normalized| Pending {
			normalized,
			ancestry: BTreeSet::new(),
			lifecycle: None,
		})
		.collect();
	// Pin the stored entry, not the normalized copy: the receiving Node
	// compares this digest with its own Registry row.
	definitions.insert(agent.clone(), stored_agent_definition);
	let mut resolved: BTreeMap<QualifiedRef, ResolvedBinding> = BTreeMap::new();
	let mut aliases = BTreeSet::new();
	let mut source_skill_support = agent_plugins.iter().any(|plugin| !plugin.skills.is_empty());
	let mut decision_hooks = BTreeSet::new();
	let task_model = task_model.filter(|_| config.model.is_none());
	if let Some(selection) = task_model {
		selection.validate()?;
	}
	let model_ref = config
		.model
		.as_ref()
		.or_else(|| task_model.map(|m| &m.model));
	if let Some(reference) = model_ref {
		let qualified = QualifiedRef {
			registry_deployment: agent.registry_deployment.clone(),
			id: reference.id.clone(),
			version: reference.version.clone(),
		};
		let entry = catalog.definition(&qualified).await?;
		if entry.kind != "model" {
			return Err(Error::Invalid(format!(
				"{} must reference a model",
				reference.id
			)));
		}
		if let Some(installation) = &entry.installation {
			catalog.installation(installation).await?;
		}
		if definitions.insert(qualified, entry).is_some() {
			return Err(Error::Invalid(
				"Agent model collides with its own identity".into(),
			));
		}
	}
	// Only a memory provider makes the memory builtins callable; a native
	// memory source alone feeds automatic context (#617).
	let mut memory_provider = false;
	for Pending { normalized, .. } in &pending {
		let kind = normalized.binding.kind;
		if kind != BindingKind::Memory
			&& !(remote && !config.exposure_policy().is_deferred() && kind == BindingKind::Source)
		{
			continue;
		}
		let target = &normalized.binding.target;
		let entry = match definitions.get(target) {
			Some(entry) => entry.clone(),
			None => {
				let entry = if let Some(builtin) =
					aidash_domain::registry::bindings::memory_defaults::definition(
						&target.id,
						&target.version,
					)? {
					builtin
				} else {
					catalog.definition(target).await?
				};
				definitions.insert(target.clone(), entry.clone());
				entry
			}
		};
		if kind == BindingKind::Memory {
			let provider =
				aidash_domain::registry::bindings::memory_provider(&entry.kind, &entry.config);
			if provider
				&& (target.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
					|| target.version
						!= aidash_domain::registry::bindings::memory_defaults::VERSION)
			{
				return Err(Error::Invalid(
					"non-built-in memory provider bindings are retired".into(),
				));
			}
			memory_provider |= provider;
		} else {
			source_skill_support |= sources::validate_definition(&entry)?
				.is_some_and(|source| source.requires_skill_support());
		}
	}
	let remote_without_mounted_skills = remote
		&& !source_skill_support
		&& !pending.iter().any(|item| {
			let binding = &item.normalized.binding;
			binding.kind == BindingKind::Skill
				&& builtin_skills::contains(&binding.target.id, &binding.target.version)
		});
	if !memory_provider && !conductor {
		pending.push(Pending {
			normalized: aidash_domain::registry::bindings::memory_defaults::binding(
				&agent.registry_deployment,
			),
			ancestry: BTreeSet::new(),
			lifecycle: None,
		});
	}
	while let Some(Pending {
		normalized,
		mut ancestry,
		lifecycle,
	}) = pending.pop()
	{
		let Binding {
			kind,
			target,
			alias,
			narrow,
			members,
			exposure: _,
		} = normalized.binding;
		let origin = normalized.origin;
		// External services are made available to a Scratch Space, not bound
		// by an Agent (#738). A registered version that still carries such a
		// Binding resolves without it: its definition is not loaded, approved
		// or pinned, and the Run gains nothing from it.
		if kind == BindingKind::ExternalService {
			continue;
		}
		target.validate()?;
		use aidash_domain::registry::bindings::builtin_agents::{optional_page, optional_tool};
		if remote && optional_page(&agent, &target) {
			// The local page reader does not accept federated Runs.
			continue;
		}
		let optional = optional_tool(&agent, &target);
		let entry = if let Some(entry) = definitions.get(&target) {
			entry.clone()
		} else {
			match catalog.definition(&target).await {
				Err(Error::NotFound(_)) if optional => continue,
				result => result?,
			}
		};
		if entry.id != target.id || entry.version != target.version {
			return Err(Error::Invalid(
				"qualified definition lookup returned a different identity".into(),
			));
		}
		// These release-owned Agents also run without the corresponding provider.
		if optional {
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone())?;
			match providers.implementation(&descriptor) {
				Err(Error::Invalid(message)) if message.starts_with("PROVIDER_UNAVAILABLE:") => {
					continue;
				}
				result => {
					result?;
				}
			}
		}
		if let Some(projection) = &entry.installation {
			catalog.installation(projection).await?;
		}
		definitions.insert(target.clone(), entry.clone());
		if definitions.len() > MAX_BINDINGS || resolved.len() >= MAX_BINDINGS {
			return Err(Error::Invalid(
				"Binding dependency closure exceeds 128 definitions".into(),
			));
		}
		if kind == BindingKind::Bundle {
			if entry.kind != "bundle" || !ancestry.insert(target.clone()) {
				return Err(Error::Invalid(
					"invalid or recursive bundle expansion".into(),
				));
			}
			let bundle: BundleConfig = serde_json::from_value(entry.config.clone())?;
			bundle.validate()?;
			if members
				.iter()
				.any(|id| !bundle.members.iter().any(|member| &member.id == id))
			{
				return Err(Error::Invalid(
					"bundle member selection names an undeclared operation".into(),
				));
			}
			for member in bundle
				.members
				.into_iter()
				.filter(|r| members.is_empty() || members.contains(&r.id))
				.map(|r| current_skill_tool(&agent.registry_deployment, r))
			{
				let definition = catalog.definition(&member).await?;
				let member_kind = match definition.kind.as_str() {
					"tool" => BindingKind::Tool,
					"bundle" => BindingKind::Bundle,
					_ => {
						return Err(Error::Invalid(
							"bundle members must be Tools or bundles".into(),
						));
					}
				};
				if member_kind == BindingKind::Tool && overrides.contains(&member) {
					// The Agent's own exposure Binding for this member takes precedence.
					continue;
				}
				definitions.insert(member.clone(), definition);
				pending.push(Pending {
					normalized: NormalizedBinding {
						binding: Binding {
							kind: member_kind,
							target: member,
							alias: None,
							narrow: narrow.clone(),
							members: vec![],
							exposure: None,
						},
						origin,
					},
					ancestry: ancestry.clone(),
					lifecycle: None,
				});
			}
			continue;
		}
		let mut provider_contract_digest = None;
		let mut provider_implementation = None;
		let mut excluded_reason = None;
		let mut effective_alias = alias;
		let mut effective_narrow = narrow;
		if kind == BindingKind::Tool {
			if entry.kind != "tool" {
				return Err(Error::Invalid(
					"Tool Binding requires a Tool descriptor".into(),
				));
			}
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone())?;
			if descriptor.operation == "setting_request"
				&& descriptor.provider == "core.human@1"
				&& !aidash_domain::setting_requests::is_tenant_configurator(&agent.id)
			{
				return Err(Error::Invalid(
					"Only the Tenant Configurator may bind setting_request.".into(),
				));
			}
			config.exposure_policy().admit_tool(&descriptor)?;
			let mut contract = providers.contract(&descriptor, &target)?;
			if optional && remote && contract.reach == aidash_domain::tool::ToolReach::Never {
				definitions.remove(&target);
				continue;
			}
			if remote_without_mounted_skills
				&& origin == BindingOrigin::Default
				&& let Some(previous) = contract.legacy_skill_reach()
			{
				contract = previous;
			}
			validate_restrictions(&descriptor.operation, &effective_narrow)?;
			effective_narrow = descriptor.narrow.intersect(&effective_narrow)?;
			aidash_domain::tool::conductor::restrict_memory(
				&agent.id,
				&descriptor.operation,
				&mut effective_narrow,
			)?;
			validate_concurrency(&contract, &effective_narrow)?;
			if let Some(tool) =
				aidash_domain::tool::provider_tools::declaration(&descriptor.provider)
			{
				let parameters = effective_narrow.provider_tool.as_ref().ok_or_else(|| {
					Error::from(tool.parameter_error(
						"missing provider_tool object with max_tool_calls and parameters",
					))
				})?;
				tool.validate(parameters)?;
				if let Some(reference) = model_ref {
					let model = definitions
						.values()
						.find(|entry| {
							entry.kind == "model"
								&& entry.id == reference.id
								&& entry.version == reference.version
						})
						.ok_or_else(|| Error::Invalid("missing Agent model".into()))?;
					let model: aidash_domain::model::ModelConfig =
						aidash_domain::model::ModelConfig::from_stored(model.config.clone())?;
					tool.eligible(&model)?;
				}
				// Mutable Tenant/delegation policy is reloaded at each send, never pinned here.
			}
			if let Some((provider, operation)) = &lifecycle
				&& (descriptor.provider != *provider
					|| descriptor.operation != *operation
					|| descriptor.lifecycle.is_some())
			{
				return Err(Error::Invalid(
					"lifecycle companion does not match its admitted provider operation".into(),
				));
			}
			let name = effective_alias.get_or_insert_with(|| descriptor.default_alias.clone());
			validate_alias(name)?;
			if reserved_aliases().contains(name.as_str()) && name != &descriptor.operation {
				return Err(Error::Invalid(
					"tool alias impersonates a reserved operation".into(),
				));
			}
			if origin == BindingOrigin::Required && name != &descriptor.operation {
				return Err(Error::Invalid(
					"mandatory tools retain their canonical aliases".into(),
				));
			}
			if !aidash_domain::tool::conductor::permits_tool(
				&agent.id,
				&agent.version,
				&descriptor,
				&contract,
			) {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
			}
			if aidash_domain::tool::configurator::TOOLS.contains(&descriptor.operation.as_str())
				&& (remote
					|| agent.id != super::system::configurator::ID
					|| agent.version != super::system::configurator::VERSION
					|| agent.registry_deployment != descriptor.registry_deployment)
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
			}
			excluded_reason = None;
			if remote
				&& agent.id == aidash_domain::tool::conductor::ID
				&& let Some(reason) =
					aidash_domain::tool::conductor::remote_exclusion(&descriptor.operation)
			{
				excluded_reason = Some(reason.into());
			}
			if remote && excluded_reason.is_none() {
				excluded_reason = remote_exclusion(origin, &contract).map_err(|error| {
					use aidash_domain::federation::execution::{
						PublicTool, ReceiverRefusal, Refusal,
					};

					tracing::warn!(%error, operation = %descriptor.operation, "remote tool binding refused");
					let tool =
						if aidash_domain::tool::providers::core_provider(&descriptor.operation)
							== Some(descriptor.provider.as_str())
						{
							PublicTool::new(&descriptor.operation)
						} else {
							None
						};
					Error::RemoteExecutionRefused(Refusal::ReceiverRefused(
						ReceiverRefusal::ToolNeverRemote { tool },
					))
				})?;
			}
			provider_contract_digest = Some(contract.digest()?);
			if excluded_reason.is_none() {
				provider_implementation = Some(providers.implementation(&descriptor)?);
			}
			if let Some(companions) = descriptor.lifecycle {
				for (companion, suffix) in
					[(companions.poll, "poll"), (companions.cancel, "cancel")]
				{
					let operation = format!(
						"{}_{suffix}",
						aidash_domain::tool::providers::lifecycle_stem(&descriptor.operation)
					);
					pending.push(Pending {
						normalized: NormalizedBinding {
							binding: Binding::tool(companion),
							origin: BindingOrigin::Companion,
						},
						ancestry: BTreeSet::new(),
						lifecycle: Some((descriptor.provider.clone(), operation)),
					});
				}
			}
		} else if kind == BindingKind::Decider {
			if entry.kind != "decider"
				|| target.registry_deployment != agent.registry_deployment
				|| !matches!(origin, BindingOrigin::Explicit | BindingOrigin::Default)
			{
				return Err(Error::Invalid(
					"Decider requires an execution-node Binding".into(),
				));
			}
			let config: aidash_domain::decision::DeciderConfig =
				serde_json::from_value(entry.config.clone())?;
			config.validate()?;
			if origin != BindingOrigin::Explicit {
				return Err(Error::Invalid("Deciders must be explicitly bound".into()));
			}
			if !decision_hooks.insert(config.hook) {
				return Err(Error::Invalid(
					"an Agent must bind at most one Decider per hook".into(),
				));
			}
			effective_narrow
				.decision
				.clone()
				.unwrap_or_default()
				.validate(&config)?;
			provider_contract_digest = Some(config.contract_digest()?);
			provider_implementation = Some(providers.decision_implementation(&config)?);
		} else {
			let expected = match kind {
				BindingKind::Skill => "skill",
				BindingKind::Memory => "memory",
				BindingKind::Source => "source",
				BindingKind::Decider => "decider",
				_ => unreachable!(),
			};
			if entry.kind != expected {
				return Err(Error::Invalid(format!(
					"Binding requires a {expected} definition"
				)));
			}
			if effective_narrow != Narrowing::default() {
				return Err(Error::Invalid(
					"native context restriction is not supported by this adapter".into(),
				));
			}
			if matches!(kind, BindingKind::Memory | BindingKind::Source)
				&& let Some(descriptor) = sources::validate_definition(&entry)?
			{
				source_skill_support |= descriptor.requires_skill_support();
			}
			catalog.source(&entry).await?;
		}
		let binding = ResolvedBinding {
			identity: target.clone(),
			digest: aidash_domain::registry::rules::digest(&serde_json::to_value(&entry)?),
			installation: entry.installation.clone(),
			definition: entry,
			origin,
			alias: effective_alias,
			narrow: effective_narrow,
			provider_contract_digest,
			provider_implementation,
			excluded_reason,
		};
		if let Some(existing) = resolved.get(&target) {
			if existing.origin == BindingOrigin::Companion || origin == BindingOrigin::Companion {
				let mut same = binding.clone();
				same.origin = existing.origin;
				if existing == &same {
					// A bundle may enumerate the same poll/cancel declaration that a
					// start operation generates. Preserve an explicit member's origin.
					if existing.origin == BindingOrigin::Companion
						&& origin != BindingOrigin::Companion
					{
						resolved.insert(target, binding);
					}
					continue;
				}
			}
			return Err(Error::Invalid(
				"conflicting expanded Binding for an exact capability".into(),
			));
		}
		if binding.excluded_reason.is_none()
			&& let Some(alias) = &binding.alias
			&& !aliases.insert(alias.clone())
		{
			return Err(Error::Invalid(format!(
				"duplicate resolved tool alias: {alias}"
			)));
		}
		resolved.insert(target, binding);
	}
	if source_skill_support {
		let support: Vec<&str> = if config.exposure_policy().is_deferred() {
			EXPOSURE_TOOLS
				.iter()
				.copied()
				.chain([SKILL_ASSET_READ])
				.collect()
		} else {
			SKILL_TOOLS.to_vec()
		};
		for operation in support {
			let identity = QualifiedRef::builtin(&agent.registry_deployment, operation);
			let support = resolved.get_mut(&identity).ok_or_else(|| {
				Error::Invalid("native Skills require all Skill support tools".into())
			})?;
			if support.alias.as_deref() != Some(operation) {
				return Err(Error::Invalid(
					"native Skill support tools retain their canonical aliases".into(),
				));
			}
			if support.excluded_reason.is_some() {
				return Err(Error::Invalid(
					"native Skill support is unavailable at this placement".into(),
				));
			}
			if support.origin == BindingOrigin::Default {
				support.origin = BindingOrigin::SkillSupport;
			}
		}
	}
	if config.instructions.trim().is_empty()
		&& !source_skill_support
		&& !config
			.bindings
			.iter()
			.any(|binding| binding.kind == BindingKind::Skill)
	{
		return Err(Error::Invalid(
			"Agent requires instructions or a bound Skill context".into(),
		));
	}
	let mut queue = definitions
		.iter()
		.map(|(r, e)| (r.clone(), e.clone()))
		.collect::<Vec<_>>();
	let mut visited = BTreeSet::new();
	while let Some((identity, entry)) = queue.pop() {
		if !visited.insert(identity.clone()) {
			continue;
		}
		for (reference, kind) in definition_references(&identity, &entry)? {
			if identity == agent
				&& aidash_domain::registry::bindings::builtin_agents::optional_tool(
					&agent, &reference,
				) && !resolved.contains_key(&reference)
			{
				continue;
			}
			let dependency = if let Some(entry) = definitions.get(&reference) {
				entry.clone()
			} else {
				let entry = catalog.definition(&reference).await?;
				if let Some(installation) = &entry.installation {
					catalog.installation(installation).await?;
				}
				if reference.id != entry.id || reference.version != entry.version {
					return Err(Error::Invalid(
						"dependency lookup returned a different identity".into(),
					));
				}
				definitions.insert(reference.clone(), entry.clone());
				if definitions.len() > MAX_BINDINGS {
					return Err(Error::Invalid(
						"Binding dependency closure exceeds 128 definitions".into(),
					));
				}
				entry
			};
			if !reference_kind_matches(&kind, &dependency.kind) {
				return Err(Error::Invalid(
					"Binding dependency has a different Registry kind".into(),
				));
			}
			queue.push((reference, dependency));
		}
	}
	validate_bundle_graph(&definitions)?;
	let definitions = definitions
		.into_iter()
		.map(|(identity, definition)| ResolvedDefinition::new(identity, definition))
		.collect::<std::result::Result<Vec<_>, _>>()?;
	let snapshot = BindingSnapshot {
		task_model: task_model.cloned(),
		schema_version: BINDING_SCHEMA,
		agent,
		remote,
		bindings: resolved.into_values().collect(),
		definitions,
		agent_plugins,
	};
	snapshot.validate()?;
	let settings = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
	validate_memory_sources(&snapshot, &settings)?;
	Ok(snapshot)
}

#[cfg(test)]
mod tests;

/// Used at execution boundaries; current authority is still required by the native adapter.
/// Returns the provider contract as pinned, before Binding restrictions apply.
pub fn recheck_provider(
	providers: &dyn ProviderCatalog,
	binding: &ResolvedBinding,
) -> Result<aidash_domain::tool::ToolContract> {
	let descriptor: ToolDescriptor = serde_json::from_value(binding.definition.config.clone())?;
	let contract = providers.contract(&descriptor, &binding.identity)?;
	let contract = match binding.provider_contract_digest.as_deref() {
		Some(digest) => contract.pinned(digest)?,
		None => None,
	}
	.ok_or_else(|| Error::Conflict("pinned provider operation contract changed".into()))?;
	providers.implementation(&descriptor)?;
	Ok(contract)
}

pub mod execution;

pub(crate) fn validate_bundle_graph(definitions: &BTreeMap<QualifiedRef, Entry>) -> Result<()> {
	fn visit(
		identity: &QualifiedRef,
		definitions: &BTreeMap<QualifiedRef, Entry>,
		path: &mut BTreeSet<QualifiedRef>,
		done: &mut BTreeSet<QualifiedRef>,
	) -> Result<()> {
		if done.contains(identity) || definitions[identity].kind != "bundle" {
			return Ok(());
		}
		if !path.insert(identity.clone()) {
			return Err(Error::Invalid("recursive bundle dependency".into()));
		}
		let bundle: BundleConfig = serde_json::from_value(definitions[identity].config.clone())?;
		for member in bundle.members {
			visit(&member, definitions, path, done)?;
		}
		path.remove(identity);
		done.insert(identity.clone());
		Ok(())
	}
	let mut done = BTreeSet::new();
	for identity in definitions.keys() {
		visit(identity, definitions, &mut BTreeSet::new(), &mut done)?;
	}
	Ok(())
}

/// Component decisions accompany Registry disclosure; they do not imply resource authority.
pub fn component_action(kind: &str) -> &'static str {
	match kind {
		"agent" => "agent.execute",
		"model" => "model.infer",
		"tool" => "tool.invoke",
		"skill" => "skill.use",
		"memory" | "source" => "registry.read",
		_ => "registry.read",
	}
}

fn validate_memory_sources(
	snapshot: &BindingSnapshot,
	settings: &aidash_domain::registry::AgentConfig,
) -> Result<()> {
	use aidash_domain::memory::{ProviderConfig, SourceConfig, SourceScope};
	if settings.memory.is_none() && !settings.sources.is_empty() {
		return Err(Error::Invalid(
			"Agent Sources require a primary memory provider".into(),
		));
	}
	if settings.sources.len() > 32 {
		return Err(Error::Invalid(
			"Agent admits at most 32 memory Sources".into(),
		));
	}
	let lookup = |reference: &aidash_domain::registry::EntityRef| {
		snapshot
			.definitions
			.iter()
			.find(|d| {
				d.identity.registry_deployment == snapshot.agent.registry_deployment
					&& d.identity.local() == *reference
			})
			.map(|d| &d.definition)
			.ok_or_else(|| {
				Error::Invalid("memory dependency is absent from the admitted closure".into())
			})
	};
	let mut thread_provider = None;
	let mut providers: Vec<_> = settings.memory.iter().cloned().collect();
	for reference in &settings.sources {
		let source: SourceConfig = serde_json::from_value(lookup(reference)?.config.clone())?;
		if source.scope == SourceScope::Participant
			&& settings.memory.as_ref() != Some(&source.memory)
		{
			return Err(Error::Invalid(
				"participant Sources require the Agent's exact primary memory provider".into(),
			));
		}
		if source.scope == SourceScope::Thread {
			if thread_provider
				.as_ref()
				.is_some_and(|p| p != &source.memory)
			{
				return Err(Error::Invalid(
					"thread Sources require one exact memory provider version".into(),
				));
			}
			thread_provider = Some(source.memory.clone());
		}
		let provider: ProviderConfig =
			serde_json::from_value(lookup(&source.memory)?.config.clone())?;
		if source.max_tokens > provider.policy.bounds.max_context_tokens {
			return Err(Error::Invalid(
				"source context cap exceeds its memory provider cap".into(),
			));
		}
		providers.push(source.memory);
	}
	let mut embedding = None;
	for reference in providers {
		let provider: ProviderConfig = serde_json::from_value(lookup(&reference)?.config.clone())?;
		let Some(role) = provider.policy.embedding.as_ref() else {
			continue;
		};
		let configuration: aidash_domain::semantic::EmbeddingConfig =
			serde_json::from_value(lookup(role)?.config.clone())?;
		if embedding
			.as_ref()
			.is_some_and(|previous| previous != &configuration)
		{
			return Err(Error::Invalid(
				"an Agent's memory providers require compatible embedding configurations".into(),
			));
		}
		embedding = Some(configuration);
	}
	Ok(())
}
