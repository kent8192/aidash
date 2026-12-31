//! OpenRouter inference transport implementing the application port.
use crate::{Error, Result};
use aidash_application::ports::{InferenceProgressSink, ModelProvider};
use aidash_application::provider_access::{Context, Inference, Operation, ProviderAccess, Source};
use aidash_application::route_refusal::{RouteReason, RouteRefusal};
use aidash_application::upstream::Service;
use aidash_domain::{
	context::recovery::Failure,
	model::ModelConfig,
	provider::{
		ContentPart, ModelRequest, ModelResponse, ToolCall,
		progress::{InferenceProgress, MAX_PROGRESS_ITEM_BYTES},
		usage::{PROVIDER_IDENTITY_FIELD_BYTES, ProviderCost, ProviderIdentity, ReportedUsage},
	},
};
use async_trait::async_trait;
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;

mod cache;
pub mod cache_salt;
pub use cache_salt::{CacheSaltKey, CacheSaltKeys, CacheSaltSettings};
mod direct;
mod issuer;
pub use issuer::CapabilityIssuer;
pub(crate) mod provider_activity;
pub mod responses;
pub(crate) mod streaming_body;
pub use streaming_body::{MediaOpener, OpenedMedia};

const MAX_CAPTURE_BYTES: u64 = 16 * 1024 * 1024;

pub struct OpenRouterProvider {
	clients: crate::keyless::Clients,
	config: ModelConfig,
	access: Arc<dyn ProviderAccess>,
	context: Context,
	/// This deployment's Cache Salt Keys; `None` rejects every salted request.
	cache_salt: Option<CacheSaltKeys>,
	/// Optional opener for streaming [`aidash_domain::media::MediaHandle`] parts (ADR 0246).
	media_opener: Option<Arc<dyn MediaOpener>>,
}

/// The broker authenticates this exact subject and checks the current lease.
/// A refreshed or rotated credential never changes the originating Run.
pub fn run_subject(context: &Context) -> Result<aidash_capability::RunSubject> {
	let refused = || Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	let run = context.run.ok_or_else(refused)?;
	let call = context
		.inference
		.as_ref()
		.and_then(|scope| scope.call)
		.ok_or_else(refused)?;
	if context.workspace_id != Some(run.workspace_id)
		|| context.tenant_id.get().is_nil()
		|| context.maintenance.is_some()
		|| run.workspace_id.get().is_nil()
		|| run.task_id.get().is_nil()
		|| run.run_id.get().is_nil()
		|| run.generation.get() <= 0
		|| call.is_nil()
	{
		return Err(refused());
	}
	Ok(aidash_capability::RunSubject {
		tenant_id: context.tenant_id,
		workspace_id: run.workspace_id.get(),
		task_id: run.task_id.get(),
		run_id: run.run_id.get(),
		execution_generation: run.generation.get(),
		call,
	})
}

/// The broker authenticates this exact answer of the Tenant Configurator and asks whether it is
/// still under way.
pub fn turn_subject(context: &Context) -> Result<aidash_capability::TurnSubject> {
	let refused = || Error::ForbiddenBecause(aidash_domain::ForbiddenReason::WrongScope);
	let turn = context.turn.ok_or_else(refused)?;
	let call = context
		.inference
		.as_ref()
		.and_then(|scope| scope.call)
		.ok_or_else(refused)?;
	if context.workspace_id.is_some()
		|| context.run.is_some()
		|| context.maintenance.is_some()
		|| context.tenant_id.get().is_nil()
		|| turn.session.is_nil()
		|| turn.message.is_nil()
		|| call.is_nil()
	{
		return Err(refused());
	}
	Ok(aidash_capability::TurnSubject {
		tenant_id: context.tenant_id,
		session: turn.session,
		turn: turn.message,
		call,
	})
}

/// Bind a Worker reservation to its lease and admitted model. No operation
/// can be minted until the transport sets the exact request bounds.
pub fn run_context(
	tenant_id: aidash_domain::TenantId,
	run: aidash_domain::RunAuthority,
	attempt: aidash_domain::ids::AttemptId,
	credential_id: Option<uuid::Uuid>,
	data_protection: aidash_domain::data_protection::DataProtection,
	model: &str,
) -> Result<Context> {
	let context = Context {
		tenant_id,
		workspace_id: Some(run.workspace_id),
		run: Some(run),
		maintenance: None,
		turn: None,
		provider_credential_id: credential_id,
		data_protection,
		inference: Some(Inference {
			provider_tools: vec![],
			model: model.to_owned(),
			operations: vec![],
			max_output_tokens: None,
			cache_breakpoints: false,
			extended_cache_ttl: false,
			call: Some(attempt.get()),
		}),
	};
	run_subject(&context)?;
	Ok(context)
}

/// Discovery and inference keep the same attempt ID. Never replace a missing
/// reservation with a newly generated ID.
fn scoped_context(base: &Context, mut scope: Inference) -> Result<Context> {
	let mut context = base.clone();
	let call = if base.run.is_some() {
		Some(run_subject(base)?.call)
	} else if base.turn.is_some() {
		Some(turn_subject(base)?.call)
	} else {
		None
	};
	if call.is_some() {
		if base
			.inference
			.as_ref()
			.is_some_and(|admitted| admitted.model != scope.model)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		scope.call = call;
	}
	context.inference = Some(scope);
	Ok(context)
}

/// Plan usage is a Run's in its Workspace, or a Tenant Configurator's turn in none.
fn admit_plan(context: &Context) -> Result<()> {
	if context.tenant_id.get().is_nil()
		|| context.run.map(|run| run.workspace_id) != context.workspace_id
		|| context.maintenance.is_some()
		|| context.provider_credential_id.is_some()
	{
		return Err(Error::Plan(
			aidash_domain::plan_connections::Failure::PersonalTenantOnly,
		));
	}
	Ok(())
}

fn call_context(base: &Context, config: &ModelConfig, request: &ModelRequest) -> Result<Context> {
	// A turn of the Tenant Configurator is in no Workspace. Its Tenant takes the place of one, so
	// that no other Tenant shares its cache.
	let home = base.workspace_id.or_else(|| {
		base.turn
			.map(|_| aidash_domain::WorkspaceId::from(base.tenant_id.get()))
	});
	if request
		.cache_scope
		.as_ref()
		.is_some_and(|scope| !base.tenant_id.get().is_nil() && Some(scope.workspace_id) != home)
		|| base.run.is_some_and(|authority| {
			request
				.routing_run
				.is_some_and(|run| run != authority.run_id.get())
		}) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	scoped_context(
		base,
		Inference {
			provider_tools: request.provider_tools.clone(),
			model: config.model_id.clone(),
			operations: vec![Operation::Chat],
			max_output_tokens: request.max_output_tokens,
			cache_breakpoints: request.cache_breakpoints,
			extended_cache_ttl: request.cache_breakpoints
				&& request.cache_ttl
					== Some(aidash_domain::provider::cache::ResolvedCacheTtl::OneHour),
			call: None,
		},
	)
}

