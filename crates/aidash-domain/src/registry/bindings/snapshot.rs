//! Rebuild the Agent's capability closure from pinned definitions at durable boundaries.
use super::*;
use crate::tool::providers::{
	ToolDescriptor, remote_exclusion, reserved_aliases, validate_restrictions,
};

impl BindingSnapshot {
	pub(super) fn references(
		&self,
		definition: &ResolvedDefinition,
	) -> Result<Vec<(QualifiedRef, String)>> {
		definition_references_with(&definition.identity, &definition.definition, |config| {
			self.normalized_agent(definition, config)
		})
	}

	/// Built-in Agents can omit the saved normalization. Only the retained
	/// four-tool set proves which implicit defaults applied before 0138.
	/// Never infer them from budget fields or change an authored version.
	fn normalized_agent(
		&self,
		agent: &ResolvedDefinition,
		config: &AgentBindings,
	) -> Result<Vec<NormalizedBinding>> {
		let node = &agent.identity.registry_deployment;
		let entry = &agent.definition;
		let mut items = entry.normalized_bindings(node)?;
		if entry.binding_normalization.is_some()
			|| !config.exposure_policy().is_ok_and(|p| p.is_deferred())
		{
			return Ok(items);
		}
		let required_v1 = |id: &str| {
			let Some(operation) = id.strip_prefix("aidash.") else {
				return false;
			};
			let mut pins = self
				.definitions
				.iter()
				.filter(|d| d.identity.registry_deployment == *node && d.identity.id == id);
			let Some(pin) = pins.next() else {
				return false;
			};
			// No mixed historical/current pair, including extra metadata left
			// outside the root's dispatch list. Search did not change in 0138.
			if pins.next().is_some() || pin.identity.version != "1.0.0" {
				return false;
			}
			let exact = if operation == "capability_search" {
				pin.definition.kind == "tool"
					&& pin.definition.config["operation"] == operation
					&& pin.definition.config["provider"] == "core.exposure@1"
			} else {
				canonical_exposure_entry(node, operation, "1.0.0")
					.is_some_and(|canonical| pin.definition == canonical)
			};
			// A delegated Agent retains metadata, without root dispatch bindings.
			// Even when a pre-0138 Agent explicitly configured an exposure tool,
			// `normalize_mode` gave `Required` precedence over `Explicit`.
			exact
				&& (agent.identity != self.agent
					|| self.bindings.iter().any(|b| {
						b.identity == pin.identity
							&& b.origin == BindingOrigin::Required
							&& b.excluded_reason.is_none()
							&& b.definition == pin.definition
							&& b.digest == pin.digest
					}))
		};
		if [
			"aidash.capability_unload",
			"aidash.capability_search",
			"aidash.capability_describe",
			"aidash.capability_load",
		]
		.into_iter()
		.all(required_v1)
			&& !config.bindings.iter().any(|b| {
				b.target.registry_deployment == *node
					&& matches!(
						b.target.id.as_str(),
						"aidash.capability_describe" | "aidash.capability_load"
					) && b.target.version != "1.0.0"
			}) {
			Entry::pin_historical_exposure(node, &mut items, |_| Some("1.0.0"));
		} else {
			// Also preserve ADR 0272-era built-in Agents without saved normalization
			// whose snapshots pin `capability_describe`/`capability_load` at 1.1.0
			// and `capability_search`/`skill_asset_read` at 1.0.0.
			let pinned_version = |id: &str| {
				let mut pins = self
					.definitions
					.iter()
					.filter(|d| d.identity.registry_deployment == *node && d.identity.id == id);
				let pin = pins.next()?;
				if pins.next().is_some() {
					return None;
				}
				Some(pin.identity.version.as_str())
			};
			if matches!(pinned_version("aidash.capability_describe"), Some("1.1.0"))
				&& matches!(pinned_version("aidash.capability_load"), Some("1.1.0"))
				&& !self.definitions.iter().any(|d| {
					d.identity.registry_deployment == *node
						&& d.identity.id == "aidash.capability_unload"
				}) {
				Entry::pin_historical_exposure(node, &mut items, |id| match id {
					"aidash.capability_describe" | "aidash.capability_load" => Some("1.1.0"),
					"aidash.capability_search" | "aidash.skill_asset_read" => {
						pinned_version(id).filter(|v| *v == "1.0.0")
					}
					_ => None,
				});
			}
		}
		Ok(items)
	}

