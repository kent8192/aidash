//! Pure Responses input serialization shared by transport and request budgets.
//!
//! This contains only model-visible input: adapters add model selection,
//! transport controls and the Tenant Cache Salt. The Native IR keeps complete
//! observable turns, and each turn's recorded reasoning items are replayed
//! unchanged before its output (#942, amending ADR 0083).
use super::{ContentPart, ModelRequest};
use crate::{Error, Result};
use serde_json::{Map, Value, json};

/// Every Aidash tool belongs to this Responses namespace.
pub const TOOL_NAMESPACE: &str = "aidash";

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
	build(request, parts, true, false, true)
}

/// Reserve the larger media framing. The estimate includes namespaced tools
/// and provider activity so it can cover either Responses transport.
pub(crate) fn projection_input_body(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value> + Clone,
) -> Result<Value> {
	let adjacent = build(request, parts.clone(), true, true, false)?;
	if request.media_anchors.is_empty() {
		return Ok(adjacent);
	}
	let inline = build(request, parts, true, true, true)?;
	Ok(if inline.to_string().len() > adjacent.to_string().len() {
		inline
	} else {
		adjacent
	})
}

/// OpenRouter's Responses API accepts flat function tools and carries no
/// namespace field on calls. Tool media follow the tool results in a user message.
pub fn openrouter_input_body(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value>,
) -> Result<Value> {
	build(request, parts, false, true, false)
}

fn build(
	request: &ModelRequest,
	parts: impl Iterator<Item = Value>,
	namespaced: bool,
	replay_activity: bool,
	inline_tool_media: bool,
) -> Result<Value> {
	let chat = request.body(parts, false, inline_tool_media);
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
			let notices = entry.notice_text();
			if !notices.is_empty() {
				input.push(
					json!({"role":"developer","content":[{"type":"input_text","text":notices}]}),
				);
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
					input.push(json!({"role":role,"content":content(&message["content"])?}));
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
				let output = match &message["content"] {
					parts @ Value::Array(_) => json!(content(parts)?),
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
		// A migration can omit untouched mappings and choose between
		// explicit sources and a selector. Requiring every schema field
		// would make an ordinary replacement impossible.
		if namespaced
			&& matches!(tool.name.as_str(), "topology_apply" | "topology_check")
			&& tool.parameters["properties"].get("migration").is_some()
		{
			definition["strict"] = json!(false);
			return definition;
		}
		let optional = match tool.name.as_str() {
			"goal_propose" if tool.parameters["properties"].get("playbooks").is_some() => "playbooks",
			"goal_propose" => "saved_topology",
			"task_plan_apply" | "topology_apply"
				if tool.parameters["properties"].get("departure_reasons").is_some() => "departure_reasons",
			"work_handoff" => "question",
			_ => return definition,
		};
		if namespaced {
			let nullable = tool.parameters["properties"][optional]["anyOf"]
				.as_array()
				.is_some_and(|alternatives| alternatives.iter().any(|schema| schema["type"] == "null"));
			if nullable && let Some(required) = definition["parameters"]["required"].as_array_mut() {
				required.push(json!(optional));
				definition["strict"] = json!(true);
			} else {
				// The deployed 1.0.0 schemas did not accept explicit null.
				definition["strict"] = json!(false);
			}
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

fn content(value: &Value) -> Result<Vec<Value>> {
	match value {
		Value::String(text) => Ok(vec![json!({"type":"input_text","text":text})]),
		Value::Array(parts) => parts
			.iter()
			.map(|part| match part["type"].as_str() {
				Some("text") => Ok(json!({"type":"input_text","text":part["text"]})),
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

	#[test]
	fn openrouter_input_uses_flat_function_tools_and_calls() {
		let body = openrouter_input_body(&request(), std::iter::empty()).unwrap();
		assert_eq!(body["tools"][0]["type"], "function");
		assert_eq!(body["tools"][0]["name"], "search");
		assert!(body["tools"][0].get("tools").is_none());
		assert!(body["input"][1].get("namespace").is_none());
		assert_eq!(body["input"][1]["type"], "function_call");
	}
}