/// Evaluate current catalog evidence and the data protection requirement for either wire API.
pub(crate) async fn verified_routes(
	outside: &mut aidash_application::OutsideTx,
	clients: &crate::keyless::Clients,
	config: &ModelConfig,
	access: &dyn ProviderAccess,
	context: &Context,
	request: &ModelRequest,
) -> Result<Vec<String>> {
	let media_routes =
		verified_media_routes(outside, clients, config, access, context, request).await?;
	if !media_routes.is_empty() {
		// Both endpoint and retention evidence were verified together just now.
		return Ok(media_routes);
	}
	crate::data_protection::zdr_routes(
		outside,
		access,
		context,
		clients,
		&config.endpoint,
		&Source::configured(&config.provider_credential, &None),
		&config.model_id,
	)
	.await
}

/// Judges every candidate's approval evidence at `now`. Discovery can take
/// seconds, so callers check before it and again with a fresh `now` after it.
fn evidence_candidates(
	config: &ModelConfig,
	formats: &[&str],
	now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<RouteRefusal>> {
	let timing = |verified, expires| {
		let mut reasons = Vec::new();
		if verified > now {
			reasons.push(RouteReason::NotYetValid);
		}
		if expires <= now {
			reasons.push(RouteReason::Expired);
		}
		reasons
	};
	let missing_formats = |approved: &[String]| {
		let mut missing: Vec<String> = formats
			.iter()
			.filter(|format| !approved.iter().any(|value| value == **format))
			.map(|format| (*format).to_owned())
			.collect();
		missing.sort();
		missing.dedup();
		missing
	};
	let mut candidates = Vec::new();
	if let Some(route) = &config.provider_route {
		let mut reasons = timing(route.verified_at, route.expires_at);
		let media_approved = formats.is_empty()
			|| config.media_routes.iter().any(|media| {
				media.tag == route.tag
					&& media.verified_at <= now
					&& media.expires_at > now
					&& missing_formats(&media.formats).is_empty()
			});
		if !media_approved {
			let approved: Vec<String> = config
				.media_routes
				.iter()
				.filter(|media| {
					media.tag == route.tag && media.verified_at <= now && media.expires_at > now
				})
				.flat_map(|media| media.formats.iter().cloned())
				.collect();
			let mut missing = missing_formats(&approved);
			// Approval must cover the entire request in one evidence record.
			if missing.is_empty() {
				missing = formats.iter().map(|format| (*format).to_owned()).collect();
			}
			missing.sort();
			missing.dedup();
			reasons.push(RouteReason::MediaFormatsNotApproved { formats: missing });
		}
		if !reasons.is_empty() {
			let refusal = RouteRefusal {
				tag: route.tag.clone(),
				reasons,
			};
			tracing::warn!(model = %config.model_id, tag = %refusal.tag, reasons = ?refusal.reasons, "provider route refused");
			return Err(Error::ProviderRouteUnavailable {
				model: config.model_id.clone(),
				refusal,
			});
		}
		candidates.push(RouteRefusal {
			tag: route.tag.clone(),
			reasons,
		});
	} else {
		for route in &config.media_routes {
			let mut reasons = timing(route.verified_at, route.expires_at);
			let missing = missing_formats(&route.formats);
			if !missing.is_empty() {
				reasons.push(RouteReason::MediaFormatsNotApproved { formats: missing });
			}
			if !reasons.is_empty() {
				tracing::warn!(model = %config.model_id, tag = %route.tag, reasons = ?reasons, "media route refused");
			}
			candidates.push(RouteRefusal {
				tag: route.tag.clone(),
				reasons,
			});
		}
		if candidates
			.iter()
			.all(|candidate| !candidate.reasons.is_empty())
		{
			return Err(Error::MediaRouteUnavailable {
				model: config.model_id.clone(),
				candidates,
			});
		}
	}
	Ok(candidates)
}

async fn verified_media_routes(
	outside: &mut aidash_application::OutsideTx,
	clients: &crate::keyless::Clients,
	config: &ModelConfig,
	access: &dyn ProviderAccess,
	context: &Context,
	request: &ModelRequest,
) -> Result<Vec<String>> {
	config.validate_provider_route_structure()?;
	let formats: Vec<&str> = request
		.content_parts
		.iter()
		.filter_map(|part| part.route_format())
		.collect();
	if formats.is_empty() && config.provider_route.is_none() {
		return Ok(Vec::new());
	}
	// Without a pin there is no candidate to report; this still fails the
	// Run rather than pausing it (#658 decides outcomes by reason).
	if !formats.is_empty() && config.provider_route.is_none() && config.media_routes.is_empty() {
		return Err(Error::Invalid(format!(
			"model {} has no verified media route",
			config.model_id
		)));
	}
	// Reject expired evidence before spending a catalog round trip.
	evidence_candidates(config, &formats, chrono::Utc::now())?;
	let discovery = discovery_context(context, &config.model_id)?;
	let source = Source::configured(&config.provider_credential, &None);
	let grant = access
		.resolve(outside, &discovery, &config.endpoint, &source)
		.await?;
	let mut url = reqwest::Url::parse(&grant.endpoint)
		.map_err(|_| Error::Invalid("invalid OpenRouter endpoint".into()))?;
	{
		let mut segments = url
			.path_segments_mut()
			.map_err(|_| Error::Invalid("invalid OpenRouter endpoint".into()))?;
		segments.pop_if_empty().push("models");
		for segment in config.model_id.split('/') {
			if segment.is_empty() || segment == "." || segment == ".." {
				return Err(Error::Invalid("invalid OpenRouter model ID".into()));
			}
			segments.push(segment);
		}
		segments.push("endpoints");
	}
	let client = clients.select(&grant)?;
	let mut endpoints = client.get(url).timeout(std::time::Duration::from_secs(15));
	if !grant.bearer.expose_secret().is_empty() {
		endpoints = endpoints.bearer_auth(grant.bearer.expose_secret());
	}
	let endpoints = outside
		.exclusive(async || {
			let endpoints = endpoints.send().await.map_err(crate::keyless::send_error)?;
			if !endpoints.status().is_success() {
				return Err(crate::response::provider_rejection(
					endpoints,
					config.provider_credential.is_some(),
				)
				.await);
			}
			crate::response::json::<Value>(endpoints, 2 * 1024 * 1024).await
		})
		.await?;
	let requirement = context.data_protection.requirement();
	let zdr = if requirement.checks_routes() {
		Some(
			crate::data_protection::zdr_catalog(
				outside,
				access,
				&discovery,
				clients,
				&config.endpoint,
				&source,
			)
			.await?,
		)
	} else {
		None
	};
	let modalities = endpoints
		.pointer("/data/architecture/input_modalities")
		.and_then(Value::as_array)
		.filter(|_| !formats.is_empty());
	if !formats.is_empty() && modalities.is_none() {
		return Err(Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"OpenRouter model modalities unavailable",
		));
	}
	for part in &request.content_parts {
		let modality = match part {
			ContentPart::Handle(handle) if handle.is_image() => "image",
			ContentPart::Handle(handle) if handle.is_audio() => "audio",
			ContentPart::Image { .. } | ContentPart::EncodedImage { .. } => "image",
			ContentPart::Audio { .. } => "audio",
			_ => continue,
		};
		if !modalities.is_some_and(|values| values.iter().any(|value| value == modality)) {
			return Err(Error::Invalid(format!(
				"OpenRouter model {} no longer supports {modality} input",
				config.model_id
			)));
		}
	}
	let endpoints = endpoints
		.pointer("/data/endpoints")
		.and_then(Value::as_array)
		.ok_or_else(|| {
			Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"OpenRouter endpoint list unavailable",
			)
		})?;
	let zdr = zdr.as_deref();
	// Evidence may have expired while the catalog requests were in flight.
	let mut candidates = evidence_candidates(config, &formats, chrono::Utc::now())?;
	let mut eligible = Vec::new();
	for candidate in &mut candidates {
		if !candidate.reasons.is_empty() {
			continue;
		}
		candidate.reasons = eligible_route(
			&candidate.tag,
			endpoints,
			zdr,
			&config.model_id,
			requirement,
		);
		if candidate.reasons.is_empty() {
			eligible.push(candidate.tag.clone());
		} else {
			tracing::warn!(model = %config.model_id, tag = %candidate.tag, reasons = ?candidate.reasons, "route refused");
		}
	}
	if eligible.is_empty() {
		if config.provider_route.is_some() {
			return Err(Error::ProviderRouteUnavailable {
				model: config.model_id.clone(),
				refusal: candidates.remove(0),
			});
		}
		return Err(Error::MediaRouteUnavailable {
			model: config.model_id.clone(),
			candidates,
		});
	}
	Ok(eligible)
}