	/// Closure definitions that the root Agent does not use directly, each with
	/// the nearest Agents above it on every closure path (ADR 0095).
	///
	/// The root Agent pins these definitions as immutable metadata only; the
	/// Agents named here use them directly in their own delegated Runs, so a
	/// Catalog Approval restriction applies to them rather than to the root.
	/// Definitions the root uses directly, the root itself and definitions no
	/// closure Agent references are omitted.
	pub fn delegated_users(&self) -> Result<BTreeMap<QualifiedRef, BTreeSet<QualifiedRef>>> {
		let kinds: BTreeMap<&QualifiedRef, &str> = self
			.definitions
			.iter()
			.map(|definition| (&definition.identity, definition.definition.kind.as_str()))
			.collect();
		let mut edges = vec![];
		for definition in &self.definitions {
			for (target, _) in self.references(definition)? {
				if kinds.contains_key(&target) {
					edges.push((definition.identity.clone(), target));
				}
			}
		}
		// Propagate to a fixpoint so merged paths and cycles are covered.
		let mut users: BTreeMap<QualifiedRef, BTreeSet<QualifiedRef>> = BTreeMap::new();
		loop {
			let mut changed = false;
			for (from, to) in &edges {
				let incoming = if kinds[from] == "agent" {
					BTreeSet::from([from.clone()])
				} else {
					users.get(from).cloned().unwrap_or_default()
				};
				let set = users.entry(to.clone()).or_default();
				let before = set.len();
				set.extend(incoming);
				changed |= set.len() != before;
			}
			if !changed {
				break;
			}
		}
		users.retain(|identity, agents| {
			*identity != self.agent && !agents.is_empty() && !agents.contains(&self.agent)
		});
		Ok(users)
	}

