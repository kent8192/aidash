//! Google's Gemini API, in its `generateContent` form.
//! <https://ai.google.dev/api/generate-content>
use super::{
	broken,
	events::Assemble,
	turn::{self, Part},
};
use crate::{Error, Result, inference::offer_text};
use aidash_application::ports::InferenceProgressSink;
use aidash_domain::{
	context::recovery::Failure,
	model::{ModelConfig, ReasoningEffort},
	provider::{
		ModelResponse, ToolCall,
		progress::{InferenceProgress, MAX_PROGRESS_ITEM_BYTES},
		usage::{ProviderIdentity, ReportedUsage},
	},
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// Google refuses a step of the current turn whose first call lacks the
/// signature it came with. This value stands in for one that Aidash may no
/// longer send.
const NO_SIGNATURE: &str = "skip_thought_signature_validator";
/// Starts the ids of calls that Google gave none.
const OWN_ID: &str = "aidash-call-";

pub(super) fn url(endpoint: &str, model: &str) -> Result<reqwest::Url> {
	let mut url = reqwest::Url::parse(endpoint)
		.map_err(|_| Error::Invalid("invalid model endpoint URL".into()))?;
	aidash_domain::provider_credentials::validate_model_id(model)?;
	url.path_segments_mut()
		.map_err(|()| Error::Invalid("invalid model endpoint URL".into()))?
		.pop_if_empty()
		.push("models")
		.push(&format!("{model}:streamGenerateContent"));
	url.set_query(Some("alt=sse"));
	Ok(url)
}

/// The request in the shape of the Gemini API.
pub(super) fn body(config: &ModelConfig, chat: &Value, output_tokens: u32) -> Result<Value> {
	let mut body = json!({});
	let mut contents: Vec<Value> = Vec::new();
	let mut names: BTreeMap<String, String> = BTreeMap::new();
	// The results of one turn go back in one content.
	let mut answering = false;
	for message in chat["messages"].as_array().into_iter().flatten() {
		let role = message["role"].as_str().unwrap_or_default();
		if role == "tool" {
			let id = message["tool_call_id"].as_str().unwrap_or_default();
			let mut response = json!({
				"name": names.get(id),
				"response": {"result": texts(&message["content"])?.join("\n")},
			});
			identify(&mut response, id);
			let part = json!({"functionResponse": response});
			if answering
				&& let Some(parts) = contents
					.last_mut()
					.and_then(|last| last["parts"].as_array_mut())
			{
				parts.push(part);
			} else {
				contents.push(json!({"role": "user", "parts": [part]}));
			}
			answering = true;
			continue;
		}
		answering = false;
		let (role, parts) = match role {
			"system" => {
				let parts = plain(&message["content"])?;
				if !parts.is_empty() {
					body["systemInstruction"] = json!({"parts": parts});
				}
				continue;
			}
			"user" => ("user", plain(&message["content"])?),
			"assistant" => ("model", said(message, &mut names)),
			_ => return Err(Error::Invalid("unsupported message role".into())),
		};
		if !parts.is_empty() {
			contents.push(json!({"role": role, "parts": parts}));
		}
	}
	body["contents"] = json!(contents);
	if let Some(tools) = chat["tools"].as_array().filter(|tools| !tools.is_empty()) {
		let declarations: Vec<Value> = tools
			.iter()
			.map(|tool| {
				json!({
					"name": tool["function"]["name"],
					"description": tool["function"]["description"],
					"parametersJsonSchema": tool["function"]["parameters"],
				})
			})
			.collect();
		body["tools"] = json!([{"functionDeclarations": declarations}]);
		if chat["tool_choice"] == "none" {
			body["toolConfig"] = json!({"functionCallingConfig": {"mode": "NONE"}});
		}
	}
	let mut generation = Map::new();
	generation.insert("maxOutputTokens".into(), json!(output_tokens));
	if let Some(schema) = chat.pointer("/response_format/json_schema/schema") {
		generation.insert("responseMimeType".into(), json!("application/json"));
		generation.insert("responseJsonSchema".into(), schema.clone());
	}
	if let Some(effort) = config.reasoning_effort {
		generation.insert(
			"thinkingConfig".into(),
			json!({"thinkingLevel": level(effort)}),
		);
	}
	body["generationConfig"] = Value::Object(generation);
	Ok(body)
}

/// The current models take no level below `LOW` and none above `XHIGH`.
fn level(effort: ReasoningEffort) -> &'static str {
	match effort {
		ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "LOW",
		ReasoningEffort::Medium => "MEDIUM",
		ReasoningEffort::High => "HIGH",
		ReasoningEffort::Xhigh | ReasoningEffort::Max => "XHIGH",
	}
}