pub(crate) fn discovery_context(context: &Context, model: &str) -> Result<Context> {
	scoped_context(
		context,
		Inference {
			provider_tools: vec![],
			model: model.into(),
			operations: vec![Operation::Discovery],
			max_output_tokens: Some(1),
			cache_breakpoints: false,
			extended_cache_ttl: false,
			call: None,
		},
	)
}

/// OpenRouter data requirements and route controls shared by both transports.
pub(crate) fn provider_preferences(
	config: &ModelConfig,
	media_routes: Vec<String>,
	requirement: aidash_domain::data_protection::Requirement,
) -> Value {
	let mut provider = requirement.provider();
	provider["require_parameters"] = json!(true);
	if let Some(route) = &config.provider_route {
		provider["only"] = json!([route.tag]);
		provider["allow_fallbacks"] = json!(false);
	} else if !media_routes.is_empty() {
		provider["only"] = json!(media_routes);
		provider["allow_fallbacks"] = json!(true);
	}
	provider
}

/// Every slug prefix may match descendant regions or variants. Only a leaf
/// tag in the endpoint catalog, and in the ZDR catalog when required, is safe
/// to send as an exact allowlist.
fn eligible_route(
	tag: &str,
	endpoints: &[Value],
	zdr: Option<&[Value]>,
	model: &str,
	requirement: aidash_domain::data_protection::Requirement,
) -> Vec<RouteReason> {
	let mut reasons = Vec::new();
	let prefix = format!("{tag}/");
	let mut tags: Vec<String> = endpoints
		.iter()
		.filter_map(|endpoint| endpoint["tag"].as_str())
		.filter(|other| other.starts_with(&prefix))
		.map(str::to_owned)
		.collect();
	tags.sort();
	tags.dedup();
	if !tags.is_empty() {
		reasons.push(RouteReason::SubTags { tags });
	}
	let matches: Vec<&Value> = endpoints
		.iter()
		.filter(|endpoint| endpoint["tag"] == tag)
		.collect();
	if matches.is_empty() {
		reasons.push(RouteReason::EndpointMissing);
	}
	if let Some(catalog) = zdr {
		if let Some(reason) =
			crate::data_protection::pinned_route_refusal(catalog, model, tag, requirement)
		{
			reasons.push(reason);
		} else if !aidash_domain::data_protection::admitted_routes(catalog, model, requirement)
			.is_ok_and(|routes| routes.iter().any(|route| route == tag))
		{
			// provider.only would also admit a safety-retention child of this tag.
			reasons.push(RouteReason::SafetyRetentionOnly);
		}
	}
	reasons
}

/// A provider without Cache Salt Keys: every salted request is rejected
/// before any provider traffic.
pub fn provider(
	clients: crate::keyless::Clients,
	config: ModelConfig,
	access: Arc<dyn ProviderAccess>,
	context: Context,
) -> Result<Arc<dyn ModelProvider>> {
	salted_provider(clients, config, access, context, None)
}

/// A provider that salts requests carrying a Cache Scope with this deployment's keys.
pub fn salted_provider(
	clients: crate::keyless::Clients,
	config: ModelConfig,
	access: Arc<dyn ProviderAccess>,
	context: Context,
	cache_salt: Option<CacheSaltKeys>,
) -> Result<Arc<dyn ModelProvider>> {
	salted_provider_with_media(clients, config, access, context, cache_salt, None)
}

/// A salted provider wired with a [`MediaOpener`] for streaming media handles (ADR 0246).
pub fn salted_provider_with_media(
	clients: crate::keyless::Clients,
	config: ModelConfig,
	access: Arc<dyn ProviderAccess>,
	context: Context,
	cache_salt: Option<CacheSaltKeys>,
	media_opener: Option<Arc<dyn MediaOpener>>,
) -> Result<Arc<dyn ModelProvider>> {
	config.validate_provider_route_structure()?;
	config.validate_model_variant()?;

	config.validate_wire_api()?;
	if config.provider == "openrouter" {
		aidash_domain::tool::provider_tools::reject_implicit_tools(&config.model_id)?;
	}
	aidash_domain::provider_credentials::validate_grants(
		&config.endpoint,
		&config.provider,
		config.provider_credential.as_deref(),
		config.plan_connection.as_deref(),
	)?;
	if let Some(provider) = config.direct_provider() {
		config.validate_direct_usage()?;
		config.request_timeout()?;
		config.stream_stall_timeout()?;
		return Ok(Arc::new(direct::DirectProvider {
			clients,
			config,
			provider,
			access,
			context,
			cache_salt,
		}));
	}
	match config.provider.as_str() {
		// A Keyless endpoint speaks Chat Completions on the same adapter;
		// `request_body` leaves out what only OpenRouter understands (#1169).
		aidash_domain::model::OPENAI_COMPATIBLE
			if config.provider_credential.is_none() && !config.uses_plan_connection() =>
		{
			config.request_timeout()?;
			config.stream_stall_timeout()?;
			Ok(Arc::new(OpenRouterProvider {
				clients,
				config,
				access,
				context,
				cache_salt,
				media_opener,
			}))
		}
		"openrouter" if !config.uses_plan_connection() => {
			config.request_timeout()?;
			config.stream_stall_timeout()?;
			// An explicit Responses declaration selects OpenRouter's Responses
			// API. Omitted or `chat` keeps the existing Chat Completions path
			// bytes (ADR 0103).
			if config.wire_api == Some(aidash_domain::model::WireApi::Responses) {
				return Ok(Arc::new(responses::ResponsesProvider {
					clients,
					config,
					access,
					context,
					cache_salt,
					media_opener,
				}));
			}
			Ok(Arc::new(OpenRouterProvider {
				clients,
				config,
				access,
				context,
				cache_salt,
				media_opener,
			}))
		}
		"chatgpt" => Err(Error::Plan(
			aidash_domain::plan_connections::Failure::PersonalTenantOnly,
		)),
		_ => Err(Error::Invalid("unsupported model provider".into())),
	}
}

