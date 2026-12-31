//! Anthropic's Messages API.
//! <https://platform.claude.com/docs/en/api/messages>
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
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const VERSION: &str = "2026-10-21";
/// Lets a request say what happens to reasoning whose conversation has changed.
const THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";

/// Whether the model decides by itself how much to think. The models before
/// that refuse the setting.
fn thinks_adaptively(model: &str) -> bool {
	!model.starts_with("claude-3")
		&& ["-4-5", "-4-1", "-4-0"]
			.iter()
			.all(|version| !model.contains(version))
		&& !["claude-opus-4-2", "claude-sonnet-4-2"]
			.iter()
			.any(|dated| model.starts_with(dated))
}

pub(super) fn headers(
	call: reqwest::RequestBuilder,
	config: &ModelConfig,
) -> reqwest::RequestBuilder {
	let call = call.header("anthropic-version", VERSION);
	if thinks_adaptively(&config.model_id) {
		call.header("anthropic-beta", THINKING_BINDING)
	} else {
		call
	}
}

/// The request in the shape of the Messages API. Cache markers stay where the
/// projection put them.
pub(super) fn body(config: &ModelConfig, chat: &Value, output_tokens: u32) -> Result<Value> {
	let mut body = json!({
		"model": config.model_id,
		"max_tokens": output_tokens,
		"stream": true,
	});
	let mut messages: Vec<Value> = Vec::new();
	// The results of one turn go back in one message.
	let mut answering = false;
	for message in chat["messages"].as_array().into_iter().flatten() {
		let role = message["role"].as_str().unwrap_or_default();
		if role == "tool" {
			let mut result = json!({
				"type": "tool_result",
				"tool_use_id": message["tool_call_id"],
			});
			let texts = texts(&message["content"])?;
			if let Some(marker) = texts.iter().find_map(|text| text.get("cache_control")) {
				result["cache_control"] = marker.clone();
			}
			let content: Vec<&str> = texts
				.iter()
				.filter_map(|text| text["text"].as_str())
				.collect();
			result["content"] = json!(content.join("\n"));
			if answering
				&& let Some(results) = messages
					.last_mut()
					.and_then(|last| last["content"].as_array_mut())
			{
				results.push(result);
			} else {
				messages.push(json!({"role": "user", "content": [result]}));
			}
			answering = true;
			continue;
		}
		answering = false;
		let blocks = match role {
			"system" => {
				let blocks = texts(&message["content"])?;
				if !blocks.is_empty() {
					body["system"] = json!(blocks);
				}
				continue;
			}
			"user" => texts(&message["content"])?,
			"assistant" => said(message)?,
			_ => return Err(Error::Invalid("unsupported message role".into())),
		};
		if !blocks.is_empty() {
			messages.push(json!({"role": role, "content": blocks}));
		}
	}
	body["messages"] = json!(messages);
	if let Some(tools) = chat["tools"].as_array().filter(|tools| !tools.is_empty()) {
		body["tools"] = tools
			.iter()
			.map(|tool| {
				json!({
					"name": tool["function"]["name"],
					"description": tool["function"]["description"],
					"input_schema": tool["function"]["parameters"],
					// Long arguments arrive as they are written, not after a silence
					// that the stall timeout would end. Aidash checks them itself.
					"eager_input_streaming": true,
				})
			})
			.collect();
		if chat["tool_choice"] == "none" {
			body["tool_choice"] = json!({"type": "none"});
		}
	}
	let mut output = serde_json::Map::new();
	if let Some(schema) = chat.pointer("/response_format/json_schema/schema") {
		output.insert(
			"format".into(),
			json!({"type": "json_schema", "schema": schema}),
		);
	}
	if thinks_adaptively(&config.model_id) {
		// A Run rewrites the state at the end of its context on every step, so
		// the reasoning of an earlier step no longer follows what it followed
		// then. Anthropic would refuse the request; this has it drop only the
		// reasoning that no longer fits.
		body["thinking"] = json!({
			"type": "adaptive",
			"block_binding": {"prefix_mismatch_behavior": "drop_block"},
		});
		if let Some(effort) = config.reasoning_effort {
			output.insert("effort".into(), json!(level(effort)));
		}
	}
	if !output.is_empty() {
		body["output_config"] = Value::Object(output);
	}
	Ok(body)
}

