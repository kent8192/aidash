// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Admission rules for provider-side input processing outside signed authority.
use std::collections::HashSet;

use aidash_capability::Failure;
use aidash_domain::provider::{ContentPart, responses};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};

/// Provider limit on explicit prompt-cache breakpoints per request.
const MAX_CACHE_BREAKPOINTS: usize = 4;

/// Parses an inbound body for admission, rejecting duplicate object members.
///
/// `Value` keeps only the last duplicate, but the broker relays the original bytes;
/// an upstream parser that keeps the first member would see unauthorized fields.
pub(crate) fn parse(body: &[u8]) -> Result<Value, Failure> {
	serde_json::from_slice::<UniqueMembers>(body).map_err(|_| Failure::ClaimViolation)?;
	serde_json::from_slice(body).map_err(|_| Failure::ClaimViolation)
}

/// Validates that no JSON object at any depth repeats a member name.
struct UniqueMembers;

impl<'de> Deserialize<'de> for UniqueMembers {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		deserializer.deserialize_any(UniqueMembersVisitor)
	}
}

struct UniqueMembersVisitor;

impl<'de> Visitor<'de> for UniqueMembersVisitor {
	type Value = UniqueMembers;

	fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("JSON without duplicate object members")
	}

	fn visit_bool<E>(self, _: bool) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_i64<E>(self, _: i64) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_u64<E>(self, _: u64) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_f64<E>(self, _: f64) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_str<E>(self, _: &str) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_unit<E>(self) -> Result<UniqueMembers, E> {
		Ok(UniqueMembers)
	}

	fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<UniqueMembers, A::Error> {
		while seq.next_element::<UniqueMembers>()?.is_some() {}
		Ok(UniqueMembers)
	}

	fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<UniqueMembers, A::Error> {
		let mut keys = HashSet::new();
		while let Some(key) = map.next_key::<String>()? {
			if !keys.insert(key) {
				return Err(serde::de::Error::custom("duplicate object member"));
			}
			map.next_value::<UniqueMembers>()?;
		}
		Ok(UniqueMembers)
	}
}

/// Counts every key that marks a cache breakpoint at any depth, whatever its
/// value: `cache_control`, and the `prompt_cache_breakpoint` that OpenRouter
/// also reads on a block of either API.
fn count_breakpoint_keys(value: &Value) -> usize {
	match value {
		Value::Object(fields) => fields
			.iter()
			.map(|(key, field)| {
				usize::from(key == "cache_control" || key == responses::CACHE_BREAKPOINT_KEY)
					+ count_breakpoint_keys(field)
			})
			.sum(),
		Value::Array(values) => values.iter().map(count_breakpoint_keys).sum(),
		_ => 0,
	}
}

/// Admits a text part's breakpoint if it has one: `marker` (or `extended_marker`
/// when signed for 1-hour explicit TTL) under `key`, with the signed authority,
/// at most [`MAX_CACHE_BREAKPOINTS`] times a request (ADR 0019, ADR 0267).
fn breakpoint(
	part: &Value,
	key: &str,
	marker: &Value,
	extended_marker: Option<&Value>,
	cache_breakpoints: bool,
	breakpoints: &mut usize,
) -> Result<(), Failure> {
	if let Some(value) = part.get(key) {
		*breakpoints += 1;
		let allowed = value == marker || extended_marker.is_some_and(|extended| value == extended);
		if !cache_breakpoints || *breakpoints > MAX_CACHE_BREAKPOINTS || !allowed {
			return Err(Failure::ClaimViolation);
		}
	}
	Ok(())
}