/// Build the Responses transport for a Run or a Configurator's turn in a
/// Personal Tenant. The server
/// supplies the owner's Scope and PlanAccess (or its policy-reloading wrapper).
/// The generic provider constructors cannot authorize a plan.
pub fn plan_provider(
	clients: crate::keyless::Clients,
	config: ModelConfig,
	access: Arc<dyn ProviderAccess>,
	scope: aidash_domain::plan_connections::Scope,
	context: Context,
	cache_salt: Option<CacheSaltKeys>,
	media_opener: Option<Arc<dyn MediaOpener>>,
) -> Result<Arc<dyn ModelProvider>> {
	use aidash_domain::plan_connections::Failure;
	if context.tenant_id != scope.tenant_id() {
		return Err(Error::Plan(Failure::PersonalTenantOnly));
	}
	admit_plan(&context)?;
	if !config.uses_plan_connection() {
		return Err(Error::Plan(Failure::Misconfigured));
	}
	config.validate_plan_usage()?;
	config.validate_wire_api()?;
	config.validate_model_variant()?;
	aidash_domain::provider_credentials::validate_grants(
		&config.endpoint,
		&config.provider,
		config.provider_credential.as_deref(),
		config.plan_connection.as_deref(),
	)?;
	config.request_timeout()?;
	config.stream_stall_timeout()?;
	Ok(Arc::new(responses::ResponsesProvider {
		clients,
		config,
		access,
		context,
		cache_salt,
		media_opener,
	}))
}

/// Whether an attempt has started to send its request to the provider. Until
/// then its failure proves that the provider did no work for it.
#[derive(Default)]
struct Dispatch(std::sync::atomic::AtomicBool);
impl Dispatch {
	fn begin(&self) {
		self.0.store(true, std::sync::atomic::Ordering::Relaxed);
	}
	fn mark(&self, error: Error) -> Error {
		if self.0.load(std::sync::atomic::Ordering::Relaxed) {
			error
		} else {
			error.before_provider_dispatch()
		}
	}
}

#[async_trait]
impl ModelProvider for OpenRouterProvider {
	async fn infer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		let deadline = self.config.request_timeout()?;
		let streaming = self.config.streaming();
		let stall = self.config.stream_stall_timeout()?;
		let dispatch = Dispatch::default();
		outside
			.deadline(deadline)
			.run(async {
				request.validate()?;

				// Unsupported routes never receive `cache_control` (ADR 0019).
				if request.cache_breakpoints && !self.config.accepts_cache_breakpoints() {
					return Err(Error::Invalid(format!(
						"model {} does not accept cache breakpoints",
						self.config.model_id
					)));
				}
				if request.cache_ttl
					== Some(aidash_domain::provider::cache::ResolvedCacheTtl::OneHour)
					&& !self.config.supports_extended_cache_ttl()
				{
					return Err(Error::Invalid(format!(
						"model {} does not support 1h prompt cache TTL",
						self.config.model_id
					)));
				}

				// Derive the salt before any provider traffic: a deployment without the
				// requested key version sends nothing rather than an unsalted request.
				let salt = request
					.cache_scope
					.as_ref()
					.map(|scope| {
						self.cache_salt
							.as_ref()
							.ok_or_else(|| {
								Error::Invalid(format!(
									"Cache Salt Key v{} is not configured on this deployment",
									scope.key_version
								))
							})?
							.line(scope)
					})
					.transpose()?;
				let session = routing_session(self.cache_salt.as_ref(), &request)?;
				for modality in request.content_parts.iter().filter_map(|part| match part {
					ContentPart::Handle(handle) if handle.is_image() => Some("image"),
					ContentPart::Handle(handle) if handle.is_audio() => Some("audio"),
					ContentPart::Image { .. } | ContentPart::EncodedImage { .. } => Some("image"),
					ContentPart::Audio { .. } => Some("audio"),
					_ => None,
				}) {
					if !self
						.config
						.modalities
						.iter()
						.any(|available| available == modality)
					{
						return Err(Error::Invalid(format!(
							"model {} does not support {modality} input",
							self.config.model_id
						)));
					}
				}
				let context = crate::data_protection::context(
					outside,
					self.access.as_ref(),
					&call_context(&self.context, &self.config, &request)?,
				)
				.await?;
				aidash_application::provider_tools::admit_request(
					&self.config,
					&context,
					&request.provider_tools,
				)?;
				let media_routes = verified_routes(
					outside,
					&self.clients,
					&self.config,
					self.access.as_ref(),
					&context,
					&request,
				)
				.await?;
				let preferences = self.config.is_openrouter().then(|| {
					provider_preferences(
						&self.config,
						media_routes,
						context.data_protection.requirement(),
					)
				});
				let controls_envelope =
					chat_controls_envelope(&self.config, &request, preferences.as_ref(), streaming);
				validate_provider_tools_slice(&controls_envelope, &request.provider_tools)?;
				let wire_body = aidash_domain::provider::wire::build_chat_wire_body(
					&request,
					&aidash_domain::provider::wire::ChatWireControls {
						model: &self.config.model_id,
						salt: salt.as_deref(),
						is_openrouter: self.config.is_openrouter(),
						reasoning_effort: self.config.reasoning_effort,
						provider_preferences: preferences.as_ref(),
						session_id: session.as_deref(),
						explicit_cache_only: self.config.explicit_cache_only(),
						streaming,
					},
				)?;
				cache::observe_wire_body(
					&wire_body,
					&request.content_parts,
					&request,
					&self.config.provider,
					session.as_deref(),
					self.cache_salt.as_ref(),
					progress,
				)?;
				let parts_for_stream = request.content_parts;
				let content_length = wire_body.content_length(&parts_for_stream)?;
				let prepared_media = streaming_body::prepare_media(
					outside,
					&wire_body,
					&parts_for_stream,
					self.media_opener.as_deref(),
				)
				.await?;
				let capture_sink =
					if wire_body.is_text_only() && content_length <= MAX_CAPTURE_BYTES {
						progress.begin_request_capture(
							aidash_domain::model::WireApi::Chat,
							&self.config.provider,
							session.as_deref(),
							content_length,
						)
					} else {
						None
					};
				let access = self
					.access
					.resolve(
						outside,
						&context,
						&self.config.endpoint,
						&Source::configured(&self.config.provider_credential, &None),
					)
					.await?;
				// Drop request-side buffers before constructing and awaiting the response stream.
				let (body, upload_progress) = streaming_body::build_streaming_body(
					wire_body,
					content_length,
					prepared_media,
					capture_sink,
					stall,
				);
				drop(parts_for_stream);
				drop(controls_envelope);
				drop(preferences);
				let mut call = self
			.clients
			.select(&access)?
			.post(format!(
				"{}/chat/completions",
				access.endpoint.trim_end_matches('/')
			))
			// Override only inference, including response-body reads. Other HTTP
			// traffic retains the shared client's timeout and connection policy.
			.timeout(deadline);
				if !access.bearer.expose_secret().is_empty() {
					call = call.bearer_auth(access.bearer.expose_secret());
				}
				let call = streaming_body::apply_streaming_body(call, content_length, body);
				let started = std::time::Instant::now();
				let result = outside
					.exclusive(async || {
						dispatch.begin();
						let response = streaming_body::send_with_timeouts(
							call,
							upload_progress,
							streaming,
							stall,
							stall,
						)
						.await?;
						metrics::histogram!("aidash_model_response_headers_seconds")
							.record(started.elapsed().as_secs_f64());
						if !response.status().is_success() {
							return Err(model_rejection_for_exposure(
								response,
								&self.config,
								request.in_history_exposure,
							)
							.await);
						}
						if streaming {
							read_stream(response, progress, stall).await
						} else {
							parse_openai(
								&crate::response::bytes(response, MAX_RESPONSE_BYTES).await?,
							)
						}
					})
					.await;
				// Unknown usage is absent, never a zero sample; a truncated or
				// refused completion is still billed.
				if let Some(usage) = billed_usage(&result) {
					for (direction, tokens) in [
						("input", usage.reported.input_tokens),
						("output", usage.reported.output_tokens),
						("input_cached_read", usage.reported.cache_read_tokens),
						("input_cached_write", usage.reported.cache_write_tokens),
					] {
						if let Some(tokens) = tokens {
							metrics::counter!(
								"aidash_model_tokens_total",
								"direction" => direction,
								"family" => self.config.metric_family()
							)
							.increment(tokens);
						}
					}
				}
				result
			})
			.await
			.map_err(|_| {
				Error::upstream(
					Service::ModelProvider,
					"call model provider",
					"model inference timed out",
				)
			})
			.flatten()
			.map_err(|error| dispatch.mark(name_input_too_large(error, &self.config)))
	}
}

