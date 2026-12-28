//! Provider reasoning of an accepted response, kept as received so that every
//! later request of the Run resends it unchanged (#942).
//!
//! Entries are opaque: Aidash never reads, reorders or trims them. Each one is
//! a JSON value, so its object keys serialize in one fixed order on every
//! request; the order of the entries is the order the provider returned.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The reasoning of one accepted response, in the shape its transport returned
/// and accepts back. A Chat request sends only Chat reasoning and a Responses
/// request only Responses items; a Run never switches transport (ADR 0103).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "format", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reasoning {
	/// Chat Completions `reasoning_details` entries: reasoning text, summaries,
	/// encrypted reasoning and signatures such as Gemini's.
	ChatDetails { details: Vec<Value> },
	/// Plain Chat reasoning text, kept only when a route returns no
	/// `reasoning_details`. `field` is the message key it arrived under,
	/// `reasoning` or `reasoning_content`, and the key it is sent back under.
	ChatText { field: ChatTextField, text: String },
	/// Responses `reasoning` output items, sent back before the turn's output.
	Responses { items: Vec<Value> },
}

/// The Chat message key plain reasoning text arrived under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChatTextField {
	Reasoning,
	ReasoningContent,
}

impl ChatTextField {
	pub fn key(self) -> &'static str {
		match self {
			Self::Reasoning => "reasoning",
			Self::ReasoningContent => "reasoning_content",
		}
	}
}

/// The private key that carries Responses reasoning items on a rendered Chat
/// message until the Responses serialization places them as input items. The
/// Chat transport removes it.
pub const RESPONSES_ITEMS_KEY: &str = "_reasoning_items";

/// Whether a replayed Responses `reasoning` item holds only what OpenRouter's
/// schema defines for one: text, opaque provider state and identifiers. The
/// Credential Broker applies this to client input it cannot otherwise
/// attribute, so nothing else can travel inside such an item.
pub fn responses_item_is_closed(item: &Value) -> bool {
	let texts = |value: &Value, kind: &str| {
		value.is_null()
			|| value.as_array().is_some_and(|parts| {
				parts.iter().all(|part| {
					part.as_object().is_some_and(|part| {
						part.len() == 2
							&& part.get("type").and_then(Value::as_str) == Some(kind)
							&& part.get("text").is_some_and(Value::is_string)
					})
				})
			})
	};
	item.as_object().is_some_and(|fields| {
		fields.iter().all(|(key, value)| match key.as_str() {
			"type" => value == "reasoning",
			"id" => value.is_string(),
			"status" | "encrypted_content" | "signature" | "format" => {
				value.is_null() || value.is_string()
			}
			"summary" => texts(value, "summary_text"),
			"content" => texts(value, "reasoning_text"),
			_ => false,
		})
	})
}

impl Reasoning {
	/// The reasoning of a Chat Completions message: its `reasoning_details`,
	/// or else its plain reasoning text. `None` when it has neither.
	pub fn from_chat_message(message: &Value) -> Option<Self> {
		if let Some(details) = message["reasoning_details"]
			.as_array()
			.filter(|details| !details.is_empty())
		{
			return Some(Self::ChatDetails {
				details: details.clone(),
			});
		}
		[ChatTextField::Reasoning, ChatTextField::ReasoningContent]
			.into_iter()
			.find_map(|field| {
				message[field.key()]
					.as_str()
					.filter(|text| !text.is_empty())
					.map(|text| Self::ChatText {
						field,
						text: text.to_owned(),
					})
			})
	}

	/// The `reasoning` items of a Responses output array, in order. `None`
	/// when there are none.
	pub fn from_responses_output(output: &[Value]) -> Option<Self> {
		let items = output
			.iter()
			.filter(|item| item["type"] == "reasoning")
			.cloned()
			.collect::<Vec<_>>();
		(!items.is_empty()).then_some(Self::Responses { items })
	}

	/// What a turn sends in place of this reasoning once its content may no
	/// longer be resent, such as after revoked evidence. Plain reasoning text
	/// becomes an empty string under the same key, because routes such as
	/// DeepSeek's reject a tool conversation whose earlier turns lack the
	/// field; `reasoning_details` that hold only plain text become an empty
	/// `reasoning` string for the same reason. Signatures, encrypted
	/// reasoning and Responses items are left out.
	pub fn withheld(&self) -> Option<Self> {
		let empty = |field| Self::ChatText {
			field,
			text: String::new(),
		};
		match self {
			Self::ChatText { field, .. } => Some(empty(*field)),
			Self::ChatDetails { details }
				if details.iter().all(|detail| {
					detail["type"] == "reasoning.text"
						&& detail
							.get("signature")
							.is_none_or(|signature| signature.is_null())
				}) =>
			{
				Some(empty(ChatTextField::Reasoning))
			}
			Self::ChatDetails { .. } | Self::Responses { .. } => None,
		}
	}

