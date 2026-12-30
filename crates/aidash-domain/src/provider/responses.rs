//! Pure Responses input serialization shared by transport and request budgets.
//!
//! This contains only model-visible input: adapters add model selection,
//! transport controls and the Tenant Cache Salt. The Native IR keeps complete
//! observable turns, and each turn's recorded reasoning items are replayed
//! unchanged before its output (#942, amending ADR 0083).
use super::{ContentPart, ModelRequest, cache};
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// Every Aidash tool belongs to this Responses namespace.
pub const TOOL_NAMESPACE: &str = "aidash";

/// The Responses spelling of an explicit cache breakpoint. OpenRouter does not
/// read `cache_control` on a block inside `input`; it takes this marker on an
/// `input_text` part and converts it for providers that use `cache_control`.
/// Without a `ttl` it is the same five-minute default as Chat (ADR 0019).
pub const CACHE_BREAKPOINT_KEY: &str = "prompt_cache_breakpoint";

/// The value of [`CACHE_BREAKPOINT_KEY`] for the five-minute default TTL.
pub fn cache_breakpoint() -> Value {
	cache_breakpoint_for(None)
}

/// The value of [`CACHE_BREAKPOINT_KEY`] with optional explicit TTL (ADR 0267).
pub fn cache_breakpoint_for(ttl: Option<cache::ResolvedCacheTtl>) -> Value {
	match ttl {
		Some(cache::ResolvedCacheTtl::OneHour) => json!({"mode":"explicit","ttl":"1h"}),
		None | Some(cache::ResolvedCacheTtl::FiveMinutes) => json!({"mode":"explicit"}),
	}
}

/// One text part, marked when it ends a cached prefix.
pub fn input_text(text: Value, breakpoint: bool) -> Value {
	input_text_with_ttl(text, breakpoint, None)
}

/// One text part, marked with an optional explicit TTL when it ends a cached
/// prefix (ADR 0267).
pub fn input_text_with_ttl(
	text: Value,
	breakpoint: bool,
	ttl: Option<cache::ResolvedCacheTtl>,
) -> Value {
	let mut part = json!({"type":"input_text","text":text});
	if breakpoint {
		part[CACHE_BREAKPOINT_KEY] = cache_breakpoint_for(ttl);
	}
	part
}

/// Whether an encoded Responses body carries an explicit cache breakpoint.
pub fn has_breakpoints(body: &Value) -> bool {
	body["input"]
		.as_array()
		.into_iter()
		.flatten()
		.flat_map(|item| [&item["content"], &item["output"]])
		.filter_map(Value::as_array)
		.flatten()
		.any(|part| part.get(CACHE_BREAKPOINT_KEY).is_some())
}

/// Whether any Responses `prompt_cache_breakpoint` in `body` declares the
/// extended one-hour TTL (`"1h"`) (ADR 0267).
pub fn has_extended_cache_ttl(body: &Value) -> bool {
	body["input"]
		.as_array()
		.into_iter()
		.flatten()
		.flat_map(|item| [&item["content"], &item["output"]])
		.filter_map(Value::as_array)
		.flatten()
		.any(|part| {
			part.get(CACHE_BREAKPOINT_KEY)
				.and_then(|marker| marker.get("ttl"))
				.and_then(Value::as_str)
				== Some("1h")
		})
}

/// How a Responses transport frames the same projected conversation.
#[derive(Clone, Copy)]
struct Framing {
	/// Tools and calls carry the Aidash namespace (the plan route).
	namespaced: bool,
	/// Replay the recorded Provider tool items (OpenRouter).
	replay_activity: bool,
	/// Tool media stay in the tool result (the plan route).
	inline_tool_media: bool,
	/// Mark the end of the Stable Prefix (OpenRouter only).
	breakpoints: bool,
}

/// The serialized input with this request's actual encoded media. Transports
/// use this entry point; budgets use [`input_body`] with media placeholders.
pub fn encoded_input_body(request: &ModelRequest) -> Result<Value> {
	input_body(
		request,
		request.content_parts.iter().map(ContentPart::openrouter),
	)
}

/// The serialized input with this request's actual encoded media for
/// OpenRouter's Responses API, whose tools are flat and calls are unqualified.
pub fn encoded_openrouter_input_body(request: &ModelRequest) -> Result<Value> {
	openrouter_input_body(
		request,
		request.content_parts.iter().map(ContentPart::openrouter),
	)
}