/// Usage the provider billed: an accepted completion, or a truncated or
/// refused one whose output is discarded but whose tokens were still spent.
fn billed_usage(result: &Result<ModelResponse>) -> Option<&ModelResponse> {
	match result {
		Ok(response) => Some(response),
		Err(error) => error.terminal_usage(),
	}
}

/// The sticky-routing id every Run step sends (ADR 0115), on the
/// Chat and the Responses transport alike. Absent without a Cache Scope, a Run
/// or the deployment's Cache Salt Keys, so standalone Model Calls send none.
pub(crate) fn routing_session(
	keys: Option<&CacheSaltKeys>,
	request: &ModelRequest,
) -> Result<Option<String>> {
	match (&request.cache_scope, request.routing_run, keys) {
		(Some(scope), Some(run), Some(keys)) => keys.session_id(scope, run).map(Some),
		_ => Ok(None),
	}
}

/// OpenRouter compression is disabled on every request. Delivery evidence
/// requires the provider to receive the entire projection.
/// A salted request's Workspace Cache Salt line starts `system`; it never enters
/// request metadata or accounting, and a Keyless endpoint gets it too, since it
/// still separates Workspaces on a shared endpoint.
///
/// `provider`, `session_id`, `transforms`, `prompt_cache_options` and
/// `reasoning` go only to OpenRouter. A Keyless (`openai_compatible`) endpoint
/// receives only Chat Completions fields, with reasoning effort as the
/// standard `reasoning_effort` (#1169).
/// The authorization envelope excludes messages and media bytes.
fn chat_controls_envelope(
	config: &ModelConfig,
	request: &ModelRequest,
	preferences: Option<&Value>,
	streaming: bool,
) -> Value {
	let mut body = json!({"model": config.model_id});
	if !request.tools.is_empty() {
		body["tools"] = Value::Array(
			request
				.tools
				.iter()
				.map(|t| {
					json!({
						"type": "function",
						"function": {
							"name": t.name,
							"description": t.description,
							"parameters": t.parameters,
						}
					})
				})
				.collect(),
		);
	}
	if let Some(cap) = request.max_output_tokens {
		body["max_tokens"] = json!(cap);
	}
	aidash_domain::tool::provider_tools::append(&mut body, &request.provider_tools);
	if !config.is_openrouter() {
		if let Some(effort) = config.reasoning_effort {
			body["reasoning_effort"] = json!(effort);
		}
	} else {
		body["transforms"] = json!([]);
		body["plugins"] = aidash_domain::tool::provider_tools::compression_disabled();
		if let Some(prefs) = preferences {
			body["provider"] = prefs.clone();
		}
		if let Some(effort) = config.reasoning_effort {
			body["reasoning"] = if matches!(effort, aidash_domain::model::ReasoningEffort::None) {
				json!({"enabled": false})
			} else {
				json!({"effort": effort})
			};
		}
	}
	if streaming {
		body["stream"] = json!(true);
		body["stream_options"] = json!({"include_usage": true});
	}
	body
}

#[cfg(feature = "test-support")]
pub fn chat_request_body(config: &ModelConfig, request: &ModelRequest) -> Value {
	request_body(config, request, vec![], None, None, Default::default())
}

