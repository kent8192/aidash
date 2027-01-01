//! Single-source streaming wire-body framing for Chat Completions,
//! ChatGPT Plan Responses, and OpenRouter Responses (ADR 0246).
//!
//! Emits ordered [`WireSegment`]s with exact UTF-8 JSON bytes around typed
//! media slots, so `Content-Length` and the streamed HTTP body are always
//! derived from the exact same serializer rules without materializing a
//! full `serde_json::Value` DOM or base64 payload in memory.
use super::{
	ContentPart, ModelContext, ModelRequest, cache, cache_control_for, reasoning, responses,
};
use crate::{
	Error, Result,
	digest::{write_canonical_value, write_json_str},
	media::encoded_base64_len,
	projection::native::{
		EXPOSURE_KEY, Envelope, NativeContext, NativeMessage, Source, media_part,
	},
	tool::provider_tools::{self, PinnedTool},
};
use serde_json::{Map, Value, json};
use std::io::Write;

/// One contiguous segment of a serialized inference request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireSegment {
	/// Already-escaped UTF-8 JSON bytes.
	Bytes(Vec<u8>),
	/// Standard base64 encoding of `request.content_parts[index]` (no quotes;
	/// surrounding `Bytes` segments carry `"data:<mime>;base64,` / `"`).
	MediaBase64 { index: usize },
}

/// Complete serialized wire body split into JSON bytes and media base64 slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireBody {
	pub segments: Vec<WireSegment>,
}

impl WireBody {
	/// Exact `Content-Length` for this request body, matching every emitted byte.
	pub fn content_length(&self, parts: &[ContentPart]) -> Result<u64> {
		let mut total = 0u64;
		for segment in &self.segments {
			let len = match segment {
				WireSegment::Bytes(bytes) => bytes.len() as u64,
				WireSegment::MediaBase64 { index } => {
					let part = parts
						.get(*index)
						.ok_or_else(|| Error::Invalid("missing media part for wire slot".into()))?;
					match part {
						ContentPart::Handle(handle) => {
							handle.validate_metadata()?;
							handle.encoded_base64_len().ok_or_else(|| {
								Error::Invalid("request media base64 length overflows u64".into())
							})?
						}
						ContentPart::Image { bytes, .. } | ContentPart::Audio { bytes, .. } => {
							encoded_base64_len(bytes.len() as u64).ok_or_else(|| {
								Error::Invalid("request media base64 length overflows u64".into())
							})?
						}
						ContentPart::EncodedImage { base64, .. } => base64.len() as u64,
						ContentPart::Text(_) => {
							return Err(Error::Invalid("wire media slot points to text".into()));
						}
					}
				}
			};
			total = total
				.checked_add(len)
				.ok_or_else(|| Error::Invalid("request body length overflows u64".into()))?;
		}
		Ok(total)
	}

	/// True when the request body carries no binary/handle media payloads.
	pub fn is_text_only(&self) -> bool {
		self.segments
			.iter()
			.all(|segment| matches!(segment, WireSegment::Bytes(_)))
	}

	/// Wrap an already-serialized JSON byte vector (e.g., Closing Extraction replay).
	pub fn raw_bytes(bytes: Vec<u8>) -> Self {
		Self {
			segments: vec![WireSegment::Bytes(bytes)],
		}
	}

	/// Serialize a `serde_json::Value` directly as bytes-only segments.
	pub fn from_json_value(value: &Value) -> Result<Self> {
		let mut buf = Vec::new();
		write_canonical_value(&mut buf, value)?;
		Ok(Self::raw_bytes(buf))
	}
}

/// Internal accumulator that merges consecutive `Bytes` segments.
struct SegmentWriter {
	segments: Vec<WireSegment>,
	current: Vec<u8>,
}

impl SegmentWriter {
	fn new() -> Self {
		Self {
			segments: Vec::new(),
			current: Vec::with_capacity(4096),
		}
	}

	fn push_raw(&mut self, bytes: &[u8]) {
		self.current.extend_from_slice(bytes);
	}

	fn push_json_str(&mut self, s: &str) -> Result<()> {
		write_json_str(&mut self.current, s)
	}

	fn push_json_value(&mut self, v: &Value) -> Result<()> {
		write_canonical_value(&mut self.current, v)
	}

	fn push_media_slot(&mut self, index: usize) {
		if !self.current.is_empty() {
			self.segments
				.push(WireSegment::Bytes(std::mem::take(&mut self.current)));
		}
		self.segments.push(WireSegment::MediaBase64 { index });
	}

	fn finish(mut self) -> WireBody {
		if !self.current.is_empty() {
			self.segments.push(WireSegment::Bytes(self.current));
		}
		WireBody {
			segments: self.segments,
		}
	}
}

impl Write for SegmentWriter {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.current.extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// Framed message content block without raw media bytes.
#[derive(Debug, Clone)]
pub(crate) enum FramedPart {
	Json(Value),
	Media { index: usize },
}

#[derive(Debug, Clone)]
pub(crate) enum FramedContent {
	Null,
	Text(String),
	Parts(Vec<FramedPart>),
}

#[derive(Debug, Clone)]
pub(crate) struct FramedMessage {
	pub role: String,
	pub content: FramedContent,
	pub tool_call_id: Option<String>,
	pub tool_calls: Option<Value>,
	pub extra: Map<String, Value>,
}

impl FramedMessage {
	fn from_plain_json(mut value: Value) -> Self {
		let Some(obj) = value.as_object_mut() else {
			return Self {
				role: String::new(),
				content: FramedContent::Null,
				tool_call_id: None,
				tool_calls: None,
				extra: Map::new(),
			};
		};
		let role = obj
			.remove("role")
			.and_then(|v| v.as_str().map(str::to_owned))
			.unwrap_or_default();
		let tool_call_id = obj
			.remove("tool_call_id")
			.and_then(|v| v.as_str().map(str::to_owned));
		let tool_calls = obj.remove("tool_calls");
		let content = match obj.remove("content") {
			None | Some(Value::Null) => FramedContent::Null,
			Some(Value::String(s)) => FramedContent::Text(s),
			Some(Value::Array(items)) => {
				FramedContent::Parts(items.into_iter().map(FramedPart::Json).collect())
			}
			Some(other) => FramedContent::Parts(vec![FramedPart::Json(other)]),
		};
		Self {
			role,
			content,
			tool_call_id,
			tool_calls,
			extra: std::mem::take(obj),
		}
	}

	/// Whether a transport has a message of its own to send for this one.
	/// Provider activity travels beside the turns and has neither.
	fn says_something(&self) -> bool {
		!matches!(self.content, FramedContent::Null) || self.tool_calls.is_some()
	}

	fn mark_last_text(&mut self, ttl: Option<cache::ResolvedCacheTtl>) -> bool {
		self.content.mark_last_text(ttl)
	}
}

impl FramedContent {
	/// Whether this content ends a cached prefix.
	fn is_marked(&self) -> bool {
		matches!(self, Self::Parts(parts) if parts.iter().any(
			|part| matches!(part, FramedPart::Json(v) if v.get("cache_control").is_some())
		))
	}