/// Serialize the projected messages and the supplied media framing in order.
/// Runtime callers supply encoded media, while budgets supply empty payload
/// frames and reserve their provider-side media allowance separately.
pub fn input_body(request: &ModelRequest, parts: impl Iterator<Item = Value>) -> Result<Value> {
	build(
		request,
		parts,
		Framing {
			namespaced: true,
			replay_activity: false,
			inline_tool_media: true,
			breakpoints: false,
		},
	)
}

/// Reserve the larger media framing. The estimate includes namespaced tools,
/// provider activity and breakpoint framing, whatever the request's cache
/// settings, so it can cover either Responses transport.
pub(crate) fn projection_input_body(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value> + Clone,
) -> Result<Value> {
	let framing = Framing {
		namespaced: true,
		replay_activity: true,
		inline_tool_media: false,
		breakpoints: true,
	};
	let mut body = build(request, parts.clone(), framing)?;
	if !request.media_anchors.is_empty() {
		let inline = build(
			request,
			parts,
			Framing {
				inline_tool_media: true,
				..framing
			},
		)?;
		if inline.to_string().len() > body.to_string().len() {
			body = inline;
		}
	}
	if request.context.caches() {
		body["instructions"] = json!([input_text_with_ttl(
			body["instructions"].take(),
			true,
			request.cache_ttl
		)]);
	}
	Ok(body)
}

/// OpenRouter's Responses API accepts flat function tools and carries no
/// namespace field on calls. Tool media follow the tool results in a user message.
/// A request with cache breakpoints marks the end of its Stable Prefix here;
/// the adapter marks the instructions, which it sends as the first item.
pub fn openrouter_input_body(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value>,
) -> Result<Value> {
	build(
		request,
		parts,
		Framing {
			namespaced: false,
			replay_activity: true,
			inline_tool_media: false,
			breakpoints: request.cache_breakpoints,
		},
	)
}

fn build(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value>,
	framing: Framing,
) -> Result<Value> {
	let Framing {
		namespaced,
		replay_activity,
		inline_tool_media,
		..
	} = framing;
	let breakpoints = framing.breakpoints && request.context.caches();
	// Breakpoint positions follow the Chat rule; only their spelling differs.
	let chat = request.body(parts, breakpoints, inline_tool_media);
	let messages = chat["messages"]
		.as_array()
		.ok_or_else(|| Error::Invalid("model request has no messages".into()))?;
	let mut input = Vec::new();
	// An in-history Run sends its head tools as the first `additional_tools`
	// item, so the top-level `tools` stays empty and the Request Head never
	// changes (ADR 0188). The adapter puts the instructions item before it.
	if request.in_history_exposure && !request.tools.is_empty() {
		input.push(additional_tools(&request.tools, namespaced));
	}
	for message in messages.iter().skip(1) {
		if request.in_history_exposure
			&& let Some(entry) = exposure_entry(message)?
		{
			if !entry.tools.is_empty() {
				input.push(additional_tools(&entry.tools, namespaced));
			}
			let marked = message["content"][0].get("cache_control").is_some();
			let notices = entry.notice_text();
			if !notices.is_empty() {
				input.push(
					json!({"role":"developer","content":[input_text_with_ttl(json!(notices), marked, request.cache_ttl)]}),
				);
			} else if marked {
				mark_last_text(&mut input, request.cache_ttl);
			}
			continue;
		}
		if replay_activity {
			for item in message["_provider_activity"]
				.as_array()
				.into_iter()
				.flatten()
			{
				if item["type"]
					.as_str()
					.is_some_and(crate::tool::provider_tools::replayable)
				{
					input.push(item.clone());
				}
			}
		}
		match message["role"].as_str() {
			Some(role @ ("user" | "assistant")) => {
				// Recorded reasoning items precede the output of their turn,
				// in the order the provider returned them.
				input.extend(
					message[super::reasoning::RESPONSES_ITEMS_KEY]
						.as_array()
						.into_iter()
						.flatten()
						.cloned(),
				);
				// A call-only assistant turn has no text message. Each call is
				// still an independent input item, followed by its result.
				if !message["content"].is_null() {
					input.push(
						json!({"role":role,"content":content(&message["content"], request.cache_ttl)?}),
					);
				}
				for call in message["tool_calls"].as_array().into_iter().flatten() {
					let mut item = json!({
						"type":"function_call",
						"call_id":call["id"],
						"name":call["function"]["name"],
						"arguments":call["function"]["arguments"],
					});
					if namespaced {
						item["namespace"] = json!(TOOL_NAMESPACE);
					}
					input.push(item);
				}
			}
			Some("tool") => {
				// A marker needs a content array. Every result of a marked
				// request uses one, so moving the marker to a later step
				// never changes the shape of an earlier result.
				let output = match &message["content"] {
					parts @ Value::Array(_) => json!(content(parts, request.cache_ttl)?),
					text if breakpoints => json!([input_text(text.clone(), false)]),
					text => text.clone(),
				};
				input.push(json!({
				"type":"function_call_output",
				"call_id":message["tool_call_id"],
				"output":output,
				}));
			}
			_ => return Err(Error::Invalid("unsupported Responses message role".into())),
		}
	}
	let mut body = json!({"instructions":request.instructions,"input":input});
	if !request.tools.is_empty() && !request.in_history_exposure {
		body["tools"] = tool_list(&request.tools, namespaced);
	}
	if request.tool_choice_none && (!request.tools.is_empty()) {
		body["tool_choice"] = json!("none");
	}
	crate::tool::provider_tools::append(&mut body, &request.provider_tools);
	if let Some(format) = &request.response_format {
		body["text"] = json!({"format":text_format(format)?});
	}
	Ok(body)
}

