//! Registry discovery, admission, publication and immutable Run binding.
use crate::{
	Error, Result,
	ports::registry::{DefinitionLookup, DefinitionWriter, RegistrationScope, RegistryRead},
};
use aidash_domain::{
	context::source::SourceDeclaration,
	model::{CacheMode, ModelConfig},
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
				return Err(Error::Invalid(
					"bundle member belongs to another Registry Deployment".into(),
				));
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
			return Err(Error::Invalid(
				"tool belongs to another Registry Deployment".into(),
			));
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
	if entry.binding_normalization.is_some() {
		return Err(Error::Invalid("Binding normalization is read-only".into()));
	}
	let selectors = selectors::has_selectors(&mut entry);
	// Check an existing `(tenant, principal, key)` idempotency record before
	// registration pin checks, selector pinning, and Agent normalization so
	// retransmissions of an already-committed pre-0138 keyed request (even
	// carrying retired fields or 1.0.0 pins) replay the stored definition while
	// new keys stay strictly validated (ADR 0272).
	if tracked
		&& let Some(key) = key
		&& let Some(saved) = scope.replay_selectors(&entry, key).await?
	{
		return Ok(saved);
	}
	validation::check_registration_pins(&entry)?;
	if tracked && selectors {
		scope.assign_id(&mut entry, key).await?;
		scope.authorize(&entry).await?;
	}
	selectors::pin(scope, &mut entry, node).await?;
	if tracked && !selectors {
		scope.assign_id(&mut entry, key).await?;
		scope.authorize(&entry).await?;
	}
	// The caller receives the definition as stored, defaults included.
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
	let inserted = register_definition(scope, validation, &entry, node).await?;
	if tracked && inserted {
		scope
			.append_event(
				"registry.registered",
				json!({"id":entry.id,"version":entry.version,"kind":entry.kind}),
			)
			.await?;
	}
	if !inserted && entry.kind == "agent" {
		return scope.definition(&entry.id, &entry.version).await;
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

/// New Agents omit `prompt_cache` to cache or say `off` (ADR 0115). Replaying a
/// registration that stored `explicit` stays idempotent.
pub(crate) async fn reject_explicit_prompt_cache(
	scope: &mut dyn DefinitionLookup,
	entry: &Entry,
) -> Result<()> {
	if !entry.says_explicit_prompt_cache()
		|| scope
			.definition(&entry.id, &entry.version)
			.await
			.is_ok_and(|stored| stored.says_explicit_prompt_cache())
	{
		return Ok(());
	}
	Err(Error::Invalid(
		"Agent prompt_cache \"explicit\" is no longer accepted: omit prompt_cache to use prompt caching, or set \"off\""
			.into(),
	))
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
	reject_explicit_prompt_cache(scope, &entry).await?;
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
/// - Agents do not get `prompt_cache`: omitted means enabled, decided per Run
///   (ADR 0115). An Agent stored with `explicit` keeps it on replay.
pub async fn apply_definition_defaults(scope: &mut dyn DefinitionLookup, entry: &mut Entry) {
	if !may_take_defaults(entry) {
		return;
	}
	let stored = stored_config(scope, entry).await;
	write_defaults(entry, stored.as_ref());
}

/// [`apply_definition_defaults`] for a definition that is not stored under its
/// own id yet, such as a Marketplace copy, which gets its id when it is staged.
pub(crate) fn apply_new_definition_defaults(entry: &mut Entry) {
	if may_take_defaults(entry) {
		write_defaults(entry, None);
	}
}

/// Give `copy` the values `stored` holds for every default that `declared`, the
/// configuration both were made from, leaves out. A later release may default
/// such a field differently, or an earlier one not at all, and neither makes an
/// unchanged copy a different one.
pub(crate) fn keep_stored_defaults(copy: &mut Entry, declared: &Value, stored: &Entry) {
	let (declared, copy, stored, table) = match copy.kind.as_str() {
		"agent" => (
			Some(declared),
			Some(&mut copy.config),
			Some(&stored.config),
			fields::AGENT_REGISTRATION,
		),
		"model" => (
			Some(declared),
			Some(&mut copy.config),
			Some(&stored.config),
			fields::MODEL_REGISTRATION,
		),
		"source" | "memory" => (
			declared.get(DECLARATION),
			copy.config.get_mut(DECLARATION),
			stored.config.get(DECLARATION),
			fields::SOURCE_REGISTRATION,
		),
		_ => return,
	};
	let (Some(declared), Some(copy), Some(stored)) = (
		declared,
		copy.and_then(Value::as_object_mut),
		stored.and_then(Value::as_object),
	) else {
		return;
	};
	for (field, class) in table {
		if !has_default(class) || !omits(declared, field) {
			continue;
		}
		match stored.get(*field) {
			Some(value) => copy.insert((*field).to_owned(), value.clone()),
			None => copy.remove(*field),
		};
	}
}

const DECLARATION: &str = "context_source";

/// Whether any default could apply. A definition without one reads nothing; a
/// config this cannot read is reported by validation.
fn may_take_defaults(entry: &Entry) -> bool {
	if !entry.config.is_object() {
		return false;
	}
	match entry.kind.as_str() {
		"agent" => true,
		"model" => omits_a_default(&entry.config, fields::MODEL_REGISTRATION),
		"source" | "memory" => entry.config.get(DECLARATION).is_some_and(|declaration| {
			// Serde also reads a struct from an array, which has no field to pin.
			declaration.is_object()
				&& omits_a_default(declaration, fields::SOURCE_REGISTRATION)
				&& serde_json::from_value::<SourceDeclaration>(declaration.clone()).is_ok()
		}),
		_ => false,
	}
}

fn write_defaults(entry: &mut Entry, stored: Option<&Value>) {
	match entry.kind.as_str() {
		"agent" => write_agent_defaults(&mut entry.config, stored),
		"model" => write_model_defaults(&mut entry.config, stored),
		"source" | "memory" => pin_policies(
			&mut entry.config[DECLARATION],
			stored.and_then(|stored| stored.get(DECLARATION)),
			fields::SOURCE_REGISTRATION,
		),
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

/// Whether registration fills the field when a definition leaves it out.
fn has_default(class: &OnRegister) -> bool {
	matches!(class, OnRegister::Pinned(_) | OnRegister::Derived)
}

/// Whether [`write_defaults`] could write anything into `config`.
fn omits_a_default(config: &Value, table: &[(&str, OnRegister)]) -> bool {
	table
		.iter()
		.any(|(field, class)| has_default(class) && omits(config, field))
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

fn write_model_defaults(config: &mut Value, stored: Option<&Value>) {
	pin_policies(config, stored, fields::MODEL_REGISTRATION);
	let Ok(model) = serde_json::from_value::<ModelConfig>(config.clone()) else {
		return;
	};
	let cache_mode = model
		.explicit_cache_by_default()
		.then(|| json!(CacheMode::Explicit));
	let wire_api = model.default_wire_api().map(|api| json!(api));
	write_derived(config, stored, "cache_mode", cache_mode);
	write_derived(config, stored, "wire_api", wire_api);
}

fn write_agent_defaults(config: &mut Value, stored: Option<&Value>) {
	if config.get("model").is_none() && stored.is_none_or(|stored| stored.get("model").is_some()) {
		config["model"] = Value::Null;
	}
	pin_policies(config, stored, fields::AGENT_REGISTRATION);
	// Omission means enabled, so a new Agent stores nothing (ADR 0115). One
	// stored before #2133 may say `explicit`, and a replay keeps it.
	let kept = stored
		.and_then(|stored| stored.get("prompt_cache"))
		.filter(|stored| *stored == "explicit")
		.cloned();
	write_derived(config, stored, "prompt_cache", kept);
}

/// Write `derived` into a `field` that `config` omits. The stored definition
/// decides when it omits the field too, down to an explicit `null`. A new
/// definition never stores `null`: it says nothing that omission does not, and
/// the database refuses it for `cache_mode`.
fn write_derived(config: &mut Value, stored: Option<&Value>, field: &str, derived: Option<Value>) {
	if !omits(config, field) {
		return;
	}
	let value = match stored.filter(|stored| omits(stored, field)) {
		Some(stored) => stored.get(field).cloned(),
		None => derived,
	};
	match (value, config.as_object_mut()) {
		(Some(value), Some(config)) => {
			config.insert(field.to_owned(), value);
		}
		(None, Some(config)) => {
			config.remove(field);
		}
		(_, None) => {}
	}
}

#[cfg(test)]
mod tests;

pub mod personal;

pub mod agent_plugin_import;

pub mod skill_import;

pub mod workbench;
