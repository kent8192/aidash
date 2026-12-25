//! Responses API transport for ChatGPT plans and OpenRouter Provider Credentials.
//!
//! Plan usage requires `stream: true` and `store: false` and keeps no
//! conversation state, so every request carries the whole projected context
//! in `input`. A Run replays its observable messages, Model Turns and
//! reasoning items (#942, amending ADR 0083). Output is
//! accepted only from `response.completed`; truncated terminal responses retain
//! text for bounded MCP sampling. Deltas feed sanitized Inference Progress.
use super::{CacheSaltKeys, MAX_RESPONSE_BYTES, safe_upstream_reason};
use crate::{Error, Result};
use aidash_application::ports::{InferenceProgressSink, ModelProvider};
use aidash_application::provider_access::{Context, Inference, Operation, ProviderAccess, Source};
use aidash_application::upstream::Service;
use aidash_domain::provider::responses::{self as input, TOOL_NAMESPACE};
use aidash_domain::{
	context::recovery::Failure as ContextFailure,
	model::ModelConfig,
	plan_connections::{Disposition, Failure},
	provider::{
		ContentPart, ModelRequest, ModelResponse, ToolCall,
		progress::{InferenceProgress, MAX_PROGRESS_ITEM_BYTES},
		usage::{ProviderCost, ReportedUsage},
	},
};
use async_trait::async_trait;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The whole stream may carry this many times the assembled limit.
const STREAM_ENVELOPE_FACTOR: usize = 128;

pub struct ResponsesProvider {
	pub clients: crate::keyless::Clients,
	pub config: ModelConfig,
	pub access: Arc<dyn ProviderAccess>,
	pub context: Context,
	pub cache_salt: Option<CacheSaltKeys>,
	/// Optional opener for streaming [`aidash_domain::media::MediaHandle`] parts (ADR 0246).
	pub media_opener: Option<Arc<dyn aidash_application::ports::execution::media::MediaOpener>>,
}

impl ResponsesProvider {
	fn call_context(
		&self,
		max_output_tokens: Option<u32>,
		cache_breakpoints: bool,
		extended_cache_ttl: bool,
		provider_tools: Vec<aidash_domain::tool::provider_tools::PinnedTool>,
	) -> Context {
		let mut context = self.context.clone();
		context.inference = Some(Inference {
			provider_tools,
			model: self.config.model_id.clone(),
			operations: vec![Operation::Chat],
			max_output_tokens,
			cache_breakpoints,
			extended_cache_ttl,
			call: None,
			hosts: vec![],
		});
		context
	}
	fn is_plan(&self) -> bool {
		self.config.uses_plan_connection()
	}
	/// Plan usage is a Plan Connection; every other Responses route is an
	/// OpenRouter model served by the Tenant's Provider Credential.
	fn source(&self) -> Source {
		if let Some(provider) = &self.config.plan_connection {
			return Source::Plan {
				provider: provider.clone(),
			};
		}
		match &self.config.provider_credential {
			Some(provider) => Source::Tenant {
				provider: provider.clone(),
			},
			None => Source::Keyless,
		}
	}
}

/// Test seam: a Plan Connection always resolves to OpenAI's fixed endpoint, so
/// a worker-driven Run cannot reach a fake OpenAI. A test registers a plan
/// model id here, after the real access port has admitted and resolved the
/// call, to send that model's requests to its fake instead. Compiled only into
/// `test-support` builds, which no production dependency enables (ADR 0006).
#[cfg(feature = "test-support")]
pub mod plan_endpoint_for_test {
	use aidash_application::provider_access::Access;
	use std::{
		collections::BTreeMap,
		sync::{Mutex, OnceLock},
	};

	fn endpoints() -> &'static Mutex<BTreeMap<String, String>> {
		static ENDPOINTS: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
		ENDPOINTS.get_or_init(Mutex::default)
	}

	/// Send the plan requests of `model_id` to `endpoint`. Model ids are
	/// unique per test, so concurrent tests do not see each other's fakes.
	pub fn redirect(model_id: &str, endpoint: &str) {
		endpoints()
			.lock()
			.expect("plan endpoint lock")
			.insert(model_id.to_owned(), endpoint.to_owned());
	}

	pub(super) fn apply(model_id: &str, mut access: Access) -> Access {
		if let Some(endpoint) = endpoints()
			.lock()
			.expect("plan endpoint lock")
			.get(model_id)
		{
			access.endpoint.clone_from(endpoint);
		}
		access
	}
}

/// A classified plan rejection and whether the access layer must act on it.
pub(crate) struct PlanRejection {
	pub error: Error,
	pub disposition: Option<Disposition>,
}

/// Classifies a non-2xx plan reply. Bodies may be `{"detail": "..."}` before
/// a stream opens, so the status decides when no code is present. Provider
/// text never leaves this function.
pub(crate) fn plan_rejection(status: u16, body: Option<&Value>) -> PlanRejection {
	let error = body
		.and_then(|body| body.get("error"))
		.filter(|e| e.is_object());
	let code = error
		.and_then(|error| error.get("code"))
		.and_then(Value::as_str);
	let param = error
		.and_then(|error| error.get("param"))
		.and_then(Value::as_str);
	if matches!(status, 400 | 413)
		&& let Some(body) = body
		&& (code == Some("context_length_exceeded") || super::context_overflow(body))
	{
		return PlanRejection {
			error: Error::ContextOverflow,
			disposition: None,
		};
	}
	// The input itself was too large: nothing about the Plan Connection is wrong.
	if let Some(error) = super::unnamed_input_too_large(status, body, false) {
		return PlanRejection {
			error,
			disposition: None,
		};
	}
	let disposition = aidash_domain::plan_connections::classify(status, code, param);
	let error = match disposition {
		Disposition::Fail(failure) => Error::Plan(failure),
		Disposition::MarkIneligible => Error::Plan(Failure::Ineligible),
		Disposition::RefreshThenReconnect => Error::Plan(Failure::NeedsReconnection),
		// Retried as transport with the usual bounded backoff.
		Disposition::Transient => plan_unavailable(),
	};
	PlanRejection {
		error,
		disposition: Some(disposition),
	}
}

fn plan_unavailable() -> Error {
	Error::upstream(
		Service::ModelProvider,
		"call model provider",
		"ChatGPT plan usage is temporarily unavailable",
	)
}