pub(crate) fn tool_list_value(specs: &[super::ToolSpec], namespaced: bool) -> Value {
	tool_list(specs, namespaced)
}

pub(crate) fn additional_tools_value(specs: &[super::ToolSpec], namespaced: bool) -> Value {
	additional_tools(specs, namespaced)
}

pub(crate) fn text_format_value(format: &Value) -> Result<Value> {
	text_format(format)
}

/// Function tools in the Responses shape, in the Aidash namespace for the
/// plan route and flat for OpenRouter.
fn tool_list(specs: &[super::ToolSpec], namespaced: bool) -> Value {
	let tools = specs.iter().map(|tool| {
		let mut definition = json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters});
		if !namespaced {
			return definition;
		}
		if has_omit_only_argument(&tool.parameters) {
			definition["strict"] = json!(false);
			return definition;
		}
		let nullable = match tool.name.as_str() {
			"goal_propose" => "saved_topology",
			"work_handoff" => "question",
			_ => return definition,
		};
		if tool.parameters["properties"].get(nullable).is_some()
			&& let Some(required) = definition["parameters"]["required"].as_array_mut()
		{
			required.push(json!(nullable));
			definition["strict"] = json!(true);
		}
		definition
	}).collect::<Vec<_>>();
	if namespaced {
		json!([{
			"type":"namespace",
			"name":TOOL_NAMESPACE,
			"description":"Tools of this Aidash agent.",
			"tools":tools,
		}])
	} else {
		json!(tools)
	}
}

/// Whether the schema has an argument that a call may leave out but not send as
/// null.
///
/// The Responses API makes a definition without `strict` strict where it can, and
/// a strict call carries every property. The model then has to invent a value for
/// such an argument (#2702).
fn has_omit_only_argument(schema: &Value) -> bool {
	let required = schema["required"].as_array();
	let own = schema["properties"].as_object().is_some_and(|properties| {
		properties.iter().any(|(name, property)| {
			!accepts_null(property)
				&& !required.is_some_and(|names| names.iter().any(|required| required == name))
		})
	});
	let named = ["properties", "$defs", "definitions"]
		.into_iter()
		.filter_map(|key| schema[key].as_object())
		.flat_map(Map::values);
	let listed = ["anyOf", "oneOf", "allOf"]
		.into_iter()
		.filter_map(|key| schema[key].as_array())
		.flatten();
	let single = ["items", "additionalProperties"]
		.into_iter()
		.filter_map(|key| schema.get(key));
	own || named
		.chain(listed)
		.chain(single)
		.any(has_omit_only_argument)
}

