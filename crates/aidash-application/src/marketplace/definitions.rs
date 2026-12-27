//! Resolve all dependencies under one current scope; never return a partial graph.
use crate::{
	Error, Result,
	ports::marketplace::DefinitionScope,
	registry::{DefinitionValidation, apply_new_definition_defaults},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	marketplace::definitions::{content, installation_id, manifest, reference, rewrite},
	marketplace::{Dependency, DependencyBinding, Version},
	registry::rules::overlay_config,
	registry::{
		AgentConfig, EntityRef, Entry,
		fields::{AGENT_INSTALLATION, MODEL_INSTALLATION, OnInstall, SOURCE_INSTALLATION},
	},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
pub fn refs(entry: &Entry, node: &str) -> Result<Vec<(EntityRef, String)>> {
	let mut refs = vec![];
	match entry.kind.as_str() {
		"agent" => {
			let config: aidash_domain::registry::bindings::AgentBindings =
				serde_json::from_value(entry.config.clone())
					.map_err(|error| Error::Invalid(format!("invalid Agent bindings: {error}")))?;
			config.validate()?;
			refs.extend(
				config
					.model
					.into_iter()
					.map(|model| (model, "model".into())),
			);
			// Only authored edges travel. The receiving Node materializes its
			// own required/default declarations during registration.
			for binding in config.bindings {
				if binding.target.registry_deployment != node {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
				let kind = match binding.kind {
					aidash_domain::registry::bindings::BindingKind::Tool => "tool",
					aidash_domain::registry::bindings::BindingKind::Bundle => "bundle",
					aidash_domain::registry::bindings::BindingKind::Skill => "skill",
					aidash_domain::registry::bindings::BindingKind::Memory => "memory",
					aidash_domain::registry::bindings::BindingKind::Source => "source",
					aidash_domain::registry::bindings::BindingKind::Decider => "decider",
					// An Agent no longer binds an External service (#738):
					// it is neither approved nor published with the Agent.
					aidash_domain::registry::bindings::BindingKind::ExternalService => {
						continue;
					}
				};
				refs.push((binding.target.local(), kind.into()));
			}
		}
		"tool" if aidash_domain::tool::legacy_config(&entry.config)?.is_some() => {
			if let Some(aidash_domain::tool::ToolConfig::Agent { node_id, agent }) =
				aidash_domain::tool::legacy_config(&entry.config)?
			{
				if node_id != node {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
				refs.push((agent, "agent".into()));
			}
		}
		"tool" => {
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(entry.config.clone())
					.map_err(|error| Error::Invalid(format!("invalid Tool descriptor: {error}")))?;
			if let Some(lifecycle) = descriptor.lifecycle {
				if lifecycle.poll.registry_deployment != node
					|| lifecycle.cancel.registry_deployment != node
				{
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
				refs.extend(
					[lifecycle.poll, lifecycle.cancel]
						.into_iter()
						.map(|r| (r.local(), "tool".into())),
				);
			}
			if let Some(aidash_domain::tool::ToolConfig::Agent { node_id, agent }) =
				descriptor.transport
			{
				// A remote reference is verified by the existing peer protocol, never
				// guessed from a same-named local row. Distribution has no remote fetch.
				if node_id != node {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
				refs.push((agent, "agent".into()));
			}
		}
		"bundle" => {
			let bundle: aidash_domain::registry::bindings::BundleConfig =
				serde_json::from_value(entry.config.clone())?;
			bundle.validate()?;
			if bundle
				.members
				.iter()
				.any(|reference| reference.registry_deployment != node)
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			refs.extend(
				bundle
					.members
					.into_iter()
					.map(|r| (r.local(), String::new())),
			);
		}
		"memory" | "source" | "reranker" => {
			let identity = aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: node.into(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			};
			for (reference, kind) in
				aidash_domain::registry::bindings::definition_references(&identity, entry)?
			{
				if reference.registry_deployment != node {
					return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
				}
				refs.push((reference.local(), kind));
			}
		}
		aidash_domain::playbook::KIND => {
			let playbook: aidash_domain::playbook::Playbook =
				serde_json::from_value(entry.config.clone()).map_err(|error| {
					Error::Invalid(format!("invalid Playbook document: {error}"))
				})?;
			// A seat that recommends an Agent at an exact version is a
			// dependency. A recommendation without one resolves when the
			// Playbook is used, and publication resolves it against the
			// publisher's Registry, so it is no reference here.
			for task in &playbook.tasks {
				for seat in task.seats() {
					if seat.kind != aidash_domain::playbook::SeatKind::Agent {
						continue;
					}
					let Some(recommended) = &seat.r#ref else {
						continue;
					};
					let (id, version) = super::playbooks::split(recommended);
					let Some(version) = version else {
						continue;
					};
					let reference = EntityRef {
						id: id.to_owned(),
						version: version.to_owned(),
					};
					if crate::registry::system::builtin_reference(&reference) {
						continue;
					}
					refs.push((reference, "agent".into()));
				}
			}
		}
		_ => {}
	}
	Ok(refs)
}
/// Whether a live Registry `Entry` still matches the immutable Marketplace
/// revision that projected it: either byte-identical, or the exact result of
/// migration `registry/0138_retire_exposure_budgets_and_unload` rewriting a
/// pre-0138 deferred Agent (ADR 0272).
pub(crate) fn matches_retained_entry(retained: &Entry, current: &Entry) -> bool {
	retained == current
		|| (current.binding_normalization.is_none()
			&& aidash_domain::registry::bindings::is_migrated_0138_agent(current, retained))
}

/// Check a frozen dependency only after resolving its live catalog authority.
/// A native Agent has no Marketplace revision to supply the original content.
pub(super) async fn matches_dependency_content(
	scope: &mut dyn DefinitionScope,
	local: &Entry,
	digest: &str,
) -> Result<bool> {
	if content(local) == digest {
		return Ok(true);
	}
	if local.kind != "agent" || local.installation.is_some() {
		return Ok(false);
	}
	Ok(scope
		.native_before_0138(&reference(local))
		.await?
		.is_some_and(|saved| matches_retained_entry(&saved, local) && content(&saved) == digest))
}

pub async fn local(scope: &mut dyn DefinitionScope, r: &EntityRef) -> Result<Entry> {
	let entry = scope.raw(r).await?;
	if let Some(projection) = &entry.installation {
		if projection.contract != 1 || projection.tenant != scope.tenant() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let install = scope
			.installation(&projection.installation)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		scope
			.require_installation_read(&install, projection.revision)
			.await?;
		let rev = scope.revision(&install.id, projection.revision).await?;
		if !matches_retained_entry(&rev.entry, &entry) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
	} else {
		scope.catalog(r, "registry.read").await?;
	}
	Ok(entry)
}
/// Typed and explicit edges share a bounded traversal. A cycle is visited once;
/// no partial graph is returned if any referenced definition is unavailable.
pub async fn local_graph(
	scope: &mut dyn DefinitionScope,
	roots: Vec<(EntityRef, String)>,
	node: &str,
) -> Result<Vec<Entry>> {
	let mut queue = roots;
	let mut seen = BTreeSet::new();
	let mut entries = vec![];
	while let Some((r, kind)) = queue.pop() {
		let entry = local(scope, &r).await?;
		if !kind.is_empty() && entry.kind != kind {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if !seen.insert((r.id, r.version)) {
			continue;
		}
		if seen.len() > 128 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		queue.extend(
			refs(&entry, node).map_err(|_| Error::ForbiddenBecause(ForbiddenReason::WrongScope))?,
		);
		entries.push(entry);
	}
	Ok(entries)
}
pub async fn publication_graph(
	scope: &mut dyn DefinitionScope,
	root: &Entry,
	requested: &[EntityRef],
	node: &str,
) -> Result<Vec<Dependency>> {
	let mut queue = refs(root, node)?;
	queue.extend(requested.iter().cloned().map(|r| (r, String::new())));
	let mut seen = BTreeSet::new();
	let mut result = vec![];
	while let Some((r, kind)) = queue.pop() {
		let entry = scope.catalog(&r, "registry.read").await?;
		if crate::registry::system::is_deployment_definition(&entry) {
			if requested.contains(&r) {
				crate::registry::system::reject_distribution(&entry)?;
			}
			if !kind.is_empty() && entry.kind != kind {
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			continue;
		}
		scope.require_export(&entry).await?;
		if !kind.is_empty() && entry.kind != kind {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if !seen.insert((r.id.clone(), r.version.clone())) {
			continue;
		}
		if seen.len() > 128 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		queue.extend(refs(&entry, node)?);
		let package = if let Some(p) = &entry.installation {
			Some(
				scope
					.revision(&p.installation, p.revision)
					.await?
					.source
					.key,
			)
		} else {
			// A locally published exact dependency also supplies a disclosure
			// path before recipients install it. Names alone never bind content.
			let version = scope.matching_publication(&r, &content(&entry)).await?;
			version.and_then(|v| {
				if v.owner_tenant != scope.tenant() || v.source != r {
					return None;
				}
				manifest(&v)
					.is_ok_and(|p| content(&p.entity) == content(&entry))
					.then_some(v.key)
			})
		};
		result.push(Dependency {
			reference: r,
			kind: entry.kind.clone(),
			digest: content(&entry),
			package,
		});
	}
	result.sort_by_key(|d| (d.reference.id.clone(), d.reference.version.clone()));
	Ok(result)
}
/// Only the host stages a Playbook's dependency tree. User bindings are
/// always limited to references authored directly on the submitted entry.
pub(super) enum Resolution<'a> {
	Submitted(&'a [DependencyBinding]),
	PlaybookChild,
}

pub async fn resolve(
	scope: &mut dyn DefinitionScope,
	validation: &DefinitionValidation,
	source: &Version,
	config: &Value,
	submitted: &[DependencyBinding],
	secrets: &BTreeMap<String, String>,
	node: &str,
) -> Result<(Entry, Vec<EntityRef>, Vec<DependencyBinding>)> {
	resolve_with(
		scope,
		validation,
		source,
		config,
		Resolution::Submitted(submitted),
		secrets,
		node,
	)
	.await
}

/// Adapts a digest-verified pre-0138 frozen Marketplace Agent manifest entry so
/// existing published packages remain installable and configurable after
/// migration 0138 without mutating their signed manifest bytes or digest
/// (ADR 0272). Runs strictly BEFORE `overlay_config` so caller-supplied retired
/// budget keys are still rejected by strict fresh validation.
pub(super) fn adapt_historical_package_entry(entry: &mut Entry, repository: &str) -> Vec<usize> {
	let mut repinned = Vec::new();
	if entry.kind != "agent" {
		return repinned;
	}
	// Only adapt configs that were valid under the historical pre-0138 schema;
	// unknown/malformed keys stay untouched so strict validation still rejects them.
	if aidash_domain::registry::bindings::AgentBindings::from_stored(entry.config.clone()).is_err()
	{
		return repinned;
	}
	let Some(config) = entry.config.as_object_mut() else {
		return repinned;
	};
	if let Some(exposure) = config.get_mut("exposure").and_then(Value::as_object_mut)
		&& exposure.get("version").and_then(Value::as_str) == Some("deferred@1")
	{
		for retired in ["metadata_bytes", "schema_bytes", "skill_bytes"] {
			exposure.remove(retired);
		}
	}
	if let Some(bindings) = config.get_mut("bindings").and_then(Value::as_array_mut) {
		bindings.retain(|binding| {
			!(binding["kind"] == "tool"
				&& binding
					.pointer("/target/registry_deployment")
					.and_then(Value::as_str)
					== Some(repository)
				&& binding.pointer("/target/id").and_then(Value::as_str)
					== Some("aidash.capability_unload")
				&& binding.pointer("/target/version").and_then(Value::as_str) == Some("1.0.0"))
		});
		for (index, binding) in bindings.iter_mut().enumerate() {
			if binding["kind"] == "tool"
				&& binding
					.pointer("/target/registry_deployment")
					.and_then(Value::as_str)
					== Some(repository)
				&& matches!(
					binding.pointer("/target/id").and_then(Value::as_str),
					Some("aidash.capability_describe" | "aidash.capability_load")
				) && binding.pointer("/target/version").and_then(Value::as_str) == Some("1.0.0")
				&& let Some(target) = binding.get_mut("target").and_then(Value::as_object_mut)
			{
				repinned.push(index);
				target.insert("version".into(), Value::String("1.1.0".into()));
			}
		}
	}
	repinned
}

pub(super) async fn resolve_with(
	scope: &mut dyn DefinitionScope,
	validation: &DefinitionValidation,
	source: &Version,
	config: &Value,
	resolution: Resolution<'_>,
	secrets: &BTreeMap<String, String>,
	node: &str,
) -> Result<(Entry, Vec<EntityRef>, Vec<DependencyBinding>)> {
	let package = manifest(source)?;
	let mut entry = package.entity;
	let repinned = adapt_historical_package_entry(&mut entry, &source.repository);
	// Whoever installs picks which of their Tenant Secrets fills each one the
	// package declares; the installed copy names those (ADR 0051).
	if config.get("secret").is_some() || config.pointer("/transport/secret").is_some() {
		return Err(Error::Invalid(
			"Tenant Secrets are chosen with `secrets`, not configuration".into(),
		));
	}
	fill_secrets(&mut entry, &package.secrets, secrets)?;
	// Configuration may tune local behavior, but executable references must
	// pass through the exact dependency bindings below (including tool kind).
	let protected: &[&str] = match entry.kind.as_str() {
		"agent" => {
			require_overridable(AGENT_INSTALLATION, config)?;
			// Fields that named dependencies before Agent Bindings.
			&["cluster", "schema_version", "tools", "skills"]
		}
		"model" => {
			require_overridable(MODEL_INSTALLATION, config)?;
			&[]
		}
		"tool" if aidash_domain::tool::legacy_config(&entry.config)?.is_some() => {
			&["transport", "node_id", "agent"]
		}
		"tool" => &[
			"registry_deployment",
			"provider",
			"operation",
			"tier",
			"default_alias",
			"lifecycle",
		],
		"bundle" => &["members"],
		"memory" if entry.config.get("schema_version").is_none() => &["engine", "policy"],
		"source" if entry.config.get("schema_version").is_none() => &["memory"],
		// The adapter decides which files a Source binds, so an installer cannot swap it.
		"memory" | "source" => &["source"],
		"reranker" => &["provider", "model"],
		// A Playbook is its document: installing one copies it as written, and
		// only the seat references are rewritten from the resolved bindings.
		aidash_domain::playbook::KIND => &["description", "inputs", "goal_example", "tasks"],
		_ => &[],
	};
	if protected.iter().any(|field| config.get(*field).is_some()) {
		return Err(requires_binding());
	}
	if matches!(entry.kind.as_str(), "memory" | "source")
		&& let Some(declaration) = config.get("context_source")
		&& !declaration.is_null()
	{
		if !declaration.is_object() {
			return Err(Error::Invalid("context_source must be an object".into()));
		}
		require_overridable(SOURCE_INSTALLATION, declaration)?;
	}
	if entry.kind == "tool"
		&& aidash_domain::tool::legacy_config(&entry.config)?.is_none()
		&& let Some(transport) = config.get("transport")
	{
		let original = entry.config.get("transport").ok_or_else(|| {
			Error::Internal("normalized definition has no original transport".into())
		})?;
		// Transport parameters may be configured, while executor edges require
		// verified dependency substitution and the Provider kind stays pinned.
		if original.get("transport") != transport.get("transport")
			|| original.get("transport").and_then(Value::as_str) == Some("agent")
		{
			return Err(Error::Invalid(
				"executor references require dependency bindings".into(),
			));
		}
	}
	overlay_config(&mut entry.config, config)?;
	// Frozen bundle qualifiers name the publishing Node. Inspect them there;
	// only verified dependency substitutions become receiving-Node references.
	let direct = refs(
		&entry,
		if matches!(entry.kind.as_str(), "bundle" | "agent") {
			&source.repository
		} else {
			node
		},
	)?;
	// refs checked the publisher on every authored binding. The installer
	// cannot override bindings. Deployment built-ins have no dependency edge
	// for rewrite(), so move only the exact retired pins identified above.
	for index in repinned {
		entry.config["bindings"][index]["target"]["registry_deployment"] =
			Value::String(node.into());
	}
	// A Playbook seat may recommend its Agent without a version, so it names no
	// exact reference until the package's own dependency supplies one. The seat
	// still stands for that dependency.
	let seats = if entry.kind == aidash_domain::playbook::KIND {
		super::playbooks::unversioned_agent_ids(&entry.config)
	} else {
		Default::default()
	};
	let is_direct = |reference: &EntityRef| {
		direct.iter().any(|(r, _)| *r == *reference) || seats.contains(&reference.id)
	};
	let (submitted, use_package_tree) = match resolution {
		Resolution::Submitted(bindings) => (bindings, source.kind == aidash_domain::playbook::KIND),
		Resolution::PlaybookChild => (&[][..], true),
	};
	let mut bindings = vec![];
	let mut seen = BTreeSet::new();
	for binding in submitted {
		if !seen.insert((binding.source.id.clone(), binding.source.version.clone())) {
			return Err(Error::Invalid("duplicate dependency binding".into()));
		}
		if !is_direct(&binding.source)
			|| !source
				.dependencies
				.iter()
				.any(|d| d.reference == binding.source)
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
	}
	for dep in &source.dependencies {
		let target = if let Some(binding) = submitted.iter().find(|b| b.source == dep.reference) {
			binding.target.clone()
		} else if let Some(package) = &dep.package
			&& (is_direct(&dep.reference) || use_package_tree)
		{
			// The transaction already maps each frozen package to its staged
			// Tenant copy. Check the copy's kind and provenance below as usual.
			let id = installation_id(scope.tenant(), package);
			let installed = scope.installation(&id).await?;
			if let Some(installed) = installed {
				reference(
					&scope
						.revision(
							&id,
							installed
								.active_revision
								.unwrap_or(installed.latest_revision),
						)
						.await?
						.entry,
				)
			} else {
				// Exact native content still qualifies; the checks below require
				// current catalog authority and the frozen digest, never a name alone.
				dep.reference.clone()
			}
		} else {
			dep.reference.clone()
		};
		let local = local(scope, &target).await?;
		if local.kind != dep.kind {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if let (Some(source_package), Some(p)) = (&dep.package, &local.installation) {
			if scope
				.revision(&p.installation, p.revision)
				.await?
				.source
				.key != *source_package
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
			}
		} else if !matches_dependency_content(scope, &local, &dep.digest).await? {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		bindings.push(DependencyBinding {
			source: dep.reference.clone(),
			target,
		});
	}
	// The copy is a new definition of this Tenant, so it pins its policies like
	// any registration. This comes before the typed rewrite, which writes the
	// meaning of an omitted policy instead.
	apply_new_definition_defaults(&mut entry);
	rewrite(&mut entry, &bindings, node)?;
	let mut roots =
		refs(&entry, node).map_err(|_| Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
	roots.extend(bindings.iter().map(|b| (b.target.clone(), String::new())));
	let graph = local_graph(scope, roots, node).await?;
	// Structural validation never resolves node-local secret references.
	validation.validate_in(&entry, false)?;
	// Installing registers the Source in this Tenant, which is the moment its files
	// are made available to the Agents that bind it (ADR 0114).
	if entry.kind == "source" {
		require_reference_files(scope, &entry).await?;
	}
	if aidash_domain::tenant_secrets::definition_personal_only(&entry)
		&& let Some(name) = aidash_domain::tenant_secrets::definition_secret(&entry)
	{
		aidash_domain::tenant_secrets::validate_name(&name)?;
	}
	if let Some((name, endpoint)) = aidash_domain::tenant_secrets::definition_shared_target(&entry)
	{
		let hosts = scope.tenant_secret_hosts(&name).await?;
		crate::tenant_secrets::admit(&name, &endpoint, hosts.as_deref())?;
	}
	for (name, endpoint) in aidash_domain::tenant_secrets::plugin_shared_targets(&entry) {
		let hosts = scope.tenant_secret_hosts(&name).await?;
		crate::tenant_secrets::admit(&name, &endpoint, hosts.as_deref())?;
	}
	if entry.kind == "agent" {
		entry.binding_normalization = None;
		let snapshot = crate::registry::bindings::resolve(
			&mut Bindings { scope, node },
			validation,
			aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: node.into(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			&entry,
			false,
		)
		.await?;
		if !entry.config["model"].is_null() {
			validation.bound_prompt_headroom(&snapshot, &Value::Null)?;
		}
		entry.binding_normalization = snapshot
			.definitions
			.iter()
			.find(|definition| definition.identity == snapshot.agent)
			.and_then(|definition| definition.definition.binding_normalization.clone());
	}
	Ok((entry, graph.iter().map(reference).collect(), bindings))
}
fn requires_binding() -> Error {
	Error::Invalid("dependency references require bindings, not configuration overrides".into())
}

/// Refuse an override of any field the installer may not set. Unknown keys are
/// left to the strict definition schema, which rejects them after the overlay.
fn require_overridable(table: &[(&str, OnInstall)], config: &Value) -> Result<()> {
	for (field, class) in table {
		if config.get(*field).is_none() {
			continue;
		}
		match class {
			OnInstall::Overridable => {}
			OnInstall::Dependency => return Err(requires_binding()),
			OnInstall::Protected => {
				return Err(Error::Invalid(format!(
					"installation config cannot override {field}"
				)));
			}
		}
	}
	Ok(())
}

/// Maps each Tenant Secret a package declares to the installing Tenant's own.
fn fill_secrets(
	entry: &mut Entry,
	declared: &[String],
	chosen: &BTreeMap<String, String>,
) -> Result<()> {
	if declared.len() != chosen.len() || declared.iter().any(|slot| !chosen.contains_key(slot)) {
		return Err(Error::Invalid(format!(
			"choose one of your Tenant Secrets for each the package declares: {}",
			declared.join(", ")
		)));
	}
	for name in chosen.values() {
		aidash_domain::tenant_secrets::validate_name(name)?;
	}
	if let Some(slot) = aidash_domain::tenant_secrets::definition_secret(entry) {
		let target = chosen.get(&slot).ok_or_else(|| {
			Error::Invalid("the package names an undeclared Tenant Secret".into())
		})?;
		aidash_domain::tenant_secrets::rename_definition_secret(entry, target);
	}
	Ok(())
}
pub async fn private_context(scope: &mut dyn DefinitionScope, entry: &Entry) -> Result<()> {
	if entry.kind != "agent" {
		return Ok(());
	}
	let config: AgentConfig = AgentConfig::from_stored(entry.config.clone())?;
	for binding in config.bindings.iter().filter(|b| {
		matches!(
			b.kind,
			aidash_domain::registry::bindings::BindingKind::Source
				| aidash_domain::registry::bindings::BindingKind::Memory
		)
	}) {
		let source = scope
			.catalog(&binding.target.local(), "registry.read")
			.await?;
		let Some(context) =
			aidash_domain::registry::bindings::sources::validate_definition(&source)?
		else {
			continue;
		};
		if let aidash_domain::registry::bindings::sources::NativeSource::ReferenceAttachments {
			references,
		} = context.source
		{
			for attachment in references {
				scope
					.require_reference_read(attachment.reference_id)
					.await?;
			}
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;

struct Bindings<'a> {
	scope: &'a mut dyn DefinitionScope,
	node: &'a str,
}
#[async_trait::async_trait]
impl crate::ports::bindings::BindingCatalog for Bindings<'_> {
	async fn definition(
		&mut self,
		reference: &aidash_domain::registry::bindings::QualifiedRef,
	) -> Result<Entry> {
		if reference.registry_deployment != self.node {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		local(self.scope, &reference.local()).await
	}
	async fn installation(
		&mut self,
		projection: &aidash_domain::registry::Projection,
	) -> Result<()> {
		if projection.tenant != self.scope.tenant() || projection.contract != 1 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let installation = self
			.scope
			.installation(&projection.installation)
			.await?
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
		if installation.tenant != projection.tenant
			|| projection.revision > installation.latest_revision
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		// Staging validates exact, readable dependencies before activation.
		// Execution admission separately requires active, individually approved
		// revisions; preparing an Agent must not grant or imply that authority.
		self.scope
			.require_installation_read(&installation, projection.revision)
			.await?;
		let revision = self
			.scope
			.revision(&installation.id, projection.revision)
			.await?;
		if revision.entry.installation.as_ref() != Some(projection) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		Ok(())
	}
	async fn source(&mut self, entry: &Entry) -> Result<()> {
		if entry.kind == "skill" {
			return Ok(());
		}
		require_reference_files(self.scope, entry).await
	}
}
/// Whoever registers a Source must be able to read every Reference file it binds.
async fn require_reference_files(scope: &mut dyn DefinitionScope, entry: &Entry) -> Result<()> {
	let Some(source) = aidash_domain::registry::bindings::sources::validate_definition(entry)?
	else {
		return Ok(());
	};
	if let aidash_domain::registry::bindings::sources::NativeSource::ReferenceAttachments {
		references,
	} = source.source
	{
		for reference in references {
			scope.require_reference_read(reference.reference_id).await?;
		}
	}
	Ok(())
}