/// The model-visible Responses body is shared with request accounting. The
/// adapter adds only route controls, model configuration, the Tenant salt and
/// the Run's Sticky-routing id, and moves the instructions to the front of
/// `input` (see [`lead_with_instructions`]).
pub(crate) fn request_body(
	config: &ModelConfig,
	request: &ModelRequest,
	salt: Option<&str>,
	session: Option<&str>,
) -> Result<Value> {
	if request
		.content_parts
		.iter()
		.any(|part| matches!(part, ContentPart::Audio { .. }))
	{
		return Err(Error::Plan(Failure::Unsupported(
			aidash_domain::plan_connections::Unsupported::Input,
		)));
	}
	let mut body = input::encoded_input_body(request)?;
	drop_unreplayable_reasoning(&mut body);
	body["model"] = json!(config.model_id);
	lead_with_instructions(
		&mut body,
		&format!("{}{}", salt.unwrap_or_default(), request.instructions),
	);
	// Plan usage requires both; neither is configurable (ADR 0007).
	body["store"] = json!(false);
	body["stream"] = json!(true);
	if let Some(cap) = request.max_output_tokens {
		body["max_output_tokens"] = json!(cap);
	}
	// With `store: false` the provider keeps no reasoning item, so a replayed
	// item is usable only with its encrypted content, which the provider
	// returns only when asked (#942). A route with passback off replays none.
	if config.reasoning_passback() {
		body["include"] = json!(["reasoning.encrypted_content"]);
	}
	if let Some(effort) = config.reasoning_effort {
		body["reasoning"] = json!({"effort": effort});
	}
	// The same value goes in the `session-id` header (see `infer_plan`).
	if let Some(session) = session {
		body["prompt_cache_key"] = json!(session);
	}
	Ok(body)
}

/// Send the salt line and the instructions as the first `input` item, a
/// `developer` message, and leave top-level `instructions` empty (#1188, #1199).
///
/// From GPT-6.2 on, OpenAI appends top-level `instructions` after
/// `input`, beyond every cache breakpoint, and bills them uncached on every
/// request (OpenAI prompt caching guide). Left there, every request re-sent
/// the whole instruction block at full price, and the Tenant Cache Salt no
/// longer started the cached prefix (ADR 0016). As the first item they are
/// part of every request's reusable prefix. Earlier models render
/// `instructions` before `input` anyway, so for them only the message
/// wrapper changes. A body without an `input` array keeps them top-level
/// rather than losing them.
pub(super) fn lead_with_instructions(body: &mut Value, text: &str) {
	let moved = match body["input"].as_array_mut() {
		Some(items) => {
			if !text.is_empty() {
				items.insert(
					0,
					json!({"role":"developer","content":[{"type":"input_text","text":text}]}),
				);
			}
			true
		}
		None => false,
	};
	body["instructions"] = json!(if moved { "" } else { text });
}

/// Remove replayed `reasoning` items that carry no encrypted content. Under
/// `store: false` such an item only names an ID the provider never stored, so
/// resending it would be rejected; it is left out of every request alike, so
/// the cached prefix stays stable. Other Responses routes resend items as
/// received (#942).
pub(super) fn drop_unreplayable_reasoning(body: &mut Value) {
	if let Some(items) = body["input"].as_array_mut() {
		items.retain(|item| {
			item["type"] != "reasoning"
				|| item["encrypted_content"]
					.as_str()
					.is_some_and(|content| !content.is_empty())
		});
	}
}

/// OpenRouter's Responses body. It uses flat function tools and no namespace
/// on calls, keeps the same provider preferences as the chat body, and never
/// sends conversation state or a previous response ID. A Run's opaque
/// `session_id` keeps it on one provider, as on chat. Streaming
/// is added by the caller only when the model streams.
pub(super) fn openrouter_request_body(
	config: &ModelConfig,
	request: &ModelRequest,
	salt: Option<&str>,
	session: Option<&str>,
	media_routes: Vec<String>,
	requirement: aidash_domain::data_protection::Requirement,
) -> Result<Value> {
	let mut body = input::encoded_openrouter_input_body(request)?;
	body["model"] = json!(config.model_id);
	lead_with_instructions(
		&mut body,
		&format!("{}{}", salt.unwrap_or_default(), request.instructions),
	);
	if let Some(cap) = request.max_output_tokens {
		body["max_output_tokens"] = json!(cap);
	}
	body["truncation"] = json!("disabled");
	body["plugins"] = aidash_domain::tool::provider_tools::compression_disabled();
	body["provider"] = super::provider_preferences(config, media_routes, requirement);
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
	}
	Ok(body)
}

#[async_trait]
impl ModelProvider for ResponsesProvider {
	async fn infer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		aidash_application::model_calls::PlanRetry::unmetered(outside, self, request, progress)
			.await
	}

	async fn infer_attempt(
		&self,
		outside: &mut aidash_application::OutsideTx,
		mut request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		retry: &mut aidash_application::model_calls::PlanRetry,
	) -> Result<ModelResponse> {
		let timeout = self.config.request_timeout()?;
		let now = std::time::Instant::now();
		let until = retry.deadline().unwrap_or_else(|| now + timeout);
		let deadline = until.saturating_duration_since(now);
		if deadline.is_zero() {
			return Err(Error::InferenceStalled);
		}
		let stall = self.config.stream_stall_timeout()?;
		outside
			.deadline(deadline)
			.run(async {
				request.validate()?;

				// A plan never takes breakpoints, and an OpenRouter route only
				// when its definition declares them (ADR 0019, ADR 0251).
				if request.cache_breakpoints
					&& (self.is_plan() || !self.config.accepts_cache_breakpoints())
				{
					return Err(Error::Invalid(format!(
						"model {} does not accept cache breakpoints",
						self.config.model_id
					)));
				}
				if request.cache_ttl
					== Some(aidash_domain::provider::cache::ResolvedCacheTtl::OneHour)
					&& (self.is_plan() || !self.config.supports_extended_cache_ttl())
				{
					return Err(Error::Invalid(format!(
						"model {} does not support 1h prompt cache TTL",
						self.config.model_id
					)));
				}
				if self.is_plan() {
					aidash_application::provider_tools::admit_request(
						&self.config,
						&self.context,
						&request.provider_tools,
					)?;
					self.infer_plan(outside, &mut request, progress, until, stall, retry)
						.await
				} else {
					self.infer_openrouter(outside, &request, progress, deadline, stall)
						.await
				}
			})
			.await
			.map_err(|_| {
				Error::upstream(
					Service::ModelProvider,
					"call model provider",
					"model inference timed out",
				)
			})?
			.map_err(|error| super::name_input_too_large(error, &self.config))
	}
}