fn accepts_null(schema: &Value) -> bool {
	schema["type"] == "null"
		|| schema["type"]
			.as_array()
			.is_some_and(|types| types.iter().any(|name| name == "null"))
		|| schema["anyOf"]
			.as_array()
			.is_some_and(|branches| branches.iter().any(accepts_null))
}

/// An `additional_tools` input item, the shape pi-ai's
/// `openai-codex-responses` sends. A later item adds or redefines tools and
/// removes none.
fn additional_tools(specs: &[super::ToolSpec], namespaced: bool) -> Value {
	json!({"type":"additional_tools","tools":tool_list(specs, namespaced)})
}

/// The Exposure Entry a rendered chat message carries, if it is one.
fn exposure_entry(message: &Value) -> Result<Option<crate::exposure::ExposureEntry>> {
	message
		.get(crate::projection::native::EXPOSURE_KEY)
		.map(|entry| {
			serde_json::from_value(entry.clone())
				.map_err(|error| Error::Invalid(format!("invalid Exposure Entry: {error}")))
		})
		.transpose()
}

/// Move a breakpoint to the last text already in `input`: an Exposure Entry
/// that only adds tools has no text of its own to mark.
fn mark_last_text(input: &mut [Value], ttl: Option<cache::ResolvedCacheTtl>) {
	for item in input.iter_mut().rev() {
		let field = if item["type"] == "function_call_output" {
			"output"
		} else {
			"content"
		};
		if let Some(part) = item
			.get_mut(field)
			.and_then(Value::as_array_mut)
			.into_iter()
			.flatten()
			.rev()
			.find(|part| part["type"] == "input_text")
		{
			part[CACHE_BREAKPOINT_KEY] = cache_breakpoint_for(ttl);
			return;
		}
	}
}

fn content(value: &Value, ttl: Option<cache::ResolvedCacheTtl>) -> Result<Vec<Value>> {
	match value {
		Value::String(text) => Ok(vec![input_text(json!(text), false)]),
		Value::Array(parts) => parts
			.iter()
			.map(|part| match part["type"].as_str() {
				Some("text") => Ok(input_text_with_ttl(
					part["text"].clone(),
					part.get("cache_control").is_some(),
					ttl,
				)),
				// Both APIs take the same nested audio part. The plan route
				// accepts no audio; its adapter refuses the request.
				Some("input_audio") => Ok(part.clone()),
				Some("image_url") => {
					Ok(json!({"type":"input_image","image_url":part["image_url"]["url"]}))
				}
				_ => Err(Error::Invalid("unsupported Responses input".into())),
			})
			.collect(),
		_ => Err(Error::Invalid(
			"unsupported Responses message content".into(),
		)),
	}
}

