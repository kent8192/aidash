//! Definition admission validates definitions without resolving any secret.
use crate::{
	Error, Result,
	ports::{bindings::ProviderCatalog, registry::CoreToolCatalog},
	provider_access::KeylessAccess,
};
use aidash_domain::exposure::{self, CapabilityIdentity, ExposureState};
use aidash_domain::registry::rules::skill_instructions;
use aidash_domain::{
	agent_plugin::McpServer,
	configuration::validate_endpoint,
	context::source::QueryPolicy,
	keyless::Destination,
	model::ModelConfig,
	nodes::DeploymentId,
	registry::{AgentConfig, Entry},
	tool::ToolConfig,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// A tool never names a Deployment secret: the value would go to an endpoint
/// the definition's author chose (#296).
fn reject_deployment_secret(transport: Option<&Value>) -> Result<()> {
	if transport.is_some_and(|transport| transport.get("credential_env").is_some()) {
		return Err(Error::Invalid(
			"tool transports cannot name a Deployment secret".into(),
		));
	}
	Ok(())
}

enum EndpointRefusal {
	NonPublic,
	PlainHttp,
}

#[derive(Clone)]
pub struct DefinitionValidation {
	provider_credentials_enabled: bool,
	plan_store_available: bool,
	/// A Tenant chooses its tool endpoints, so they follow the Keyless endpoint
	/// rule (ADR 0036, #376). Without origins, only public addresses pass.
	keyless: KeylessAccess,
	tenant_secrets_enabled: bool,
	/// This Deployment serves Previews, so it offers the Live preview tools
	/// (ADR 0068). A Deployment without a preview domain offers none.
	preview_available: bool,
	egress_limits: aidash_domain::egress::Limits,
	core_tools: Arc<dyn CoreToolCatalog>,
}
/// Validate current registration fields before deserializing immutable pin types.
pub(crate) fn check_registration_pins(entry: &Entry) -> Result<()> {
	match entry.kind.as_str() {
		"model" if entry.config.get("projection_versions").is_some() => Err(Error::Invalid(
			"model field projection_versions has been removed. Models use native.".into(),
		)),
		"agent" => {
			for (field, allowed) in [
				("projection_version", &["native"][..]),
				("harness_contract", &["structured@3", "structured@4"][..]),
			] {
				if let Some(value) = entry.config.get(field)
					&& !value.is_null()
					&& !value.as_str().is_some_and(|pin| allowed.contains(&pin))
				{
					return Err(Error::Invalid(format!(
						"{field} value {value} is invalid or retired. Allowed values: {}.",
						allowed.join(", ")
					)));
				}
			}
			// Retired `capability_unload` and 1.0.0 exposure tool declarations (which
			// still describe retired byte budgets and unloading) are retained only for
			// historical Run/Agent compatibility; new registrations must use 1.1.0 (ADR 0272).
			if let Some(bindings) = entry.config.get("bindings").and_then(Value::as_array) {
				for binding in bindings {
					let id = binding.pointer("/target/id").and_then(Value::as_str);
					let version = binding.pointer("/target/version").and_then(Value::as_str);
					if id == Some("aidash.capability_unload") {
						return Err(Error::Invalid(
							"aidash.capability_unload has been retired (ADR 0272)".into(),
						));
					}
					if matches!(
						id,
						Some("aidash.capability_describe" | "aidash.capability_load")
					) && version == Some("1.0.0")
					{
						return Err(Error::Invalid(format!(
							"{}@1.0.0 has been retired for new Agents; use 1.1.0 (ADR 0272)",
							id.unwrap()
						)));
					}
				}
			}
			Ok(())
		}
		"memory" | "source" => {
			// Serde also reads a struct from an array of its fields, but the
			// policies are pinned and later queried by name.
			if entry
				.config
				.get("context_source")
				.is_some_and(|declaration| !declaration.is_object() && !declaration.is_null())
			{
				return Err(Error::Invalid("context_source must be an object".into()));
			}
			if let Some(value) = entry.config.pointer("/context_source/query")
				&& serde_json::from_value::<QueryPolicy>(value.clone()).is_err()
			{
				return Err(Error::Invalid(format!(
					"query value {value} is invalid or retired. Allowed values: {}.",
					json!(QueryPolicy::latest())
				)));
			}
			Ok(())
		}
		_ => Ok(()),
	}
}

impl DefinitionValidation {
	pub fn new(core_tools: Arc<dyn CoreToolCatalog>) -> Self {
		Self {
			provider_credentials_enabled: false,
			plan_store_available: false,
			keyless: KeylessAccess::default(),
			tenant_secrets_enabled: false,
			preview_available: false,
			egress_limits: aidash_domain::egress::Limits::default(),
			core_tools,
		}
	}
	/// Whether this Deployment serves Previews and therefore offers the Live
	/// preview tools (ADR 0068).
	pub fn with_preview_available(mut self, available: bool) -> Self {
		self.preview_available = available;
		self
	}

	pub fn preview_available(&self) -> bool {
		self.preview_available
	}

	/// The Deployment's permitted private origins. Every clone of `origins`
	/// shares one list, so origins added later still count.
	pub fn with_keyless_origins(mut self, origins: KeylessAccess) -> Self {
		self.keyless = origins;
		self
	}
	/// Why an endpoint at `origin` may not be called, or `None` when it may.
	fn refused_endpoint(&self, origin: &str) -> Result<Option<EndpointRefusal>> {
		Ok(match self.keyless.destination(origin)? {
			Destination::Forbidden => Some(EndpointRefusal::NonPublic),
			Destination::PublicOnly if !origin.starts_with("https://") => {
				Some(EndpointRefusal::PlainHttp)
			}
			Destination::Permitted | Destination::PublicOnly => None,
		})
	}
	fn validate_tool_endpoint(&self, endpoint: &str) -> Result<()> {
		let url =
			url::Url::parse(endpoint).map_err(|_| Error::Invalid("invalid endpoint URL".into()))?;
		match self.refused_endpoint(&url.origin().ascii_serialization())? {
			None => Ok(()),
			Some(EndpointRefusal::NonPublic) => Err(Error::Invalid(
				"TOOL_ENDPOINT_FORBIDDEN: a tool endpoint at a non-public address needs its origin in [keyless_endpoints] permitted_private_origins"
					.into(),
			)),
			Some(EndpointRefusal::PlainHttp) => Err(Error::Invalid(
				"TOOL_ENDPOINT_FORBIDDEN: tool endpoints require HTTPS unless the Deployment permits their origin"
					.into(),
			)),
		}
	}
	/// Remote MCP servers of the plugins an Agent takes in follow the same rule.
	fn validate_plugin_servers(
		&self,
		bindings: &aidash_domain::registry::bindings::AgentBindings,
	) -> Result<()> {
		for plugin in &bindings.agent_plugins {
			self.validate_agent_plugin(plugin)?;
		}
		for (_, server) in aidash_domain::agent_plugin::server_secrets(
			&bindings.agent_plugins,
			&bindings.agent_plugin_settings,
		) {
			if !self.tenant_secrets_enabled {
				return Err(Error::Invalid(
					"Tenant Secrets are not available on this Deployment".into(),
				));
			}
			// The value never travels in plaintext.
			aidash_domain::tenant_secrets::endpoint_host(server.url.as_str())?;
		}
		Ok(())
	}
	/// Enforce the Deployment's endpoint policy before an imported plugin is stored.
	pub fn validate_agent_plugin(
		&self,
		plugin: &aidash_domain::agent_plugin::AgentPluginRef,
	) -> Result<()> {
		for (name, server) in &plugin.servers {
			let McpServer::Remote(remote) = server else {
				continue;
			};
			let reason = match self.refused_endpoint(&remote.url.origin().ascii_serialization())? {
				None => continue,
				Some(EndpointRefusal::NonPublic) => "",
				Some(EndpointRefusal::PlainHttp) => " needs HTTPS unless its origin is permitted",
			};
			return Err(Error::Invalid(format!(
				"AGENT_PLUGIN_SERVER_FORBIDDEN: {}/{name}{reason}",
				plugin.name
			)));
		}
		Ok(())
	}
	pub fn with_egress_limits(mut self, limits: aidash_domain::egress::Limits) -> Self {
		self.egress_limits = limits;
		self
	}
	pub fn with_provider_credentials(mut self, configured: bool) -> Self {
		self.provider_credentials_enabled = configured;
		self
	}
	/// A Self-hosted PostgreSQL Store can hold Plan Tokens even while use is forbidden.
	pub fn with_plan_connections(mut self, store_available: bool) -> Self {
		self.plan_store_available = store_available;
		self
	}
	/// Tenant Secrets exist wherever the Secret Store can hold them: a
	/// PostgreSQL Store reads them locally, and Cloud and Dedicated route
	/// through the Tenant Secret broker (ADR 0051, ADR 0095).
	pub fn with_tenant_secrets(mut self, enabled: bool) -> Self {
		self.tenant_secrets_enabled = enabled;
		self
	}
	fn provider_source(&self, endpoint: &str, provider: &str, catalog: Option<&str>) -> Result<()> {
		self.grant_source(endpoint, provider, catalog, None)
	}
	fn grant_source(
		&self,
		endpoint: &str,
		provider: &str,
		catalog: Option<&str>,
		plan: Option<&str>,
	) -> Result<()> {
		aidash_domain::provider_credentials::validate_grants(endpoint, provider, catalog, plan)?;
		if catalog.is_some() && !self.provider_credentials_enabled {
			return Err(Error::Invalid("Secret Store is not configured".into()));
		}
		if plan.is_some() && !self.plan_store_available {
			return Err(Error::Invalid(
				"Plan Connections need a Self-hosted PostgreSQL Secret Store".into(),
			));
		}
		Ok(())
	}
	/// Why the Deployment cannot offer the provider an exact Tool needs, or
	/// `Ok(())` when it can.
	pub fn provider_available(&self, entry: &Entry) -> Result<()> {
		if entry.kind == "tool" && aidash_domain::tool::legacy_config(&entry.config)?.is_none() {
			let descriptor: aidash_domain::tool::providers::ToolDescriptor =
				serde_json::from_value(entry.config.clone())?;
			self.core_tools.provider_available(&descriptor)?;
		}
		Ok(())
	}

	/// Whether the Deployment has the Secret Store or Plan Connection feature a
	/// definition's model source names. A Tenant Secret slot itself is checked
	/// against the Tenant's active secrets by the caller.
	pub fn source_slot_available(&self, entry: &Entry) -> Result<bool> {
		if entry.kind == "model" {
			let model: aidash_domain::model::ModelConfig =
				aidash_domain::model::ModelConfig::from_stored(entry.config.clone())?;
			if model.provider_credential.is_some() && !self.provider_credentials_enabled {
				return Ok(false);
			}
			if model.plan_connection.is_some() && !self.plan_store_available {
				return Ok(false);
			}
		}
		Ok(true)
	}

	/// The 1.0.0 declarations of native tools that changed for #745.
	pub fn legacy_node_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		self.core_tools.legacy_specifications()
	}
	pub fn pre_scratch_node_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		self.core_tools.pre_scratch_specifications()
	}
	pub fn digest_skill_node_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		self.core_tools.digest_skill_specifications()
	}
	pub fn node_specifications(
		&self,
	) -> std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> {
		let mut specifications = crate::tools::builtins()
			.into_iter()
			.map(|(name, tool)| (name, tool.declaration()))
			.collect::<std::collections::BTreeMap<_, _>>();
		specifications.extend(self.core_tools.specifications(
			&aidash_domain::capabilities::CoreCapabilities {
				outbound: false,
				files: true,
				shell: true,
				python: true,
				patch: true,
				skills: true,
				sharing: true,
				external_agent: true,
			},
		));
		let external_agent = crate::external_agent::specification();
		specifications.insert(external_agent.name.clone(), external_agent);
		specifications
	}
	pub fn validate_in(&self, e: &Entry, local: bool) -> Result<()> {
		check_registration_pins(e)?;
		self.validate_definition(e, local, false)
	}

	/// References to immutable definitions can contain fields retired since registration.
	pub(super) fn validate_stored(&self, e: &Entry, local: bool) -> Result<()> {
		self.validate_definition(e, local, true)
	}

	fn validate_definition(&self, e: &Entry, local: bool, stored: bool) -> Result<()> {
		aidash_domain::registry::rules::validate_metadata(e, local)?;
		match e.kind.as_str() {
			"playbook" => {
				let playbook = aidash_domain::playbook::Playbook::decode(&e.config.to_string())
					.map_err(Error::InvalidDocument)?;
				let violations = playbook.violations();
				if !violations.is_empty() {
					return Err(Error::InvalidDocument(violations));
				}
			}
			"external_service" => {
				let service = aidash_domain::egress::definition(e)?;
				if let Some(limits) = service.limits {
					limits.lower_than(self.egress_limits)?;
				}
				if service.secret.is_some() && !self.tenant_secrets_enabled {
					return Err(Error::Invalid("Tenant Secrets are unavailable".into()));
				}
			}
			"decider" => {
				let config: aidash_domain::decision::DeciderConfig =
					serde_json::from_value(e.config.clone()).map_err(|error| {
						Error::Invalid(format!("invalid Decider config: {error}"))
					})?;
				config.validate()?;
				if local && !self.provider_credentials_enabled {
					return Err(Error::Invalid("Secret Store is not configured".into()));
				}
			}
			"memory" | "source" if e.config.get("schema_version").is_some() => {
				let descriptor: aidash_domain::registry::bindings::sources::NativeContext =
					serde_json::from_value(e.config.clone())?;
				descriptor.validate(&e.kind)?;
			}

			"memory" => {
				serde_json::from_value::<aidash_domain::memory::ProviderConfig>(e.config.clone())?
					.policy
					.validate()?
			}
			"source" => {
				let config: aidash_domain::memory::SourceConfig =
					serde_json::from_value(e.config.clone())?;
				if config.max_tokens == 0
					|| config.max_tokens > i32::MAX as usize
					|| config.memory.id.is_empty()
					|| semver::Version::parse(&config.memory.version).is_err()
				{
					return Err(Error::Invalid(
						"memory source requires a versioned provider and positive context cap"
							.into(),
					));
				}
			}
			"reranker" => {
				let config: aidash_domain::memory::RerankerConfig =
					serde_json::from_value(e.config.clone())?;
				if let aidash_domain::memory::RerankerConfig::Model { model } = config
					&& (model.id.is_empty() || semver::Version::parse(&model.version).is_err())
				{
					return Err(Error::Invalid(
						"reranker requires an exact model version".into(),
					));
				}
			}
			"tokenizer" => {
				serde_json::from_value::<aidash_domain::memory::TokenizerConfig>(e.config.clone())?;
			}
			"embedding" => self.validate_embedding(
				&serde_json::from_value(e.config.clone())
					.map_err(|e| Error::Invalid(e.to_string()))?,
			)?,
			"model" => {
				let m: ModelConfig = if stored {
					ModelConfig::from_stored(e.config.clone())?
				} else {
					serde_json::from_value(e.config.clone())
						.map_err(|error| Error::Invalid(error.to_string()))?
				};
				// A plan model names `chatgpt`, a Provider Credential model
				// `openrouter` and a Keyless endpoint `openai_compatible` (#1169).
				m.validate_provider_grant()?;
				let provider = if m.uses_plan_connection() {
					"chatgpt"
				} else if m.provider_credential.is_some() {
					"openrouter"
				} else {
					aidash_domain::model::OPENAI_COMPATIBLE
				};
				if m.provider != provider
					|| m.model_id.trim().is_empty()
					|| m.context_window < 2048
					|| m.provider_max_output_tokens == Some(0)
					|| (m.provider != "openai_compatible" && m.provider_max_output_tokens.is_none())
					|| !m.modalities.iter().any(|m| m == "text")
				{
					return Err(Error::Invalid(
					"model requires openrouter with provider_credential, chatgpt with plan_connection or openai_compatible for a Keyless endpoint, model_id, text modality, context_window >= 2048 and positive provider_max_output_tokens (optional for Keyless)"
						.into(),
				));
				}
				m.request_timeout()?;
				m.stream_stall_timeout()?;
				m.validate_cache_mode()?;
				m.validate_provider_route()?;
				m.validate_wire_api()?;
				m.validate_model_family()?;
				m.validate_compaction_threshold()?;
				if m.provider == "openrouter" {
					aidash_domain::tool::provider_tools::reject_implicit_tools(&m.model_id)?;
				}
				m.validate_model_variant()?;

				if m.provider_credential.is_some() || m.plan_connection.is_some() {
					aidash_domain::provider_credentials::validate_model_id(&m.model_id)?;
				}
				m.validate_plan_usage()?;
				for route in &m.media_routes {
					if route.tag.is_empty()
						|| !route
							.tag
							.bytes()
							.all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte))
						|| route.formats.is_empty()
						|| route.source.trim().is_empty()
						|| route.verified_at >= route.expires_at
						|| route.formats.iter().any(|format| {
							!matches!(
								format.as_str(),
								"image/png"
									| "image/jpeg" | "image/gif"
									| "image/webp" | "wav" | "mp3"
									| "m4a" | "aac" | "ogg" | "webm"
									| "flac"
							)
						}) {
						return Err(Error::Invalid("invalid media route evidence".into()));
					}
				}
				self.grant_source(
					&m.endpoint,
					&m.provider,
					m.provider_credential.as_deref(),
					m.plan_connection.as_deref(),
				)?;
			}
			"agent" => {
				let input: aidash_domain::registry::bindings::AgentBindings = if stored {
					aidash_domain::registry::bindings::AgentBindings::from_stored(e.config.clone())?
				} else {
					serde_json::from_value(e.config.clone())?
				};
				input.validate()?;
				self.validate_plugin_servers(&input)?;
			}
			"tool" if aidash_domain::tool::legacy_config(&e.config)?.is_some() => {
				return Err(Error::Invalid(
					"Tool registration requires a versioned Provider descriptor".into(),
				));
			}
			"tool"
				if stored && aidash_domain::registry::bindings::is_retired_capability_unload(e) =>
			{
				// Existing pre-0138 Tenant tool rows remain readable in storage (ADR 0272);
				// new registration (`!stored`) and execution still refuse them.
			}
			"tool" => {
				reject_deployment_secret(e.config.get("transport"))?;
				let descriptor: aidash_domain::tool::providers::ToolDescriptor =
					serde_json::from_value(e.config.clone()).map_err(|error| {
						Error::Invalid(format!("invalid Tool descriptor: {error}"))
					})?;
				self.contract(
					&descriptor,
					&aidash_domain::registry::bindings::QualifiedRef {
						registry_deployment: descriptor.registry_deployment.clone(),
						id: e.id.clone(),
						version: e.version.clone(),
					},
				)?;
				if let Some(transport) = &descriptor.transport {
					self.validate_tool(&serde_json::to_value(transport)?)?;
				}
				if local {
					self.core_tools.provider_available(&descriptor)?;
				}
			}
			"bundle" => {
				let bundle: aidash_domain::registry::bindings::BundleConfig =
					serde_json::from_value(e.config.clone())?;
				bundle.validate()?;
			}
			"skill" => aidash_domain::registry::rules::validate_skill(e)?,
			_ => {}
		}
		Ok(())
	}

	pub fn validate_embedding(
		&self,
		config: &aidash_domain::semantic::EmbeddingConfig,
	) -> Result<()> {
		if config.provider_credential.is_some() {
			aidash_domain::provider_credentials::validate_model_id(&config.model)?;
		}
		config.validate_provider_grant()?;
		self.provider_source(
			&config.endpoint,
			&config.provider,
			config.provider_credential.as_deref(),
		)?;
		config.validate_parameters()?;
		Ok(())
	}

	pub fn validate_tool(&self, value: &Value) -> Result<()> {
		reject_deployment_secret(Some(value))?;
		let cfg: ToolConfig =
			serde_json::from_value(value.clone()).map_err(|e| Error::Invalid(e.to_string()))?;
		match &cfg {
			ToolConfig::Native {
				operation,
				allowed_hosts,
			} => {
				if !matches!(operation.as_str(), "echo" | "http_get")
					|| (operation == "http_get" && allowed_hosts.is_empty())
				{
					return Err(Error::Invalid(
						"native tools support echo or http_get with allowed_hosts".into(),
					));
				}
			}
			ToolConfig::Http {
				endpoint,
				replay,
				secret,
				..
			}
			| ToolConfig::Mcp {
				endpoint,
				replay,
				secret,
				..
			} => {
				validate_endpoint(endpoint)?;
				self.validate_tool_endpoint(endpoint)?;
				if let ToolConfig::Http {
					oauth_connection: Some(resource),
					secret_owner,
					..
				} = &cfg
				{
					aidash_domain::oauth_connections::validate_destination(resource, endpoint)?;
					if secret.is_some() || !secret_owner.is_any() {
						return Err(Error::Invalid(
							"Choose either an OAuth Connection or a Tenant Secret.".into(),
						));
					}
				}
				if let Some(name) = secret {
					if !self.tenant_secrets_enabled {
						return Err(Error::Invalid(
							"Tenant Secrets are not available on this Deployment".into(),
						));
					}
					aidash_domain::tenant_secrets::validate_name(name)?;
					// The value never travels in plaintext.
					aidash_domain::tenant_secrets::endpoint_host(endpoint)?;
				}
				if !matches!(replay.as_str(), "read_only" | "idempotent" | "unsafe") {
					return Err(Error::Invalid(
						"replay must be read_only, idempotent or unsafe".into(),
					));
				}
				if let ToolConfig::Mcp {
					replay,
					idempotency_argument,
					..
				} = &cfg && replay == "idempotent"
					&& idempotency_argument
						.as_ref()
						.is_none_or(|s| s.trim().is_empty())
				{
					return Err(Error::Invalid(
					"idempotent MCP tools require an idempotency_argument supported by the server"
						.into(),
				));
				}
			}
			ToolConfig::Agent { node_id, agent } => {
				DeploymentId::parse(node_id)?;
				if agent.id.is_empty()
					|| agent.id.len() > 100
					|| !agent
						.id
						.as_bytes()
						.first()
						.is_some_and(u8::is_ascii_alphanumeric)
					|| !agent
						.id
						.bytes()
						.all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
					|| semver::Version::parse(&agent.version).is_err()
				{
					return Err(Error::Invalid(
						"agent tool requires a valid executor ID and semantic version".into(),
					));
				}
			}
			ToolConfig::Script {
				language,
				source,
				dependencies,
				declared_effects,
				data_flows,
				replay,
				input_schema,
				output_schema,
				examples,
				bundled_app,
				image: _,
			} => {
				let effects = aidash_domain::tool::script::validate_script_config(
					*language,
					source,
					dependencies,
					declared_effects,
					*replay,
					input_schema,
					output_schema,
					examples,
					bundled_app.as_ref(),
				)?;
				aidash_domain::app_api::flows::validate_declared_flows(data_flows, &effects)?;
			}
		}
		Ok(())
	}

	pub fn bound_prompt_headroom(
		&self,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
		private_context: &Value,
	) -> Result<usize> {
		self.bound_prompt_headroom_under(
			snapshot,
			private_context,
			&aidash_domain::standing_instructions::StandingInstructions::default(),
		)
	}

	/// [`Self::bound_prompt_headroom`] for a Run that pinned Tenant and Node
	/// Instructions (#1010): they are part of its system text, so they are
	/// measured with it.
	pub fn bound_prompt_headroom_under(
		&self,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
		private_context: &Value,
		standing: &aidash_domain::standing_instructions::StandingInstructions,
	) -> Result<usize> {
		snapshot.validate()?;
		let config = AgentConfig::from_snapshot(snapshot)?;
		let reference = config.required_model()?;
		let model = snapshot
			.definitions
			.iter()
			.find(|d| {
				d.identity.registry_deployment == snapshot.agent.registry_deployment
					&& d.identity.local() == *reference
			})
			.ok_or_else(|| Error::NotFound(reference.id.clone()))?;
		let model = ModelConfig::from_stored(model.definition.config.clone())?;
		let contract = aidash_domain::registry::execution_contract(
			config.projection_version,
			config.harness_contract,
		)
		.map_err(Error::ProjectionRetired)?;
		if config.exposure_policy().is_deferred() {
			return self.deferred_headroom(
				snapshot,
				&config,
				&model,
				private_context,
				contract,
				standing,
			);
		}
		let mut fragments: Vec<(&str, String)> = vec![];
		let mut specifications = vec![];
		for binding in &snapshot.bindings {
			if binding.excluded_reason.is_some() {
				continue;
			}
			if binding.definition.kind == "skill" {
				fragments.push((
					"registry_skills",
					format!(
						"\nSkill {}@{}:\n{}",
						binding.identity.id,
						binding.identity.version,
						if aidash_domain::registry::rules::is_release_skill(&binding.definition) {
							crate::capabilities::skills::release_summary(&binding.definition)
						} else {
							skill_instructions(&binding.definition)?
						}
					),
				));
			} else if binding.definition.kind == "tool" {
				let alias = binding
					.alias
					.as_deref()
					.ok_or_else(|| Error::Invalid("Tool has no alias".into()))?;
				let spec = crate::tools::plugin_specification(&binding.definition, alias);
				specifications.push(spec);
			}
		}
		let fragments = fragments
			.iter()
			.map(|(slot, text)| (*slot, text.as_str()))
			.collect::<Vec<_>>();
		let instructions = aidash_domain::harness_contract::system_text(
			contract,
			standing,
			&config.instructions,
			&fragments,
			"",
		);
		aidash_domain::context::request_context_budget(
			model.context_window,
			&instructions,
			&specifications,
			private_context,
			&registration_projection(),
			aidash_domain::provider::InputFormat::for_model(&model),
		)
		.map_err(Into::into)
	}

	/// `deferred@1`: the request carries Mandatory exposure, eager tools,
	/// eager Skill blocks, and the initial unloaded capability index (ADR 0272).
	#[allow(clippy::too_many_arguments)]
	fn deferred_headroom(
		&self,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
		config: &AgentConfig,
		model: &ModelConfig,
		private_context: &Value,
		contract: aidash_domain::harness_contract::HarnessContract,
		standing: &aidash_domain::standing_instructions::StandingInstructions,
	) -> Result<usize> {
		let node = self.node_specifications();
		let specifications = crate::registry::bindings::execution::bound_specifications(
			snapshot,
			|binding, descriptor| {
				Ok(
					match (&descriptor.transport, node.get(&descriptor.operation)) {
						(None, Some(specification)) => specification.clone(),
						_ => crate::tools::plugin_specification(
							&binding.definition,
							binding.alias.as_deref().unwrap_or_default(),
						),
					},
				)
			},
		)?;
		let attachments = config
			.skill_attachments
			.iter()
			.map(crate::capabilities::skills::attachment_skill)
			.collect::<Result<Vec<_>>>()?;
		let catalog = exposure::catalog(snapshot, &specifications, &attachments, None)?;
		let selection = exposure::select(&catalog, &ExposureState::default());
		let mut fragments: Vec<(&str, String)> = vec![];
		for alias in &selection.skills {
			let capability = catalog
				.iter()
				.find(|capability| &capability.alias == alias)
				.ok_or_else(|| Error::Invalid("selected Skill is not Discoverable".into()))?;
			// Only Registry Skills can be eager.
			if !matches!(capability.identity, CapabilityIdentity::Registry(_)) {
				continue;
			}
			fragments.push((
				"resident_skills",
				exposure::resident_block(
					capability,
					&exposure::registry_skill_body(snapshot, capability)?,
				),
			));
		}
		if !selection.index.is_empty() {
			fragments.push(("capability_index", selection.index));
		}
		let fragments = fragments
			.iter()
			.map(|(slot, text)| (*slot, text.as_str()))
			.collect::<Vec<_>>();
		let instructions = aidash_domain::harness_contract::system_text(
			contract,
			standing,
			&config.instructions,
			&fragments,
			"",
		);
		let exposed = specifications
			.into_iter()
			.filter(|(alias, _)| selection.tools.contains(alias))
			.map(|(_, specification)| specification)
			.collect::<Vec<_>>();
		aidash_domain::context::request_context_budget(
			model.context_window,
			&instructions,
			&exposed,
			private_context,
			&registration_projection(),
			aidash_domain::provider::InputFormat::for_model(model),
		)
		.map_err(Into::into)
	}
}