fn media(part: &Value) -> Result<ContentPart, Failure> {
	let (mime, encoded) = match part.get("type").and_then(Value::as_str) {
		Some("image_url") => {
			let (mime, encoded) = part
				.pointer("/image_url/url")
				.and_then(Value::as_str)
				.and_then(|url| url.strip_prefix("data:"))
				.and_then(|url| url.split_once(";base64,"))
				.ok_or(Failure::ClaimViolation)?;
			if ContentPart::modality_for_media_type(mime).ok() != Some("image") {
				return Err(Failure::ClaimViolation);
			}
			(mime, encoded)
		}
		Some("input_audio") => {
			let mime = match part.pointer("/input_audio/format").and_then(Value::as_str) {
				Some("wav") => "audio/wav",
				Some("mp3") => "audio/mpeg",
				Some("m4a") => "audio/mp4",
				Some("aac") => "audio/aac",
				Some("ogg") => "audio/ogg",
				Some("webm") => "audio/webm",
				Some("flac") => "audio/flac",
				_ => return Err(Failure::ClaimViolation),
			};
			let encoded = part
				.pointer("/input_audio/data")
				.and_then(Value::as_str)
				.ok_or(Failure::ClaimViolation)?;
			(mime, encoded)
		}
		_ => return Err(Failure::ClaimViolation),
	};
	let bytes = STANDARD
		.decode(encoded)
		.map_err(|_| Failure::ClaimViolation)?;
	ContentPart::from_media(mime, bytes).map_err(|_| Failure::ClaimViolation)
}

/// The longest Image Description an embedding request may carry with its
/// image, in bytes: `MAX_IMAGE_DESCRIPTION_CHARS` characters of up to four
/// bytes each.
const MAX_EMBEDDING_TEXT_BYTES: usize =
	aidash_domain::semantic::indexing::MAX_IMAGE_DESCRIPTION_CHARS * 4;

/// The embedding adapter sends one image as a single inline media part,
/// optionally after one text part holding its Image Description (#622).
pub(crate) fn embedding_input(input: Option<&Value>) -> Result<(), Failure> {
	let input = input.ok_or(Failure::ClaimViolation)?;
	if input.is_string() {
		return Ok(());
	}
	let [document] = input
		.as_array()
		.map(Vec::as_slice)
		.ok_or(Failure::ClaimViolation)?
	else {
		return Err(Failure::ClaimViolation);
	};
	let document = document.as_object().ok_or(Failure::ClaimViolation)?;
	if document.len() != 1 {
		return Err(Failure::ClaimViolation);
	}
	let part = match document
		.get("content")
		.and_then(Value::as_array)
		.map(Vec::as_slice)
		.ok_or(Failure::ClaimViolation)?
	{
		[part] => part,
		[text, part] => {
			let text = text.as_object().ok_or(Failure::ClaimViolation)?;
			let words = text
				.get("text")
				.and_then(Value::as_str)
				.ok_or(Failure::ClaimViolation)?;
			if text.len() != 2
				|| text.get("type").and_then(Value::as_str) != Some("text")
				|| words.trim().is_empty()
				|| words.len() > MAX_EMBEDDING_TEXT_BYTES
			{
				return Err(Failure::ClaimViolation);
			}
			part
		}
		_ => return Err(Failure::ClaimViolation),
	};
	let fields = part.as_object().ok_or(Failure::ClaimViolation)?;
	let image = fields
		.get("image_url")
		.and_then(Value::as_object)
		.ok_or(Failure::ClaimViolation)?;
	if fields.len() != 2
		|| fields.get("type").and_then(Value::as_str) != Some("image_url")
		|| image.len() != 1
		|| !image.contains_key("url")
	{
		return Err(Failure::ClaimViolation);
	}
	// Media count and size are not capped (#1168 decision 12); the provider
	// names an input it refuses as too large.
	media(part)?;
	Ok(())
}