impl ResponsesProvider {
	/// OpenAI's plan Responses API, with the Plan Connection refresh rules.
	async fn infer_plan(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &mut ModelRequest,
		progress: &dyn InferenceProgressSink,
		until: std::time::Instant,
		stall: std::time::Duration,
		retry: &mut aidash_application::model_calls::PlanRetry,
	) -> Result<ModelResponse> {
		for part in &request.content_parts {
			let modality = match part {
				ContentPart::Handle(handle) if handle.is_image() => "image",
				ContentPart::Handle(handle) if handle.is_audio() => {
					return Err(Error::Plan(Failure::Unsupported(
						aidash_domain::plan_connections::Unsupported::Input,
					)));
				}
				ContentPart::Image { .. } | ContentPart::EncodedImage { .. } => "image",
				ContentPart::Audio { .. } => {
					return Err(Error::Plan(Failure::Unsupported(
						aidash_domain::plan_connections::Unsupported::Input,
					)));
				}
				_ => continue,
			};
			if !self.config.modalities.iter().any(|value| value == modality) {
				return Err(Error::Invalid(format!(
					"model {} does not support {modality} input",
					self.config.model_id
				)));
			}
		}
		let salt = salt_line(self, request)?;
		// Plan usage keeps a Run's requests on the machine that holds its cache
		// only when each one names the Run in a `session-id` header. A body
		// `prompt_cache_key` alone changed nothing in the #1188 measurements;
		// with the header, a single Run read at least the previous input minus
		// 1,024 tokens on 21 of 23 calls instead of none. The value is the
		// opaque Sticky-routing id (ADR 0115).
		let session = super::routing_session(self.cache_salt.as_ref(), request)?;
		let controls_envelope = responses_controls_envelope(
			&self.config,
			request,
			&request.provider_tools,
			true,
			None,
			true,
		);
		let replayed = super::closing_replay_opt(
			&self.config,
			aidash_domain::model::WireApi::Responses,
			&controls_envelope,
			session.clone(),
			progress,
		)?;
		let effective_session = replayed
			.as_ref()
			.map(|(_, s)| s.clone())
			.unwrap_or_else(|| session.clone());
		let context = self.call_context(
			request.max_output_tokens,
			false,
			false,
			request.provider_tools.clone(),
		);
		let source = self.source();
		let in_history_exposure = request.in_history_exposure;
		// OpenAI may reject an access token that has not expired; one
		// forced refresh may follow before the owner is asked to reconnect.
		// On retry, the caller re-enters with `retry` carrying the deadline
		// and `ModelRequest` (ADR 0246 — no buffered body retained).
		let (wire_body, parts_ref): (aidash_domain::provider::wire::WireBody, &[ContentPart]) =
			match &replayed {
				Some((body, _)) => (
					aidash_domain::provider::wire::WireBody::from_json_value(body)?,
					&[],
				),
				None => (
					aidash_domain::provider::wire::build_responses_wire_body(
						request,
						&aidash_domain::provider::wire::ResponsesWireControls {
							model: &self.config.model_id,
							salt: salt.as_deref(),
							is_plan: true,
							provider_tools: &request.provider_tools,
							reasoning_passback: self.config.reasoning_passback(),
							reasoning_effort: self.config.reasoning_effort,
							provider_preferences: None,
							session_id: effective_session.as_deref(),
							explicit_cache_only: false,
							streaming: true,
						},
					)?,
					&request.content_parts,
				),
			};
		let content_length = wire_body.content_length(parts_ref)?;
		super::cache::observe_wire_body(
			&wire_body,
			parts_ref,
			request,
			&self.config.provider,
			effective_session.as_deref(),
			self.cache_salt.as_ref(),
			progress,
		)?;
		// Rechecks current execution authority and pre-egress integrity on
		// BOTH initial send and 401 refresh retry.
		let prepared_media = super::streaming_body::prepare_media(
			&wire_body,
			parts_ref,
			self.media_opener.as_deref(),
		)
		.await?;
		let capture_sink = if wire_body.is_text_only()
			&& content_length <= aidash_domain::memory::closing::MAX_WIRE_REQUEST_BYTES as u64
		{
			progress.begin_request_capture(
				aidash_domain::model::WireApi::Responses,
				&self.config.provider,
				effective_session.as_deref(),
				content_length,
			)
		} else {
			None
		};
		let access = self
			.access
			.resolve(outside, &context, &self.config.endpoint, &source)
			.await?;
		#[cfg(feature = "test-support")]
		let access = plan_endpoint_for_test::apply(&self.config.model_id, access);
		let client = self.clients.select(&access)?;
		let (body, upload_progress) = super::streaming_body::build_streaming_body(
			wire_body,
			content_length,
			prepared_media,
			capture_sink,
			stall,
		);
		let remaining = until.saturating_duration_since(std::time::Instant::now());
		if remaining.is_zero() {
			return Err(Error::InferenceStalled);
		}
		let mut call = client
			.post(format!(
				"{}/responses",
				access.endpoint.trim_end_matches('/')
			))
			.timeout(remaining)
			.bearer_auth(access.bearer.expose_secret());
		if let Some(session) = &effective_session {
			call = call.header("session-id", session);
		}
		let call = super::streaming_body::apply_streaming_body(call, content_length, body);
		let started = std::time::Instant::now();
		let outcome = outside
			.exclusive(async || {
				let response = super::streaming_body::send_with_timeouts(
					call,
					upload_progress,
					true,
					stall,
					stall,
				)
				.await?;
				metrics::histogram!("aidash_model_response_headers_seconds")
					.record(started.elapsed().as_secs_f64());
				if response.status().is_success() {
					return Ok(Ok(read_stream(response, progress, stall, false).await));
				}
				let status = response.status().as_u16();
				let body = crate::response::json::<Value>(response, 16_384).await.ok();
				Ok::<_, Error>(Err((status, body)))
			})
			.await?;
		match outcome {
			Ok(result) => {
				// A rejected bearer reported after the stream opened still
				// needs its refresh or reconnection. Progress was shown, so
				// this call is not replayed; a refreshed token serves the
				// next attempt.
				let disposition = match result {
					Err(Error::Plan(Failure::Ineligible)) => Some(Disposition::MarkIneligible),
					Err(Error::Plan(Failure::NeedsReconnection)) => {
						Some(Disposition::RefreshThenReconnect)
					}
					_ => None,
				};
				if let Some(disposition) = disposition
					&& self
						.access
						.plan_rejected(outside, &context, disposition)
						.await?
				{
					return Err(plan_unavailable());
				}
				result
			}
			Err((status, body)) => {
				if let Some(error) =
					super::exposure_rejection_flag(status, body.as_ref(), in_history_exposure)
				{
					return Err(error);
				}
				let rejection = plan_rejection(status, body.as_ref());
				match rejection.disposition {
					Some(Disposition::RefreshThenReconnect) if retry.deadline().is_none() => {
						if self
							.access
							.plan_rejected(outside, &context, Disposition::RefreshThenReconnect)
							.await?
						{
							return Err(retry.refreshed(std::mem::take(request), until));
						}
					}
					// OpenAI asks for a new sign-in only after a terminal refresh
					// error or a confirmed revocation; a freshly refreshed token's
					// rejection is neither, so it is retried as unavailability.
					Some(Disposition::RefreshThenReconnect) => return Err(plan_unavailable()),
					Some(Disposition::MarkIneligible) => {
						self.access
							.plan_rejected(outside, &context, Disposition::MarkIneligible)
							.await?;
					}
					_ => {}
				}
				Err(rejection.error)
			}
		}
	}

