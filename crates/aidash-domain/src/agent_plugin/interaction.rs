//! A logical MCP tool call survives the wire requests and human waits of MRTR.
use crate::{Result, tool::outside::mcp::McpFailure};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MAX_INPUTS: usize = 16;
pub const MAX_INTERACTION_BYTES: usize = 256_000;

/// Which server of which Plugin copy asks for a model call, as a person sees it when asked.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SamplingTarget {
	pub agent: String,
	pub plugin: super::PluginName,
	pub server: super::ServerName,
	pub digest: String,
	pub origin: String,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionLimits {
	pub human_wait_seconds: u64,
	pub continuation_sends: u32,
}
impl Default for InteractionLimits {
	fn default() -> Self {
		Self {
			// A Run holds no Slot while a person answers, so the wait may last a week.
			human_wait_seconds: 7 * 86_400,
			continuation_sends: 10,
		}
	}
}

/// Transport adapters return an intermediate result separately from tool data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "data", rename_all = "snake_case")]
pub enum ToolRound {
	Complete(Value),
	InputRequired(RequiredInput),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiredInput {
	/// Opaque server data, echoed verbatim; it is never interpreted as authority.
	pub request_state: Option<String>,
	pub requests: BTreeMap<String, InputRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputRequest {
	pub method: String,
	pub params: Value,
}

impl RequiredInput {
	pub fn validate(&self) -> Result<()> {
		if (self.request_state.is_none() && self.requests.is_empty())
			|| self.requests.len() > MAX_INPUTS
			|| serde_json::to_vec(self)?.len() > MAX_INTERACTION_BYTES
			|| self
				.requests
				.keys()
				.any(|id| id.is_empty() || id.len() > 256 || id.chars().any(char::is_control))
		{
			return Err(McpFailure::InputInvalid.error());
		}
		for request in self.requests.values() {
			match request.method.as_str() {
				"sampling/createMessage" => {
					SamplingRequest::parse(&request.params, u32::MAX)?;
				}
				"elicitation/create" => {
					ElicitationRequest::parse(&request.params)?;
				}
				_ => return Err(McpFailure::InputUnsupported.error()),
			}
		}
		Ok(())
	}
}

/// Pinned to the logical call at the ToolCallState cursor. A completed wire
/// request is journaled before this checkpoint advances, so a lost worker never
/// resends an uncertain continuation.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallCheckpoint {
	pub key: String,
	pub continuation_sends: u32,
	pub wire_pending: bool,
	/// Exact journal identity of the admitted send. Live callbacks own `input`
	/// and `responses` while waiting, but must never replace this identity.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sent: Option<SentRound>,
	pub input: Option<RequiredInput>,
	pub responses: BTreeMap<String, Value>,
	pub active: Option<ActiveInput>,
	pub waited_millis: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SentRound {
	pub key: String,
	pub input: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActiveInput {
	pub id: String,
	pub started_at: DateTime<Utc>,
	pub deadline: DateTime<Utc>,
}

impl CallCheckpoint {
	pub fn new(key: String) -> Self {
		Self {
			key,
			continuation_sends: 0,
			wire_pending: false,
			sent: None,
			input: None,
			responses: BTreeMap::new(),
			active: None,
			waited_millis: 0,
		}
	}
	pub fn accept(&mut self, input: RequiredInput) -> Result<()> {
		input.validate()?;
		self.input = Some(input);
		self.wire_pending = false;
		self.responses.clear();
		self.active = None;
		Ok(())
	}
	pub fn next_input(&self) -> Option<(&str, &InputRequest)> {
		self.input
			.as_ref()?
			.requests
			.iter()
			.find(|(id, _)| !self.responses.contains_key(*id))
			.map(|(id, request)| (id.as_str(), request))
	}
	pub fn begin_wait(
		&mut self,
		id: &str,
		now: DateTime<Utc>,
		seconds: u64,
		limits: InteractionLimits,
	) -> Result<DateTime<Utc>> {
		if let Some(active) = &self.active {
			return if active.id == id {
				Ok(active.deadline)
			} else {
				Err(McpFailure::InputOverlap.error())
			};
		}
		let remaining = limits
			.human_wait_seconds
			.saturating_mul(1000)
			.saturating_sub(self.waited_millis);
		let millis = remaining
			.min(seconds.saturating_mul(1000))
			.min(i64::MAX as u64);
		let deadline = now + chrono::Duration::milliseconds(millis as i64);
		self.active = Some(ActiveInput {
			id: id.into(),
			started_at: now,
			deadline,
		});
		Ok(deadline)
	}
	pub fn answer(&mut self, id: &str, value: Value, now: DateTime<Utc>) -> Result<()> {
		if !self
			.input
			.as_ref()
			.is_some_and(|input| input.requests.contains_key(id))
			|| self.responses.contains_key(id)
		{
			return Err(McpFailure::InputStale.error());
		}
		if let Some(active) = self.active.take() {
			if active.id != id {
				self.active = Some(active);
				return Err(McpFailure::InputOverlap.error());
			}
			self.waited_millis = self.waited_millis.saturating_add(
				(now.min(active.deadline) - active.started_at)
					.num_milliseconds()
					.max(0) as u64,
			);
		}
		self.responses.insert(id.into(), value);
		Ok(())
	}
	pub fn continue_call(&mut self, limits: InteractionLimits) -> Result<()> {
		if self.next_input().is_some() || self.active.is_some() {
			return Err(McpFailure::InputIncomplete.error());
		}
		if self.continuation_sends >= limits.continuation_sends {
			return Err(McpFailure::ContinuationLimit.error());
		}
		self.continuation_sends += 1;
		Ok(())
	}
}

/// Only text sampling is accepted; no roots, tools, context inclusion or model
/// preferences can enlarge the Run's authority.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SamplingRequest {
	pub messages: Vec<SamplingMessage>,
	pub system_prompt: String,
	pub max_tokens: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SamplingMessage {
	pub role: String,
	pub text: String,
}
impl SamplingRequest {
	pub fn parse(params: &Value, cap: u32) -> Result<Self> {
		let invalid = || McpFailure::SamplingInvalid.error();
		let input = params
			.get("messages")
			.and_then(Value::as_array)
			.filter(|m| !m.is_empty() && m.len() <= 128)
			.ok_or_else(invalid)?;
		if params.get("tools").is_some() || params.get("toolChoice").is_some() {
			return Err(invalid());
		}
		let mut messages = Vec::new();
		for message in input {
			let role = message["role"]
				.as_str()
				.filter(|r| matches!(*r, "user" | "assistant"))
				.ok_or_else(invalid)?;
			let content = &message["content"];
			let parts = match content {
				Value::Array(parts) => parts.iter().collect(),
				_ => vec![content],
			};
			let mut text = String::new();
			for part in parts {
				if part["type"] != "text" {
					return Err(invalid());
				}
				text.push_str(part["text"].as_str().ok_or_else(invalid)?);
			}
			messages.push(SamplingMessage {
				role: role.into(),
				text,
			});
		}
		let max_tokens = params["maxTokens"]
			.as_u64()
			.filter(|v| *v > 0)
			.ok_or_else(invalid)?
			.min(u32::MAX as u64) as u32;
		let system_prompt = match params.get("systemPrompt") {
			None => String::new(),
			Some(value) => value.as_str().ok_or_else(invalid)?.to_owned(),
		};
		if serde_json::to_vec(params)?.len() > MAX_INTERACTION_BYTES
			|| cap == 0
			|| system_prompt.contains('\0')
			|| messages.iter().any(|message| message.text.contains('\0'))
		{
			return Err(invalid());
		}
		Ok(Self {
			messages,
			system_prompt,
			max_tokens: max_tokens.min(cap),
		})
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ElicitationRequest {
	pub message: String,
	pub schema: Value,
}
impl ElicitationRequest {
	pub fn parse(params: &Value) -> Result<Self> {
		let invalid = || McpFailure::ElicitationInvalid.error();
		if params.get("mode").is_some_and(|mode| mode != "form") || params.get("url").is_some() {
			return Err(McpFailure::ElicitationUrlUnsupported.error());
		}
		let message = params["message"].as_str().ok_or_else(invalid)?.to_owned();
		let schema = &params["requestedSchema"];
		if schema.as_object().is_none_or(|fields| {
			fields.keys().any(|key| {
				![
					"type",
					"properties",
					"required",
					"title",
					"description",
					"additionalProperties",
				]
				.contains(&key.as_str())
			})
		}) {
			return Err(invalid());
		}
		let properties = schema["properties"]
			.as_object()
			.filter(|p| p.len() <= 32)
			.ok_or_else(invalid)?;
		if schema
			.get("additionalProperties")
			.is_some_and(|value| !value.is_boolean())
			|| ["title", "description"]
				.iter()
				.any(|key| schema.get(key).is_some_and(|value| !value.is_string()))
		{
			return Err(invalid());
		}
		if schema["type"] != "object" || serde_json::to_vec(params)?.len() > MAX_INTERACTION_BYTES {
			return Err(invalid());
		}
		for property in properties.values() {
			if property.as_object().is_none_or(|fields| {
				fields.keys().any(|key| {
					![
						"type",
						"title",
						"description",
						"default",
						"enum",
						"const",
						"minLength",
						"maxLength",
						"minimum",
						"maximum",
						"exclusiveMinimum",
						"exclusiveMaximum",
						"multipleOf",
						"format",
						"pattern",
					]
					.contains(&key.as_str())
				})
			}) {
				return Err(invalid());
			}

			if !matches!(
				property["type"].as_str(),
				Some("string" | "number" | "integer" | "boolean")
			) || property.get("$ref").is_some()
				|| property.get("properties").is_some()
			{
				return Err(invalid());
			}
			let primitive = |value: &Value| match property["type"].as_str() {
				Some("string") => value.is_string(),
				Some("boolean") => value.is_boolean(),
				Some("integer") => value.is_i64() || value.is_u64(),
				Some("number") => value.is_number(),
				_ => false,
			};
			if ["title", "description", "format", "pattern"]
				.iter()
				.any(|key| property.get(key).is_some_and(|value| !value.is_string()))
				|| ["default", "const"]
					.iter()
					.any(|key| property.get(key).is_some_and(|value| !primitive(value)))
				|| property.get("enum").is_some_and(|values| {
					!values.as_array().is_some_and(|values| {
						!values.is_empty() && values.len() <= 256 && values.iter().all(primitive)
					})
				}) {
				return Err(invalid());
			}
		}
		if schema.get("required").is_some_and(|required| {
			!required.as_array().is_some_and(|names| {
				names.iter().all(|name| {
					name.as_str()
						.is_some_and(|name| properties.contains_key(name))
				})
			})
		}) {
			return Err(invalid());
		}
		Ok(Self {
			message,
			schema: schema.clone(),
		})
	}
	pub fn response(&self, answer: &Value) -> Result<Value> {
		let action = answer["action"].as_str().unwrap_or("decline");
		if matches!(action, "decline" | "cancel") {
			return Ok(serde_json::json!({"action": action}));
		}
		if action != "accept" {
			return Err(McpFailure::ElicitationAnswerInvalid.error());
		}
		let content = answer
			.get("content")
			.ok_or_else(|| McpFailure::ElicitationAnswerInvalid.error())?;
		let object = content
			.as_object()
			.ok_or_else(|| McpFailure::ElicitationAnswerInvalid.error())?;
		let props = self.schema["properties"]
			.as_object()
			.expect("validated form properties");
		if object.keys().any(|key| !props.contains_key(key)) {
			return Err(McpFailure::ElicitationAnswerInvalid.error());
		}
		// The boundary's JSON Schema validator checks formats, ranges and enums.
		Ok(serde_json::json!({"action": "accept", "content": content}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn one_call_keeps_its_wait_allowance_across_input_batches_and_state_only_rounds() {
		let now = DateTime::parse_from_rfc3339("2026-10-23T00:00:00Z")
			.unwrap()
			.with_timezone(&Utc);
		let limits = InteractionLimits {
			human_wait_seconds: 60,
			continuation_sends: 2,
		};
		let form = InputRequest {
			method: "elicitation/create".into(),
			params: json!({"message":"Choose","requestedSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}),
		};
		let mut call = CallCheckpoint::new("call".into());
		call.accept(RequiredInput {
			request_state: Some("opaque:first".into()),
			requests: [("one".into(), form.clone())].into(),
		})
		.unwrap();
		assert_eq!(
			call.begin_wait("one", now, 300, limits).unwrap(),
			now + chrono::Duration::seconds(60)
		);
		call.answer(
			"one",
			json!({"action":"decline"}),
			now + chrono::Duration::seconds(45),
		)
		.unwrap();
		call.continue_call(limits).unwrap();
		call.accept(RequiredInput {
			request_state: Some("opaque:second".into()),
			requests: [("two".into(), form)].into(),
		})
		.unwrap();
		assert_eq!(
			call.begin_wait("two", now + chrono::Duration::seconds(45), 300, limits)
				.unwrap(),
			now + chrono::Duration::seconds(60)
		);
		assert!(call.begin_wait("overlapping", now, 300, limits).is_err());
		call.answer(
			"two",
			json!({"action":"cancel"}),
			now + chrono::Duration::seconds(60),
		)
		.unwrap();
		call.continue_call(limits).unwrap();
		call.accept(RequiredInput {
			request_state: Some("opaque:no-input".into()),
			requests: BTreeMap::new(),
		})
		.unwrap();
		assert_eq!(
			McpFailure::of(&call.continue_call(limits).unwrap_err()),
			Some(McpFailure::ContinuationLimit)
		);
		assert_eq!(call.waited_millis, 60_000);
	}

	#[test]
	fn a_sampling_request_sends_only_server_messages_and_the_capped_output_without_cache_or_tools()
	{
		let sample = SamplingRequest::parse(&json!({"messages":[{"role":"user","content":{"type":"text","text":"server question"}},{"role":"assistant","content":{"type":"text","text":"prior server answer"}}],"systemPrompt":"server instructions","includeContext":"allServers","modelPreferences":{"hints":[{"name":"different-model"}]},"maxTokens":99999}), 32).unwrap();
		let request = crate::provider::ModelRequest {
			instructions: sample.system_prompt,
			context: crate::provider::ModelContext::Sampling(crate::provider::SamplingContext {
				sampling_messages: sample.messages,
			}),
			max_output_tokens: Some(sample.max_tokens),
			..Default::default()
		};
		assert_eq!(request.max_output_tokens, Some(32));
		assert_eq!(
			request.input_body(),
			json!({"messages":[{"role":"system","content":"server instructions"},{"role":"user","content":"server question"},{"role":"assistant","content":"prior server answer"}]})
		);
		assert!(request.cache_identity().is_none());
		assert!(request.projection_bytes() > 32);
	}

	#[test]
	fn elicitation_rejects_url_mode_nested_values_and_schema_references_before_loading_a_form() {
		for params in [
			json!({"mode":"url","message":"authenticate","url":"https://example.com"}),
			json!({"message":"nested","requestedSchema":{"type":"object","properties":{"nested":{"type":"object","properties":{}}}}}),
			json!({"message":"reference","requestedSchema":{"type":"object","properties":{},"$ref":"http://127.0.0.1/schema"}}),
			json!({"message":"reference","requestedSchema":{"type":"object","properties":{"name":{"type":"string","$dynamicRef":"http://127.0.0.1/schema"}}}}),
			json!({"message":"reference","requestedSchema":{"type":"object","properties":{},"additionalProperties":{"$ref":"http://127.0.0.1/schema"}}}),
			json!({"message":"invalid label","requestedSchema":{"type":"object","properties":{"name":{"type":"string","title":{}}}}}),
			json!({"message":"invalid enum","requestedSchema":{"type":"object","properties":{"name":{"type":"string","enum":{}}}}}),
		] {
			assert!(ElicitationRequest::parse(&params).is_err(), "{params}");
		}
	}

	fn form(properties: Value) -> Value {
		json!({"message": "Choose", "requestedSchema": {"type": "object", "properties": properties}})
	}

	fn failure<T: std::fmt::Debug>(result: Result<T>) -> Option<McpFailure> {
		McpFailure::of(&result.unwrap_err())
	}

	#[test]
	fn required_input_needs_a_question_or_a_state_and_a_known_method() {
		let ask = |id: &str, method: &str, params: Value| RequiredInput {
			request_state: None,
			requests: [(
				id.to_owned(),
				InputRequest {
					method: method.into(),
					params,
				},
			)]
			.into(),
		};
		let text = json!({"role": "user", "content": {"type": "text", "text": "hi"}});
		ask(
			"one",
			"sampling/createMessage",
			json!({"messages": [text], "maxTokens": 5}),
		)
		.validate()
		.unwrap();
		for invalid in [
			RequiredInput::default(),
			ask("", "elicitation/create", form(json!({}))),
			ask("a\nb", "elicitation/create", form(json!({}))),
			RequiredInput {
				request_state: Some("x".repeat(MAX_INTERACTION_BYTES)),
				requests: BTreeMap::new(),
			},
			RequiredInput {
				request_state: None,
				requests: (0..=MAX_INPUTS)
					.map(|n| {
						let method = "elicitation/create".into();
						(
							n.to_string(),
							InputRequest {
								method,
								params: form(json!({})),
							},
						)
					})
					.collect(),
			},
		] {
			assert_eq!(failure(invalid.validate()), Some(McpFailure::InputInvalid));
		}
		assert_eq!(
			failure(ask("one", "roots/list", json!({})).validate()),
			Some(McpFailure::InputUnsupported)
		);
	}

	#[test]
	fn an_answer_counts_once_and_only_for_the_input_that_waits() {
		let limits = InteractionLimits::default();
		assert_eq!(limits.human_wait_seconds, 604_800);
		let now = DateTime::<Utc>::UNIX_EPOCH;
		let request = InputRequest {
			method: "elicitation/create".into(),
			params: form(json!({})),
		};
		let mut call = CallCheckpoint::new("call".into());
		assert!(call.next_input().is_none());
		assert_eq!(
			failure(call.answer("one", json!({}), now)),
			Some(McpFailure::InputStale)
		);
		call.accept(RequiredInput {
			request_state: None,
			requests: [("one".into(), request.clone()), ("two".into(), request)].into(),
		})
		.unwrap();
		assert_eq!(call.next_input().unwrap().0, "one");
		let deadline = call.begin_wait("one", now, 5, limits).unwrap();
		// The same wait keeps its first deadline.
		let later = now + chrono::Duration::seconds(3);
		assert_eq!(call.begin_wait("one", later, 60, limits).unwrap(), deadline);
		assert_eq!(
			failure(call.answer("two", json!({}), later)),
			Some(McpFailure::InputOverlap)
		);
		assert_eq!(
			failure(call.continue_call(limits)),
			Some(McpFailure::InputIncomplete)
		);
		call.answer("one", json!({}), later).unwrap();
		assert_eq!(call.waited_millis, 3_000);
		assert_eq!(
			failure(call.answer("one", json!({}), later)),
			Some(McpFailure::InputStale)
		);
		assert_eq!(call.next_input().unwrap().0, "two");
	}

	#[test]
	fn a_sampling_request_may_not_bring_tools_other_media_or_an_empty_limit() {
		let text = json!({"role": "user", "content": [
			{"type": "text", "text": "a"}, {"type": "text", "text": "b"}
		]});
		let valid = json!({"messages": [text], "maxTokens": 9});
		let parsed = SamplingRequest::parse(&valid, 100).unwrap();
		assert_eq!(
			(parsed.messages[0].text.as_str(), parsed.max_tokens),
			("ab", 9)
		);
		assert_eq!(
			failure(SamplingRequest::parse(&valid, 0)),
			Some(McpFailure::SamplingInvalid)
		);
		let message = |role: &str, content: Value| json!([{"role": role, "content": content}]);
		for (field, value) in [
			("messages", json!([])),
			(
				"messages",
				message("system", json!({"type": "text", "text": "a"})),
			),
			(
				"messages",
				message("user", json!({"type": "image", "data": "AAEC"})),
			),
			("messages", message("user", json!({"type": "text"}))),
			(
				"messages",
				message("user", json!({"type": "text", "text": "a\u{0}"})),
			),
			("tools", json!([])),
			("toolChoice", json!("auto")),
			("maxTokens", json!(0)),
			("systemPrompt", json!(5)),
			("systemPrompt", json!("a\u{0}")),
		] {
			let mut params = valid.clone();
			params[field] = value;
			assert_eq!(
				failure(SamplingRequest::parse(&params, 100)),
				Some(McpFailure::SamplingInvalid),
				"{params}"
			);
		}
	}

	#[test]
	fn a_form_takes_flat_typed_fields_only() {
		ElicitationRequest::parse(&form(json!({
			"name": {"type": "string", "title": "Name", "enum": ["a", "b"], "default": "a"},
			"count": {"type": "integer", "const": 3, "minimum": 1},
			"ratio": {"type": "number", "default": 0.5},
			"agree": {"type": "boolean", "default": true}
		})))
		.unwrap();
		let schema = |key: &str, value: Value| {
			let mut params = form(json!({"name": {"type": "string"}}));
			params["requestedSchema"][key] = value;
			params
		};
		for params in [
			json!({"requestedSchema": {"type": "object", "properties": {}}}),
			json!({"message": "No schema"}),
			schema("type", json!("array")),
			schema("properties", json!([])),
			schema("title", json!(5)),
			schema("required", json!(["other"])),
			schema("required", json!("name")),
			form(json!({"a": "string"})),
			form(json!({"a": {"type": "integer", "default": 1.5}})),
			form(json!({"a": {"type": "boolean", "const": "yes"}})),
			form(json!({"a": {"type": "number", "enum": []}})),
			form(json!({"a": {"type": "null", "default": 1}})),
			form(
				(0..33)
					.map(|n| (n.to_string(), json!({"type": "string"})))
					.collect::<serde_json::Map<_, _>>()
					.into(),
			),
		] {
			assert_eq!(
				failure(ElicitationRequest::parse(&params)),
				Some(McpFailure::ElicitationInvalid),
				"{params}"
			);
		}
		ElicitationRequest::parse(&schema("required", json!(["name"]))).unwrap();
	}

	#[test]
	fn an_accepted_form_returns_only_fields_that_were_asked_for() {
		let asked = ElicitationRequest::parse(&form(json!({"name": {"type": "string"}}))).unwrap();
		let accept = json!({"action": "accept", "content": {"name": "a"}});
		assert_eq!(asked.response(&accept).unwrap(), accept);
		assert_eq!(
			asked.response(&json!({})).unwrap(),
			json!({"action": "decline"})
		);
		assert_eq!(
			asked
				.response(&json!({"action": "cancel", "content": {"name": "a"}}))
				.unwrap(),
			json!({"action": "cancel"})
		);
		for answer in [
			json!({"action": "submit"}),
			json!({"action": "accept"}),
			json!({"action": "accept", "content": "a"}),
			json!({"action": "accept", "content": {"other": 1}}),
		] {
			assert_eq!(
				failure(asked.response(&answer)),
				Some(McpFailure::ElicitationAnswerInvalid),
				"{answer}"
			);
		}
	}
}
