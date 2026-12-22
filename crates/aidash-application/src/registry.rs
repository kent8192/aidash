//! Registry discovery, admission, publication and immutable Run binding.
use crate::{
	Error, Result,
	ports::registry::{DefinitionLookup, DefinitionWriter, RegistrationScope, RegistryRead},
};
use aidash_domain::{
	context::source::SourceDeclaration,
	model::{CacheMode, ModelConfig},
	projection::PromptCache,
	registry::{
		Entry, Search,
		fields::{self, OnRegister},
	},
	tool::ToolConfig,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub mod bindings;
pub mod office;
mod selectors;
pub mod system;
pub mod validation;
pub use validation::DefinitionValidation;

pub async fn list(scope: &mut dyn RegistryRead, search: &Search) -> Result<Vec<Entry>> {
	let rows = scope.definitions(search.kind.as_deref(), 0, None).await?;
	let mut entries = Vec::new();
	for row in rows {
		let entry: Entry = serde_json::from_value(row.metadata)?;
		if search.matches(&entry) {
			entries.push(entry);
		}
	}
	Ok(entries)
}
/// Runtime resource adapters read immutable documents. Executable graph
/// selection is exclusively the persisted Run Binding snapshot.
pub async fn get_for_run(
	scope: &mut dyn DefinitionLookup,
	run: impl Into<aidash_domain::RunMetadata>,
	id: &str,
	version: &str,
) -> Result<Entry> {
	let run = run.into();
	let root = scope.definition(&run.agent_id, &run.agent_version).await?;
	let _ = root;
	scope.definition(id, version).await
}

pub async fn validate_references(
	scope: &mut dyn DefinitionLookup,
	validation: &DefinitionValidation,
	entry: &Entry,
	node: &str,
) -> Result<()> {
	validation.validate_in(entry, true)?;
	if entry.kind == "source"
		&& let Some(aidash_domain::registry::bindings::sources::NativeContext {
			source:
				aidash_domain::registry::bindings::sources::NativeSource::ReferenceAttachments {
					references,
				},
			..
		}) = aidash_domain::registry::bindings::sources::validate_definition(entry)?
	{
		for reference in references {
			scope.require_reference_read(reference.reference_id).await?;
		}
	}
	// A Tenant Secret goes only to the hosts it records (ADR 0051). A personal-only
	// definition names the person's own secret: only the name is validated here and
	// the hosts are enforced against that row at dispatch (ADR 0100).
	if aidash_domain::tenant_secrets::definition_personal_only(entry)
		&& let Some(name) = aidash_domain::tenant_secrets::definition_secret(entry)
	{
		aidash_domain::tenant_secrets::validate_name(&name)?;
	}
	if let Some((name, endpoint)) = aidash_domain::tenant_secrets::definition_shared_target(entry) {
		let hosts = scope.tenant_secret_hosts(&name).await?;
		crate::tenant_secrets::admit(&name, &endpoint, hosts.as_deref())?;
	}
	// A remote server of an Agent Plugin that may use the shared secret is checked as a Registry
	// tool is; a personal-only one is checked against the person's own row at dispatch.
	for (name, endpoint) in aidash_domain::tenant_secrets::plugin_shared_targets(entry) {
		let hosts = scope.tenant_secret_hosts(&name).await?;
		crate::tenant_secrets::admit(&name, &endpoint, hosts.as_deref())?;
	}
	if entry.kind == "bundle" {
		let bundle: aidash_domain::registry::bindings::BundleConfig =
			serde_json::from_value(entry.config.clone())?;
		for member in bundle.members {
			if member.registry_deployment != node {
				return Err(Error::Forbidden);
			}
			let definition = scope.definition(&member.id, &member.version).await?;
			if !matches!(definition.kind.as_str(), "tool" | "bundle") {
				return Err(Error::Invalid(
					"bundle member must be a Tool or bundle".into(),
				));
			}
		}
	}
	if entry.kind == "tool" && aidash_domain::tool::legacy_config(&entry.config)?.is_none() {
		let descriptor: aidash_domain::tool::providers::ToolDescriptor =
			serde_json::from_value(entry.config.clone())?;
		if descriptor.registry_deployment != node {
			return Err(Error::Forbidden);
		}
		if let Some(lifecycle) = descriptor.lifecycle {
			for (reference, suffix) in [(lifecycle.poll, "poll"), (lifecycle.cancel, "cancel")] {
				let companion = scope.definition(&reference.id, &reference.version).await?;
				let companion: aidash_domain::tool::providers::ToolDescriptor =
					serde_json::from_value(companion.config)?;
				let operation = format!(
					"{}_{suffix}",
					aidash_domain::tool::providers::lifecycle_stem(&descriptor.operation)
				);
				if companion.provider != descriptor.provider
					|| companion.operation != operation
					|| companion.lifecycle.is_some()
				{
					return Err(Error::Invalid(
						"lifecycle companion differs from the provider operation".into(),
					));
				}
			}
		}
	}
	if entry.kind == "agent" {
		let snapshot = bindings::resolve(
			&mut bindings::catalog::LookupCatalog {
				definitions: scope,
				node,
			},
			validation,
			aidash_domain::registry::bindings::QualifiedRef {
				registry_deployment: node.into(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			},
			entry,
			false,
		)
		.await?;
		if !entry.config["model"].is_null() {
			validation.bound_prompt_headroom(&snapshot, &Value::Null)?;
		}
	}
	let memory_references = match entry.kind.as_str() {
		"memory" | "source" if entry.config.get("schema_version").is_some() => vec![],
		"memory" => {
			let config: aidash_domain::memory::ProviderConfig =
				serde_json::from_value(entry.config.clone())?;
			let mut references = Vec::new();
			for role in [
				config.policy.extraction,
				config.policy.derivation,
				config.policy.reflection,
			] {
				if let aidash_domain::memory::RoleModel::Entry(reference) = role {
					references.push((reference, "model"));
				}
			}
			if let Some(reference) = config.policy.embedding {
				references.push((reference, "embedding"));
			}
			references.push((config.policy.reranker, "reranker"));
			references.push((config.policy.tokenizer, "tokenizer"));
			references
		}
		"source" => {
			let config: aidash_domain::memory::SourceConfig =
				serde_json::from_value(entry.config.clone())?;
			vec![(config.memory, "memory")]
		}
		"reranker" => match serde_json::from_value::<aidash_domain::memory::RerankerConfig>(
			entry.config.clone(),
		)? {
			aidash_domain::memory::RerankerConfig::Model { model } => vec![(model, "model")],
			aidash_domain::memory::RerankerConfig::Rrf => vec![],
		},
		_ => vec![],
	};
	for (reference, kind) in memory_references {
		let referenced = scope.definition(&reference.id, &reference.version).await?;
		// Memory role references need a Tenant Registry row. The built-in
		// Memory and its internal roles are available only as declarations.
		let declared_only = aidash_domain::registry::bindings::memory_defaults::definition(
			&reference.id,
			&reference.version,
		)?
		.is_some();
		if referenced.kind != kind || referenced.installation.is_some() || declared_only {
			return Err(Error::Invalid(format!(
				"memory role {} requires an immutable local {kind} definition",
				reference.id
			)));
		}
		validation.validate_stored(&referenced, true)?;
		if entry.kind == "memory" && kind == "embedding" {
			let provider: aidash_domain::memory::ProviderConfig =
				serde_json::from_value(entry.config.clone())?;
			let embedding: aidash_domain::semantic::EmbeddingConfig =
				serde_json::from_value(referenced.config.clone())?;
			aidash_domain::memory::graph::validate_capacity(
				&provider.policy.bounds,
				embedding.dimensions,
			)?;
		}
		if entry.kind == "source" {
			let source: aidash_domain::memory::SourceConfig =
				serde_json::from_value(entry.config.clone())?;
			let provider: aidash_domain::memory::ProviderConfig =
				serde_json::from_value(referenced.config)?;
			if source.max_tokens > provider.policy.bounds.max_context_tokens {
				return Err(Error::Invalid(
					"source context cap exceeds its memory provider cap".into(),
				));
			}
		}
	}
	let transport = if entry.kind == "tool" {
		match aidash_domain::tool::legacy_config(&entry.config)? {
			Some(transport) => Some(transport),
			None => {
				serde_json::from_value::<aidash_domain::tool::providers::ToolDescriptor>(
					entry.config.clone(),
				)
				.map_err(|error| Error::Invalid(error.to_string()))?
				.transport
			}
		}
	} else {
		None
	};
	if let Some(ToolConfig::Agent { node_id, agent }) = transport
		&& node_id == node
		&& scope
			.executor_kind(&agent.id, &agent.version)
			.await?
			.as_deref()
			!= Some("agent")
	{
		return Err(Error::Invalid(
			"agent tool executor must reference a local agent".into(),
		));
	}
	Ok(())
}

pub async fn register(
	scope: &mut dyn RegistrationScope,
	validation: &DefinitionValidation,
	mut entry: Entry,
	key: Option<Uuid>,
	tracked: bool,
	node: &str,
) -> Result<Entry> {
	system::reject_owner_definition(&entry)?;
	validation::check_registration_pins(&entry)?;
	if entry.binding_normalization.is_some() {
		return Err(Error::Invalid("Binding normalization is read-only".into()));
	}
	let selectors = selectors::has_selectors(&mut entry);
	if tracked && selectors {
		if let Some(key) = key
			&& let Some(saved) = scope.replay_selectors(&entry, key).await?
		{
			return Ok(saved);
		}
		scope.assign_id(&mut entry, key).await?;
		scope.authorize(&entry).await?;
	}
	selectors::pin(scope, &mut entry, node).await?;
	bindings::normalize_agent(
		&mut bindings::catalog::LookupCatalog {
			definitions: scope,
			node,
		},
		&mut entry,
		node,
	)
	.await?;
	if tracked && !selectors {
		scope.assign_id(&mut entry, key).await?;
		scope.authorize(&entry).await?;
	}
	// The caller receives the definition as stored, defaults included.
	apply_definition_defaults(scope, &mut entry).await;
	let inserted = register_definition(scope, validation, &entry, node).await?;
	if tracked && inserted {
		scope
			.append_event(
				"registry.registered",
				json!({"id":entry.id,"version":entry.version,"kind":entry.kind}),
			)
			.await?;
	}
	Ok(entry)
}

/// External services are made available to a Scratch Space, never bound by an
/// Agent (#738). Registered versions that still carry the legacy Binding keep
/// it, since their digests are pinned; nothing reads it any more, so it grants
/// nothing. A new registration may not add one.
fn reject_external_service_bindings(entry: &Entry) -> Result<()> {
	if entry.kind != "agent" {
		return Ok(());
	}
	// Read loosely: a malformed config keeps the error normalization gives it.
	let binds_service = entry.config["bindings"].as_array().is_some_and(|bindings| {
		bindings
			.iter()
			.any(|binding| binding["kind"] == "external_service")
	});
	if binds_service {
		return Err(Error::Invalid(
			"External services are made available to a Scratch Space, not bound by an Agent (#738)"
				.into(),
		));
	}
	Ok(())
}

pub async fn register_definition(
	scope: &mut dyn DefinitionWriter,
	validation: &DefinitionValidation,
	entry: &Entry,
	node: &str,
) -> Result<bool> {
	system::reject_owner_definition(entry)?;
	validation::check_registration_pins(entry)?;
	reject_external_service_bindings(entry)?;
	if entry.kind == "model" {
		// A refused model reads nothing, not even for its defaults.
		validation.validate_in(entry, true)?;
	}
	let mut entry = entry.clone();
	selectors::pin(scope, &mut entry, node).await?;
	apply_definition_defaults(scope, &mut entry).await;
	bindings::normalize_agent(
		&mut bindings::catalog::LookupCatalog {
			definitions: scope,
			node,
		},
		&mut entry,
		node,
	)
	.await?;
	validate_references(scope, validation, &entry, node).await?;
	scope.insert_definition(&entry).await
}

/// The versioned policies and derived wire and cache settings a new definition
/// gets when it names none (ADR 0249, ADR 0251).
/// The values are written into the definition, so its bytes, digest and every
/// Binding snapshot pin them. Stored definitions are never rewritten (ADR 0093):
/// when this id and version are already registered, a field the stored
/// definition omits stays omitted, so replaying a registration made before these
/// defaults remains idempotent. Applying the defaults twice changes nothing, so
/// callers apply them to the entry they return or test, and
/// [`register_definition`] applies them again before the insert.
///
/// - [`fields`] says which policies are pinned for every Agent and for the
///   `context_source` declaration of a Source or a Memory provider.
/// - A model on an allowlisted OpenRouter route declares `explicit` caching
///   (ADR 0115).
/// - An OpenRouter Provider Credential model declares the wire API its family
///   was found at parity on, `responses` or `chat` (ADR 0251).
/// - On models that accept cache breakpoints, Agents default to explicit caching.
pub async fn apply_definition_defaults(scope: &mut dyn DefinitionLookup, entry: &mut Entry) {
	if !entry.config.is_object() {
		return;
	}
	match entry.kind.as_str() {
		"agent" => apply_agent_defaults(scope, entry).await,
		"model" => apply_model_defaults(scope, entry).await,
		"source" | "memory" => apply_source_defaults(scope, entry).await,
		_ => {}
	}
}

/// The definition already registered under this id and version. Absent or
/// unreadable is `None`: registration reports the real error later.
async fn stored_config(scope: &mut dyn DefinitionLookup, entry: &Entry) -> Option<Value> {
	if entry.id.is_empty() {
		return None;
	}
	scope
		.definition(&entry.id, &entry.version)
		.await
		.ok()
		.filter(|stored| stored.kind == entry.kind)
		.map(|stored| stored.config)
}

/// An explicit `null` reads as omitted, so it pins nothing either.
fn omits(config: &Value, field: &str) -> bool {
	config.get(field).is_none_or(Value::is_null)
}

/// Whether [`pin_policies`] could write anything into `config`.
fn omits_a_pinned_policy(config: &Value, table: &[(&str, OnRegister)]) -> bool {
	table
		.iter()
		.any(|(field, class)| matches!(class, OnRegister::Pinned(_)) && omits(config, field))
}

/// Write every pinned policy that `config` omits, unless `stored` omits it too.
fn pin_policies(config: &mut Value, stored: Option<&Value>, table: &[(&str, OnRegister)]) {
	for (field, class) in table {
		if let OnRegister::Pinned(latest) = class
			&& omits(config, field)
			&& !stored.is_some_and(|stored| omits(stored, field))
		{
			config[*field] = latest();
		}
	}
}

async fn apply_source_defaults(scope: &mut dyn DefinitionLookup, entry: &mut Entry) {
	const DECLARATION: &str = "context_source";
	// A declaration this cannot read is reported by validation.
	if !entry.config.get(DECLARATION).is_some_and(|declaration| {
		omits_a_pinned_policy(declaration, fields::SOURCE_REGISTRATION)
			&& serde_json::from_value::<SourceDeclaration>(declaration.clone()).is_ok()
	}) {
		return;
	}
	let stored = stored_config(scope, entry).await;
	pin_policies(
		&mut entry.config[DECLARATION],
		stored.as_ref().and_then(|stored| stored.get(DECLARATION)),
		fields::SOURCE_REGISTRATION,
	);
}

async fn apply_model_defaults(scope: &mut dyn DefinitionLookup, entry: &mut Entry) {
	// Reads nothing for a model this does not apply to; a config this cannot
	// read is reported by validation.
	let derived = model_defaults(&entry.config);
	if derived.is_empty() && !omits_a_pinned_policy(&entry.config, fields::MODEL_REGISTRATION) {
		return;
	}
	let stored = stored_config(scope, entry).await;
	pin_policies(
		&mut entry.config,
		stored.as_ref(),
		fields::MODEL_REGISTRATION,
	);
	for (field, value) in derived {
		if stored
			.as_ref()
			.is_none_or(|stored| stored.get(field).is_some())
		{
			entry.config[field] = value;
		}
	}
}

async fn apply_agent_defaults(scope: &mut dyn DefinitionLookup, entry: &mut Entry) {
	let stored = stored_config(scope, entry).await;
	let stored_omits = |field: &str| {
		stored
			.as_ref()
			.is_some_and(|stored| stored.get(field).is_none())
	};
	if entry.config.get("model").is_none() && !stored_omits("model") {
		entry.config["model"] = Value::Null;
	}
	let model = entry.config.get("model").and_then(|model| {
		Some((
			model.get("id")?.as_str()?.to_owned(),
			model.get("version")?.as_str()?.to_owned(),
		))
	});
	// An unknown or invalid model is reported by reference validation.
	let model = match model {
		Some((id, version)) => match scope.definition(&id, &version).await {
			Ok(model) if model.kind == "model" => ModelConfig::from_stored(model.config).ok(),
			_ => None,
		},
		None => None,
	};
	pin_policies(
		&mut entry.config,
		stored.as_ref(),
		fields::AGENT_REGISTRATION,
	);
	if entry.config.get("prompt_cache").is_none()
		&& !stored_omits("prompt_cache")
		&& model
			.as_ref()
			.is_some_and(ModelConfig::accepts_cache_breakpoints)
	{
		entry.config["prompt_cache"] = json!(PromptCache::Explicit);
	}
}

/// The defaults for the fields a model definition leaves out.
fn model_defaults(config: &Value) -> Vec<(&'static str, Value)> {
	let Ok(model) = serde_json::from_value::<ModelConfig>(config.clone()) else {
		return vec![];
	};
	[
		(
			"cache_mode",
			model
				.explicit_cache_by_default()
				.then(|| json!(CacheMode::Explicit)),
		),
		("wire_api", model.default_wire_api().map(|api| json!(api))),
	]
	.into_iter()
	.filter(|(field, _)| config.get(field).is_none())
	.filter_map(|(field, value)| Some((field, value?)))
	.collect()
}

#[cfg(test)]
mod tests;

pub mod personal;

pub mod agent_plugin_import;

pub mod skill_import;

pub mod workbench;