#[cfg(any(test, feature = "test-support"))]
fn request_body(
	config: &ModelConfig,
	request: &ModelRequest,
	media_routes: Vec<String>,
	salt: Option<&str>,
	session: Option<&str>,
	requirement: aidash_domain::data_protection::Requirement,
) -> Value {
	let mut body = request.input_body();
	if let Some(salt) = salt {
		// With a cache breakpoint, `system` is one marked text block; the
		// salt starts its text, so cached prefixes stay per Workspace.
		let system = match &mut body["messages"][0]["content"] {
			Value::Array(blocks) => &mut blocks[0]["text"],
			text => text,
		};
		let salted = format!("{salt}{}", system.as_str().unwrap_or_default());
		*system = Value::String(salted);
	}
	body["model"] = json!(config.model_id);
	if let Some(cap) = request.max_output_tokens {
		body["max_tokens"] = json!(cap);
	}
	if !config.is_openrouter() {
		if let Some(effort) = config.reasoning_effort {
			body["reasoning_effort"] = json!(effort);
		}
		return body;
	}
	body["transforms"] = json!([]);
	body["plugins"] = aidash_domain::tool::provider_tools::compression_disabled();
	body["provider"] = provider_preferences(config, media_routes, requirement);
	if let Some(effort) = config.reasoning_effort {
		body["reasoning"] = if matches!(effort, aidash_domain::model::ReasoningEffort::None) {
			json!({"enabled": false})
		} else {
			json!({"effort": effort})
		};
	}
	if let Some(session) = session {
		body["session_id"] = json!(session);
	}
	if config.explicit_cache_only() {
		body["prompt_cache_options"] = json!({"mode": "explicit"});
		if request.cache_breakpoints
			&& let Some(messages) = body["messages"].as_array_mut()
		{
			mark_previous_step(messages);
		}
	}
	body
}

/// Explicit mode looks up only the breakpoints in the request itself, so the
/// entry the previous step wrote is read only if its position is marked again:
/// the last message with content before the last Model Turn, which is where
/// the history breakpoint sat on that step (ADR 0115).
#[cfg(any(test, feature = "test-support"))]
fn mark_previous_step(messages: &mut [Value]) {
	let Some(assistant) = messages
		.iter()
		.rposition(|message| message["role"] == "assistant")
	else {
		return;
	};
	// `system` at index 0 already has its own marker.
	aidash_domain::projection::native::mark_last_text(&mut messages[1..assistant]);
}

pub(crate) async fn model_rejection_for_exposure(
	response: reqwest::Response,
	config: &ModelConfig,
	in_history_exposure: bool,
) -> Error {
	let status = response.status().as_u16();
	let retry_after = crate::tools::tool_retry_after(response.headers());
	let body = crate::response::json::<Value>(response, 16_384).await.ok();
	exposure_rejection_flag(status, body.as_ref(), in_history_exposure).unwrap_or_else(|| {
		rejection_after(
			status,
			retry_after,
			body.as_ref(),
			config.provider_credential.is_some(),
		)
	})
}

#[cfg(test)]
fn rejection(status: u16, body: Option<&Value>, config: &ModelConfig) -> Error {
	name_input_too_large(
		rejection_after(status, None, body, config.provider_credential.is_some()),
		config,
	)
}

pub(crate) fn exposure_rejection_flag(
	status: u16,
	body: Option<&Value>,
	in_history_exposure: bool,
) -> Option<Error> {
	if !in_history_exposure || !matches!(status, 400 | 422) {
		return None;
	}
	let text = body?.to_string().to_ascii_lowercase();
	["additional_tools", "capability_call"]
		.iter()
		.any(|needle| text.contains(needle))
		.then(|| Error::ProviderRejected {
			status,
			reason: format!(
				"{}: the provider refused the appended tool definitions",
				aidash_domain::exposure::EXPOSURE_ENTRIES_REJECTED
			),
		})
}

#[cfg(test)]
pub(crate) fn exposure_rejection(
	status: u16,
	body: Option<&Value>,
	request: &ModelRequest,
) -> Option<Error> {
	exposure_rejection_flag(status, body, request.in_history_exposure)
}

/// The Credential Broker sends only this classification across the trust
/// boundary. Its own request-body limit is handled before upstream dispatch.
pub fn input_rejection_code(status: u16, body: Option<&Value>) -> Option<&'static str> {
	match input_rejection(status, body, false)? {
		Error::ContextOverflow => Some("provider_context_overflow"),
		Error::ProviderInputTooLarge { .. } => Some("provider_payload_too_large"),
		_ => None,
	}
}

/// Only explicit evidence of an input context limit warrants a Summary.
/// A bare 413 calls for payload reduction.
fn input_rejection(status: u16, body: Option<&Value>, in_stream: bool) -> Option<Error> {
	if matches!(status, 400 | 413) && body.is_some_and(context_overflow) {
		return Some(Error::ContextOverflow);
	}
	unnamed_input_too_large(status, body, in_stream)
}

/// Both Chat and Responses consume the same normalized Broker envelope.
/// Keep the reason unadorned here. The outer inference boundary adds
/// provider and model once, including for errors from an open stream.
fn rejection_after(
	status: u16,
	retry_after: Option<std::time::Duration>,
	body: Option<&Value>,
	byok: bool,
) -> Error {
	if byok {
		let code = body
			.and_then(|body| body.pointer("/error/code"))
			.and_then(Value::as_str);
		match (status, code) {
			(413, Some("broker_request_body_too_large")) => {
				return Error::BrokerRequestBodyTooLarge;
			}
			(400, Some("provider_context_overflow")) => return Error::ContextOverflow,
			(413, Some("provider_payload_too_large")) => {
				return Error::ProviderInputTooLarge {
					status,
					reason: "provider payload limit exceeded".into(),
				};
			}
			_ => {}
		}
	}
	if let Some(error) = input_rejection(status, body, false) {
		return error;
	}
	crate::response::rejection_after(status, retry_after, body, byok)
}

/// A failure that arrived inside an open stream, where no model is at hand.
fn stream_rejection(status: u16, body: Option<&Value>, byok: bool) -> Error {
	input_rejection(status, body, true)
		.unwrap_or_else(|| crate::response::rejection(status, body, byok))
}

/// [`input_too_large`] where the model is not at hand. Inside a stream the
/// status is often not the provider's own, so `in_stream` trusts the phrase.
pub(crate) fn unnamed_input_too_large(
	status: u16,
	body: Option<&Value>,
	in_stream: bool,
) -> Option<Error> {
	input_too_large(status, body)
		.or_else(|| in_stream.then(|| size_phrase(body)).flatten())
		.map(|message| Error::ProviderInputTooLarge {
			status,
			reason: message,
		})
}

/// Complete a size refusal classified without the model with its provider and model.
pub(crate) fn name_input_too_large(error: Error, config: &ModelConfig) -> Error {
	match error {
		Error::ProviderInputTooLarge { status, reason } => Error::ProviderInputTooLarge {
			status,
			reason: provider_input_too_large(&config.provider, &config.model_id, &reason),
		},
		other => other,
	}
}

/// The provider's own words when it refused the request's input as too large:
/// a `413`, or a `400` whose message says so. Aidash checks no size
/// beforehand, so this is how a size limit reaches the Run (#1168 decision 12).
fn input_too_large(status: u16, body: Option<&Value>) -> Option<String> {
	if status == 413
		|| (status == 400
			&& body
				.and_then(|b| b.pointer("/error/code"))
				.and_then(Value::as_str)
				== Some("provider_input_too_large"))
		|| body
			.and_then(openrouter_error_type)
			.is_some_and(|kind| matches!(kind, "payload_too_large" | "image_too_large"))
	{
		return Some(provider_message(body).unwrap_or_else(|| format!("HTTP {status}")));
	}
	(status == 400).then(|| size_phrase(body)).flatten()
}

