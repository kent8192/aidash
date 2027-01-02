//! The own APIs of the model makers, called with a key that the Tenant pasted.
//!
//! Anthropic and Google get their native APIs, because both call their
//! OpenAI-compatible endpoints unfit for lasting use, and neither carries the
//! reasoning there that a tool loop has to send back. OpenAI gets the Responses
//! API that ChatGPT plans use, without what only a plan accepts.
//!
//! All three stream, take text only and share this transport. Each adapter
//! turns the Chat-shaped request that accounting measures into its API's body.
mod anthropic;
mod events;
mod gemini;
mod turn;

use super::{CacheSaltKeys, MAX_RESPONSE_BYTES, responses, streaming_body};
use crate::{
	Error, Result,
	broker::{BrokerCode, BrokerFailure, SECRET_CALL},
};
use aidash_application::{
	ports::{InferenceProgressSink, ModelProvider},
	provider_access::{Access, Context, ProviderAccess, Source},
	upstream::Service,
};
use aidash_domain::{
	context::recovery::Failure,
	data_protection::Destination,
	model::{ModelConfig, WireApi},
	provider::{
		ContentPart, ModelRequest, ModelResponse,
		cache::ResolvedCacheTtl,
		usage::ReportedUsage,
		wire::{ResponsesRoute, ResponsesWireControls, WireBody, build_responses_wire_body},
	},
	provider_credentials::Provider,
};
use async_trait::async_trait;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The output bound of a call to an API that demands one, when nobody set any.
/// Reasoning counts toward it, even where the API does not return it.
const DEFAULT_OUTPUT_TOKENS: u32 = 32_000;

pub(super) struct DirectProvider {
	pub(super) clients: crate::keyless::Clients,
	pub(super) config: ModelConfig,
	pub(super) provider: Provider,
	pub(super) access: Arc<dyn ProviderAccess>,
	pub(super) context: Context,
	pub(super) cache_salt: Option<CacheSaltKeys>,
}

/// A failure of the provider to keep to its own API.
fn broken(reason: impl Into<String>) -> Error {
	Error::upstream(Service::ModelProvider, "call model provider", reason.into())
}

/// The response of a turn that ended as `end` says: well, in a way that Aidash
/// knows, or in one that it does not.
fn settle(
	parts: Vec<turn::Part>,
	reported: ReportedUsage,
	end: std::result::Result<(), Option<Failure>>,
) -> Result<ModelResponse> {
	let (text, tool_calls) = turn::said(&parts);
	let mut response = ModelResponse {
		usage_complete: reported.input_tokens.is_some() && reported.output_tokens.is_some(),
		input_tokens: reported.input_tokens.unwrap_or(0),
		output_tokens: reported.output_tokens.unwrap_or(0),
		reported,
		..Default::default()
	};
	match end {
		// Refused output is never acted on; only its usage settles the call.
		Err(Some(failure @ Failure::Refused)) => {
			Err(Error::TerminalResponse(failure, Box::new(response)))
		}
		// A cut-off call may parse, so none of them is kept.
		Err(Some(failure)) => {
			response.text = text;
			Err(Error::TerminalResponse(failure, Box::new(response)))
		}
		Err(None) => Err(broken("provider ended its response for an unusual reason")),
		Ok(()) => {
			if !text.trim().is_empty() {
				response.text = text;
			}
			response.tool_calls = tool_calls;
			response.reasoning = turn::record(&parts);
			super::validate_response(&response)?;
			Ok(response)
		}
	}
}

#[async_trait]
impl ModelProvider for DirectProvider {
	async fn infer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
	) -> Result<ModelResponse> {
		let deadline = self.config.request_timeout()?;
		let stall = self.config.stream_stall_timeout()?;
		let dispatch = super::Dispatch::default();
		outside
			.deadline(deadline)
			.run(self.send(outside, request, progress, &dispatch, deadline, stall))
			.await
			.map_err(|_| broken("model inference timed out"))
			.flatten()
			.map_err(|error| dispatch.mark(super::name_input_too_large(error, &self.config)))
	}
}