/// Chat Completions' `response_format` in the Responses `text.format` shape.
fn text_format(format: &Value) -> Result<Value> {
	match format["type"].as_str() {
		Some("json_schema") => {
			let schema = &format["json_schema"];
			let mut value = Map::new();
			value.insert("type".into(), json!("json_schema"));
			for key in ["name", "schema", "strict", "description"] {
				if let Some(field) = schema.get(key) {
					value.insert(key.into(), field.clone());
				}
			}
			Ok(Value::Object(value))
		}
		Some("json_object") => Ok(json!({"type":"json_object"})),
		Some("text") => Ok(json!({"type":"text"})),
		_ => Err(Error::Invalid("unsupported response format".into())),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::projection::native::{NativeContext, NativeMessage};
	use crate::provider::{ModelRequest, ToolCall, ToolSpec};

	fn request() -> ModelRequest {
		ModelRequest {
			instructions: "Answer".into(),
			tools: vec![ToolSpec {
				name: "search".into(),
				description: "Search".into(),
				parameters: json!({"type":"object"}),
			}],
			context: crate::provider::ModelContext::Native(NativeContext {
				revision: Default::default(),
				run_message_summary: None,
				standalone: false,
				attachments: vec![],
				history: vec![NativeMessage::Assistant {
					text: Some("Looking".into()),
					tool_calls: vec![ToolCall {
						id: "call-1".into(),
						name: "search".into(),
						arguments: json!({"q":"x"}),
					}],
					reasoning: None,
				}],
				volatile: String::new(),
				harness: None,
			}),
			..Default::default()
		}
	}

	#[test]
	fn plan_input_keeps_the_aidash_tool_namespace() {
		let body = input_body(&request(), std::iter::empty()).unwrap();
		assert_eq!(body["tools"][0]["type"], "namespace");
		assert_eq!(body["tools"][0]["name"], TOOL_NAMESPACE);
		assert_eq!(body["input"][1]["namespace"], TOOL_NAMESPACE);
	}

	#[test]
	fn plan_tool_parameters_distinguish_nullable_options_from_legacy_options() {
		let mut request = request();
		let optional = json!({"anyOf":[{"type":"object"},{"type":"null"}]});
		request.tools.extend([
			ToolSpec {
				name: "work_handoff".into(),
				description: "Hand work to the Entry Point".into(),
				parameters: json!({
					"type":"object",
					"required":["instruction"],
					"properties":{"instruction":{"type":"string"},"question":optional},
					"additionalProperties":false
				}),
			},
			ToolSpec {
				name: "goal_propose".into(),
				description: "Propose a Goal".into(),
				parameters: json!({
					"type":"object",
					"required":["goal"],
					"properties":{"goal":{"type":"string"},"playbooks":{"type":"array"}},
					"additionalProperties":false
				}),
			},
		]);
		let body = input_body(&request, std::iter::empty()).unwrap();
		let tools = body["tools"][0]["tools"].as_array().unwrap();
		assert!(tools[0].get("strict").is_none());
		assert_eq!(tools[1]["strict"], true);
		assert_eq!(
			tools[1]["parameters"]["required"],
			json!(["instruction", "question"])
		);
		assert_eq!(tools[1]["parameters"]["properties"]["question"], optional);
		assert_eq!(tools[2]["strict"], false);
		assert_eq!(tools[2]["parameters"], request.tools[2].parameters);
	}

	#[rstest::rstest]
	#[case::plain(json!({"type":"string"}), Some(false))]
	#[case::inside_a_nullable_list(
		json!({"type":["array","null"],"items":{"type":"object","properties":{"unit":{"type":"string"}}}}),
		Some(false)
	)]
	#[case::inside_a_nullable_branch(
		json!({"anyOf":[{"type":"object","properties":{"unit":{"type":"string"}}},{"type":"null"}]}),
		Some(false)
	)]
	#[case::null_type(json!({"type":["string","null"]}), None)]
	#[case::null_branch(json!({"anyOf":[{"type":"string"},{"type":"null"}]}), None)]
	fn plan_tools_let_a_call_leave_out_an_argument_that_cannot_be_null(
		#[case] digest: Value,
		#[case] strict: Option<bool>,
	) {
		let parameters = json!({
			"type":"object",
			"required":["alias"],
			"properties":{"alias":{"type":"string"},"digest":digest},
			"additionalProperties":false
		});
		let request = ModelRequest {
			tools: vec![ToolSpec {
				name: "capability_load".into(),
				description: "Load a capability".into(),
				parameters: parameters.clone(),
			}],
			..Default::default()
		};
		let plan = input_body(&request, std::iter::empty()).unwrap();
		let tool = &plan["tools"][0]["tools"][0];
		assert_eq!(tool.get("strict").and_then(Value::as_bool), strict);
		assert_eq!(tool["parameters"], parameters);
		let flat = openrouter_input_body(&request, std::iter::empty()).unwrap();
		assert!(flat["tools"][0].get("strict").is_none());
	}

	#[test]
	fn openrouter_input_uses_flat_function_tools_and_calls() {
		let body = openrouter_input_body(&request(), std::iter::empty()).unwrap();
		assert_eq!(body["tools"][0]["type"], "function");
		assert_eq!(body["tools"][0]["name"], "search");
		assert!(body["tools"][0].get("tools").is_none());
		assert!(body["input"][1].get("namespace").is_none());
		assert_eq!(body["input"][1]["type"], "function_call");
	}

	#[test]
	fn cache_breakpoint_for_omits_ttl_on_5m_and_emits_1h_when_active() {
		assert_eq!(cache_breakpoint_for(None), json!({"mode":"explicit"}));
		assert_eq!(
			cache_breakpoint_for(Some(cache::ResolvedCacheTtl::FiveMinutes)),
			json!({"mode":"explicit"})
		);
		assert_eq!(
			cache_breakpoint_for(Some(cache::ResolvedCacheTtl::OneHour)),
			json!({"mode":"explicit","ttl":"1h"})
		);
	}
}