	/// OpenRouter's Responses API, authenticated by the Tenant's Provider
	/// Credential. It shares the chat transport's route checks, provider
	/// preferences, salt and rejection mapping, and reports usage and cost.
	async fn infer_openrouter(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &ModelRequest,
		progress: &dyn InferenceProgressSink,
		deadline: std::time::Duration,
		stall: std::time::Duration,
	) -> Result<ModelResponse> {
		for part in &request.content_parts {
			let modality = match part {
				ContentPart::Handle(handle) if handle.is_image() => Some("image"),
				ContentPart::Handle(handle) if handle.is_audio() => Some("audio"),
				ContentPart::Image { .. } | ContentPart::EncodedImage { .. } => Some("image"),
				ContentPart::Audio { .. } => Some("audio"),
				_ => None,
			};
			if let Some(modality) = modality
				&& !self.config.modalities.iter().any(|value| value == modality)
			{
				return Err(Error::Invalid(format!(
					"model {} does not support {modality} input",
					self.config.model_id
				)));
			}
		}
		let mut context = crate::data_protection::context(
			outside,
			self.access.as_ref(),
			&self.call_context(
				request.max_output_tokens,
				request.cache_breakpoints,
				request.cache_breakpoints
					&& request.cache_ttl
						== Some(aidash_domain::provider::cache::ResolvedCacheTtl::OneHour),
				request.provider_tools.clone(),
			),
		)
		.await?;
		aidash_application::provider_tools::admit_request(
			&self.config,
			&context,
			&request.provider_tools,
		)?;
		// Clone only the small provider_tools metadata vector — never clone the
		// full ModelRequest/history/media (ADR 0246).
		let mut provider_tools = request.provider_tools.clone();
		for tool in &mut provider_tools {
			if tool.tool_type == "openrouter:shell" {
				let id = self
					.access
					.provider_container(
						outside,
						&context,
						&tool.binding.parameters["environment"]["network_policy"],
					)
					.await?;
				if !aidash_domain::tool::provider_tools::valid_container_id(&id) {
					return Err(Error::Invalid("invalid provider container id".into()));
				}
				tool.binding.parameters["environment"]["container_id"] = json!(id);
			}
		}
		context
			.inference
			.as_mut()
			.expect("inference context")
			.provider_tools = provider_tools.clone();
		let salt = salt_line(self, request)?;
		let session = super::routing_session(self.cache_salt.as_ref(), request)?;
		let media_routes = super::verified_routes(
			outside,
			&self.clients,
			&self.config,
			self.access.as_ref(),
			&context,
			request,
		)
		.await?;
		let preferences = super::provider_preferences(
			&self.config,
			media_routes,
			context.data_protection.requirement(),
		);
		let streaming = self.config.streaming();
		let controls_envelope = responses_controls_envelope(
			&self.config,
			request,
			&provider_tools,
			false,
			Some(&preferences),
			streaming,
		);
		super::validate_provider_tools_slice(&controls_envelope, &provider_tools)?;
		let replayed = super::closing_replay_opt(
			&self.config,
			aidash_domain::model::WireApi::Responses,
			&controls_envelope,
			session.clone(),
			progress,
		)?;
		let (wire_body, session, parts_ref): (
			aidash_domain::provider::wire::WireBody,
			Option<String>,
			&[ContentPart],
		) = match replayed {
			Some((body, replay_session)) => {
				// A captured prefix keeps the markers it was sent with, so
				// this call needs the authority to send them again. It is only
				// replayed when this model accepts them.
				let inference = context.inference.as_mut().expect("inference context");
				inference.cache_breakpoints |= input::has_breakpoints(&body);
				inference.extended_cache_ttl |= input::has_extended_cache_ttl(&body);
				(
					aidash_domain::provider::wire::WireBody::from_json_value(&body)?,
					replay_session,
					&[],
				)
			}
			None => (
				aidash_domain::provider::wire::build_responses_wire_body(
					request,
					&aidash_domain::provider::wire::ResponsesWireControls {
						model: &self.config.model_id,
						salt: salt.as_deref(),
						is_plan: false,
						provider_tools: &provider_tools,
						reasoning_passback: false,
						reasoning_effort: self.config.reasoning_effort,
						provider_preferences: Some(&preferences),
						session_id: session.as_deref(),
						explicit_cache_only: self.config.explicit_cache_only(),
						streaming,
					},
				)?,
				session,
				&request.content_parts,
			),
		};
		let content_length = wire_body.content_length(parts_ref)?;
		super::cache::observe_wire_body(
			&wire_body,
			parts_ref,
			request,
			&self.config.provider,
			session.as_deref(),
			self.cache_salt.as_ref(),
			progress,
		)?;
		let prepared_media = super::streaming_body::prepare_media(
			&wire_body,
			parts_ref,
			self.media_opener.as_deref(),
		)
		.await?;
		let capture_sink = if wire_body.is_text_only()
			&& content_length <= aidash_domain::memory::closing::MAX_WIRE_REQUEST_BYTES as u64
		{
			progress.begin_request_capture(
				aidash_domain::model::WireApi::Responses,
				&self.config.provider,
				session.as_deref(),
				content_length,
			)
		} else {
			None
		};
		let access = self
			.access
			.resolve(outside, &context, &self.config.endpoint, &self.source())
			.await?;
		let in_history_exposure = request.in_history_exposure;
		// Drop request-side buffers before awaiting the response stream.
		let (body, upload_progress) = super::streaming_body::build_streaming_body(
			wire_body,
			content_length,
			prepared_media,
			capture_sink,
			stall,
		);
		drop(controls_envelope);
		drop(preferences);
		drop(provider_tools);
		let mut call = self
			.clients
			.select(&access)?
			.post(format!(
				"{}/responses",
				access.endpoint.trim_end_matches('/')
			))
			.timeout(deadline);
		if !access.bearer.expose_secret().is_empty() {
			call = call.bearer_auth(access.bearer.expose_secret());
		}
		let call = super::streaming_body::apply_streaming_body(call, content_length, body);
		let started = std::time::Instant::now();
		let result = outside
			.exclusive(async || {
				let response = super::streaming_body::send_with_timeouts(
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
					return Err(super::model_rejection_for_exposure(
						response,
						&self.config,
						in_history_exposure,
					)
					.await);
				}
				if streaming {
					read_stream(response, progress, stall, true).await
				} else {
					parse_response(&crate::response::bytes(response, MAX_RESPONSE_BYTES).await?)
				}
			})
			.await;
		record_token_metrics(&result, self.config.metric_family());
		result
	}
}