	/// The pinned Agent Plugin Skills are exactly those of the copies the Agent definition names.
	fn validate_agent_plugins(&self, config: &AgentBindings) -> Result<()> {
		// #554 has personal-auth proxies ready; admitting plugin content, hooks and stdio remains separate.
		if self.remote && !config.agent_plugins.is_empty() {
			return Err(Error::Invalid(
				"Agent Plugins are unavailable remotely".into(),
			));
		}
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
		let mut normalized = self.normalized_agent(agent, config)?;
		if self.agent.id == crate::tool::conductor::ID {
			normalized.retain(|item| item.binding.kind != BindingKind::Memory);
		} else {
			let has_non_builtin = normalized.iter().any(|binding| {
				binding.binding.kind == BindingKind::Memory
					&& (binding.binding.target.id != super::memory_defaults::MEMORY_ID
						|| binding.binding.target.version != super::memory_defaults::VERSION)
					&& definitions
						.get(&binding.binding.target)
						.is_some_and(|entry| {
							super::memory_provider(&entry.definition.kind, &entry.definition.config)
						})
			});
			if has_non_builtin {
				return Err(Error::Invalid(
					"non-built-in memory provider bindings are retired".into(),
				));
			}
			if !normalized.iter().any(|binding| {
				binding.binding.kind == BindingKind::Memory
					&& definitions
						.get(&binding.binding.target)
						.is_some_and(|entry| {
							super::memory_provider(&entry.definition.kind, &entry.definition.config)
						})
			}) {
				normalized.push(super::memory_defaults::binding(
					&self.agent.registry_deployment,
				));
			}
		}
		normalized.extend(
			super::builtin_skills::bindings(config, &self.agent.registry_deployment)
				.filter(|binding| definitions.contains_key(&binding.binding.target)),
		);
		normalized.extend(
			config
				.internal_memory_defaults(&self.agent)
				.into_iter()
				.filter(|binding| definitions.contains_key(&binding.binding.target)),
		);
		let overrides = NormalizedBinding::member_overrides(&normalized);
		let mut pending = normalized
			.into_iter()
			.map(|binding| (binding, BTreeSet::new(), None::<(String, String)>))
			.collect::<Vec<_>>();
		let mut expected = BTreeMap::<QualifiedRef, NormalizedBinding>::new();
		let mut source_skill_support = config.has_plugin_skills();
		let mut decision_hooks = BTreeSet::new();
		while let Some((mut normalized, mut ancestry, lifecycle)) = pending.pop() {
			let binding = &mut normalized.binding;
			// Exposure selects request visibility only; it never changes the closure.
			binding.exposure = None;
			// An Agent no longer binds an External service (#738); resolution
			// leaves such a Binding of an older version out of the closure.
			if binding.kind == BindingKind::ExternalService {
				continue;
			}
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
			// A Run admitted before migration 0138 may still hold retired
			// `capability_unload` in its immutable snapshot; it grants nothing now (ADR 0272).
			if binding.kind == BindingKind::Tool && super::is_retired_capability_unload(entry) {
				continue;
			}
			let kind = match binding.kind {
				BindingKind::Tool => "tool",
				BindingKind::Bundle => "bundle",
				BindingKind::Skill => "skill",
				BindingKind::Memory => "memory",
				BindingKind::Source => "source",
				BindingKind::Decider => "decider",
				BindingKind::ExternalService => "external_service",
			};
			if entry.kind != kind {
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
				if !crate::tool::conductor::permits_tool(
					&self.agent.id,
					&self.agent.version,
					&descriptor,
					&contract,
				) {
					return Err(Error::Invalid(
						"snapshot contains tools outside the Conductor's role".into(),
					));
				}
				validate_restrictions(&descriptor.operation, &binding.narrow)?;
				binding.narrow = descriptor.narrow.intersect(&binding.narrow)?;
				crate::tool::conductor::restrict_memory(
					&self.agent.id,
					&descriptor.operation,
					&mut binding.narrow,
				)?;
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
			} else if binding.kind == BindingKind::Decider {
				let config: crate::decision::DeciderConfig =
					serde_json::from_value(entry.config.clone())?;
				config.validate()?;
				binding.validate()?;
				if binding.target.registry_deployment != self.agent.registry_deployment
					|| normalized.origin == BindingOrigin::Default
					|| !decision_hooks.insert(config.hook)
				{
					return Err(Error::Invalid(
						"duplicate hook or non-execution-node Decider Binding".into(),
					));
				}
				binding
					.narrow
					.decision
					.clone()
					.unwrap_or_default()
					.validate(&config)?;
			} else {
				if binding.narrow != Narrowing::default() {
					return Err(Error::Invalid(
						"snapshot context restriction is unsupported".into(),
					));
				}
				if matches!(binding.kind, BindingKind::Memory | BindingKind::Source)
					&& let Some(descriptor) = sources::validate_definition(entry)?
				{
					source_skill_support |= descriptor.requires_skill_support();
				}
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
		if source_skill_support {
			for operation in EXPOSURE_TOOLS.iter().copied().chain([SKILL_ASSET_READ]) {
				let latest = QualifiedRef::builtin(&self.agent.registry_deployment, operation);
				let historical: &[&str] = match operation {
					"capability_describe" | "capability_load" => &["1.1.0", "1.0.0"],
					"capability_search" | "skill_asset_read" => &["1.0.0"],
					_ => &[],
				};
				let key = if expected.contains_key(&latest) {
					latest
				} else {
					historical
						.iter()
						.map(|version| QualifiedRef {
							version: (*version).into(),
							..latest.clone()
						})
						.find(|candidate| expected.contains_key(candidate))
						.unwrap_or(latest)
				};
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
		// Runs admitted before #738 or ADR 0272 may still hold an external_service
		// or retired `capability_unload` binding; neither grants anything now.
		let saved_bindings = self
			.bindings
			.iter()
			.filter(|binding| {
				binding.definition.kind != "external_service"
					&& !super::is_retired_capability_unload(&binding.definition)
			})
			.collect::<Vec<_>>();
		if saved_bindings.len() != expected.len() {
			return Err(Error::Invalid(
				"Run Bindings differ from the normalized Agent closure".into(),
			));
		}
		for saved in saved_bindings {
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
				let pinned = match saved.provider_contract_digest.as_deref() {
					Some(digest) => contract.pinned(digest)?,
					None => None,
				}
				.ok_or_else(|| {
					Error::Invalid("Tool snapshot differs from its Provider contract".into())
				})?;
				let mut excluded_reason: Option<String> = None;
				if self.remote && excluded_reason.is_none() {
					let conductor = (self.agent.id == crate::tool::conductor::ID)
						.then(|| crate::tool::conductor::remote_exclusion(&descriptor.operation))
						.flatten();
					excluded_reason = match conductor {
						Some(reason) => Some(reason.into()),
						None => remote_exclusion(expected.origin, &pinned)?,
					};
				}
				// A Workbench test may also exclude a Schedule tool
				// (`for_workbench_test`); excluding only takes a tool away.
				if excluded_reason.is_none()
					&& descriptor.provider == "core.duties@1"
					&& saved.excluded_reason.as_deref() == Some(super::WORKBENCH_SCHEDULE_EXCLUSION)
				{
					excluded_reason = saved.excluded_reason.clone();
				}
				if saved.excluded_reason != excluded_reason
					|| excluded_reason.is_some() && saved.provider_implementation.is_some()
				{
					return Err(Error::Invalid(
						"Tool snapshot differs from its placement or Provider contract".into(),
					));
				}
			} else if expected.binding.kind == BindingKind::Decider {
				let config: crate::decision::DeciderConfig =
					serde_json::from_value(saved.definition.config.clone())?;
				if saved.provider_contract_digest.as_deref() != Some(&config.contract_digest()?)
					|| saved
						.provider_implementation
						.as_deref()
						.is_none_or(|id| id.trim().is_empty())
					|| saved.excluded_reason.is_some()
				{
					return Err(Error::Invalid(
						"Decider snapshot differs from its provider/builder contracts".into(),
					));
				}
			}
		}
		let contexts = self
			.bindings
			.iter()
			.filter(|binding| {
				binding.excluded_reason.is_none()
					&& matches!(binding.definition.kind.as_str(), "memory" | "source")
					&& binding.definition.config.get("schema_version").is_some()
			})
			.map(|binding| {
				serde_json::from_value::<sources::NativeContext>(binding.definition.config.clone())
			})
			.collect::<std::result::Result<Vec<_>, _>>()?;
		sources::validate_mounts(contexts)?;
		sources::validate_dependencies(self)?;
		Ok(())
	}
}
