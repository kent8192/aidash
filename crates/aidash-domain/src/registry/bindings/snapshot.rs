//! Rebuild the Agent's capability closure from pinned definitions at durable boundaries.
use super::*;
use crate::tool::providers::{
	ToolDescriptor, reserved_aliases, validate_concurrency, validate_restrictions,
};

impl BindingSnapshot {
	/// The pinned Agent Plugin Skills are exactly those of the copies the Agent definition names.
	fn validate_agent_plugins(&self, config: &AgentBindings) -> Result<()> {
		let differs = || {
			Error::Invalid(
				"AGENT_PLUGIN_CHANGED: pinned Agent Plugins differ from the Agent".into(),
			)
		};
		if self.agent_plugins.len() != config.agent_plugins.len() {
			return Err(differs());
		}
		for (pinned, reference) in self.agent_plugins.iter().zip(&config.agent_plugins) {
			let names = pinned
				.skills
				.iter()
				.map(|skill| crate::capabilities::skills::validate(skill).map(|meta| meta.name))
				.collect::<Result<Vec<_>>>()?;
			if pinned.digest != reference.digest || names != reference.skills {
				return Err(differs());
			}
		}
		Ok(())
	}

	pub(super) fn validate_closure(
		&self,
		config: &AgentBindings,
		definitions: &BTreeMap<&QualifiedRef, &ResolvedDefinition>,
	) -> Result<()> {
		self.validate_agent_plugins(config)?;
		let agent = definitions
			.get(&self.agent)
			.ok_or_else(|| Error::Invalid("snapshot lacks Agent".into()))?;
		let mut normalized = agent.definition.checked_bindings(config)?;
		normalized.extend(
			super::builtin_skills::bindings(config)
				.filter(|binding| definitions.contains_key(&binding.binding.target)),
		);
		let overrides = NormalizedBinding::member_overrides(&normalized);
		let mut pending = normalized
			.into_iter()
			.map(|binding| (binding, BTreeSet::new(), None::<(String, String)>))
			.collect::<Vec<_>>();
		let mut expected = BTreeMap::<QualifiedRef, NormalizedBinding>::new();

		while let Some((mut normalized, mut ancestry, lifecycle)) = pending.pop() {
			let binding = &mut normalized.binding;
			// Exposure selects request visibility only; it never changes the closure.
			binding.exposure = None;
			if binding.kind == BindingKind::Tool
				&& super::builtin_agents::optional_tool(&self.agent, &binding.target)
				&& !definitions.contains_key(&binding.target)
			{
				continue;
			}
			let entry = &definitions
				.get(&binding.target)
				.ok_or_else(|| Error::Invalid("snapshot lacks a bound definition".into()))?
				.definition;
			if entry.kind != binding.kind.as_str() {
				return Err(Error::Invalid(
					"snapshot Binding has a different kind".into(),
				));
			}
			if binding.kind == BindingKind::Bundle {
				if !ancestry.insert(binding.target.clone()) {
					return Err(Error::Invalid("recursive snapshot bundle expansion".into()));
				}
				let bundle: BundleConfig = serde_json::from_value(entry.config.clone())?;
				bundle.validate()?;
				if binding
					.members
					.iter()
					.any(|id| !bundle.members.iter().any(|r| &r.id == id))
				{
					return Err(Error::Invalid(
						"snapshot selects an undeclared bundle member".into(),
					));
				}
				for member in bundle
					.members
					.into_iter()
					.filter(|r| binding.members.is_empty() || binding.members.contains(&r.id))
				{
					let kind = match definitions.get(&member).map(|d| d.definition.kind.as_str()) {
						Some("tool") => BindingKind::Tool,
						Some("bundle") => BindingKind::Bundle,
						_ => {
							return Err(Error::Invalid(
								"snapshot bundle member is not a Tool or bundle".into(),
							));
						}
					};
					if kind == BindingKind::Tool && overrides.contains(&member) {
						continue;
					}
					pending.push((
						NormalizedBinding {
							binding: Binding {
								kind,
								target: member,
								alias: None,
								narrow: binding.narrow.clone(),
								members: vec![],
								exposure: None,
							},
							origin: normalized.origin,
						},
						ancestry.clone(),
						None,
					));
				}
				continue;
			}
			if binding.kind == BindingKind::Tool {
				let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone())?;
				config.exposure_policy()?.admit_tool(&descriptor)?;
				let contract = descriptor.declared_contract(binding.target.clone())?;
				if let Some(name) = binding.target.id.strip_prefix("aidash.")
					&& let Some(tool) = BuiltinTool::parse(name)
					&& contract.builtin != Some(tool)
				{
					return Err(Error::Invalid(
						"snapshot changes a builtin operation".into(),
					));
				}
				validate_restrictions(&descriptor.operation, &binding.narrow)?;
				binding.narrow = descriptor.narrow.intersect(&binding.narrow)?;
				validate_concurrency(&contract, &binding.narrow)?;
				if let Some((provider, operation)) = lifecycle
					&& (descriptor.provider != provider
						|| descriptor.operation != operation
						|| descriptor.lifecycle.is_some())
				{
					return Err(Error::Invalid(
						"snapshot lifecycle companion has a different operation".into(),
					));
				}
				let alias = binding
					.alias
					.get_or_insert_with(|| descriptor.default_alias.clone());
				validate_alias(alias)?;
				if (normalized.origin == BindingOrigin::Required
					|| reserved_aliases().contains(alias.as_str()))
					&& alias != &descriptor.operation
				{
					return Err(Error::Invalid(
						"snapshot changes a reserved operation alias".into(),
					));
				}
				if let Some(companions) = descriptor.lifecycle {
					for (companion, suffix) in
						[(companions.poll, "poll"), (companions.cancel, "cancel")]
					{
						let operation = format!(
							"{}_{suffix}",
							crate::tool::providers::lifecycle_stem(&descriptor.operation)
						);
						pending.push((
							NormalizedBinding {
								binding: Binding::tool(companion),
								origin: BindingOrigin::Companion,
							},
							BTreeSet::new(),
							Some((descriptor.provider.clone(), operation)),
						));
					}
				}
			} else if binding.narrow != Narrowing::default() {
				return Err(Error::Invalid(
					"Skill bindings cannot set tool restrictions".into(),
				));
			}
			if let Some(existing) = expected.get(&binding.target) {
				if (existing.origin == BindingOrigin::Companion
					|| normalized.origin == BindingOrigin::Companion)
					&& existing.binding == *binding
				{
					if existing.origin == BindingOrigin::Companion {
						expected.insert(binding.target.clone(), normalized);
					}
					continue;
				}
				return Err(Error::Invalid(
					"conflicting snapshot Binding expansion".into(),
				));
			}
			expected.insert(binding.target.clone(), normalized);
			if expected.len() > MAX_BINDINGS {
				return Err(Error::Invalid(
					"snapshot Binding closure exceeds 128 entries".into(),
				));
			}
		}
		if config.has_plugin_skills() {
			for operation in EXPOSURE_TOOLS.iter().copied().chain([SKILL_ASSET_READ]) {
				let key = QualifiedRef::builtin(operation);
				let binding = expected
					.get_mut(&key)
					.ok_or_else(|| Error::Invalid("snapshot lacks native Skill support".into()))?;
				if binding.binding.alias.as_deref() != Some(operation) {
					return Err(Error::Invalid(
						"native Skill support tools retain their canonical aliases".into(),
					));
				}
				if binding.origin == BindingOrigin::Default {
					binding.origin = BindingOrigin::SkillSupport;
				}
			}
		}
		let mut seen = BTreeSet::new();
		if self.bindings.len() != expected.len() {
			return Err(Error::Invalid(
				"Run Bindings differ from the normalized Agent closure".into(),
			));
		}
		for saved in &self.bindings {
			let expected = expected.get(&saved.identity).ok_or_else(|| {
				Error::Invalid("Run Binding is absent from the normalized Agent closure".into())
			})?;
			if !seen.insert(&saved.identity)
				|| saved.origin != expected.origin
				|| saved.alias != expected.binding.alias
				|| saved.narrow != expected.binding.narrow
			{
				return Err(Error::Invalid(
					"Run Bindings differ from the normalized Agent closure".into(),
				));
			}
			if expected.binding.kind == BindingKind::Tool {
				let descriptor: ToolDescriptor =
					serde_json::from_value(definitions[&saved.identity].definition.config.clone())?;
				let contract = descriptor.declared_contract(saved.identity.clone())?;
				if saved.provider_contract_digest.as_deref() != Some(contract.digest()?.as_str()) {
					return Err(Error::Invalid(
						"Tool snapshot differs from its Provider contract".into(),
					));
				}
				if saved.excluded_reason.is_some() && saved.provider_implementation.is_some() {
					return Err(Error::Invalid(
						"An excluded Tool cannot carry a Provider implementation".into(),
					));
				}
			}
		}
		Ok(())
	}
}