/// `cache_breakpoints` is the signed authority for explicit prompt-cache writes.
/// `{"type":"ephemeral"}` (and `{"type":"ephemeral","ttl":"1h"}` when
/// `extended_cache_ttl` is signed) on `messages[*].content[*]` text parts is
/// allowed, at most four times; every other `cache_control` key is rejected.
pub(crate) fn chat_input(
	value: &Value,
	cache_breakpoints: bool,
	extended_cache_ttl: bool,
) -> Result<(), Failure> {
	routing_fields(value)?;
	// Each admitted breakpoint is counted below; any breakpoint key left over
	// sits somewhere else (tools, message level, non-text part, nested) and is rejected.
	// JSON parsing bounds nesting; inspect keys, not ordinary message text.
	let mut breakpoints = 0;
	chat_messages(
		value,
		cache_breakpoints,
		extended_cache_ttl,
		&mut breakpoints,
	)?;
	if count_breakpoint_keys(value) != breakpoints {
		return Err(Failure::ClaimViolation);
	}
	Ok(())
}

fn chat_messages(
	value: &Value,
	cache_breakpoints: bool,
	extended_cache_ttl: bool,
	breakpoints: &mut usize,
) -> Result<(), Failure> {
	let Some(messages) = value.get("messages") else {
		return Ok(());
	};
	let extended = extended_cache_ttl.then(|| json!({"type": "ephemeral", "ttl": "1h"}));
	let messages = messages.as_array().ok_or(Failure::ClaimViolation)?;
	for message in messages {
		match message.get("content") {
			None | Some(Value::Null | Value::String(_)) => {}
			Some(Value::Array(content)) => {
				for part in content {
					if part.get("type").and_then(Value::as_str) == Some("text") {
						if part.get("text").and_then(Value::as_str).is_none() {
							return Err(Failure::ClaimViolation);
						}
						breakpoint(
							part,
							"cache_control",
							&json!({"type": "ephemeral"}),
							extended.as_ref(),
							cache_breakpoints,
							breakpoints,
						)?;
						continue;
					}
					media(part)?;
				}
			}
			_ => return Err(Failure::ClaimViolation),
		}
	}
	Ok(())
}

/// A Responses `input_image` carries one data URL. Remote URLs, file IDs and
/// every other input part are outside the signed inference authority.
fn response_media(part: &Value) -> Result<ContentPart, Failure> {
	let (mime, encoded) = part
		.get("image_url")
		.and_then(Value::as_str)
		.and_then(|url| url.strip_prefix("data:"))
		.and_then(|url| url.split_once(";base64,"))
		.ok_or(Failure::ClaimViolation)?;
	if ContentPart::modality_for_media_type(mime).ok() != Some("image") {
		return Err(Failure::ClaimViolation);
	}
	let bytes = STANDARD
		.decode(encoded)
		.map_err(|_| Failure::ClaimViolation)?;
	ContentPart::from_media(mime, bytes).map_err(|_| Failure::ClaimViolation)
}

/// A Responses audio part is the nested Chat part and nothing else. The API
/// also reads `audio_url`, a sibling `format` and a PCM `sample_rate`, which
/// the adapter never sends, so they are outside the signed authority. So is a
/// format the API refuses for every model: no stored model can route it here.
fn response_audio(part: &Value) -> Result<ContentPart, Failure> {
	let closed = |value: &Value, keys: [&str; 2]| {
		value.as_object().is_some_and(|fields| {
			fields.len() == keys.len() && keys.iter().all(|key| fields.contains_key(*key))
		})
	};
	if !closed(part, ["type", "input_audio"])
		|| !closed(&part["input_audio"], ["data", "format"])
		|| part["input_audio"]["format"]
			.as_str()
			.is_none_or(aidash_domain::model::responses_refuses_audio)
	{
		return Err(Failure::ClaimViolation);
	}
	media(part)
}

