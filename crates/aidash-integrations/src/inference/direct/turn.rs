//! The order of what a model said in one turn.
//!
//! Aidash records the text and the calls of a turn, and both providers want
//! their opaque reasoning back in the place where it stood among them. Its
//! record therefore holds that reasoning together with marks, and never repeats
//! the text or the arguments of a call: what Aidash withholds or shortens later
//! does not return through it.
use aidash_domain::provider::{ToolCall, reasoning::Reasoning};
use serde_json::{Value, json};

const TEXT: &str = "aidash.text";
const CALL: &str = "aidash.call";

/// One part of a turn. A signature belongs to the part that it came on.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Part {
	/// What the provider alone can read.
	Opaque(Value),
	Text(String, Option<String>),
	Call(ToolCall, Option<String>),
}

/// The record of a turn, unless nothing in it needs one.
pub(super) fn record(parts: &[Part]) -> Option<Reasoning> {
	let details: Vec<Value> = parts
		.iter()
		.map(|part| match part {
			Part::Opaque(block) => block.clone(),
			Part::Text(text, signature) => {
				signed(json!({"type": TEXT, "bytes": text.len()}), signature)
			}
			Part::Call(call, signature) => signed(json!({"type": CALL, "id": call.id}), signature),
		})
		.collect();
	parts
		.iter()
		.any(|part| match part {
			Part::Opaque(_) => true,
			Part::Text(_, signature) | Part::Call(_, signature) => signature.is_some(),
		})
		.then_some(Reasoning::ChatDetails { details })
}

fn signed(mut mark: Value, signature: &Option<String>) -> Value {
	if let Some(signature) = signature {
		mark["signature"] = json!(signature);
	}
	mark
}

/// The parts of a recorded assistant message in the Chat shape, in the order in
/// which they came. A message that lost its record, or part of it, comes out as
/// its text followed by its calls.
pub(super) fn parts(message: &Value) -> Vec<Part> {
	let text = match &message["content"] {
		Value::String(text) => text.clone(),
		Value::Array(blocks) => blocks
			.iter()
			.filter_map(|block| block["text"].as_str())
			.collect(),
		_ => String::new(),
	};
	let mut calls: Vec<ToolCall> = message["tool_calls"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|call| {
			ToolCall::from_provider_text(
				call["id"].as_str().unwrap_or_default().to_owned(),
				call["function"]["name"]
					.as_str()
					.unwrap_or_default()
					.to_owned(),
				call["function"]["arguments"].as_str().unwrap_or_default(),
			)
		})
		.collect();
	let details = message["reasoning_details"]
		.as_array()
		.map(Vec::as_slice)
		.unwrap_or_default();
	let bytes = |detail: &Value| detail["bytes"].as_u64().unwrap_or(0) as usize;
	let marked: usize = details
		.iter()
		.filter(|detail| detail["type"] == TEXT)
		.map(bytes)
		.sum();
	// Marks of another length describe a text that is gone.
	let whole = marked == text.len();
	let mut rest = text.as_str();
	let mut parts = Vec::new();
	for detail in details {
		let signature = detail["signature"].as_str().map(str::to_owned);
		if detail["type"] == TEXT {
			let Some((head, tail)) = (if whole {
				rest.split_at_checked(bytes(detail))
			} else {
				Some((rest, ""))
			}) else {
				continue;
			};
			rest = tail;
			if !head.is_empty() || signature.is_some() {
				parts.push(Part::Text(head.to_owned(), signature));
			}
		} else if detail["type"] == CALL {
			if let Some(at) = calls.iter().position(|call| detail["id"] == call.id) {
				parts.push(Part::Call(calls.remove(at), signature));
			}
		} else {
			parts.push(Part::Opaque(detail.clone()));
		}
	}
	if !rest.is_empty() {
		let at = parts
			.iter()
			.position(|part| matches!(part, Part::Call(..)))
			.unwrap_or(parts.len());
		parts.insert(at, Part::Text(rest.to_owned(), None));
	}
	parts.extend(calls.into_iter().map(|call| Part::Call(call, None)));
	parts
}

/// What the parts say to Aidash itself.
pub(super) fn said(parts: &[Part]) -> (String, Vec<ToolCall>) {
	let mut text = String::new();
	let mut calls = Vec::new();
	for part in parts {
		match part {
			Part::Text(piece, _) => text.push_str(piece),
			Part::Call(call, _) => calls.push(call.clone()),
			Part::Opaque(_) => {}
		}
	}
	(text, calls)
}
