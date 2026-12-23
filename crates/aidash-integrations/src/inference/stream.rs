//! Assembly of an OpenAI-compatible server-sent completion stream.
//!
//! Deltas are accumulated into the same JSON shape as a non-streamed completion
//! and validated by `parse_openai`, so a streamed and a non-streamed response
//! with the same content are accepted or rejected identically. Only sanitized
//! progress (text, and tool-call identity plus argument size) is offered while
//! the stream is open; argument text and reasoning never leave the assembler
//! before the completion is assembled. Reasoning is assembled into the same
//! `reasoning_details` and plain reasoning fields a non-streamed message has,
//! so `parse_openai` captures it identically (#942).
use super::{parse_openai, provider_identity, safe_upstream_reason};
use crate::{Error, Result};
use aidash_application::ports::InferenceProgressSink;
use aidash_application::upstream::Service;
use aidash_domain::provider::{
	ModelResponse,
	progress::{InferenceProgress, MAX_PROGRESS_ITEM_BYTES},
	usage::ProviderIdentity,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};
use std::collections::{BTreeMap, BTreeSet};

/// The whole stream may carry this many times the assembled limit. A response
/// that fits the limit can arrive as one-token deltas, each wrapped in a few
/// hundred bytes of chunk envelope; reasoning and unknown fields count too.
const STREAM_ENVELOPE_FACTOR: usize = 128;
/// The assembled JSON of one tool call around its strings:
/// `{"id":"","type":"function","function":{"name":"","arguments":""}},`.
pub(super) const TOOL_CALL_STRUCTURE_BYTES: usize = 64;

#[derive(Default)]
struct PartialCall {
	id: Option<String>,
	name: Option<String>,
	arguments: Option<String>,
}

/// The `usage` object of a chunk, kept as raw JSON text so its cost decimals
/// round exactly as in a non-streamed body rather than through `f64` first.
#[derive(Deserialize)]
struct RawUsage<'a> {
	#[serde(borrow)]
	usage: Option<&'a RawValue>,
}

/// The non-streamed completion body equivalent to an assembled stream.
#[derive(Serialize)]
struct Completion {
	choices: Value,
	#[serde(skip_serializing_if = "Option::is_none")]
	usage: Option<Box<RawValue>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	model: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	provider: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	provider_route: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	id: Option<String>,
}

/// Incrementally parses SSE bytes and assembles one completion choice.
pub(crate) struct StreamAssembler<'a> {
	progress: &'a dyn InferenceProgressSink,
	limit: usize,
	line: Vec<u8>,
	/// The previous line ended in CR, so a leading LF completes that CRLF.
	pending_cr: bool,
	/// No line has been dispatched yet, so a leading UTF-8 BOM may still appear.
	at_start: bool,
	data: Option<Vec<u8>>,
	received: usize,
	assembled: usize,
	content: String,
	/// Assembled `reasoning_details` entries in first-seen order. Fragments
	/// sharing an `index` form one entry; see [`Self::reasoning_detail`].
	reasoning_details: Vec<Value>,
	/// Position in `reasoning_details` of each entry `index` seen so far.
	reasoning_positions: BTreeMap<u64, usize>,
	/// Plain reasoning text by the delta key it arrived under.
	reasoning_text: BTreeMap<&'static str, String>,
	annotations: Vec<Value>,
	refusal: Option<String>,
	calls: BTreeMap<u64, PartialCall>,
	/// A tool call fragment omitted its index, claiming the stream's sole call.
	unindexed: bool,
	finish_reason: Option<String>,
	usage: Option<Box<RawValue>>,
	identity: ProviderIdentity,
	/// Conflicting reports cannot identify one route. Keep those fields
	/// unknown even if a later chunk repeats one of the alternatives.
	ambiguous_identity: BTreeSet<&'static str>,
	done: bool,
	output_started: bool,
}

impl<'a> StreamAssembler<'a> {
	/// `limit` bounds the assembled response and any single SSE line or event;
	/// every received byte counts toward `STREAM_ENVELOPE_FACTOR` times it.
	pub(crate) fn new(progress: &'a dyn InferenceProgressSink, limit: usize) -> Self {
		Self {
			progress,
			limit,
			line: Vec::new(),
			pending_cr: false,
			at_start: true,
			data: None,
			received: 0,
			assembled: 0,
			content: String::new(),
			reasoning_details: Vec::new(),
			reasoning_positions: BTreeMap::new(),
			reasoning_text: BTreeMap::new(),
			annotations: Vec::new(),
			refusal: None,
			calls: BTreeMap::new(),
			unindexed: false,
			finish_reason: None,
			usage: None,
			identity: ProviderIdentity::default(),
			ambiguous_identity: BTreeSet::new(),
			done: false,
			output_started: false,
		}
	}