/// A Responses body may carry only model-visible messages, the client's own
/// function calls and the reasoning and provider items replayed with them. It
/// has no `messages` field. At most four breakpoints are allowed: `prompt_cache_breakpoint` on an `input_text` part, or
/// `cache_control` on an `input_text` or `output_text` part. A breakpoint key
/// anywhere else is rejected below.
pub(crate) fn responses_input(
	value: &Value,
	cache_breakpoints: bool,
	extended_cache_ttl: bool,
	container: Option<&str>,
) -> Result<(), Failure> {
	if value.get("messages").is_some() {
		return Err(Failure::ClaimViolation);
	}
	routing_fields(value)?;
	let mut breakpoints = 0;
	match value.get("input") {
		None | Some(Value::Null) => {}
		Some(Value::String(_)) => {}
		Some(Value::Array(items)) => {
			for item in items {
				match item.get("type").and_then(Value::as_str) {
					Some("function_call") => {
						for key in ["call_id", "name", "arguments"] {
							if item.get(key).and_then(Value::as_str).is_none() {
								return Err(Failure::ClaimViolation);
							}
						}
					}
					Some("function_call_output") => {
						if item.get("call_id").and_then(Value::as_str).is_none() {
							return Err(Failure::ClaimViolation);
						}
						response_output(
							item.get("output"),
							cache_breakpoints,
							extended_cache_ttl,
							&mut breakpoints,
						)?;
					}
					// Each turn's reasoning is sent back with it (#942).
					Some("reasoning")
						if aidash_domain::provider::reasoning::responses_item_is_closed(item) => {}
					// Replayed provider items are model-authored history. They must
					// stay inside the closed shape the inference adapter produces.
					Some(kind)
						if aidash_domain::tool::provider_tools::replayable(kind)
							&& aidash_domain::tool::provider_tools::replay_item_is_closed(
								item, container,
							) => {}
					Some("message") | None if item.get("role").is_some() => response_message(
						item,
						cache_breakpoints,
						extended_cache_ttl,
						&mut breakpoints,
					)?,
					_ => return Err(Failure::ClaimViolation),
				}
			}
		}
		_ => return Err(Failure::ClaimViolation),
	}
	if count_breakpoint_keys(value) != breakpoints {
		return Err(Failure::ClaimViolation);
	}
	Ok(())
}

/// A tool result is one string. A token that signs breakpoints also admits it
/// as exactly one `input_text` part, the only shape that can carry a marker.
fn response_output(
	output: Option<&Value>,
	cache_breakpoints: bool,
	extended_cache_ttl: bool,
	breakpoints: &mut usize,
) -> Result<(), Failure> {
	match output {
		Some(Value::String(_)) => Ok(()),
		Some(Value::Array(parts)) if cache_breakpoints => {
			let [part] = parts.as_slice() else {
				return Err(Failure::ClaimViolation);
			};
			let closed = part.as_object().is_some_and(|fields| {
				fields.keys().all(|key| {
					matches!(key.as_str(), "type" | "text")
						|| key == responses::CACHE_BREAKPOINT_KEY
				})
			});
			if !closed
				|| part.get("type").and_then(Value::as_str) != Some("input_text")
				|| part.get("text").and_then(Value::as_str).is_none()
			{
				return Err(Failure::ClaimViolation);
			}
			let extended = extended_cache_ttl.then(|| json!({"mode": "explicit", "ttl": "1h"}));
			breakpoint(
				part,
				responses::CACHE_BREAKPOINT_KEY,
				&responses::cache_breakpoint(),
				extended.as_ref(),
				cache_breakpoints,
				breakpoints,
			)
		}
		_ => Err(Failure::ClaimViolation),
	}
}