/// Anthropic has no level below `low`, and its current models always think.
fn level(effort: ReasoningEffort) -> &'static str {
	match effort {
		ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
		ReasoningEffort::Medium => "medium",
		ReasoningEffort::High => "high",
		ReasoningEffort::Xhigh => "xhigh",
		ReasoningEffort::Max => "max",
	}
}

/// The text blocks of a message. Anthropic refuses blank ones.
fn texts(content: &Value) -> Result<Vec<Value>> {
	let blocks = match content {
		Value::Null => Vec::new(),
		Value::String(text) => vec![json!({"type": "text", "text": text})],
		Value::Array(parts) if parts.iter().all(|part| part["type"] == "text") => parts.clone(),
		_ => return Err(Error::Invalid("unsupported message content".into())),
	};
	Ok(blocks
		.into_iter()
		.filter(|block| {
			block["text"]
				.as_str()
				.is_some_and(|text| !text.trim().is_empty())
		})
		.collect())
}

fn said(message: &Value) -> Result<Vec<Value>> {
	let mut blocks: Vec<Value> = turn::parts(message)
		.into_iter()
		.filter_map(|part| match part {
			// Another provider's record says nothing to this one.
			Part::Opaque(block) => matches!(
				block["type"].as_str(),
				Some("thinking" | "redacted_thinking")
			)
			.then_some(block),
			Part::Text(text, _) => {
				(!text.trim().is_empty()).then(|| json!({"type": "text", "text": text}))
			}
			Part::Call(call, _) => Some(json!({
				"type": "tool_use",
				"id": call.id,
				"name": call.name,
				"input": call.arguments,
			})),
		})
		.collect();
	let marker = message["content"]
		.as_array()
		.into_iter()
		.flatten()
		.find_map(|part| part.get("cache_control"));
	if let Some(marker) = marker
		&& let Some(text) = blocks
			.iter_mut()
			.rev()
			.find(|block| block["type"] == "text")
	{
		text["cache_control"] = marker.clone();
	}
	Ok(blocks)
}

enum Block {
	Text(String),
	Call {
		id: String,
		name: String,
		input: String,
	},
	Opaque(Value),
}

/// Assembles the message of a stream.
pub(super) struct Reply<'a> {
	progress: &'a dyn InferenceProgressSink,
	limit: usize,
	held: usize,
	blocks: BTreeMap<u64, Block>,
	usage: serde_json::Map<String, Value>,
	model: Option<String>,
	id: Option<String>,
	stop: Option<String>,
	done: bool,
}

impl<'a> Reply<'a> {
	pub(super) fn new(progress: &'a dyn InferenceProgressSink, limit: usize) -> Self {
		Self {
			progress,
			limit,
			held: 0,
			blocks: BTreeMap::new(),
			usage: serde_json::Map::new(),
			model: None,
			id: None,
			stop: None,
			done: false,
		}
	}

	fn hold(&mut self, bytes: usize) -> Result<()> {
		if bytes > self.limit.saturating_sub(self.held) {
			return Err(broken(format!("response exceeds {} bytes", self.limit)));
		}
		self.held += bytes;
		Ok(())
	}

	fn begin(&mut self, index: u64, block: &Value) -> Result<()> {
		self.hold(block.to_string().len())?;
		let text = |key: &str| block[key].as_str().unwrap_or_default().to_owned();
		let started = match block["type"].as_str() {
			Some("text") => {
				let text = text("text");
				offer_text(self.progress, &text);
				Block::Text(text)
			}
			Some("tool_use") => Block::Call {
				id: text("id"),
				name: text("name"),
				input: String::new(),
			},
			_ => Block::Opaque(block.clone()),
		};
		self.blocks.insert(index, started);
		self.offer_call(index);
		Ok(())
	}

	fn grow(&mut self, index: u64, delta: &Value) -> Result<()> {
		let (field, added) = match delta["type"].as_str() {
			Some("text_delta") => ("text", &delta["text"]),
			Some("input_json_delta") => ("input", &delta["partial_json"]),
			Some("thinking_delta") => ("thinking", &delta["thinking"]),
			Some("signature_delta") => ("signature", &delta["signature"]),
			_ => return Ok(()),
		};
		let added = added.as_str().unwrap_or_default();
		self.hold(added.len())?;
		match self.blocks.get_mut(&index) {
			Some(Block::Text(text)) if field == "text" => {
				text.push_str(added);
				offer_text(self.progress, added);
			}
			Some(Block::Call { input, .. }) if field == "input" => {
				input.push_str(added);
				self.offer_call(index);
			}
			Some(Block::Opaque(block)) => {
				let whole = format!("{}{added}", block[field].as_str().unwrap_or_default());
				block[field] = json!(whole);
			}
			_ => return Err(broken("provider sent a delta for no block")),
		}
		Ok(())
	}