fn texts(content: &Value) -> Result<Vec<&str>> {
	match content {
		Value::Null => Ok(Vec::new()),
		Value::String(text) => Ok(vec![text]),
		Value::Array(parts) => parts
			.iter()
			.map(|part| {
				part["text"]
					.as_str()
					.ok_or_else(|| Error::Invalid("unsupported message content".into()))
			})
			.collect(),
		_ => Err(Error::Invalid("unsupported message content".into())),
	}
}

fn plain(content: &Value) -> Result<Vec<Value>> {
	Ok(texts(content)?
		.into_iter()
		.filter(|text| !text.is_empty())
		.map(|text| json!({"text": text}))
		.collect())
}

/// Google matches a result to its call by the id that Google gave.
fn identify(part: &mut Value, id: &str) {
	if !id.starts_with(OWN_ID) {
		part["id"] = json!(id);
	}
}

fn said(message: &Value, names: &mut BTreeMap<String, String>) -> Vec<Value> {
	let mut first = true;
	turn::parts(message)
		.into_iter()
		.filter_map(|part| {
			let (mut part, signature) = match part {
				Part::Opaque(_) => return None,
				Part::Text(text, signature) => (json!({"text": text}), signature),
				Part::Call(call, signature) => {
					names.insert(call.id.clone(), call.name.clone());
					let mut function = json!({"name": call.name, "args": call.arguments});
					identify(&mut function, &call.id);
					let signature = signature
						.or_else(|| std::mem::take(&mut first).then(|| NO_SIGNATURE.to_owned()));
					first = false;
					(json!({"functionCall": function}), signature)
				}
			};
			if let Some(signature) = signature {
				part["thoughtSignature"] = json!(signature);
			}
			Some(part)
		})
		.collect()
}

/// Assembles the content of a stream.
pub(super) struct Reply<'a> {
	progress: &'a dyn InferenceProgressSink,
	limit: usize,
	held: usize,
	parts: Vec<Part>,
	usage: Value,
	model: Option<String>,
	id: Option<String>,
	finish: Option<String>,
	blocked: bool,
}

impl<'a> Reply<'a> {
	pub(super) fn new(progress: &'a dyn InferenceProgressSink, limit: usize) -> Self {
		Self {
			progress,
			limit,
			held: 0,
			parts: Vec::new(),
			usage: Value::Null,
			model: None,
			id: None,
			finish: None,
			blocked: false,
		}
	}