/// Only the presence of the Cache Scope affects the registration byte quota.
fn registration_projection() -> aidash_domain::context::RequestProjection {
	aidash_domain::context::RequestProjection::Native(aidash_domain::projection::CacheScope {
		tenant: String::new(),
		key_version: 0,
	})
}

/// The Node's Decision Provider: Jev through OpenRouter's System One API with
/// the Tenant's Provider Credential (ADR 0041). Admission pins this identity.
pub fn decision_implementation_id() -> String {
	format!(
		"{}:aidash-{}",
		aidash_domain::decision::PROVIDER,
		env!("CARGO_PKG_VERSION")
	)
}

impl crate::ports::bindings::ProviderCatalog for DefinitionValidation {
	fn decision_implementation(
		&self,
		config: &aidash_domain::decision::DeciderConfig,
	) -> Result<String> {
		config.validate()?;
		// The compiled adapter exists independently of the Tenant's live
		// credential. Missing credential authority pauses at decision dispatch.
		Ok(decision_implementation_id())
	}
	fn contract(
		&self,
		descriptor: &aidash_domain::tool::providers::ToolDescriptor,
		identity: &aidash_domain::registry::bindings::QualifiedRef,
	) -> Result<aidash_domain::tool::ToolContract> {
		Ok(descriptor.declared_contract(identity.clone())?)
	}
	fn implementation(
		&self,
		descriptor: &aidash_domain::tool::providers::ToolDescriptor,
	) -> Result<String> {
		self.core_tools.provider_available(descriptor)?;
		Ok(format!(
			"{}:aidash-{}",
			descriptor.provider,
			env!("CARGO_PKG_VERSION")
		))
	}
}

#[cfg(test)]
mod tests;