/// The provider's message when it names the input's own size.
fn size_phrase(body: Option<&Value>) -> Option<String> {
	// Phrases about the size of the input itself, never about a parameter
	// such as `max_tokens` or a malformed payload.
	const PATTERNS: [&str; 9] = [
		"file too large",
		"image too large",
		"request too large",
		"payload too large",
		"entity too large",
		"file size",
		"image size",
		"request size",
		"maximum allowed size",
	];
	let message = provider_message(body)?;
	let lower = message.to_ascii_lowercase();
	PATTERNS
		.iter()
		.any(|pattern| lower.contains(pattern))
		.then_some(message)
}

/// The provider's own message, bounded and single-line so it cannot carry
/// much of the input back.
fn provider_message(body: Option<&Value>) -> Option<String> {
	let message = ["/error/message", "/error/metadata/raw", "/detail"]
		.iter()
		.find_map(|pointer| body?.pointer(pointer).and_then(Value::as_str))?;
	let text: String = message
		.chars()
		.map(|c| if c.is_control() { ' ' } else { c })
		.take(300)
		.collect();
	let text = text.trim();
	(!text.is_empty()).then(|| text.to_owned())
}

/// The `provider_input_too_large` refusal, naming the provider, the model and
/// the provider's message.
pub(crate) fn provider_input_too_large(provider: &str, model: &str, message: &str) -> String {
	format!(
		"provider_input_too_large: {provider} refused the input to {model} as too large: {message}"
	)
}

/// Provider-proven Context Overflow, as reported by OpenRouter ("This endpoint's
/// maximum context length is N tokens...") or relayed upstream wording.
/// OpenRouter's canonical refusal type. Chat places it in `error.metadata`,
/// and a failed Responses object carries it beside `error`. Protocol-native
/// codes and messages are best effort, so this type is checked first.
/// <https://openrouter.ai/docs/api_reference/errors-and-debugging#typed-error-codes>
pub(crate) fn openrouter_error_type(body: &Value) -> Option<&str> {
	[
		"/error/metadata/error_type",
		"/error_type",
		"/response/error_type",
	]
	.iter()
	.find_map(|pointer| body.pointer(pointer).and_then(Value::as_str))
}

fn context_overflow(body: &Value) -> bool {
	if openrouter_error_type(body) == Some("context_length_exceeded") {
		return true;
	}
	const PATTERNS: [&str; 7] = [
		// Anthropic and Google, when their own APIs are called.
		"exceed context limit",
		"exceeds the maximum number of tokens allowed",
		"maximum context length",
		"context_length_exceeded",
		"context length exceeded",
		"prompt is too long",
		"exceeds the context window",
	];
	["/error/code", "/error/message", "/error/metadata/raw"]
		.iter()
		.filter_map(|pointer| body.pointer(pointer).and_then(Value::as_str))
		.any(|text| {
			let text = text.to_ascii_lowercase();
			PATTERNS.iter().any(|pattern| text.contains(pattern))
		})
}

/// Largest accepted completion, whether received whole or assembled from a stream.
const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Read a streamed completion until `[DONE]`. Data events reset the stall timer;
/// provider keepalive comments reset it only until the first output arrives
/// (see `StreamAssembler::push`). Endpoints that ignore `stream`
/// and answer with a whole JSON completion are parsed as a non-streamed
/// response, without progress.
async fn read_stream(
	mut response: reqwest::Response,
	progress: &dyn InferenceProgressSink,
	stall: std::time::Duration,
) -> Result<ModelResponse> {
	match stream::media_type(&response) {
		stream::MediaType::EventStream => {}
		stream::MediaType::Json => {
			return parse_openai(&crate::response::bytes(response, MAX_RESPONSE_BYTES).await?);
		}
		stream::MediaType::Other => {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"provider answered a streamed request with an unsupported content type",
			));
		}
	}
	let mut assembler = stream::StreamAssembler::new(progress, MAX_RESPONSE_BYTES);
	let mut last_data = tokio::time::Instant::now();
	while !assembler.done() {
		let chunk = tokio::time::timeout_at(last_data + stall, response.chunk())
			.await
			.map_err(|_| Error::InferenceStalled)?
			.map_err(crate::http_error)?;
		let Some(chunk) = chunk else {
			break;
		};
		if assembler.push(&chunk)? {
			last_data = tokio::time::Instant::now();
		}
	}
	assembler.finish()
}

pub(crate) fn safe_upstream_reason(detail: &str) -> String {
	let normalized = detail.to_ascii_lowercase();
	if normalized.contains("audio")
		&& (normalized.contains("exceed")
			|| normalized.contains("too long")
			|| normalized.contains("duration limit"))
	{
		return "Audio exceeds the provider limit".into();
	}
	"upstream rejected the request".into()
}

/// Only the cost fields OpenRouter reports in credits, kept as raw JSON text.
/// Without `serde_json`'s `arbitrary_precision`, a parsed `Value` would already
/// have rounded each decimal to the nearest `f64`.
#[derive(Deserialize)]
struct RawCosts<'a> {
	#[serde(borrow)]
	usage: Option<RawUsageCosts<'a>>,
}
#[derive(Deserialize)]
struct RawUsageCosts<'a> {
	#[serde(borrow)]
	cost: Option<&'a RawValue>,
	#[serde(borrow)]
	cost_details: Option<RawCostDetails<'a>>,
}
#[derive(Deserialize)]
struct RawCostDetails<'a> {
	#[serde(borrow)]
	upstream_inference_cost: Option<&'a RawValue>,
}

fn provider_cost(body: &[u8]) -> Option<ProviderCost> {
	// A cost field with an unexpected shape is unknown, not a parse failure.
	let usage = serde_json::from_slice::<RawCosts>(body).ok()?.usage?;
	ProviderCost::from_report(
		usage.cost.map(RawValue::get),
		usage
			.cost_details
			.and_then(|details| details.upstream_inference_cost)
			.map(RawValue::get),
	)
}

#[derive(Deserialize)]
struct RawResponseCosts<'a> {
	#[serde(borrow)]
	response: Option<RawResponseUsage<'a>>,
}
#[derive(Deserialize)]
struct RawResponseUsage<'a> {
	#[serde(borrow)]
	usage: Option<RawUsageCosts<'a>>,
}

/// OpenRouter's reported cost inside a Responses terminal event. Parsed from
/// the raw event bytes so the decimal keeps its exact text, as the chat path
/// does.
pub(crate) fn response_provider_cost(event: &[u8]) -> Option<ProviderCost> {
	let usage = serde_json::from_slice::<RawResponseCosts>(event)
		.ok()?
		.response?
		.usage?;
	ProviderCost::from_report(
		usage.cost.map(RawValue::get),
		usage
			.cost_details
			.and_then(|details| details.upstream_inference_cost)
			.map(RawValue::get),
	)
}