/// Lightweight control-only JSON envelope for `provider_tools::authorize` and
/// Closing Extraction compatibility checks (excludes input items and media bytes).
fn responses_controls_envelope(
	config: &ModelConfig,
	request: &ModelRequest,
	provider_tools: &[aidash_domain::tool::provider_tools::PinnedTool],
	is_plan: bool,
	preferences: Option<&Value>,
	streaming: bool,
) -> Value {
	let mut body = json!({"model": config.model_id});
	if !request.tools.is_empty() && !request.in_history_exposure {
		body["tools"] = Value::Array(
			request
				.tools
				.iter()
				.map(|t| {
					json!({
						"type": "function",
						"name": t.name,
						"description": t.description,
						"parameters": t.parameters,
					})
				})
				.collect(),
		);
	}
	aidash_domain::tool::provider_tools::append(&mut body, provider_tools);
	if let Some(cap) = request.max_output_tokens {
		body["max_output_tokens"] = json!(cap);
	}
	if is_plan {
		body["store"] = json!(false);
		body["stream"] = json!(true);
		if config.reasoning_passback() {
			body["include"] = json!(["reasoning.encrypted_content"]);
		}
		if let Some(effort) = config.reasoning_effort {
			body["reasoning"] = json!({"effort": effort});
		}
	} else {
		body["truncation"] = json!("disabled");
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
		if streaming {
			body["stream"] = json!(true);
		}
	}
	body
}

/// Resolve the Tenant Cache Salt line before any provider traffic: a node
/// without the requested key version sends nothing rather than an unsalted
/// request.
fn salt_line(provider: &ResponsesProvider, request: &ModelRequest) -> Result<Option<String>> {
	request
		.cache_scope
		.as_ref()
		.map(|scope| {
			provider
				.cache_salt
				.as_ref()
				.ok_or_else(|| {
					Error::Invalid(format!(
						"Cache Salt Key v{} is not configured on this node",
						scope.key_version
					))
				})?
				.line(scope)
		})
		.transpose()
}

fn parse_response(body: &[u8]) -> Result<ModelResponse> {
	let value: Value = serde_json::from_slice(body).map_err(|error| {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			format!("invalid response JSON: {error}"),
		)
	})?;
	let cost = super::provider_cost(body);
	match value["status"].as_str() {
		Some("incomplete") => incomplete(&value, cost, true),
		Some("failed") => Err(openrouter_stream_failure(
			value.get("error"),
			value.get("error_type"),
		)),
		_ if value.get("error").is_some_and(Value::is_object) => Err(openrouter_stream_failure(
			value.get("error"),
			value.get("error_type"),
		)),
		_ => completed_with_cost(&value, cost, true),
	}
}

/// Token metrics match the Chat Completions path: a billed response counts,
/// a failure with no reported usage does not.
fn record_token_metrics(result: &Result<ModelResponse>, family: &'static str) {
	if let Some(usage) = super::billed_usage(result) {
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
					"family" => family
				)
				.increment(tokens);
			}
		}
	}
}

async fn read_stream(
	mut response: reqwest::Response,
	progress: &dyn InferenceProgressSink,
	stall: std::time::Duration,
	openrouter: bool,
) -> Result<ModelResponse> {
	let untyped = !response
		.headers()
		.contains_key(reqwest::header::CONTENT_TYPE);
	match super::stream::media_type(&response) {
		super::stream::MediaType::EventStream => {}
		// ChatGPT plan responses can stream SSE without a Content-Type header.
		super::stream::MediaType::Other if untyped && !openrouter => {}
		// OpenRouter may answer a streamed request with one JSON response.
		super::stream::MediaType::Json if openrouter => {
			return parse_response(&crate::response::bytes(response, MAX_RESPONSE_BYTES).await?);
		}
		_ => {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				if openrouter {
					"Responses API answered without an event stream"
				} else {
					"ChatGPT plan usage answered without an event stream"
				},
			));
		}
	}
	let mut assembler = if openrouter {
		Assembler::openrouter(progress, MAX_RESPONSE_BYTES)
	} else {
		Assembler::new(progress, MAX_RESPONSE_BYTES)
	};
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

