//! What a model request used, read from the provider's answer while it passes.

use super::ModelApi;
use crate::inference::{identity_field, provider_activity};
use aidash_domain::provider::usage::{ProviderIdentity, ReportedUsage, UsageOutcome};
use hyper::HeaderMap;
use serde_json::Value;

/// The longest event or JSON answer that is read. The last event of an OpenAI
/// stream repeats the whole answer.
const LIMIT: usize = 16 * 1024 * 1024;

pub(super) struct UsageReader {
	api: ModelApi,
	/// An event stream carries one JSON object in each `data` line. Any other
	/// answer is one JSON text.
	events: bool,
	/// The line or the text so far, until it outgrows [`LIMIT`].
	pending: Option<Vec<u8>>,
	reported: ReportedUsage,
	/// Anthropic's input that came from no cache.
	uncached: Option<u64>,
	/// The provider ended its answer.
	complete: bool,
}

impl UsageReader {
	pub(super) fn new(api: ModelApi, headers: &HeaderMap) -> Self {
		Self {
			api,
			events: headers
				.get(hyper::header::CONTENT_TYPE)
				.is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream")),
			pending: Some(Vec::new()),
			reported: ReportedUsage::default(),
			uncached: None,
			complete: false,
		}
	}

	pub(super) fn read(&mut self, mut bytes: &[u8]) {
		while self.events
			&& let Some(end) = bytes.iter().position(|byte| *byte == b'\n')
		{
			self.keep(&bytes[..end]);
			self.line();
			bytes = &bytes[end + 1..];
		}
		self.keep(bytes);
	}

	/// The answer's body ended.
	pub(super) fn end(&mut self) {
		if self.events {
			self.line();
			return;
		}
		self.complete = true;
		let text = self.pending.take().unwrap_or_default();
		match serde_json::from_slice(&text) {
			// Google answers a stream request with an array unless asked for events.
			Ok(Value::Array(answers)) => answers.iter().for_each(|answer| self.event(answer)),
			Ok(answer) => self.event(&answer),
			Err(_) => {}
		}
	}

	/// An answer that was cut short, or that tells no tokens, is as unknown as any
	/// other interrupted dispatch.
	pub(super) fn outcome(&self) -> UsageOutcome {
		let tokens = self.reported.input_tokens.or(self.reported.output_tokens);
		if self.complete && tokens.is_some() {
			UsageOutcome::Completed(self.reported.clone())
		} else {
			UsageOutcome::Unknown
		}
	}

	fn keep(&mut self, part: &[u8]) {
		if let Some(pending) = &mut self.pending
			&& pending.len() + part.len() <= LIMIT
		{
			pending.extend_from_slice(part);
		} else {
			self.pending = None;
		}
	}

	fn line(&mut self) {
		let line = self.pending.replace(Vec::new()).unwrap_or_default();
		if let Some(data) = line.strip_prefix(b"data:")
			&& let Ok(event) = serde_json::from_slice(data)
		{
			self.event(&event);
		}
	}

	fn event(&mut self, event: &Value) {
		let kind = event["type"].as_str().unwrap_or_default();
		match self.api {
			ModelApi::Anthropic => {
				// `message_start` holds the message, which is all of a JSON answer.
				let message = event.get("message").unwrap_or(event);
				self.identify(message, "model", "id");
				self.anthropic(message);
				self.complete |= kind == "message_stop";
			}
			ModelApi::OpenAi => {
				let response = event.get("response").unwrap_or(event);
				self.identify(response, "model", "id");
				if response["usage"].is_object() {
					let count = |pointer: &str| response.pointer(pointer).and_then(Value::as_u64);
					self.reported.input_tokens = count("/usage/input_tokens");
					self.reported.cache_read_tokens =
						count("/usage/input_tokens_details/cached_tokens");
					self.reported.output_tokens = count("/usage/output_tokens");
					self.reported.reasoning_tokens =
						count("/usage/output_tokens_details/reasoning_tokens");
				}
				self.complete |= matches!(
					kind,
					"response.completed" | "response.incomplete" | "response.failed"
				);
			}
			ModelApi::Google => {
				self.identify(event, "modelVersion", "responseId");
				if let Some(usage) = event.get("usageMetadata") {
					let count = |name: &str| usage[name].as_u64();
					// Google counts tool results and thoughts apart.
					self.reported.input_tokens =
						sum(count("promptTokenCount"), count("toolUsePromptTokenCount"));
					self.reported.cache_read_tokens = count("cachedContentTokenCount");
					self.reported.output_tokens =
						sum(count("candidatesTokenCount"), count("thoughtsTokenCount"));
					self.reported.reasoning_tokens = count("thoughtsTokenCount");
				}
				let ended = |candidate: &Value| candidate["finishReason"].is_string();
				self.complete |= event["promptFeedback"]["blockReason"].is_string()
					|| event["candidates"]
						.as_array()
						.is_some_and(|candidates| candidates.iter().any(ended));
			}
		}
	}

	/// Each event repeats the counts it changes. Anthropic counts cached input
	/// apart from the rest, where [`ReportedUsage`] has it within the input.
	fn anthropic(&mut self, message: &Value) {
		let count = |name: &str| message["usage"][name].as_u64();
		let reported = &mut self.reported;
		self.uncached = count("input_tokens").or(self.uncached);
		reported.cache_read_tokens =
			count("cache_read_input_tokens").or(reported.cache_read_tokens);
		reported.cache_write_tokens =
			count("cache_creation_input_tokens").or(reported.cache_write_tokens);
		reported.output_tokens = count("output_tokens").or(reported.output_tokens);
		reported.reasoning_tokens = message["usage"]["output_tokens_details"]["thinking_tokens"]
			.as_u64()
			.or(reported.reasoning_tokens);
		reported.input_tokens = sum(
			self.uncached,
			sum(reported.cache_read_tokens, reported.cache_write_tokens),
		);
		reported
			.server_tool_use
			.extend(provider_activity::usage(message));
	}

	fn identify(&mut self, answer: &Value, model: &str, id: &str) {
		let seen = self.reported.provider_identity.take().unwrap_or_default();
		let identity = ProviderIdentity {
			reported_model: identity_field(answer, model).or(seen.reported_model),
			provider_request_id: identity_field(answer, id).or(seen.provider_request_id),
			..Default::default()
		};
		self.reported.provider_identity =
			(identity != ProviderIdentity::default()).then_some(identity);
	}
}

fn sum(left: Option<u64>, right: Option<u64>) -> Option<u64> {
	match (left, right) {
		(Some(left), Some(right)) => Some(left.saturating_add(right)),
		(left, right) => left.or(right),
	}
}