pub fn parse_openai(body: &[u8]) -> Result<ModelResponse> {
	let value: Value = serde_json::from_slice(body).map_err(|error| {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			format!("invalid response JSON: {error}"),
		)
	})?;
	let choice = value.pointer("/choices/0").ok_or_else(|| {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"provider returned no completion choice",
		)
	})?;
	let message = &choice["message"];
	let count = |pointer: &str| value.pointer(pointer).and_then(Value::as_u64);
	let reported = ReportedUsage {
		server_tool_use: provider_activity::usage(&value),
		input_tokens: count("/usage/prompt_tokens"),
		output_tokens: count("/usage/completion_tokens"),
		cache_read_tokens: count("/usage/prompt_tokens_details/cached_tokens"),
		cache_write_tokens: count("/usage/prompt_tokens_details/cache_write_tokens"),
		reasoning_tokens: count("/usage/completion_tokens_details/reasoning_tokens"),
		cost: provider_cost(body),
		provider_identity: provider_identity(&value),
	};
	let usage = ModelResponse {
		usage_complete: reported.input_tokens.is_some() && reported.output_tokens.is_some(),
		input_tokens: reported.input_tokens.unwrap_or(0),
		output_tokens: reported.output_tokens.unwrap_or(0),
		reported,
		..Default::default()
	};
	// Ordinary inference rejects every terminal response. Bounded MCP sampling
	// can accept truncated text, while no terminal tool call may escape.
	let terminal = |failure| {
		let mut response = usage.clone();
		if matches!(
			failure,
			Failure::OutputTruncated | Failure::ModelContextWindowExceeded
		) {
			response.text = message["content"].as_str().unwrap_or_default().to_owned();
		}
		Err(Error::TerminalResponse(failure, Box::new(response)))
	};
	if !message["refusal"].is_null() {
		return terminal(Failure::Refused);
	}
	if ["native_finish_reason", "finish_reason"]
		.iter()
		.any(|key| choice[*key] == "model_context_window_exceeded")
	{
		return terminal(Failure::ModelContextWindowExceeded);
	}
	match choice["finish_reason"].as_str() {
		Some("stop" | "tool_calls") => {}
		Some("length") => return terminal(Failure::OutputTruncated),
		Some("content_filter") => return terminal(Failure::Refused),
		_ => {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"provider returned an unexpected finish reason",
			));
		}
	}
	let content = message["content"].as_str().unwrap_or_default();
	let mut result = ModelResponse {
		provider_activity: provider_activity::chat(message),
		text: if content.trim().is_empty() {
			String::new()
		} else {
			content.to_owned()
		},
		// Kept as received; the harness decides whether the Run records it.
		reasoning: aidash_domain::provider::reasoning::Reasoning::from_chat_message(message),
		..usage
	};
	if let Some(calls) = message["tool_calls"].as_array() {
		for call in calls {
			if call["type"].as_str().is_some_and(|kind| kind != "function") {
				if let Some(activity) = provider_activity::item(call) {
					result.provider_activity.push(activity);
					continue;
				}
				return Err(Error::upstream(
					Service::ModelProvider,
					"call model provider",
					"unknown provider tool call",
				));
			}
			// Argument text that is not a JSON object becomes a Rejected Call (#1193).
			result.tool_calls.push(ToolCall::from_provider_text(
				field(call, "id")?,
				field(&call["function"], "name")?,
				call.pointer("/function/arguments")
					.and_then(Value::as_str)
					.ok_or_else(|| {
						Error::upstream(
							Service::ModelProvider,
							"call model provider",
							"missing tool arguments",
						)
					})?,
			));
		}
	}
	if (choice["finish_reason"] == "tool_calls") == result.tool_calls.is_empty() {
		return Err(Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"provider finish reason does not match tool calls",
		));
	}
	validate_response(&result)?;
	Ok(result)
}

/// Retain bounded, explicit response fields only. In particular, a provider
/// name is not an endpoint tag, and no requested value fills a missing field.
fn provider_identity(value: &Value) -> Option<ProviderIdentity> {
	let identity = ProviderIdentity {
		reported_model: identity_field(value, "model"),
		reported_provider: identity_field(value, "provider"),
		// OpenRouter's ordinary completion schema does not report an exact
		// endpoint tag. Preserve one only if explicitly supplied upstream.
		reported_route: identity_field(value, "provider_route"),
		provider_request_id: identity_field(value, "id"),
	};
	(identity != ProviderIdentity::default()).then_some(identity)
}

/// One such field, if it is bounded text.
pub(crate) fn identity_field(value: &Value, name: &str) -> Option<String> {
	value
		.get(name)
		.and_then(Value::as_str)
		.filter(|text| {
			!text.trim().is_empty()
				&& text.len() <= PROVIDER_IDENTITY_FIELD_BYTES
				&& !text.chars().any(char::is_control)
		})
		.map(str::to_owned)
}

fn field(v: &Value, key: &str) -> Result<String> {
	v[key].as_str().map(str::to_owned).ok_or_else(|| {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			format!("provider omitted {key}"),
		)
	})
}
fn validate_response(r: &ModelResponse) -> Result<()> {
	let mut ids = std::collections::HashSet::new();
	if r.text.is_empty() && r.tool_calls.is_empty() {
		return Err(Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"empty model response",
		));
	}
	for c in &r.tool_calls {
		if c.id.is_empty() || !ids.insert(&c.id) || !c.arguments.is_object() {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"invalid or duplicate model tool call",
			));
		}
	}
	Ok(())
}

/// Offer text in pieces that each fit a stored progress item.
fn offer_text(progress: &dyn InferenceProgressSink, mut text: &str) {
	const PIECE: usize = MAX_PROGRESS_ITEM_BYTES / 2;
	while !text.is_empty() {
		let mut end = text.len().min(PIECE);
		while !text.is_char_boundary(end) {
			end -= 1;
		}
		let (piece, rest) = text.split_at(end);
		progress.offer(InferenceProgress::Text {
			text: piece.to_owned(),
		});
		text = rest;
	}
}

mod stream;

#[cfg(test)]
pub(crate) mod tests;

fn validate_provider_tools_slice(
	body: &Value,
	tools: &[aidash_domain::tool::provider_tools::PinnedTool],
) -> Result<()> {
	let signed = tools
		.iter()
		.map(|tool| {
			(
				tool.tool_type.as_str(),
				tool.digest(),
				tool.binding.max_tool_calls,
			)
		})
		.collect::<Vec<_>>();
	aidash_domain::tool::provider_tools::authorize(
		body,
		signed
			.iter()
			.map(|(kind, digest, calls)| (*kind, digest.as_str(), *calls)),
	)?;
	Ok(())
}