/// Incrementally parses a Responses event stream. Text deltas and tool-call
/// identity become progress; the accepted output comes only from the final
/// `response.completed` event.
pub(crate) struct Assembler<'a> {
	progress: &'a dyn InferenceProgressSink,
	limit: usize,
	/// OpenRouter reports usage cost and uses its own failure table.
	openrouter: bool,
	line: Vec<u8>,
	pending_cr: bool,
	at_start: bool,
	data: Option<Vec<u8>>,
	received: usize,
	streamed: usize,
	calls: BTreeMap<u64, (Option<String>, Option<String>, u64)>,
	finished: Option<Result<ModelResponse>>,
	output_started: bool,
}

impl<'a> Assembler<'a> {
	pub(crate) fn new(progress: &'a dyn InferenceProgressSink, limit: usize) -> Self {
		Self::with_mode(progress, limit, false)
	}

	pub(crate) fn openrouter(progress: &'a dyn InferenceProgressSink, limit: usize) -> Self {
		Self::with_mode(progress, limit, true)
	}

	fn with_mode(progress: &'a dyn InferenceProgressSink, limit: usize, openrouter: bool) -> Self {
		Self {
			progress,
			limit,
			openrouter,
			line: Vec::new(),
			pending_cr: false,
			at_start: true,
			data: None,
			received: 0,
			streamed: 0,
			calls: BTreeMap::new(),
			finished: None,
			output_started: false,
		}
	}

	/// Whether a terminal event (`completed`, `incomplete`, `failed` or
	/// `error`) arrived.
	pub(crate) fn done(&self) -> bool {
		self.finished.is_some()
	}

	/// Consumes one network chunk; data is live in both phases, while
	/// comments are live only before the first output.
	pub(crate) fn push(&mut self, mut chunk: &[u8]) -> Result<bool> {
		let stream_limit = self.limit.saturating_mul(STREAM_ENVELOPE_FACTOR);
		if chunk.len() > stream_limit.saturating_sub(self.received) {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				format!("response stream exceeds {stream_limit} bytes"),
			));
		}
		self.received += chunk.len();
		let mut live = false;
		while !chunk.is_empty() && !self.done() {
			if std::mem::take(&mut self.pending_cr) && chunk[0] == b'\n' {
				chunk = &chunk[1..];
				continue;
			}
			let end = chunk.iter().position(|byte| matches!(byte, b'\n' | b'\r'));
			let part = &chunk[..end.unwrap_or(chunk.len())];
			if part.len() > self.limit.saturating_sub(self.line.len()) {
				return Err(self.overflow());
			}
			self.line.extend_from_slice(part);
			let Some(end) = end else {
				// A data line still arriving is liveness: the stream ends with
				// one `response.completed` event carrying the whole response,
				// which can take longer than the stall timeout to receive.
				live |= !part.is_empty() && self.line.starts_with(b"data");
				break;
			};
			self.pending_cr = chunk[end] == b'\r';
			chunk = &chunk[end + 1..];
			let line = std::mem::take(&mut self.line);
			live |= self.field(&line)?;
		}
		Ok(live)
	}

	pub(crate) fn finish(self) -> Result<ModelResponse> {
		self.finished.unwrap_or_else(|| {
			Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"provider stream ended before completion",
			))
		})
	}

	fn overflow(&self) -> Error {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			format!("response exceeds {} bytes", self.limit),
		)
	}

	fn field(&mut self, mut line: &[u8]) -> Result<bool> {
		if std::mem::take(&mut self.at_start) {
			line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
		}
		if line.is_empty() {
			if let Some(data) = self.data.take().filter(|data| !data.is_empty()) {
				self.event(&data)?;
				return Ok(true);
			}
			return Ok(false);
		}
		if line[0] == b':' {
			return Ok(!self.output_started);
		}
		let (name, value) = match line.iter().position(|byte| *byte == b':') {
			Some(colon) => {
				let value = &line[colon + 1..];
				(&line[..colon], value.strip_prefix(b" ").unwrap_or(value))
			}
			None => (line, &[][..]),
		};
		// The `event:` field repeats the JSON `type`; only `data` is read.
		if name != b"data" {
			return Ok(false);
		}
		let data = self.data.get_or_insert_with(Vec::new);
		let separator = usize::from(!data.is_empty());
		if value.len() + separator > self.limit.saturating_sub(data.len()) {
			return Err(self.overflow());
		}
		if separator == 1 {
			data.push(b'\n');
		}
		data.extend_from_slice(value);
		Ok(!value.is_empty())
	}

	fn event(&mut self, data: &[u8]) -> Result<()> {
		if data == b"[DONE]" {
			return Ok(());
		}
		let event: Value = serde_json::from_slice(data).map_err(|error| {
			Error::upstream(
				Service::ModelProvider,
				"call model provider",
				format!("invalid response JSON: {error}"),
			)
		})?;
		let kind = event["type"].as_str().unwrap_or_default();
		let output_delta = kind == "response.output_text.delta"
			|| (self.openrouter && kind == "response.content_part.delta")
			|| kind == "response.function_call_arguments.delta"
			|| (kind.starts_with("response.reasoning") && kind.ends_with(".delta"));
		self.output_started |= (output_delta
			&& event["delta"]
				.as_str()
				.is_some_and(|delta| !delta.is_empty()))
			|| (kind == "response.output_item.added"
				&& event["item"]["type"] == "function_call"
				&& ["call_id", "name", "arguments"].into_iter().any(|key| {
					event["item"][key]
						.as_str()
						.is_some_and(|value| !value.is_empty())
				}));
		match event["type"].as_str() {
			// OpenRouter also emits `response.content_part.delta` for text.
			Some("response.output_text.delta") => {
				if let Some(text) = event["delta"].as_str() {
					self.grow(text.len())?;
					offer_text(self.progress, text);
				}
			}
			Some("response.content_part.delta") if self.openrouter => {
				if let Some(text) = event["delta"].as_str() {
					self.grow(text.len())?;
					offer_text(self.progress, text);
				}
			}
			Some("response.output_item.added") => {
				let item = &event["item"];
				if item["type"] == "function_call" {
					let index = event["output_index"].as_u64().unwrap_or(0);
					let id = item["call_id"].as_str().map(str::to_owned);
					let name = item["name"].as_str().map(str::to_owned).map(tool_name);
					// A new call also costs its structure, so calls without an
					// identity under distinct indices still reach the cap.
					let structure = if self.calls.contains_key(&index) {
						0
					} else {
						super::stream::TOOL_CALL_STRUCTURE_BYTES
					};
					self.grow(
						id.as_ref().map_or(0, String::len)
							+ name.as_ref().map_or(0, String::len)
							+ structure,
					)?;
					self.calls.insert(index, (id, name, 0));
					self.offer_call(index);
				}
			}
			Some("response.function_call_arguments.delta") => {
				let index = event["output_index"].as_u64().unwrap_or(0);
				if let Some(delta) = event["delta"].as_str() {
					self.grow(delta.len())?;
					if let Some(call) = self.calls.get_mut(&index) {
						call.2 += delta.len() as u64;
					}
					self.offer_call(index);
				}
			}
			// OpenRouter names its terminal success event `response.done` in
			// parts of its documentation; accept both spellings.
			Some("response.completed") => {
				let cost = self
					.openrouter
					.then(|| super::response_provider_cost(data))
					.flatten();
				self.finished = Some(completed_with_cost(
					&event["response"],
					cost,
					self.openrouter,
				));
			}
			Some("response.done") if self.openrouter => {
				let cost = self
					.openrouter
					.then(|| super::response_provider_cost(data))
					.flatten();
				self.finished = Some(completed_with_cost(&event["response"], cost, true));
			}
			Some("response.incomplete") => {
				let response = &event["response"];
				let cost = self
					.openrouter
					.then(|| super::response_provider_cost(data))
					.flatten();
				self.finished = Some(incomplete(response, cost, self.openrouter));
			}
			Some("response.failed") => {
				let error = event.pointer("/response/error").cloned();
				self.finished = Some(Err(if self.openrouter {
					openrouter_stream_failure(error.as_ref(), event.pointer("/response/error_type"))
				} else {
					stream_failure(error.as_ref())
				}));
			}
			Some("error") => {
				self.finished = Some(Err(if self.openrouter {
					openrouter_stream_failure(event.get("error").or(Some(&event)), None)
				} else {
					stream_failure(
						event
							.get("error")
							.filter(|error| error.is_object())
							.or(Some(&event)),
					)
				}));
			}
			// Lifecycle, reasoning and other events are liveness only.
			_ => {}
		}
		Ok(())
	}

	fn offer_call(&self, index: u64) {
		let Some((id, name, bytes)) = self.calls.get(&index) else {
			return;
		};
		let display =
			32 + id.as_ref().map_or(0, String::len) + name.as_ref().map_or(0, String::len)
				<= MAX_PROGRESS_ITEM_BYTES / 2;
		self.progress.offer(InferenceProgress::ToolCall {
			index: u32::try_from(index).unwrap_or(u32::MAX),
			id: id.clone().filter(|_| display),
			name: name.clone().filter(|_| display),
			argument_bytes: *bytes,
		});
	}

	fn grow(&mut self, bytes: usize) -> Result<()> {
		if bytes > self.limit.saturating_sub(self.streamed) {
			return Err(self.overflow());
		}
		self.streamed += bytes;
		Ok(())
	}
}