fn response_message(
	item: &Value,
	cache_breakpoints: bool,
	extended_cache_ttl: bool,
	breakpoints: &mut usize,
) -> Result<(), Failure> {
	let extended_chat = extended_cache_ttl.then(|| json!({"type": "ephemeral", "ttl": "1h"}));
	let extended_responses = extended_cache_ttl.then(|| json!({"mode": "explicit", "ttl": "1h"}));
	match item.get("content") {
		None | Some(Value::Null | Value::String(_)) => Ok(()),
		Some(Value::Array(content)) => {
			for part in content {
				match part.get("type").and_then(Value::as_str) {
					Some(kind @ ("input_text" | "output_text")) => {
						if part.get("text").and_then(Value::as_str).is_none() {
							return Err(Failure::ClaimViolation);
						}
						breakpoint(
							part,
							"cache_control",
							&json!({"type": "ephemeral"}),
							extended_chat.as_ref(),
							cache_breakpoints,
							breakpoints,
						)?;
						// The API defines this marker for input parts only.
						if kind == "input_text" {
							breakpoint(
								part,
								responses::CACHE_BREAKPOINT_KEY,
								&responses::cache_breakpoint(),
								extended_responses.as_ref(),
								cache_breakpoints,
								breakpoints,
							)?;
						}
					}
					Some("input_image") => {
						response_media(part)?;
					}
					Some("input_audio") => {
						response_audio(part)?;
					}
					_ => return Err(Failure::ClaimViolation),
				}
			}
			Ok(())
		}
		_ => Err(Failure::ClaimViolation),
	}
}

/// `session_id` reaches OpenRouter's observability destinations, so it must be
/// the adapter's opaque form, never an identifier a caller chose. The only
/// `prompt_cache_options` a token admits is the one that stops implicit writes;
/// a longer lifetime would raise the signed call's cost (ADR 0115).
fn routing_fields(value: &Value) -> Result<(), Failure> {
	if let Some(session) = value.get("session_id") {
		let opaque = session
			.as_str()
			.and_then(|session| session.strip_prefix(aidash_domain::projection::SESSION_ID_PREFIX))
			.is_some_and(|hex| {
				hex.len() == 32
					&& hex
						.bytes()
						.all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
			});
		if !opaque {
			return Err(Failure::ClaimViolation);
		}
	}
	if value
		.get("prompt_cache_options")
		.is_some_and(|options| options != &json!({"mode": "explicit"}))
	{
		return Err(Failure::ClaimViolation);
	}
	Ok(())
}

/// A decision body may carry only the decision itself and its routing. `trace`,
/// `user` and `session_id` reach OpenRouter's observability destinations, and
/// any other `provider` preference could widen routing. A System One body routes
/// only by zero data retention, with a token that names no hosts; a Decisions
/// API body names exactly the hosts its token signs from the Decider Route, and
/// OpenRouter may move only between those (ADR 0066).
pub(crate) fn decision_input(
	value: &Value,
	decisions: bool,
	hosts: &[String],
	requirement: aidash_domain::data_protection::Requirement,
) -> Result<(), Failure> {
	let fields = value.as_object().ok_or(Failure::ClaimViolation)?;
	let provider = fields.get("provider");
	let mut expected = requirement.provider();
	if decisions {
		expected["only"] = json!(hosts);
		expected["allow_fallbacks"] = json!(true);
	}
	// A strict zero data retention System One body also lists the routes
	// it may use; the broker checks them against the ZDR catalog.
	let mut provider = provider.cloned();
	if !decisions
		&& requirement == aidash_domain::data_protection::Requirement::Zdr
		&& let Some(Value::Object(fields)) = provider.as_mut()
		&& fields
			.get("only")
			.and_then(Value::as_array)
			.is_some_and(|only| !only.is_empty() && only.iter().all(Value::is_string))
	{
		fields.remove("only");
	}
	let routed = (if decisions {
		!hosts.is_empty()
	} else {
		hosts.is_empty()
	}) && provider.as_ref() == Some(&expected);
	if fields
		.keys()
		.any(|key| !matches!(key.as_str(), "model" | "state" | "questions" | "provider"))
		|| !fields.contains_key("state")
		|| fields
			.get("questions")
			.and_then(Value::as_object)
			.is_none_or(|questions| questions.is_empty())
		|| !routed
	{
		return Err(Failure::ClaimViolation);
	}
	Ok(())
}