	/// Whether the terminal `[DONE]` event was received.
	pub(crate) fn done(&self) -> bool {
		self.done
	}

	/// Consume one network chunk. Dispatched data is live in both phases;
	/// comments are live until the first output.
	pub(crate) fn push(&mut self, mut chunk: &[u8]) -> Result<bool> {
		let stream_limit = self.limit.saturating_mul(STREAM_ENVELOPE_FACTOR);
		if chunk.len() > stream_limit.saturating_sub(self.received) {
			return Err(Error::upstream(
				Service::ModelProvider,
				"read provider stream",
				format!("response stream exceeds {stream_limit} bytes"),
			));
		}
		self.received += chunk.len();
		let mut live = false;
		while !chunk.is_empty() && !self.done {
			// SSE lines end in CRLF, LF or a bare CR; a CRLF split across
			// chunks is still one line ending.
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
				break;
			};
			self.pending_cr = chunk[end] == b'\r';
			chunk = &chunk[end + 1..];
			let mut line = std::mem::take(&mut self.line);
			live |= self.field(&line)?;
			line.clear();
			self.line = line;
		}
		Ok(live)
	}

	/// Validate the complete stream exactly like a non-streamed completion.
	pub(crate) fn finish(self) -> Result<ModelResponse> {
		if !self.done {
			return Err(Error::upstream(
				Service::ModelProvider,
				"read provider stream",
				"provider stream ended before completion",
			));
		}
		let Some(finish_reason) = self.finish_reason else {
			return Err(Error::upstream(
				Service::ModelProvider,
				"read provider stream",
				"provider stream ended without a finish reason",
			));
		};
		let mut message = Map::new();
		message.insert("content".into(), Value::String(self.content));
		if !self.reasoning_details.is_empty() {
			message.insert(
				"reasoning_details".into(),
				Value::Array(self.reasoning_details),
			);
		}
		for (key, text) in self.reasoning_text {
			message.insert(key.into(), Value::String(text));
		}
		if !self.annotations.is_empty() {
			message.insert("annotations".into(), json!(self.annotations));
		}
		message.insert(
			"refusal".into(),
			self.refusal.map_or(Value::Null, Value::String),
		);
		if !self.calls.is_empty() {
			let calls = self
				.calls
				.into_values()
				.map(|call| {
					let mut function = Map::new();
					if let Some(name) = call.name {
						function.insert("name".into(), Value::String(name));
					}
					if let Some(arguments) = call.arguments {
						function.insert("arguments".into(), Value::String(arguments));
					}
					let mut value = Map::new();
					if let Some(id) = call.id {
						value.insert("id".into(), Value::String(id));
					}
					value.insert("type".into(), json!("function"));
					value.insert("function".into(), Value::Object(function));
					Value::Object(value)
				})
				.collect();
			message.insert("tool_calls".into(), Value::Array(calls));
		}
		let completion = Completion {
			choices: json!([{"finish_reason": finish_reason, "message": message}]),
			usage: self.usage,
			model: self.identity.reported_model,
			provider: self.identity.reported_provider,
			provider_route: self.identity.reported_route,
			id: self.identity.provider_request_id,
		};
		let body = serde_json::to_vec(&completion).map_err(|error| {
			Error::upstream(
				Service::ModelProvider,
				"read provider stream",
				format!("invalid response JSON: {error}"),
			)
		})?;
		parse_openai(&body)
	}

	fn overflow(&self) -> Error {
		Error::upstream(
			Service::ModelProvider,
			"read provider stream",
			format!("response exceeds {} bytes", self.limit),
		)
	}

	fn field(&mut self, mut line: &[u8]) -> Result<bool> {
		// SSE permits one UTF-8 BOM at the start of the stream only.
		if std::mem::take(&mut self.at_start) {
			line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
		}
		if line.is_empty() {
			// An empty data buffer dispatches nothing, as in the SSE specification.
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
		Ok(false)
	}

	fn event(&mut self, data: &[u8]) -> Result<()> {
		if data == b"[DONE]" {
			self.done = true;
			return Ok(());
		}
		let chunk: Value = serde_json::from_slice(data).map_err(|error| {
			Error::upstream(
				Service::ModelProvider,
				"read provider stream",
				format!("invalid response JSON: {error}"),
			)
		})?;
		if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
			return Err(rejected(error));
		}
		if let Some(identity) = provider_identity(&chunk) {
			for (name, retained, incoming) in [
				(
					"model",
					&mut self.identity.reported_model,
					identity.reported_model,
				),
				(
					"provider",
					&mut self.identity.reported_provider,
					identity.reported_provider,
				),
				(
					"provider_route",
					&mut self.identity.reported_route,
					identity.reported_route,
				),
				(
					"id",
					&mut self.identity.provider_request_id,
					identity.provider_request_id,
				),
			] {
				if self.ambiguous_identity.contains(name) {
					continue;
				}
				if let Some(incoming) = incoming {
					if retained.as_ref().is_some_and(|value| value != &incoming) {
						*retained = None;
						self.ambiguous_identity.insert(name);
					} else {
						*retained = Some(incoming);
					}
				}
			}
		}
		if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
			// A non-streamed body is read at `/choices/0`, so a chunk contributes at
			// most one choice zero. An omitted index can only identify the sole
			// choice of a chunk; with several, it is ambiguous.
			let unindexed = |choice: &Value| choice.get("index").is_none_or(Value::is_null);
			if choices.len() > 1 && choices.iter().any(unindexed) {
				return Err(Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					"provider stream returned ambiguous unindexed choices",
				));
			}
			let mut zero = choices
				.iter()
				.filter(|choice| unindexed(choice) || choice["index"] == 0);
			if let Some(choice) = zero.next() {
				if zero.next().is_some() {
					return Err(Error::upstream(
						Service::ModelProvider,
						"read provider stream",
						"provider stream returned duplicate choice 0",
					));
				}
				self.choice(choice)?;
			}
		}
		if chunk.get("usage").is_some_and(Value::is_object) {
			let raw = serde_json::from_slice::<RawUsage>(data).map_err(|error| {
				Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					format!("invalid response JSON: {error}"),
				)
			})?;
			self.usage = raw.usage.map(ToOwned::to_owned);
		}
		Ok(())
	}

	fn choice(&mut self, choice: &Value) -> Result<()> {
		let delta = &choice["delta"];
		self.output_started |= ["content", "reasoning", "reasoning_content"]
			.into_iter()
			.any(|key| delta[key].as_str().is_some_and(|text| !text.is_empty()))
			|| delta["reasoning_details"].as_array().is_some_and(|items| {
				items.iter().any(|item| {
					["text", "summary", "data"]
						.into_iter()
						.any(|key| item[key].as_str().is_some_and(|text| !text.is_empty()))
				})
			}) || delta["tool_calls"]
			.as_array()
			.is_some_and(|calls| !calls.is_empty());
		if let Some(annotations) = delta.get("annotations").and_then(Value::as_array) {
			let size = serde_json::to_vec(annotations)?.len();
			if size > self.limit.saturating_sub(self.assembled) {
				return Err(self.overflow());
			}
			self.assembled += size;
			self.annotations.extend(annotations.iter().cloned());
		}
		let reason = if choice["native_finish_reason"] == "model_context_window_exceeded" {
			Some("model_context_window_exceeded")
		} else {
			choice.get("finish_reason").and_then(Value::as_str)
		};
		if let Some(finish_reason) = &self.finish_reason {
			// A completed choice takes no further output, like a whole completion.
			let delta = choice.get("delta");
			let output = ["content", "refusal", "tool_calls"].into_iter().any(|key| {
				delta
					.and_then(|delta| delta.get(key))
					.is_some_and(|value| match value {
						Value::Null => false,
						Value::String(text) => !text.is_empty(),
						Value::Array(items) => !items.is_empty(),
						_ => true,
					})
			});
			// OpenRouter may repeat "length" on its usage chunk and supply
			// the more specific native reason on either chunk. Keep both
			// the strongest stop reason and the terminal usage.
			let repeats = reason.is_none_or(|reason| reason == finish_reason)
				|| matches!(
					(finish_reason.as_str(), reason),
					("length", Some("model_context_window_exceeded"))
						| ("model_context_window_exceeded", Some("length"))
				);
			if !repeats || output {
				return Err(Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					"provider stream continued after its finish reason",
				));
			}
			if reason == Some("model_context_window_exceeded") {
				self.finish_reason = reason.map(str::to_owned);
			}
			return Ok(());
		}
		if let Some(reason) = reason {
			if reason == "error" {
				return Err(rejected(choice.get("error").unwrap_or(&Value::Null)));
			}
			self.finish_reason = Some(reason.to_owned());
		}
		let Some(delta) = choice.get("delta") else {
			return Ok(());
		};
		// Reasoning is assembled for the completion, never offered as progress.
		for key in ["reasoning", "reasoning_content"] {
			if let Some(text) = delta
				.get(key)
				.and_then(Value::as_str)
				.filter(|text| !text.is_empty())
			{
				self.grow(text.len())?;
				self.reasoning_text.entry(key).or_default().push_str(text);
			}
		}
		for detail in delta
			.get("reasoning_details")
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
		{
			self.reasoning_detail(detail)?;
		}
		if let Some(text) = delta.get("content").and_then(Value::as_str) {
			self.grow(text.len())?;
			self.content.push_str(text);
			offer_text(self.progress, text);
		}
		if let Some(text) = delta.get("refusal").and_then(Value::as_str) {
			self.grow(text.len())?;
			self.refusal.get_or_insert_with(String::new).push_str(text);
		}
		if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
			// An omitted index can only identify the sole call of the stream: a
			// delta position says nothing about which call a later delta extends,
			// so neither side may make the stream multi-call once one is seen.
			let unindexed = calls.iter().any(|call| call.get("index").is_none());
			let later = calls.iter().any(|call| {
				call.get("index")
					.and_then(Value::as_u64)
					.is_some_and(|index| index != 0)
			});
			if (unindexed && (calls.len() > 1 || self.calls.keys().any(|index| *index != 0)))
				|| (self.unindexed && later)
			{
				return Err(Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					"provider stream returned ambiguous unindexed tool calls",
				));
			}
			self.unindexed |= unindexed;
			// Fragments of one index in a delta would merge into one call that the
			// equivalent non-streamed response keeps as separate entries.
			let indices = calls.iter().map(call_index).collect::<Result<Vec<_>>>()?;
			let mut unique = indices.clone();
			unique.sort_unstable();
			unique.dedup();
			if unique.len() != indices.len() {
				return Err(Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					"provider stream repeated a tool call index in one delta",
				));
			}
			for (index, call) in indices.into_iter().zip(calls) {
				self.tool_call(index, call)?;
			}
		}
		Ok(())
	}

	/// Add one streamed `reasoning_details` fragment. A fragment whose `index`
	/// was seen before continues that entry: its `text`, `summary` and `data`
	/// strings are appended, and its other non-null fields are set, such as a
	/// signature that arrives last. Any other fragment is a new entry. This is
	/// OpenRouter's documented rule that the sequence is built by concatenating
	/// chunks in order, and it yields the entries a non-streamed body carries.
	fn reasoning_detail(&mut self, fragment: &Value) -> Result<()> {
		// An entry that is not an object cannot continue another one; it is
		// kept as received, as a non-streamed body keeps it.
		let Value::Object(fragment) = fragment else {
			self.grow(serde_json::to_vec(fragment)?.len())?;
			self.reasoning_details.push(fragment.clone());
			return Ok(());
		};
		// A fragment continues an entry only with the same `index` and type;
		// a reused index with another type starts a new entry.
		let position = fragment
			.get("index")
			.and_then(Value::as_u64)
			.and_then(|index| self.reasoning_positions.get(&index).copied())
			.filter(|&position| {
				fragment.get("type").is_none_or(|kind| {
					self.reasoning_details[position]
						.get("type")
						.is_none_or(|seen| seen == kind)
				})
			});
		let Some(position) = position else {
			self.grow(serde_json::to_vec(fragment)?.len())?;
			if let Some(index) = fragment.get("index").and_then(Value::as_u64) {
				self.reasoning_positions
					.insert(index, self.reasoning_details.len());
			}
			self.reasoning_details.push(Value::Object(fragment.clone()));
			return Ok(());
		};
		let Value::Object(entry) = &mut self.reasoning_details[position] else {
			unreachable!("indexed entries are objects");
		};
		let mut growth = 0_usize;
		for (key, value) in fragment {
			let current = entry.get(key);
			let append = matches!(key.as_str(), "text" | "summary" | "data")
				&& matches!(current, Some(Value::String(_)))
				&& value.is_string();
			if append {
				let more = value.as_str().unwrap_or_default();
				growth = growth.saturating_add(more.len());
				if let Some(Value::String(current)) = entry.get_mut(key) {
					current.push_str(more);
				}
			} else if !(value.is_null() && current.is_some()) {
				growth = growth
					.saturating_add(serde_json::to_vec(value)?.len())
					.saturating_add(key.len());
				entry.insert(key.clone(), value.clone());
			}
		}
		self.grow(growth)
	}

	fn tool_call(&mut self, index: u64, fragment: &Value) -> Result<()> {
		let id = fragment.get("id").and_then(Value::as_str);
		let function = fragment.get("function");
		let name = function
			.and_then(|function| function.get("name"))
			.and_then(Value::as_str);
		let arguments = function
			.and_then(|function| function.get("arguments"))
			.and_then(Value::as_str);
		// A new call also costs its JSON structure, so empty fragments under
		// distinct indices cannot assemble unbounded calls within the cap.
		let structure = if self.calls.contains_key(&index) {
			0
		} else {
			TOOL_CALL_STRUCTURE_BYTES
		};
		let growth = [id, name, arguments]
			.into_iter()
			.flatten()
			.map(str::len)
			.sum::<usize>()
			+ structure;
		self.grow(growth)?;
		let call = self.calls.entry(index).or_default();
		set_identity(&mut call.id, id)?;
		set_identity(&mut call.name, name)?;
		if let Some(arguments) = arguments {
			call.arguments
				.get_or_insert_with(String::new)
				.push_str(arguments);
		}
		let argument_bytes = call.arguments.as_ref().map_or(0, String::len) as u64;
		// Identity is display data only; omit it rather than exceed an item bound.
		let display = 32
			+ call.id.as_ref().map_or(0, String::len)
			+ call.name.as_ref().map_or(0, String::len)
			<= MAX_PROGRESS_ITEM_BYTES / 2;
		self.progress.offer(InferenceProgress::ToolCall {
			index: index as u32,
			id: call.id.clone().filter(|_| display),
			name: call.name.clone().filter(|_| display),
			argument_bytes,
		});
		Ok(())
	}

	fn grow(&mut self, bytes: usize) -> Result<()> {
		if bytes > self.limit.saturating_sub(self.assembled) {
			return Err(self.overflow());
		}
		self.assembled += bytes;
		Ok(())
	}
}