	fn part(&mut self, part: &Value) -> Result<()> {
		let bytes = part.to_string().len();
		if bytes > self.limit.saturating_sub(self.held) {
			return Err(broken(format!("response exceeds {} bytes", self.limit)));
		}
		self.held += bytes;
		let signature = part["thoughtSignature"].as_str().map(str::to_owned);
		if let Some(call) = part.get("functionCall") {
			let id = call["id"].as_str().filter(|id| !id.is_empty()).map_or_else(
				|| format!("{OWN_ID}{}", uuid::Uuid::new_v4()),
				str::to_owned,
			);
			let name = call["name"].as_str().unwrap_or_default().to_owned();
			let arguments = call.get("args").map_or_else(String::new, Value::to_string);
			let display = 32 + id.len() + name.len() <= MAX_PROGRESS_ITEM_BYTES / 2;
			self.progress.offer(InferenceProgress::ToolCall {
				index: u32::try_from(self.parts.len()).unwrap_or(u32::MAX),
				id: display.then(|| id.clone()),
				name: display.then(|| name.clone()),
				argument_bytes: arguments.len() as u64,
			});
			self.parts.push(Part::Call(
				ToolCall::from_provider_text(id, name, &arguments),
				signature,
			));
			return Ok(());
		}
		// A summary of the reasoning is no part of the answer.
		let text = part["text"]
			.as_str()
			.filter(|_| part["thought"] != true)
			.unwrap_or_default();
		if text.is_empty() && signature.is_none() {
			return Ok(());
		}
		offer_text(self.progress, text);
		match self.parts.last_mut() {
			Some(Part::Text(whole, held @ None)) => {
				whole.push_str(text);
				*held = signature;
			}
			_ => self.parts.push(Part::Text(text.to_owned(), signature)),
		}
		Ok(())
	}

	fn usage(&self) -> ReportedUsage {
		let count = |key: &str| self.usage[key].as_u64();
		let thoughts = count("thoughtsTokenCount");
		ReportedUsage {
			input_tokens: count("promptTokenCount")
				.map(|prompt| prompt + count("toolUsePromptTokenCount").unwrap_or(0)),
			// Google counts the reasoning apart from the answer, and leaves out
			// an answer of no tokens.
			output_tokens: count("candidatesTokenCount")
				.or(thoughts.map(|_| 0))
				.map(|answer| answer + thoughts.unwrap_or(0)),
			cache_read_tokens: count("cachedContentTokenCount"),
			reasoning_tokens: thoughts,
			provider_identity: Some(ProviderIdentity {
				reported_model: self.model.clone(),
				provider_request_id: self.id.clone(),
				..Default::default()
			})
			.filter(|identity| *identity != ProviderIdentity::default()),
			..Default::default()
		}
	}
}

impl Assemble for Reply<'_> {
	fn event(&mut self, event: &Value) -> Result<()> {
		if let Some(error) = event.get("error") {
			let status = error["code"]
				.as_u64()
				.and_then(|code| u16::try_from(code).ok())
				.filter(|code| (400..=599).contains(code))
				.unwrap_or(500);
			return Err(crate::inference::stream_rejection(
				status,
				Some(event),
				true,
			));
		}
		if event["usageMetadata"].is_object() {
			self.usage = event["usageMetadata"].clone();
		}
		self.model = crate::inference::identity_field(event, "modelVersion").or(self.model.take());
		self.id = crate::inference::identity_field(event, "responseId").or(self.id.take());
		self.blocked |= event["promptFeedback"]["blockReason"].is_string();
		let candidate = &event["candidates"][0];
		for part in candidate["content"]["parts"]
			.as_array()
			.into_iter()
			.flatten()
		{
			self.part(part)?;
		}
		if let Some(finish) = candidate["finishReason"].as_str() {
			self.finish = Some(finish.to_owned());
		}
		Ok(())
	}

	fn finish(self) -> Result<ModelResponse> {
		let usage = self.usage();
		if self.finish.is_none() && !self.blocked {
			return Err(broken("provider stream ended before completion"));
		}
		let end = match self.finish.as_deref() {
			_ if self.blocked => Err(Some(Failure::Refused)),
			Some("STOP") => Ok(()),
			Some("MAX_TOKENS") => Err(Some(Failure::OutputTruncated)),
			Some(
				"SAFETY" | "RECITATION" | "LANGUAGE" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII",
			) => Err(Some(Failure::Refused)),
			_ => Err(None),
		};
		super::settle(self.parts, usage, end)
	}
}