/// The Aidash tool name of a call into [`TOOL_NAMESPACE`]. Calls carry the
/// namespace in its own field; a qualified name is accepted as well.
fn tool_name(name: String) -> String {
	match name
		.strip_prefix(TOOL_NAMESPACE)
		.and_then(|rest| rest.strip_prefix('.'))
	{
		Some(unqualified) => unqualified.to_owned(),
		None => name,
	}
}

/// A failure that arrived after the stream opened. It is classified like an
/// HTTP rejection, but nothing is retried: progress was already shown.
fn stream_failure(error: Option<&Value>) -> Error {
	let body = error.map(|error| json!({"error": error}));
	let status = match error
		.and_then(|error| error.get("code"))
		.and_then(Value::as_str)
	{
		// Classified like a rejected request, so the harness compacts and
		// retries instead of retrying the same oversized request.
		_ if body.as_ref().is_some_and(super::context_overflow) => 400,
		Some("subscription_sharing_usage_limit_exceeded") => 429,
		Some(code) if code.ends_with("_unavailable") => 503,
		_ => 502,
	};
	if let Some(error) = super::unnamed_input_too_large(status, body.as_ref(), true) {
		return error;
	}
	let rejection = plan_rejection(status, body.as_ref());
	match rejection.error {
		rejected if rejected.is_flattened() => Error::upstream(
			Service::ModelProvider,
			"call model provider",
			safe_upstream_reason(
				error
					.and_then(|error| error.get("message"))
					.and_then(Value::as_str)
					.unwrap_or_default(),
			),
		),
		rejected => rejected,
	}
}

/// An OpenRouter failure that arrived after the stream opened. It is mapped
/// like a rejected request, but nothing is replayed because progress was
/// already shown.
fn openrouter_stream_failure(error: Option<&Value>, error_type: Option<&Value>) -> Error {
	let mut body = error.map(|error| json!({"error": error}));
	// A failed Responses object carries OpenRouter's canonical `error_type`
	// beside `error`. Move it where Chat places it so both wires classify alike.
	if let Some(kind) = error_type.filter(|kind| kind.is_string()) {
		let body = body.get_or_insert_with(|| json!({"error": {}}));
		if let Some(error) = body["error"].as_object_mut() {
			match error
				.entry("metadata")
				.or_insert_with(|| json!({}))
				.as_object_mut()
			{
				Some(metadata) => {
					metadata.entry("error_type").or_insert_with(|| kind.clone());
				}
				None => {
					error.insert("metadata".into(), json!({"error_type": kind}));
				}
			}
		}
	}
	let code = error.and_then(|error| error.get("code"));
	// An explicit HTTP-equivalent code takes precedence over message heuristics,
	// just as it does for Chat Completions and pre-stream HTTP rejections.
	let status = code
		.and_then(Value::as_u64)
		.and_then(|code| u16::try_from(code).ok())
		.filter(|code| (400..=599).contains(code))
		.unwrap_or_else(
			|| match body.as_ref().and_then(super::openrouter_error_type) {
				Some("context_length_exceeded") => 400,
				Some("payload_too_large") => 413,
				_ => match code.and_then(Value::as_str) {
					Some("rate_limit_exceeded") => 429,
					Some(code) if code.ends_with("_unavailable") => 503,
					_ if body.as_ref().is_some_and(super::context_overflow) => 400,
					_ => 502,
				},
			},
		);
	// A failure inside an open stream names no model, so it keeps the plain mapping.
	super::stream_rejection(status, body.as_ref(), true)
}