/// The explicit index of a fragment, or 0 for the sole unindexed call.
fn call_index(fragment: &Value) -> Result<u64> {
	match fragment.get("index") {
		Some(index) => index
			.as_u64()
			.filter(|index| u32::try_from(*index).is_ok())
			.ok_or_else(|| {
				Error::upstream(
					Service::ModelProvider,
					"read provider stream",
					"invalid streamed tool call index",
				)
			}),
		None => Ok(0),
	}
}

/// A tool call's ID and name arrive once and may be repeated, never changed.
fn set_identity(slot: &mut Option<String>, value: Option<&str>) -> Result<()> {
	match (slot.as_deref(), value) {
		(_, None | Some("")) => Ok(()),
		(None | Some(""), Some(value)) => {
			*slot = Some(value.to_owned());
			Ok(())
		}
		(Some(current), Some(value)) if current == value => Ok(()),
		_ => Err(Error::upstream(
			Service::ModelProvider,
			"read provider stream",
			"invalid or duplicate model tool call",
		)),
	}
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

/// Normalize a mid-stream provider error like a non-streamed HTTP rejection.
fn rejected(error: &Value) -> Error {
	let status = error
		.get("code")
		.and_then(Value::as_u64)
		.and_then(|code| u16::try_from(code).ok())
		.filter(|code| (400..=599).contains(code))
		.unwrap_or(502);
	if matches!(status, 400 | 413) && super::context_overflow(&json!({"error": error})) {
		return Error::ContextOverflow;
	}
	if let Some(error) =
		super::unnamed_input_too_large(status, Some(&json!({"error": error})), true)
	{
		return error;
	}
	if let Some(error) = crate::response::throttle(status, None, Some(&json!({"error": error}))) {
		return error;
	}
	let detail = error
		.get("message")
		.and_then(Value::as_str)
		.unwrap_or("upstream rejected the request without a readable reason");
	Error::ProviderRejected {
		status,
		reason: safe_upstream_reason(detail),
	}
}

/// How a 2xx answer to a streamed request is encoded.
pub(crate) enum MediaType {
	EventStream,
	/// A whole completion from an endpoint that ignores `stream`.
	Json,
	Other,
}

pub(crate) fn media_type(response: &reqwest::Response) -> MediaType {
	let essence = response
		.headers()
		.get(reqwest::header::CONTENT_TYPE)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.split(';').next())
		.map(str::trim);
	match essence {
		Some(essence) if essence.eq_ignore_ascii_case("text/event-stream") => {
			MediaType::EventStream
		}
		Some(essence) if essence.eq_ignore_ascii_case("application/json") => MediaType::Json,
		_ => MediaType::Other,
	}
}

#[cfg(test)]
mod tests;