	/// Put one text string in a content array, the only shape a breakpoint
	/// fits. Other content is already an array or has no text.
	fn into_parts(self) -> Self {
		match self {
			Self::Text(text) => Self::Parts(vec![FramedPart::Json(
				json!({"type": "text", "text": text}),
			)]),
			content => content,
		}
	}

	fn mark_last_text(&mut self, ttl: Option<cache::ResolvedCacheTtl>) -> bool {
		match self {
			FramedContent::Parts(parts) => {
				if let Some(FramedPart::Json(val)) = parts
					.iter_mut()
					.rev()
					.find(|part| matches!(part, FramedPart::Json(v) if v["type"] == "text"))
				{
					val["cache_control"] = cache_control_for(ttl);
					return true;
				}
				false
			}
			FramedContent::Text(text) => {
				let text = std::mem::take(text);
				*self = FramedContent::Parts(vec![FramedPart::Json(json!({
					"type": "text",
					"text": text,
					"cache_control": cache_control_for(ttl),
				}))]);
				true
			}
			FramedContent::Null => false,
		}
	}
}

fn mark_last_text_in(messages: &mut [FramedMessage], ttl: Option<cache::ResolvedCacheTtl>) {
	for message in messages.iter_mut().rev() {
		if message.mark_last_text(ttl) {
			return;
		}
	}
}

fn framed_part_from_content_part(index: usize, part: &ContentPart) -> FramedPart {
	match part {
		ContentPart::Text(text) => {
			FramedPart::Json(media_part(json!({"type": "text", "text": text})))
		}
		ContentPart::Handle(_)
		| ContentPart::Image { .. }
		| ContentPart::EncodedImage { .. }
		| ContentPart::Audio { .. } => FramedPart::Media { index },
	}
}

fn chat_messages_framed(
	native: &NativeContext,
	content_parts: &[ContentPart],
	anchors: &std::collections::BTreeMap<crate::media::MediaKey, std::ops::Range<usize>>,
	breakpoint: bool,
	inline_tool_media: bool,
	ttl: Option<cache::ResolvedCacheTtl>,
) -> Vec<FramedMessage> {
	let mut messages = Vec::with_capacity(
		native.history.len() + 2 + usize::from(native.run_message_summary.is_some()),
	);
	if !native.attachments.is_empty() {
		let parts = native
			.attachments
			.iter()
			.map(|envelope| FramedPart::Json(json!({"type": "text", "text": envelope.text()})))
			.collect();
		messages.push(FramedMessage {
			role: "user".into(),
			content: FramedContent::Parts(parts),
			tool_call_id: None,
			tool_calls: None,
			extra: Map::new(),
		});
	}
	let mut slots: Vec<Option<FramedPart>> = content_parts
		.iter()
		.enumerate()
		.map(|(index, part)| Some(framed_part_from_content_part(index, part)))
		.collect();
	let mut tool_media: Vec<FramedPart> = Vec::new();
	for (idx, message) in native.history.iter().enumerate() {
		let mut wire = FramedMessage::from_plain_json(message.chat_value());
		let mut attached = Vec::new();
		for media in message.anchored_media() {
			if let Some(range) = anchors.get(&media.key)
				&& let Some(slice) = slots.get_mut(range.clone())
			{
				attached.extend(slice.iter_mut().filter_map(Option::take));
			} else {
				let text = media
					.reference
					.omission_text(crate::media::MediaOmission::Limit);
				attached.push(FramedPart::Json(media_part(
					json!({"type": "text", "text": text}),
				)));
			}
		}
		match message {
			NativeMessage::Tool { .. } if !inline_tool_media => tool_media.extend(attached),
			_ if !attached.is_empty() => {
				let mut parts = match std::mem::replace(&mut wire.content, FramedContent::Null) {
					FramedContent::Text(text) => {
						vec![FramedPart::Json(json!({"type": "text", "text": text}))]
					}
					FramedContent::Null => {
						vec![FramedPart::Json(json!({"type": "text", "text": null}))]
					}
					FramedContent::Parts(existing) => existing,
				};
				parts.extend(attached);
				wire.content = FramedContent::Parts(parts);
			}
			_ => {}
		}
		messages.push(wire);
		if !tool_media.is_empty()
			&& !matches!(
				native.history.get(idx + 1),
				Some(NativeMessage::Tool { .. })
			) {
			messages.push(FramedMessage {
				role: "user".into(),
				content: FramedContent::Parts(std::mem::take(&mut tool_media)),
				tool_call_id: None,
				tool_calls: None,
				extra: Map::new(),
			});
		}
	}
	for range in anchors.values() {
		if let Some(slice) = slots.get_mut(range.clone()) {
			slice.fill(None);
		}
	}
	if breakpoint {
		mark_last_text_in(&mut messages, ttl);
	}
	if let Some(summary) = &native.run_message_summary {
		let parts = summary
			.envelopes()
			.map(|envelope| FramedPart::Json(json!({"type": "text", "text": envelope.text()})))
			.collect();
		messages.push(FramedMessage {
			role: "user".into(),
			content: FramedContent::Parts(parts),
			tool_call_id: None,
			tool_calls: None,
			extra: Map::new(),
		});
	}
	let remaining: Vec<FramedPart> = slots.into_iter().flatten().collect();
	if native.volatile == "{}" && native.harness.is_none() && remaining.is_empty() {
		return messages;
	}
	let volatile = if native.standalone {
		native.volatile.clone()
	} else {
		Envelope::raw_text(Source::Step, json!({"scope": "request"}), &native.volatile)
	};
	let content = if native.harness.is_none() && remaining.is_empty() {
		FramedContent::Text(volatile)
	} else {
		let mut parts = vec![FramedPart::Json(json!({"type": "text", "text": volatile}))];
		parts.extend(remaining);
		if let Some(harness) = &native.harness {
			parts.push(FramedPart::Json(json!({"type": "text", "text": harness})));
		}
		FramedContent::Parts(parts)
	};
	messages.push(FramedMessage {
		role: "user".into(),
		content,
		tool_call_id: None,
		tool_calls: None,
		extra: Map::new(),
	});
	messages
}

fn write_chat_media_part_exact(
	writer: &mut SegmentWriter,
	index: usize,
	part: &ContentPart,
) -> Result<()> {
	match part {
		ContentPart::Handle(handle) => {
			if handle.is_image() {
				writer.push_raw(br#"{"image_url":{"url":"data:"#);
				writer.push_raw(handle.media_type.as_bytes());
				writer.push_raw(b";base64,");
				writer.push_media_slot(index);
				writer.push_raw(br#""},"type":"image_url"}"#);
			} else {
				let fmt = ContentPart::format_for_media_type(&handle.media_type)?;
				writer.push_raw(br#"{"input_audio":{"data":""#);
				writer.push_media_slot(index);
				writer.push_raw(br#"","format":"#);
				writer.push_json_str(fmt)?;
				writer.push_raw(br#"},"type":"input_audio"}"#);
			}
		}
		ContentPart::Image { media_type, .. } | ContentPart::EncodedImage { media_type, .. } => {
			writer.push_raw(br#"{"image_url":{"url":"data:"#);
			writer.push_raw(media_type.as_bytes());
			writer.push_raw(b";base64,");
			writer.push_media_slot(index);
			writer.push_raw(br#""},"type":"image_url"}"#);
		}
		ContentPart::Audio { format, .. } => {
			writer.push_raw(br#"{"input_audio":{"data":""#);
			writer.push_media_slot(index);
			writer.push_raw(br#"","format":"#);
			writer.push_json_str(format)?;
			writer.push_raw(br#"},"type":"input_audio"}"#);
		}
		ContentPart::Text(_) => return Err(Error::Invalid("media slot points to text".into())),
	}
	Ok(())
}

fn write_responses_media_part_exact(
	writer: &mut SegmentWriter,
	index: usize,
	part: &ContentPart,
) -> Result<()> {
	match part {
		// Both APIs take the same nested audio part.
		ContentPart::Audio { .. } => write_chat_media_part_exact(writer, index, part)?,
		ContentPart::Handle(handle) if handle.is_audio() => {
			write_chat_media_part_exact(writer, index, part)?
		}
		ContentPart::Handle(handle) if handle.is_image() => {
			writer.push_raw(br#"{"image_url":"data:"#);
			writer.push_raw(handle.media_type.as_bytes());
			writer.push_raw(b";base64,");
			writer.push_media_slot(index);
			writer.push_raw(br#"","type":"input_image"}"#);
		}
		ContentPart::Image { media_type, .. } | ContentPart::EncodedImage { media_type, .. } => {
			writer.push_raw(br#"{"image_url":"data:"#);
			writer.push_raw(media_type.as_bytes());
			writer.push_raw(b";base64,");
			writer.push_media_slot(index);
			writer.push_raw(br#"","type":"input_image"}"#);
		}
		_ => return Err(Error::Invalid("unsupported Responses input".into())),
	}
	Ok(())
}

fn write_framed_content_chat(
	writer: &mut SegmentWriter,
	content: &FramedContent,
	parts_src: &[ContentPart],
) -> Result<()> {
	match content {
		FramedContent::Null => writer.push_raw(b"null"),
		FramedContent::Text(s) => writer.push_json_str(s)?,
		FramedContent::Parts(parts) => {
			writer.push_raw(b"[");
			for (i, part) in parts.iter().enumerate() {
				if i > 0 {
					writer.push_raw(b",");
				}
				match part {
					FramedPart::Json(v) => writer.push_json_value(v)?,
					FramedPart::Media { index } => {
						let src = parts_src.get(*index).ok_or_else(|| {
							Error::Invalid("missing media part for chat wire slot".into())
						})?;
						write_chat_media_part_exact(writer, *index, src)?;
					}
				}
			}
			writer.push_raw(b"]");
		}
	}
	Ok(())
}

fn write_framed_content_responses(
	writer: &mut SegmentWriter,
	content: &FramedContent,
	parts_src: &[ContentPart],
	ttl: Option<cache::ResolvedCacheTtl>,
) -> Result<()> {
	match content {
		FramedContent::Text(s) => {
			writer.push_raw(br#"[{"text":"#);
			writer.push_json_str(s)?;
			writer.push_raw(br#","type":"input_text"}]"#);
		}
		FramedContent::Parts(parts) => {
			writer.push_raw(b"[");
			for (i, part) in parts.iter().enumerate() {
				if i > 0 {
					writer.push_raw(b",");
				}
				match part {
					FramedPart::Json(v) => match v["type"].as_str() {
						Some("text") => {
							writer.push_raw(b"{");
							if v.get("cache_control").is_some() {
								writer.push_json_str(responses::CACHE_BREAKPOINT_KEY)?;
								writer.push_raw(b":");
								writer.push_json_value(&responses::cache_breakpoint_for(ttl))?;
								writer.push_raw(b",");
							}
							writer.push_raw(br#""text":"#);
							writer.push_json_value(&v["text"])?;
							writer.push_raw(br#","type":"input_text"}"#);
						}
						Some("image_url") => {
							writer.push_raw(br#"{"image_url":"#);
							writer.push_json_value(&v["image_url"]["url"])?;
							writer.push_raw(br#","type":"input_image"}"#);
						}
						_ => return Err(Error::Invalid("unsupported Responses input".into())),
					},
					FramedPart::Media { index } => {
						let src = parts_src.get(*index).ok_or_else(|| {
							Error::Invalid("missing media part for responses wire slot".into())
						})?;
						write_responses_media_part_exact(writer, *index, src)?;
					}
				}
			}
			writer.push_raw(b"]");
		}
		FramedContent::Null => {
			return Err(Error::Invalid(
				"unsupported Responses message content".into(),
			));
		}
	}
	Ok(())
}

fn write_chat_message(
	writer: &mut SegmentWriter,
	message: &FramedMessage,
	parts_src: &[ContentPart],
) -> Result<()> {
	let mut keys: Vec<&str> = Vec::with_capacity(4 + message.extra.len());
	keys.push("content");
	keys.push("role");
	if message.tool_call_id.is_some() {
		keys.push("tool_call_id");
	}
	if message.tool_calls.is_some() {
		keys.push("tool_calls");
	}
	for k in message.extra.keys() {
		keys.push(k.as_str());
	}
	keys.sort_unstable();
	writer.push_raw(b"{");
	for (i, key) in keys.iter().enumerate() {
		if i > 0 {
			writer.push_raw(b",");
		}
		writer.push_json_str(key)?;
		writer.push_raw(b":");
		match *key {
			"content" => write_framed_content_chat(writer, &message.content, parts_src)?,
			"role" => writer.push_json_str(&message.role)?,
			"tool_call_id" => {
				writer.push_json_str(message.tool_call_id.as_deref().unwrap_or_default())?
			}
			"tool_calls" => writer.push_json_value(message.tool_calls.as_ref().unwrap())?,
			other => writer.push_json_value(&message.extra[other])?,
		}
	}
	writer.push_raw(b"}");
	Ok(())
}

/// Top-level Chat Completions wire parameters assembled without media bytes.
pub struct ChatWireControls<'a> {
	pub model: &'a str,
	pub salt: Option<&'a str>,
	pub is_openrouter: bool,
	pub reasoning_effort: Option<crate::model::ReasoningEffort>,
	pub provider_preferences: Option<&'a Value>,
	pub session_id: Option<&'a str>,
	pub explicit_cache_only: bool,
	pub streaming: bool,
}

/// Build single-source streaming wire segments for Chat Completions
/// (OpenRouter and Keyless `openai_compatible`).
pub fn build_chat_wire_body(
	request: &ModelRequest,
	controls: &ChatWireControls<'_>,
) -> Result<WireBody> {
	let breakpoints = request.cache_breakpoints && request.context.caches();
	let system_text = match controls.salt {
		Some(salt) => format!("{salt}{}", request.instructions),
		None => request.instructions.clone(),
	};
	let system = if breakpoints {
		FramedMessage {
			role: "system".into(),
			content: FramedContent::Parts(vec![FramedPart::Json(json!({
				"type": "text",
				"text": system_text,
				"cache_control": cache_control_for(request.cache_ttl),
			}))]),
			tool_call_id: None,
			tool_calls: None,
			extra: Map::new(),
		}
	} else {
		FramedMessage {
			role: "system".into(),
			content: FramedContent::Text(system_text),
			tool_call_id: None,
			tool_calls: None,
			extra: Map::new(),
		}
	};
	let mut messages = vec![system];
	match &request.context {
		ModelContext::Native(native) => {
			messages.extend(chat_messages_framed(
				native,
				&request.content_parts,
				&request.media_anchors,
				breakpoints,
				false,
				request.cache_ttl,
			));
		}
		ModelContext::Sampling(sample) => {
			messages.extend(sample.sampling_messages.iter().map(|m| FramedMessage {
				role: m.role.clone(),
				content: FramedContent::Text(m.text.clone()),
				tool_call_id: None,
				tool_calls: None,
				extra: Map::new(),
			}));
		}
	}
	for msg in &mut messages {
		msg.extra.remove("_provider_activity");
		msg.extra.remove(EXPOSURE_KEY);
		msg.extra.remove(reasoning::RESPONSES_ITEMS_KEY);
	}
	messages.retain(FramedMessage::says_something);
	if controls.is_openrouter
		&& controls.explicit_cache_only
		&& request.cache_breakpoints
		&& let Some(assistant) = messages.iter().rposition(|m| m.role == "assistant")
	{
		mark_last_text_in(&mut messages[1..assistant], request.cache_ttl);
	}

	let mut envelope = Map::new();
	let dispatcher = request
		.in_history_exposure
		.then(crate::exposure::capability_call_spec);
	if !request.tools.is_empty() || dispatcher.is_some() {
		let tools: Vec<Value> = request
			.tools
			.iter()
			.chain(dispatcher.as_ref())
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
			.collect();
		envelope.insert("tools".into(), Value::Array(tools));
	}
	if request.tool_choice_none && envelope.contains_key("tools") {
		envelope.insert("tool_choice".into(), json!("none"));
	}
	if let Some(format) = &request.response_format {
		envelope.insert("response_format".into(), format.clone());
	}
	let mut dummy = Value::Object(envelope);
	provider_tools::append(&mut dummy, &request.provider_tools);
	let mut fields = match dummy {
		Value::Object(m) => m,
		_ => unreachable!(),
	};
	fields.insert("model".into(), json!(controls.model));
	if let Some(cap) = request.max_output_tokens {
		fields.insert("max_tokens".into(), json!(cap));
	}
	if !controls.is_openrouter {
		if let Some(effort) = controls.reasoning_effort {
			fields.insert("reasoning_effort".into(), json!(effort));
		}
	} else {
		fields.insert("transforms".into(), json!([]));
		fields.insert("plugins".into(), provider_tools::compression_disabled());
		if let Some(provider) = controls.provider_preferences {
			fields.insert("provider".into(), provider.clone());
		}
		if let Some(effort) = controls.reasoning_effort {
			fields.insert(
				"reasoning".into(),
				if matches!(effort, crate::model::ReasoningEffort::None) {
					json!({"enabled": false})
				} else {
					json!({"effort": effort})
				},
			);
		}
		if let Some(session) = controls.session_id {
			fields.insert("session_id".into(), json!(session));
		}
		if controls.explicit_cache_only {
			fields.insert("prompt_cache_options".into(), json!({"mode": "explicit"}));
		}
	}
	if controls.streaming {
		fields.insert("stream".into(), json!(true));
		fields.insert("stream_options".into(), json!({"include_usage": true}));
	}

	let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
	keys.push("messages");
	keys.sort_unstable();

	let mut writer = SegmentWriter::new();
	writer.push_raw(b"{");
	for (i, key) in keys.iter().enumerate() {
		if i > 0 {
			writer.push_raw(b",");
		}
		writer.push_json_str(key)?;
		writer.push_raw(b":");
		if *key == "messages" {
			writer.push_raw(b"[");
			for (mi, message) in messages.iter().enumerate() {
				if mi > 0 {
					writer.push_raw(b",");
				}
				write_chat_message(&mut writer, message, &request.content_parts)?;
			}
			writer.push_raw(b"]");
		} else {
			writer.push_json_value(&fields[*key])?;
		}
	}
	writer.push_raw(b"}");
	Ok(writer.finish())
}

/// Who serves a Responses request. Each takes fields that the others refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesRoute {
	/// OpenAI, billed to a person's ChatGPT plan.
	Plan,
	/// OpenAI, billed to the Tenant's API key.
	Openai,
	OpenRouter,
}

/// Top-level Responses wire parameters assembled without cloning `ModelRequest`.
pub struct ResponsesWireControls<'a> {
	pub model: &'a str,
	pub salt: Option<&'a str>,
	pub route: ResponsesRoute,
	pub provider_tools: &'a [PinnedTool],
	pub reasoning_passback: bool,
	pub reasoning_effort: Option<crate::model::ReasoningEffort>,
	pub provider_preferences: Option<&'a Value>,
	pub session_id: Option<&'a str>,
	pub explicit_cache_only: bool,
	pub streaming: bool,
}

enum ResponsesItem {
	Json(Value),
	Message {
		role: String,
		content: FramedContent,
	},
	FunctionCallOutput {
		call_id: String,
		output: FramedContent,
	},
}

impl ResponsesItem {
	fn mark_last_text(&mut self, ttl: Option<cache::ResolvedCacheTtl>) -> bool {
		match self {
			Self::Json(_) => false,
			Self::Message { content, .. }
			| Self::FunctionCallOutput {
				output: content, ..
			} => content.mark_last_text(ttl),
		}
	}
}

/// Build streaming wire segments for OpenAI and OpenRouter Responses
/// without cloning `ModelRequest` or media bytes.
pub fn build_responses_wire_body(
	request: &ModelRequest,
	controls: &ResponsesWireControls<'_>,
) -> Result<WireBody> {
	let openrouter = controls.route == ResponsesRoute::OpenRouter;
	if !openrouter
		&& request.content_parts.iter().any(|part| match part {
			ContentPart::Audio { .. } => true,
			ContentPart::Handle(h) => h.is_audio(),
			_ => false,
		}) {
		return Err(Error::Invalid("unsupported Responses input".into()));
	}
	// OpenAI itself has no cache markers; its adapters refuse such a request.
	let breakpoints = openrouter && request.cache_breakpoints && request.context.caches();
	let namespaced = controls.route == ResponsesRoute::Plan;
	let replay_activity = openrouter;
	let inline_tool_media = !openrouter;

	let mut messages: Vec<FramedMessage> = Vec::new();
	match &request.context {
		ModelContext::Native(native) => {
			messages.extend(chat_messages_framed(
				native,
				&request.content_parts,
				&request.media_anchors,
				breakpoints,
				inline_tool_media,
				request.cache_ttl,
			));
		}
		ModelContext::Sampling(sample) => {
			messages.extend(sample.sampling_messages.iter().map(|m| FramedMessage {
				role: m.role.clone(),
				content: FramedContent::Text(m.text.clone()),
				tool_call_id: None,
				tool_calls: None,
				extra: Map::new(),
			}));
		}
	}

	// Explicit mode reads only the breakpoints in the request, so the previous
	// step's position is marked again, as on Chat (ADR 0115).
	if breakpoints
		&& controls.explicit_cache_only
		// Provider activity is framed as a message of its own. It is part of the
		// same step, not the turn that follows the previous position.
		&& let Some(assistant) = messages
			.iter()
			.rposition(|m| m.role == "assistant" && m.says_something())
	{
		mark_last_text_in(&mut messages[..assistant], request.cache_ttl);
	}

	let mut input: Vec<ResponsesItem> = Vec::new();
	let instructions_text = format!(
		"{}{}",
		controls.salt.unwrap_or_default(),
		request.instructions
	);
	if !instructions_text.is_empty() {
		input.push(ResponsesItem::Json(json!({
			"role": "developer",
			"content": [responses::input_text_with_ttl(json!(instructions_text), breakpoints, request.cache_ttl)],
		})));
	}
	if request.in_history_exposure && !request.tools.is_empty() {
		input.push(ResponsesItem::Json(responses::additional_tools_value(
			&request.tools,
			namespaced,
		)));
	}
	for message in messages {
		if request.in_history_exposure
			&& let Some(entry_val) = message.extra.get(EXPOSURE_KEY)
		{
			let entry: crate::exposure::ExposureEntry =
				serde_json::from_value(entry_val.clone())
					.map_err(|error| Error::Invalid(format!("invalid Exposure Entry: {error}")))?;
			if !entry.tools.is_empty() {
				input.push(ResponsesItem::Json(responses::additional_tools_value(
					&entry.tools,
					namespaced,
				)));
			}
			let marked = message.content.is_marked();
			let notices = entry.notice_text();
			if !notices.is_empty() {
				input.push(ResponsesItem::Json(json!({
					"role": "developer",
					"content": [responses::input_text_with_ttl(json!(notices), marked, request.cache_ttl)],
				})));
			} else if marked {
				// An entry that only adds tools has no text of its own to mark.
				input
					.iter_mut()
					.rev()
					.any(|item| item.mark_last_text(request.cache_ttl));
			}
			continue;
		}
		if replay_activity
			&& let Some(items) = message
				.extra
				.get("_provider_activity")
				.and_then(Value::as_array)
		{
			for item in items {
				if item["type"]
					.as_str()
					.is_some_and(provider_tools::replayable)
				{
					input.push(ResponsesItem::Json(item.clone()));
				}
			}
		}
		match message.role.as_str() {
			"user" | "assistant" => {
				if let Some(items) = message
					.extra
					.get(reasoning::RESPONSES_ITEMS_KEY)
					.and_then(Value::as_array)
				{
					for item in items {
						if !openrouter
							&& item["type"] == "reasoning"
							&& item["encrypted_content"]
								.as_str()
								.is_none_or(|c| c.is_empty())
						{
							continue;
						}
						input.push(ResponsesItem::Json(item.clone()));
					}
				}
				if !matches!(message.content, FramedContent::Null) {
					input.push(ResponsesItem::Message {
						role: message.role,
						content: message.content,
					});
				}
				for call in message
					.tool_calls
					.as_ref()
					.and_then(Value::as_array)
					.into_iter()
					.flatten()
				{
					let mut item = json!({
						"type": "function_call",
						"call_id": call["id"],
						"name": call["function"]["name"],
						"arguments": call["function"]["arguments"],
					});
					if namespaced {
						item["namespace"] = json!(responses::TOOL_NAMESPACE);
					}
					input.push(ResponsesItem::Json(item));
				}
			}
			"tool" => {
				input.push(ResponsesItem::FunctionCallOutput {
					call_id: message.tool_call_id.unwrap_or_default(),
					// Every result of a marked request is an array, so moving
					// the marker never changes the shape of an earlier result.
					output: if breakpoints {
						message.content.into_parts()
					} else {
						message.content
					},
				});
			}
			_ => return Err(Error::Invalid("unsupported Responses message role".into())),
		}
	}

	let mut envelope = Map::new();
	envelope.insert("instructions".into(), json!(""));
	envelope.insert("model".into(), json!(controls.model));
	if !request.tools.is_empty() && !request.in_history_exposure {
		envelope.insert(
			"tools".into(),
			responses::tool_list_value(&request.tools, namespaced),
		);
	}
	if request.tool_choice_none && !request.tools.is_empty() {
		envelope.insert("tool_choice".into(), json!("none"));
	}
	let mut dummy = Value::Object(envelope);
	provider_tools::append(&mut dummy, controls.provider_tools);
	let mut fields = match dummy {
		Value::Object(m) => m,
		_ => unreachable!(),
	};
	if let Some(format) = &request.response_format {
		fields.insert(
			"text".into(),
			json!({"format": responses::text_format_value(format)?}),
		);
	}
	if let Some(cap) = request.max_output_tokens {
		fields.insert("max_output_tokens".into(), json!(cap));
	}
	if !openrouter {
		fields.insert("store".into(), json!(false));
		fields.insert("stream".into(), json!(true));
		if controls.reasoning_passback {
			fields.insert("include".into(), json!(["reasoning.encrypted_content"]));
		}
		if let Some(effort) = controls.reasoning_effort {
			fields.insert("reasoning".into(), json!({"effort": effort}));
		}
		if let Some(session) = controls.session_id {
			fields.insert("prompt_cache_key".into(), json!(session));
		}
	} else {
		fields.insert("truncation".into(), json!("disabled"));
		fields.insert("plugins".into(), provider_tools::compression_disabled());
		if let Some(provider) = controls.provider_preferences {
			fields.insert("provider".into(), provider.clone());
		}
		if let Some(effort) = controls.reasoning_effort {
			fields.insert(
				"reasoning".into(),
				if matches!(effort, crate::model::ReasoningEffort::None) {
					json!({"enabled": false})
				} else {
					json!({"effort": effort})
				},
			);
		}
		if let Some(session) = controls.session_id {
			fields.insert("session_id".into(), json!(session));
		}
		if controls.explicit_cache_only {
			fields.insert("prompt_cache_options".into(), json!({"mode": "explicit"}));
		}
		if controls.streaming {
			fields.insert("stream".into(), json!(true));
		}
	}

	let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
	keys.push("input");
	keys.sort_unstable();

	let mut writer = SegmentWriter::new();
	writer.push_raw(b"{");
	for (i, key) in keys.iter().enumerate() {
		if i > 0 {
			writer.push_raw(b",");
		}
		writer.push_json_str(key)?;
		writer.push_raw(b":");
		if *key == "input" {
			writer.push_raw(b"[");
			for (ii, item) in input.iter().enumerate() {
				if ii > 0 {
					writer.push_raw(b",");
				}
				match item {
					ResponsesItem::Json(v) => writer.push_json_value(v)?,
					ResponsesItem::Message { role, content } => {
						writer.push_raw(br#"{"content":"#);
						// OpenAI accepts assistant history as a string. OpenRouter
						// needs the parts to carry its cache breakpoints.
						if !openrouter
							&& role == "assistant"
							&& let FramedContent::Text(text) = content
						{
							writer.push_json_str(text)?;
						} else {
							write_framed_content_responses(
								&mut writer,
								content,
								&request.content_parts,
								request.cache_ttl,
							)?;
						}
						writer.push_raw(br#","role":"#);
						writer.push_json_str(role)?;
						writer.push_raw(b"}");
					}
					ResponsesItem::FunctionCallOutput { call_id, output } => {
						writer.push_raw(br#"{"call_id":"#);
						writer.push_json_str(call_id)?;
						writer.push_raw(br#","output":"#);
						match output {
							FramedContent::Text(s) => writer.push_json_str(s)?,
							FramedContent::Parts(_) => {
								write_framed_content_responses(
									&mut writer,
									output,
									&request.content_parts,
									request.cache_ttl,
								)?;
							}
							FramedContent::Null => writer.push_raw(b"null"),
						}
						writer.push_raw(br#","type":"function_call_output"}"#);
					}
				}
			}
			writer.push_raw(b"]");
		} else {
			writer.push_json_value(&fields[*key])?;
		}
	}
	writer.push_raw(b"}");
	Ok(writer.finish())
}

#[cfg(test)]
mod run_requests;
#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		media::{
			MediaHandle, MediaKey, MediaRendition, MediaSource, ModelMedia, PageImageSelection,
		},
		projection::{
			CacheScope,
			native::{NativeContext, NativeMessage},
		},
		provider::ToolCall,
	};
	use base64::Engine as _;

	fn assemble(body: &WireBody, parts: &[ContentPart]) -> Vec<u8> {
		let mut out = Vec::new();
		for seg in &body.segments {
			match seg {
				WireSegment::Bytes(b) => out.extend_from_slice(b),
				WireSegment::MediaBase64 { index } => match &parts[*index] {
					ContentPart::Image { bytes, .. } | ContentPart::Audio { bytes, .. } => {
						out.extend_from_slice(
							base64::engine::general_purpose::STANDARD
								.encode(bytes)
								.as_bytes(),
						);
					}
					ContentPart::EncodedImage { base64, .. } => {
						out.extend_from_slice(base64.as_bytes())
					}
					ContentPart::Handle(h) => {
						let dummy = vec![0x42u8; h.size_bytes as usize];
						out.extend_from_slice(
							base64::engine::general_purpose::STANDARD
								.encode(&dummy)
								.as_bytes(),
						);
					}
					ContentPart::Text(_) => panic!("unexpected text in media slot"),
				},
			}
		}
		out
	}

	fn sample_request_with_len(raw_len: usize) -> ModelRequest {
		let key = MediaKey { seq: 1, index: 0 };
		let mut data = vec![0x42u8; raw_len];
		if data.len() >= 8 {
			data[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
		}
		let sha = crate::digest::raw_hex_sha256(&data);
		let mut anchors = std::collections::BTreeMap::new();
		anchors.insert(key, 0..2);
		ModelRequest {
			instructions: "System \"東京\"\n\\slash".into(),
			context: ModelContext::Native(NativeContext {
				revision: Default::default(),
				run_message_summary: None,
				standalone: false,
				attachments: vec![],
				history: vec![
					NativeMessage::Assistant {
						text: Some("Calling tool 東京".into()),
						tool_calls: vec![ToolCall {
							id: "c1".into(),
							name: "read".into(),
							arguments: json!({"path": "a/\"b\".png"}),
						}],
						reasoning: None,
					},
					NativeMessage::Tool {
						tool_call_id: "c1".into(),
						envelope: Envelope {
							source: Source::Step,
							provenance: json!({"ok": true}),
							revision: None,
							trust: crate::projection::native::Trust::Data,
							content: json!("ok"),
						},
						media: vec![crate::media::AnchoredMedia {
							key,
							reference: crate::media::MediaReference {
								selection: ModelMedia::PageImage(PageImageSelection {
									visual: None,
									page_image: sha.clone(),
									page: 1,
									source_digest: sha.clone(),
									source: crate::media::DocumentSource { scope:crate::capabilities::operations::FileScope::WorkspaceFiles, file_id:uuid::Uuid::from_u128(8), version:1,
										path: "doc.pdf".into(),
									},
								}),
								name: "Page 1".into(),
								audio: false,
								unavailable: false,
								format: None,
							},
						}],
					},
				],
				volatile: r#"{"note":"volatile\n\"utf8\" 東京"}"#.into(),
				harness: None,
			}),
			tools: vec![crate::provider::ToolSpec {
				name: "read".into(),
				description: "Read a file".into(),
				parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
			}],
			content_parts: vec![
				ContentPart::Text("Page 1 label".into()),
				ContentPart::Handle(Box::new(MediaHandle {
					media_type: "image/png".into(),
					size_bytes: raw_len as u64,
					sha256: sha.clone(),
					source: MediaSource::BlobStore {
						selection: ModelMedia::PageImage(PageImageSelection {
							visual: None,
							page_image: sha.clone(),
							page: 1,
							source_digest: sha,
							source: crate::media::DocumentSource { scope:crate::capabilities::operations::FileScope::WorkspaceFiles, file_id:uuid::Uuid::from_u128(8), version:1,
								path: "doc.pdf".into(),
							},
						}),
						immutable_verified: true,
					},
					rendition: MediaRendition::Original,
					anchor: Some(key),
				})),
			],
			media_anchors: anchors,
			cache_scope: Some(CacheScope {
				workspace_id: uuid::Uuid::from_u128(1).into(),
				key_version: 1,
			}),
			cache_breakpoints: true,
			..Default::default()
		}
	}

	#[test]
	fn content_length_matches_emitted_bytes_across_all_transports_and_remainders() {
		for raw_len in [0, 1, 2, 3, 65_536, 65_537, 65_538] {
			let request = sample_request_with_len(raw_len);
			let prefs = json!({"require_parameters": true, "only": ["leaf"]});

			let chat = build_chat_wire_body(
				&request,
				&ChatWireControls {
					model: "example/model",
					salt: Some("aidash-cache-scope:v1:0123456789abcdef0123456789abcdef\n"),
					is_openrouter: true,
					reasoning_effort: None,
					provider_preferences: Some(&prefs),
					session_id: Some("aidash-session-0123456789abcdef0123456789abcdef"),
					explicit_cache_only: true,
					streaming: true,
				},
			)
			.unwrap();
			let chat_len = chat.content_length(&request.content_parts).unwrap();
			let chat_bytes = assemble(&chat, &request.content_parts);
			assert_eq!(chat_bytes.len() as u64, chat_len, "chat raw_len={raw_len}");
			assert!(!chat.is_text_only());
			let parsed: Value = serde_json::from_slice(&chat_bytes).unwrap();
			assert_eq!(parsed["model"], "example/model");

			for route in [ResponsesRoute::Plan, ResponsesRoute::OpenRouter] {
				let is_plan = route == ResponsesRoute::Plan;
				let resp = build_responses_wire_body(
					&request,
					&ResponsesWireControls {
						model: "example/responses",
						salt: Some("aidash-cache-scope:v1:0123456789abcdef0123456789abcdef\n"),
						route,
						provider_tools: &[],
						reasoning_passback: is_plan,
						reasoning_effort: None,
						provider_preferences: (!is_plan).then_some(&prefs),
						session_id: Some("aidash-session-0123456789abcdef0123456789abcdef"),
						explicit_cache_only: true,
						streaming: true,
					},
				)
				.unwrap();
				let resp_len = resp.content_length(&request.content_parts).unwrap();
				let resp_bytes = assemble(&resp, &request.content_parts);
				assert_eq!(
					resp_bytes.len() as u64,
					resp_len,
					"responses is_plan={is_plan} raw_len={raw_len}"
				);
				let parsed: Value = serde_json::from_slice(&resp_bytes).unwrap();
				assert_eq!(parsed["model"], "example/responses");
				let marked = parsed.to_string().contains(responses::CACHE_BREAKPOINT_KEY);
				assert_eq!(marked, !is_plan, "a plan never receives a breakpoint");
				assert_eq!(parsed.get("prompt_cache_options").is_some(), !is_plan);
			}
		}
	}

	fn openrouter_body(request: &ModelRequest, explicit_cache_only: bool) -> Value {
		let body = build_responses_wire_body(
			request,
			&ResponsesWireControls {
				model: "example/responses",
				salt: None,
				route: ResponsesRoute::OpenRouter,
				provider_tools: &[],
				reasoning_passback: false,
				reasoning_effort: None,
				provider_preferences: None,
				session_id: None,
				explicit_cache_only,
				streaming: false,
			},
		)
		.unwrap();
		let bytes = assemble(&body, &request.content_parts);
		assert_eq!(
			bytes.len() as u64,
			body.content_length(&request.content_parts).unwrap()
		);
		serde_json::from_slice(&bytes).unwrap()
	}

	/// Indexes of the input items that carry a breakpoint, and their total.
	fn marked_items(body: &Value) -> (Vec<usize>, usize) {
		let items = body["input"].as_array().unwrap();
		let marked = |item: &Value| item.to_string().contains(responses::CACHE_BREAKPOINT_KEY);
		(
			(0..items.len()).filter(|i| marked(&items[*i])).collect(),
			body.to_string()
				.matches(responses::CACHE_BREAKPOINT_KEY)
				.count(),
		)
	}

	/// One tool step per entry, after the Task attachment.
	fn tool_steps(steps: usize) -> ModelRequest {
		let mut request = sample_request_with_len(0);
		request.content_parts.clear();
		request.media_anchors.clear();
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		let envelope = |text: String| Envelope {
			source: Source::Step,
			provenance: json!({}),
			revision: None,
			trust: crate::projection::native::Trust::Data,
			content: json!(text),
		};
		native.attachments = vec![envelope("task".into())];
		native.history = (0..steps)
			.flat_map(|step| {
				[
					NativeMessage::Assistant {
						text: None,
						tool_calls: vec![ToolCall {
							id: format!("c{step}"),
							name: "read".into(),
							arguments: json!({}),
						}],
						reasoning: None,
					},
					NativeMessage::Tool {
						tool_call_id: format!("c{step}"),
						envelope: envelope(format!("result {step}")),
						media: vec![],
					},
				]
			})
			.collect();
		request
	}

	/// ADR 0251: a tool loop ends on a `function_call_output`, whose string
	/// has no place for a marker, so it becomes one `input_text` part.
	#[test]
	fn responses_breakpoints_close_the_head_and_the_latest_tool_result() {
		let body = openrouter_body(&tool_steps(2), false);
		// instructions, task, call, result, call, result, volatile
		assert_eq!(marked_items(&body), (vec![0, 5], 2));
		let input = body["input"].as_array().unwrap();
		assert_eq!(input[0]["role"], "developer");
		assert_eq!(input[5]["type"], "function_call_output");
		assert_eq!(
			input[5]["output"],
			json!([{
				"type":"input_text",
				"text":input[5]["output"][0]["text"],
				"prompt_cache_breakpoint":{"mode":"explicit"}
			}])
		);
		assert!(!body.to_string().contains("cache_control"));
		assert!(body.get("prompt_cache_options").is_none());

		// Explicit mode also marks where the previous step ended.
		let body = openrouter_body(&tool_steps(2), true);
		assert_eq!(marked_items(&body), (vec![0, 3, 5], 3));
		assert_eq!(body["prompt_cache_options"], json!({"mode":"explicit"}));
	}

	/// Provider activity is framed as an assistant message of its own. It must
	/// not pass for the turn that follows the previous step's position.
	#[test]
	fn provider_activity_never_hides_the_previous_responses_breakpoint() {
		let mut request = tool_steps(2);
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		let activity = |id: &str| NativeMessage::ProviderActivity {
			items: vec![json!({
				"type":"openrouter:advisor","id":id,"instance_name":"advisor_0",
				"status":"ok","advice":"observable advice"
			})],
		};
		native.history.insert(2, activity("a1"));
		native.history.push(activity("a2"));
		let body = openrouter_body(&request, true);
		// instructions, task, call, result, activity, call, result, activity,
		// volatile
		assert_eq!(marked_items(&body), (vec![0, 3, 6], 3));
		let input = body["input"].as_array().unwrap();
		assert_eq!(input[4]["type"], "openrouter:advisor");
		assert_eq!(input[7]["type"], "openrouter:advisor");
	}

	/// The next step moves the marker and changes nothing else in the prefix.
	#[test]
	fn a_moved_responses_breakpoint_keeps_the_earlier_items() {
		fn unmarked(body: &Value) -> Vec<Value> {
			let mut items = body["input"].as_array().unwrap().clone();
			for item in &mut items {
				for field in ["content", "output"] {
					for part in item
						.get_mut(field)
						.and_then(Value::as_array_mut)
						.into_iter()
						.flatten()
					{
						part.as_object_mut()
							.unwrap()
							.remove(responses::CACHE_BREAKPOINT_KEY);
					}
				}
			}
			items
		}
		let (first, second) = (
			unmarked(&openrouter_body(&tool_steps(2), false)),
			unmarked(&openrouter_body(&tool_steps(3), false)),
		);
		// Everything before the volatile message.
		assert_eq!(first[..6], second[..6]);
	}

	#[test]
	fn an_unmarked_responses_request_keeps_string_tool_results() {
		let mut request = tool_steps(1);
		request.cache_breakpoints = false;
		let body = openrouter_body(&request, false);
		assert_eq!(marked_items(&body), (vec![], 0));
		assert!(body["input"][3]["output"].is_string());
	}

	/// The sent bytes and the body that budgets, digests and diagnostics use
	/// are built separately and must describe one request.
	#[test]
	fn the_streamed_responses_input_matches_the_accounted_one() {
		let mut request = sample_request_with_len(8);
		request.content_parts[1] = ContentPart::Audio {
			format: "wav".into(),
			bytes: b"RIFF0000WAVEfmt ".to_vec(),
		};
		let sent = openrouter_body(&request, false);
		let accounted = responses::encoded_openrouter_input_body(&request).unwrap();
		let sent = sent["input"].as_array().unwrap();
		// The adapter leads with the instructions item.
		assert_eq!(&sent[1..], accounted["input"].as_array().unwrap());
		let audio: Vec<&Value> = sent
			.iter()
			.flat_map(|item| item["content"].as_array().into_iter().flatten())
			.filter(|part| part["type"] == "input_audio")
			.collect();
		let data = base64::engine::general_purpose::STANDARD.encode(b"RIFF0000WAVEfmt ");
		assert_eq!(
			audio,
			[&json!({"type":"input_audio","input_audio":{"data":data,"format":"wav"}})]
		);
	}

	#[test]
	fn plan_responses_still_refuse_audio() {
		let mut request = sample_request_with_len(8);
		request.content_parts[1] = ContentPart::Audio {
			format: "wav".into(),
			bytes: b"RIFF0000WAVE".to_vec(),
		};
		let error = build_responses_wire_body(
			&request,
			&ResponsesWireControls {
				model: "example/responses",
				salt: None,
				route: ResponsesRoute::Plan,
				provider_tools: &[],
				reasoning_passback: true,
				reasoning_effort: None,
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: true,
			},
		)
		.unwrap_err();
		assert!(error.to_string().contains("unsupported Responses input"));
	}

	/// An Exposure Entry becomes an `additional_tools` item, which carries no
	/// marker; its Skill body text can, and otherwise the text before it does.
	#[rstest::rstest]
	#[case::skills(true)]
	#[case::tools_only(false)]
	fn an_exposure_entry_never_drops_the_responses_breakpoint(#[case] skills: bool) {
		let mut request = tool_steps(1);
		request.in_history_exposure = true;
		let entry = crate::exposure::ExposureEntry {
			generation: 0,
			tools: request.tools.clone(),
			skills: if skills {
				vec![crate::exposure::EntrySkill {
					alias: "guide".into(),
					text: "Skill guide body.".into(),
				}]
			} else {
				vec![]
			},
		};
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		native.history.push(NativeMessage::Exposure { entry });
		let sent = openrouter_body(&request, false);
		// instructions, head tools, task, call, result, added tools, [skills], volatile
		assert_eq!(
			marked_items(&sent),
			(vec![0, if skills { 6 } else { 4 }], 2)
		);
		let accounted = responses::encoded_openrouter_input_body(&request).unwrap();
		assert_eq!(
			&sent["input"].as_array().unwrap()[1..],
			accounted["input"].as_array().unwrap()
		);
	}

	#[test]
	fn streaming_digests_match_value_digests_exactly() {
		let request = sample_request_with_len(12);
		assert_eq!(
			request.source_request_digest().unwrap(),
			crate::registry::rules::digest(&serde_json::to_value(&request).unwrap())
		);
		let scope = request.cache_scope.as_ref().unwrap();
		let expected_cache = crate::registry::rules::digest(&json!({
			"projection_version": request.context.projection_version(),
			"workspace_id": scope.workspace_id,
			"key_version": scope.key_version,
			"instructions": request.instructions,
			"tools": request.tools,
		}));
		assert_eq!(request.cache_identity().unwrap(), expected_cache);
	}

	#[test]
	fn explicit_ttl_wire_markers_emit_1h_and_omit_ttl_for_5m() {
		let mut req_5m = tool_steps(1);
		req_5m.cache_ttl = Some(cache::ResolvedCacheTtl::FiveMinutes);
		let chat_5m = build_chat_wire_body(
			&req_5m,
			&ChatWireControls {
				model: "anthropic/claude-haiku-5.5",
				salt: None,
				is_openrouter: true,
				reasoning_effort: None,
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: false,
			},
		)
		.unwrap();
		let chat_5m_json: Value =
			serde_json::from_slice(&assemble(&chat_5m, &req_5m.content_parts)).unwrap();
		assert_eq!(
			chat_5m_json["messages"][0]["content"][0]["cache_control"],
			json!({"type":"ephemeral"})
		);
		assert!(!chat_5m_json.to_string().contains(r#""ttl""#));

		let mut req_1h = tool_steps(1);
		req_1h.cache_ttl = Some(cache::ResolvedCacheTtl::OneHour);
		let chat_1h = build_chat_wire_body(
			&req_1h,
			&ChatWireControls {
				model: "anthropic/claude-haiku-5.5",
				salt: None,
				is_openrouter: true,
				reasoning_effort: None,
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: false,
			},
		)
		.unwrap();
		let chat_1h_json: Value =
			serde_json::from_slice(&assemble(&chat_1h, &req_1h.content_parts)).unwrap();
		assert_eq!(
			chat_1h_json["messages"][0]["content"][0]["cache_control"],
			json!({"type":"ephemeral","ttl":"1h"})
		);
		assert_eq!(
			req_1h.input_body()["messages"][0]["content"][0]["cache_control"],
			json!({"type":"ephemeral","ttl":"1h"})
		);

		let resp_1h = openrouter_body(&req_1h, false);
		assert_eq!(
			resp_1h["input"][0]["content"][0]["prompt_cache_breakpoint"],
			json!({"mode":"explicit","ttl":"1h"})
		);
		assert_eq!(
			resp_1h["input"][3]["output"][0]["prompt_cache_breakpoint"],
			json!({"mode":"explicit","ttl":"1h"})
		);
		let resp_5m = openrouter_body(&req_5m, false);
		assert_eq!(
			resp_5m["input"][0]["content"][0]["prompt_cache_breakpoint"],
			json!({"mode":"explicit"})
		);
		assert!(!resp_5m.to_string().contains(r#""ttl""#));
	}
}