fn incomplete(
	response: &Value,
	cost: Option<ProviderCost>,
	openrouter: bool,
) -> Result<ModelResponse> {
	let failure = match response
		.pointer("/incomplete_details/reason")
		.and_then(Value::as_str)
	{
		Some("max_output_tokens" | "max_messages") => ContextFailure::OutputTruncated,
		Some("model_context_window_exceeded") => ContextFailure::ModelContextWindowExceeded,
		Some("content_filter") => ContextFailure::Refused,
		_ => {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"provider returned an incomplete response",
			));
		}
	};
	let mut result = usage_only_with_cost(response, cost, openrouter);
	if matches!(
		failure,
		ContextFailure::OutputTruncated | ContextFailure::ModelContextWindowExceeded
	) {
		// Keep partial text for terminal accounting. Never parse incomplete calls.
		for item in response["output"].as_array().into_iter().flatten() {
			if item["type"] == "message" {
				for part in item["content"].as_array().into_iter().flatten() {
					if part["type"] == "output_text" {
						result
							.text
							.push_str(part["text"].as_str().unwrap_or_default());
					}
				}
			}
		}
	}
	Err(Error::TerminalResponse(failure, Box::new(result)))
}

fn reported(response: &Value, openrouter: bool) -> ReportedUsage {
	let count = |pointer: &str| response.pointer(pointer).and_then(Value::as_u64);
	ReportedUsage {
		server_tool_use: if openrouter {
			super::provider_activity::usage(response)
		} else {
			Default::default()
		},
		input_tokens: count("/usage/input_tokens"),
		output_tokens: count("/usage/output_tokens"),
		cache_read_tokens: count("/usage/input_tokens_details/cached_tokens"),
		cache_write_tokens: openrouter
			.then(|| count("/usage/input_tokens_details/cache_write_tokens"))
			.flatten(),
		reasoning_tokens: count("/usage/output_tokens_details/reasoning_tokens"),
		// Plan usage is billed to the owner's plan: Aidash learns no cost.
		// OpenRouter's reported cost is attached by its transport.
		cost: None,
		provider_identity: super::provider_identity(response),
	}
}

fn usage_only_with_cost(
	response: &Value,
	cost: Option<ProviderCost>,
	openrouter: bool,
) -> ModelResponse {
	let mut reported = reported(response, openrouter);
	reported.cost = cost;
	ModelResponse {
		usage_complete: reported.input_tokens.is_some() && reported.output_tokens.is_some(),
		input_tokens: reported.input_tokens.unwrap_or(0),
		output_tokens: reported.output_tokens.unwrap_or(0),
		reported,
		..Default::default()
	}
}

/// The accepted result of a `response.completed` event, validated like a
/// non-streamed Chat Completions response.
#[cfg(test)]
pub(crate) fn completed(response: &Value) -> Result<ModelResponse> {
	completed_with_cost(response, None, false)
}

fn completed_with_cost(
	response: &Value,
	cost: Option<ProviderCost>,
	openrouter: bool,
) -> Result<ModelResponse> {
	if response["status"]
		.as_str()
		.is_some_and(|status| status != "completed")
	{
		return Err(Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"provider completed a response that is not complete",
		));
	}
	let usage = usage_only_with_cost(response, cost, openrouter);
	let output = response["output"].as_array().ok_or_else(|| {
		Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"provider returned no output",
		)
	})?;
	let mut result = usage.clone();
	if openrouter {
		result.provider_activity = super::provider_activity::responses(response);
	}
	// Reasoning items are kept as received, in order; the harness decides
	// whether the Run records and replays them (#942).
	result.reasoning = aidash_domain::provider::reasoning::Reasoning::from_responses_output(output);
	let mut refused = false;
	for item in output {
		match item["type"].as_str() {
			Some("message") => {
				for part in item["content"].as_array().into_iter().flatten() {
					match part["type"].as_str() {
						Some("output_text") => {
							result
								.text
								.push_str(part["text"].as_str().unwrap_or_default());
						}
						Some("refusal") => refused = true,
						_ => {}
					}
				}
			}
			Some("function_call") => {
				if item.get("subagent_id").is_some() || item.get("subagent_items").is_some() {
					return Err(Error::upstream(
						Service::ModelProvider,
						"call model provider",
						"Subagent function inheritance is not supported",
					));
				}
				if openrouter
					&& aidash_domain::tool::provider_tools::declaration(
						item["name"].as_str().unwrap_or_default(),
					)
					.is_some()
				{
					continue;
				}
				let field = |key: &str| {
					item[key].as_str().map(str::to_owned).ok_or_else(|| {
						Error::upstream(
							Service::ModelProvider,
							"call model provider",
							format!("provider omitted {key}"),
						)
					})
				};
				// Argument text that is not a JSON object becomes a Rejected Call (#1193).
				result.tool_calls.push(ToolCall::from_provider_text(
					field("call_id")?,
					tool_name(field("name")?),
					&field("arguments")?,
				));
			}
			// Reasoning was captured above; other items carry no output.
			_ => {}
		}
	}
	// Refused output is never acted on; only its usage settles the call.
	if refused {
		return Err(Error::TerminalResponse(
			ContextFailure::Refused,
			Box::new(usage),
		));
	}
	if result.text.trim().is_empty() {
		result.text.clear();
	}
	let mut ids = std::collections::HashSet::new();
	if result.text.is_empty() && result.tool_calls.is_empty() {
		return Err(Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"empty model response",
		));
	}
	for call in &result.tool_calls {
		if call.id.is_empty() || !ids.insert(&call.id) || !call.arguments.is_object() {
			return Err(Error::upstream(
				Service::ModelProvider,
				"call model provider",
				"invalid or duplicate model tool call",
			));
		}
	}
	Ok(result)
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

#[cfg(test)]
mod tests;