	/// Add this reasoning to a rendered Chat assistant message in the form its
	/// transport resends: Chat fields directly, Responses items on
	/// [`RESPONSES_ITEMS_KEY`].
	pub fn render_chat(&self, message: &mut Value) {
		match self {
			Self::ChatDetails { details } => message["reasoning_details"] = json!(details),
			Self::ChatText { field, text } => message[field.key()] = json!(text),
			Self::Responses { items } => message[RESPONSES_ITEMS_KEY] = json!(items),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The shapes OpenRouter returned for GPT, Claude and Gemini (#2139).
	#[test]
	fn every_observed_reasoning_item_is_closed() {
		for item in [
			json!({"type":"reasoning","id":"rs-1","status":"completed","summary":[],"encrypted_content":"opaque"}),
			json!({"type":"reasoning","id":"rs-1","summary":[{"type":"summary_text","text":"short"}],"encrypted_content":null}),
			json!({"type":"reasoning","id":"rs-1","status":"completed","signature":"opaque","content":[{"type":"reasoning_text","text":"think"}],"format":"anthropic-claude-v1"}),
			json!({"type":"reasoning","id":"rs-1","status":"completed","content":null,"encrypted_content":"opaque"}),
		] {
			assert!(responses_item_is_closed(&item), "{item}");
		}
	}

	#[test]
	fn a_reasoning_item_carries_nothing_else() {
		let valid = json!({"type":"reasoning","id":"rs-1"});
		assert!(responses_item_is_closed(&valid));
		for (key, value) in [
			("type", json!("message")),
			("id", json!(1)),
			("tools", json!([])),
			("prompt_cache_breakpoint", json!({"mode":"explicit"})),
			(
				"encrypted_content",
				json!({"url":"https://example.invalid"}),
			),
			("summary", json!("text")),
			("summary", json!([{"type":"reasoning_text","text":"x"}])),
			(
				"content",
				json!([{"type":"input_image","image_url":"https://example.invalid/x.png"}]),
			),
			(
				"content",
				json!([{"type":"reasoning_text","text":"x","cache_control":{"type":"ephemeral"}}]),
			),
			(
				"content",
				json!([{"type":"reasoning_text","text":{"url":"x"}}]),
			),
		] {
			let mut item = valid.clone();
			item[key] = value;
			assert!(!responses_item_is_closed(&item), "{item}");
		}
		assert!(!responses_item_is_closed(&json!("reasoning")));
	}

	#[test]
	fn chat_details_win_over_plain_text_and_keep_every_entry() {
		let message = json!({
			"reasoning": "plain",
			"reasoning_details": [
				{"type":"reasoning.text","text":"a","signature":null,"format":"unknown","index":0},
				{"type":"reasoning.encrypted","data":"sig","id":"call-1","format":"google-gemini-v1","index":1},
			],
		});
		let Some(Reasoning::ChatDetails { details }) = Reasoning::from_chat_message(&message)
		else {
			panic!("expected details");
		};
		assert_eq!(
			details,
			message["reasoning_details"].as_array().unwrap().clone()
		);
	}

	#[test]
	fn plain_text_keeps_the_key_it_arrived_under() {
		let message = json!({"reasoning_content": "think", "reasoning_details": []});
		let reasoning = Reasoning::from_chat_message(&message).unwrap();
		assert_eq!(
			reasoning,
			Reasoning::ChatText {
				field: ChatTextField::ReasoningContent,
				text: "think".into(),
			}
		);
		let mut rendered = json!({"role":"assistant"});
		reasoning.render_chat(&mut rendered);
		assert_eq!(
			rendered,
			json!({"role":"assistant","reasoning_content":"think"})
		);
		assert!(Reasoning::from_chat_message(&json!({"reasoning": ""})).is_none());
	}

	#[test]
	fn responses_items_keep_their_order() {
		let output = [
			json!({"type":"reasoning","id":"rs_1","encrypted_content":"x","summary":[]}),
			json!({"type":"message","content":[]}),
			json!({"type":"reasoning","id":"rs_2","encrypted_content":"y","summary":[]}),
		];
		assert_eq!(
			Reasoning::from_responses_output(&output),
			Some(Reasoning::Responses {
				items: vec![output[0].clone(), output[2].clone()],
			})
		);
		assert!(Reasoning::from_responses_output(&output[1..2]).is_none());
	}

	#[test]
	fn stored_reasoning_round_trips() {
		let reasoning = Reasoning::ChatDetails {
			details: vec![json!({"type":"reasoning.text","text":"a","index":0})],
		};
		let value = serde_json::to_value(&reasoning).unwrap();
		assert_eq!(value["format"], "chat_details");
		assert_eq!(
			serde_json::from_value::<Reasoning>(value).unwrap(),
			reasoning
		);
	}
}