	fn offer_call(&self, index: u64) {
		let Some(Block::Call { id, name, input }) = self.blocks.get(&index) else {
			return;
		};
		let display = 32 + id.len() + name.len() <= MAX_PROGRESS_ITEM_BYTES / 2;
		self.progress.offer(InferenceProgress::ToolCall {
			index: u32::try_from(index).unwrap_or(u32::MAX),
			id: display.then(|| id.clone()),
			name: display.then(|| name.clone()),
			argument_bytes: input.len() as u64,
		});
	}

	fn merge_usage(&mut self, usage: &Value) {
		// Later counts are of the whole message so far.
		for (key, count) in usage.as_object().into_iter().flatten() {
			if !count.is_null() {
				self.usage.insert(key.clone(), count.clone());
			}
		}
	}

	fn usage(&self) -> ReportedUsage {
		let count = |key: &str| self.usage.get(key).and_then(Value::as_u64);
		let (read, write) = (
			count("cache_read_input_tokens"),
			count("cache_creation_input_tokens"),
		);
		ReportedUsage {
			// Anthropic counts the cached input apart from the rest.
			input_tokens: count("input_tokens")
				.map(|fresh| fresh + read.unwrap_or(0) + write.unwrap_or(0)),
			output_tokens: count("output_tokens"),
			cache_read_tokens: read,
			cache_write_tokens: write,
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
		let index = event["index"].as_u64().unwrap_or(0);
		match event["type"].as_str() {
			Some("message_start") => {
				let message = &event["message"];
				self.model = crate::inference::identity_field(message, "model");
				self.id = crate::inference::identity_field(message, "id");
				self.merge_usage(&message["usage"]);
			}
			Some("content_block_start") => self.begin(index, &event["content_block"])?,
			Some("content_block_delta") => self.grow(index, &event["delta"])?,
			Some("message_delta") => {
				if let Some(stop) = event["delta"]["stop_reason"].as_str() {
					self.stop = Some(stop.to_owned());
				}
				self.merge_usage(&event["usage"]);
			}
			Some("message_stop") => self.done = true,
			Some("error") => {
				let status = match event["error"]["type"].as_str() {
					Some("invalid_request_error") => 400,
					Some("authentication_error") => 401,
					Some("billing_error") => 402,
					Some("permission_error") => 403,
					Some("not_found_error") => 404,
					Some("request_too_large") => 413,
					Some("rate_limit_error") => 429,
					Some("overloaded_error") => 529,
					Some("timeout_error") => 504,
					_ => 500,
				};
				return Err(crate::inference::stream_rejection(
					status,
					Some(event),
					true,
				));
			}
			// `ping`, `content_block_stop` and what a later API adds.
			_ => {}
		}
		Ok(())
	}

	fn done(&self) -> bool {
		self.done
	}

	fn finish(self) -> Result<ModelResponse> {
		if !self.done {
			return Err(broken("provider stream ended before completion"));
		}
		let usage = self.usage();
		let parts: Vec<Part> = self
			.blocks
			.into_values()
			.filter_map(|block| match block {
				Block::Text(text) => Some(Part::Text(text, None)),
				Block::Call { id, name, input } => Some(Part::Call(
					ToolCall::from_provider_text(id, name, &input),
					None,
				)),
				Block::Opaque(block) => matches!(
					block["type"].as_str(),
					Some("thinking" | "redacted_thinking")
				)
				.then_some(Part::Opaque(block)),
			})
			.collect();
		super::settle(
			parts,
			usage,
			match self.stop.as_deref() {
				Some("end_turn" | "tool_use" | "stop_sequence") => Ok(()),
				Some("max_tokens") => Err(Some(Failure::OutputTruncated)),
				Some("model_context_window_exceeded") => {
					Err(Some(Failure::ModelContextWindowExceeded))
				}
				Some("refusal") => Err(Some(Failure::Refused)),
				_ => Err(None),
			},
		)
	}
}