impl DirectProvider {
	async fn send(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: ModelRequest,
		progress: &dyn InferenceProgressSink,
		dispatch: &super::Dispatch,
		deadline: Duration,
		stall: Duration,
	) -> Result<ModelResponse> {
		self.check(&request)?;
		let salt = super::responses::salt_line(self.cache_salt.as_ref(), &request)?;
		let session = super::routing_session(self.cache_salt.as_ref(), &request)?;
		let context = crate::data_protection::context(
			outside,
			self.access.as_ref(),
			&super::call_context(&self.context, &self.config, &request)?,
		)
		.await?;
		context
			.data_protection
			.permits(Destination::DirectProvider)?;
		aidash_application::provider_tools::admit_request(
			&self.config,
			&context,
			&request.provider_tools,
		)?;
		let body = self.body(&request, salt.as_deref(), session.as_deref(), progress)?;
		let length = body.content_length(&[])?;
		let capture = if self.provider == Provider::Openai && length <= super::MAX_CAPTURE_BYTES {
			progress.begin_request_capture(
				WireApi::Responses,
				&self.config.provider,
				session.as_deref(),
				length,
			)
		} else {
			None
		};
		let media = streaming_body::prepare_media(outside, &body, &[], None).await?;
		let access = self
			.access
			.resolve(
				outside,
				&context,
				&self.config.endpoint,
				&Source::configured(&self.config.provider_credential, &None),
			)
			.await?;
		let (stream, upload) =
			streaming_body::build_streaming_body(body, length, media, capture, stall);
		let call = streaming_body::apply_streaming_body(
			self.call(&access)?.timeout(deadline),
			length,
			stream,
		);
		let in_history_exposure = request.in_history_exposure;
		let is_forwarded = access.forwarded;
		drop(request);
		let started = std::time::Instant::now();
		let result = outside
			.exclusive(async || {
				dispatch.begin();
				let response =
					streaming_body::send_with_timeouts(call, upload, true, stall, stall).await?;
				metrics::histogram!("aidash_model_response_headers_seconds")
					.record(started.elapsed().as_secs_f64());
				// What the broker refuses says nothing about the key.
				if is_forwarded
					&& let Some(failure) = BrokerFailure::from_headers(response.headers())
				{
					return Err(self.unforwarded(failure));
				}
				if !response.status().is_success() {
					return Err(super::model_rejection_for_exposure(
						response,
						&self.config,
						in_history_exposure,
					)
					.await);
				}
				match self.provider {
					Provider::Anthropic => {
						events::read(
							response,
							anthropic::Reply::new(progress, MAX_RESPONSE_BYTES),
							stall,
						)
						.await
					}
					Provider::Google => {
						events::read(
							response,
							gemini::Reply::new(progress, MAX_RESPONSE_BYTES),
							stall,
						)
						.await
					}
					_ => {
						responses::read_stream(response, progress, stall, ResponsesRoute::Openai)
							.await
					}
				}
			})
			.await;
		responses::record_token_metrics(&result, self.config.metric_family());
		result
	}

	fn check(&self, request: &ModelRequest) -> Result<()> {
		request.validate()?;
		if request
			.content_parts
			.iter()
			.any(|part| !matches!(part, ContentPart::Text(_)))
		{
			return Err(Error::Invalid(format!(
				"model {} accepts text only",
				self.config.model_id
			)));
		}
		if request.cache_breakpoints && !self.config.accepts_cache_breakpoints() {
			return Err(Error::Invalid(format!(
				"model {} does not accept cache breakpoints",
				self.config.model_id
			)));
		}
		if request.cache_ttl == Some(ResolvedCacheTtl::OneHour)
			&& !self.config.supports_extended_cache_ttl()
		{
			return Err(Error::Invalid(format!(
				"model {} does not support 1h prompt cache TTL",
				self.config.model_id
			)));
		}
		Ok(())
	}

	fn body(
		&self,
		request: &ModelRequest,
		salt: Option<&str>,
		session: Option<&str>,
		progress: &dyn InferenceProgressSink,
	) -> Result<WireBody> {
		if self.provider == Provider::Openai {
			let body = build_responses_wire_body(
				request,
				&ResponsesWireControls {
					model: &self.config.model_id,
					salt,
					route: ResponsesRoute::Openai,
					provider_tools: &[],
					reasoning_passback: self.config.reasoning_passback(),
					reasoning_effort: self.config.reasoning_effort,
					provider_preferences: None,
					session_id: session,
					explicit_cache_only: false,
					streaming: true,
				},
			)?;
			super::cache::observe_wire_body(
				&body,
				&request.content_parts,
				request,
				&self.config.provider,
				session,
				self.cache_salt.as_ref(),
				progress,
			)?;
			return Ok(body);
		}
		let mut chat = request.input_body();
		if let Some(salt) = salt {
			// A marked `system` is one text block; the salt starts its text.
			let system = match &mut chat["messages"][0]["content"] {
				Value::Array(blocks) => &mut blocks[0]["text"],
				text => text,
			};
			*system = json!(format!("{salt}{}", system.as_str().unwrap_or_default()));
		}
		chat["model"] = json!(self.config.model_id);
		if progress.cache_probe().is_some() {
			// The probe compares the prefix that both APIs are given in this order.
			super::cache::encode(
				&chat,
				request,
				&self.config.provider,
				session,
				self.cache_salt.as_ref(),
				progress,
			)?;
		}
		let output_tokens = request
			.max_output_tokens
			.or(self.config.provider_max_output_tokens)
			.unwrap_or(DEFAULT_OUTPUT_TOKENS);
		let body = if self.provider == Provider::Anthropic {
			anthropic::body(&self.config, &chat, output_tokens)?
		} else {
			gemini::body(&self.config, &chat, output_tokens)?
		};
		Ok(WireBody::from_json_value(&body)?)
	}

	fn call(&self, access: &Access) -> Result<reqwest::RequestBuilder> {
		let endpoint = access.endpoint.trim_end_matches('/');
		let client = self.clients.select(access)?;
		let key = access.bearer.expose_secret();
		let call = match self.provider {
			Provider::Anthropic => {
				anthropic::headers(client.post(format!("{endpoint}/messages")), &self.config)
			}
			Provider::Google => client.post(gemini::url(endpoint, &self.config.model_id)?),
			_ => client.post(format!("{endpoint}/responses")),
		};
		if access.forwarded {
			return Ok(call.header(SECRET_CALL, sensitive(key)?));
		}
		Ok(match self.provider {
			Provider::Anthropic => call.header("x-api-key", sensitive(key)?),
			Provider::Google => call.header("x-goog-api-key", sensitive(key)?),
			_ => call.bearer_auth(key),
		})
	}

	/// The broker did not get the call to the provider, or not back.
	fn unforwarded(&self, failure: BrokerFailure) -> Error {
		match failure.code {
			// Only a key that somebody pastes again cures this.
			BrokerCode::SecretUnavailable => Error::ProviderUnbound {
				provider: self.provider.id().into(),
			},
			// A model call waits for these like for an outage of the provider itself.
			BrokerCode::Unavailable | BrokerCode::UpstreamUnreachable | BrokerCode::RateLimited => {
				broken("the broker did not reach the provider")
			}
			BrokerCode::Rejected | BrokerCode::DestinationRefused => failure.into_error(),
		}
	}
}

/// A header value that no log of the request shows.
fn sensitive(key: &str) -> Result<reqwest::header::HeaderValue> {
	let mut value = reqwest::header::HeaderValue::from_str(key)
		.map_err(|_| Error::Invalid("the key of the Connection has unusable characters".into()))?;
	value.set_sensitive(true);
	Ok(value)
}

#[cfg(test)]
mod tests;
