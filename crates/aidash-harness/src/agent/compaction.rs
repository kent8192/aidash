//! Keeps the conversation of a Run below what its Model takes.
//!
//! A provider reuses a prompt only up to the first byte that changed, so the conversation grows at
//! its end alone and older turns are never touched on the way. Once it is large, many of them are
//! folded into a summary at once. That loses the cached conversation a single time, and the next
//! prompts start with each other again.
//!
//! The summary is put together by code from the calls and their answers. No model writes it.
use super::Progress;
use crate::brief;
use aidash_domain::{
	projection::native::{Envelope, NativeMessage, Source},
	tool::BuiltinTool,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::VecDeque, ops::Range};

/// Older turns are folded when a prompt had this many tokens, however many the Model takes.
const LARGE_PROMPT: u64 = 80_000;
/// How many bytes of a conversation count as one token where no provider has counted.
const BYTES_PER_TOKEN: usize = 4;
/// Folding takes away at least this part of a large conversation, or the lost cache costs more.
const LEAST_GAIN: usize = 8;

/// The bytes for one kind of entry in the summary. There are two.
const ENTRIES: usize = 7 * 1024;
const ARGUMENTS: usize = 400;
const OUTCOME: usize = 400;
const EXCERPT: usize = 160;

/// How often one step makes its prompt smaller after a refusal.
pub(crate) const RETRIES: usize = 2;

struct Keep {
	least_turns: usize,
	most_turns: usize,
	/// Turns past the least number stay while all of them are not larger than this.
	bytes: usize,
}

const ROUTINE: Keep = Keep {
	least_turns: 2,
	most_turns: 8,
	bytes: 24 * 1024,
};

/// What is left of a conversation that was refused: the turns, and the bytes of each answer to a
/// call in the older ones and in the newest.
const AFTER_REFUSAL: [(Keep, usize, usize); RETRIES] = [
	(ROUTINE, 4 * 1024, 32 * 1024),
	(
		Keep {
			least_turns: 1,
			most_turns: 1,
			bytes: 0,
		},
		4 * 1024,
		4 * 1024,
	),
];

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
	compactions: u64,
	turns: u64,
	/// Entries that made room for newer ones.
	dropped: u64,
	/// What the Run changed for others or in its files.
	changes: VecDeque<Value>,
	/// What it only looked at, ran or was told.
	log: VecDeque<Value>,
}

fn size(value: &impl Serialize) -> usize {
	serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

fn clip(text: &str, most: usize) -> String {
	if text.len() <= most {
		return text.to_owned();
	}
	let kept = &text[..text.floor_char_boundary(most)];
	format!("{kept}… [{} bytes]", text.len())
}

/// The short values of `value`, which name what it is about. A long text keeps its beginning.
fn outline(value: &Value, depth: usize) -> Value {
	match value {
		Value::String(text) => clip(text, EXCERPT).into(),
		Value::Array(items) if depth == 0 => json!(format!("[{} items]", items.len())),
		Value::Array(items) => {
			let mut kept: Vec<_> = items
				.iter()
				.take(3)
				.map(|item| outline(item, depth - 1))
				.collect();
			if items.len() > kept.len() {
				kept.push(json!(format!("[{} items]", items.len())));
			}
			kept.into()
		}
		Value::Object(_) if depth == 0 => json!("{…}"),
		Value::Object(fields) => fields
			.iter()
			.map(|(key, value)| (clip(key, 64), outline(value, depth - 1)))
			.collect::<Map<_, _>>()
			.into(),
		other => other.clone(),
	}
}

/// Take the largest value out of `fields`, or out of the object that is the largest.
fn drop_largest(fields: &mut Map<String, Value>) {
	let largest = fields.iter().max_by_key(|(_, value)| size(value));
	let Some(key) = largest.map(|(key, _)| key.clone()) else {
		return;
	};
	match fields.get_mut(&key).and_then(Value::as_object_mut) {
		Some(inner) if !inner.is_empty() => drop_largest(inner),
		_ => {
			fields.remove(&key);
		}
	}
}

/// An outline of `value` in `most` bytes. The largest fields go first, so ids and versions stay.
fn short(value: &Value, most: usize) -> Value {
	let mut outline = outline(value, 3);
	while size(&outline) > most {
		match outline.as_object_mut() {
			Some(fields) => drop_largest(fields),
			None => return clip(&outline.to_string(), most / 2).into(),
		}
	}
	outline
}

/// Whether the call changes what others see, or a file. Of these the Run must know longest.
fn is_change(tool: &str) -> bool {
	use BuiltinTool::*;
	matches!(
		BuiltinTool::parse(tool),
		Some(
			WorkClaim
				| WorkClaimRelease
				| MessagePost
				| HelpRequest
				| SpecialistCreate
				| ArtifactPublish
				| CandidateSubmit
				| GoalPropose
				| HumanRequest
				| ConnectionRequest
				| DutyCreate | DutyUpdate
				| CollectionCreate
				| CollectionRuleSet
				| RecordWrite
				| FileImport | FileSave
				| FileRemove | FileCopy
				| ApplyPatch | DocumentCreate
		)
	)
}

impl Summary {
	fn add(&mut self, is_change: bool, entry: Value) {
		let entries = if is_change {
			&mut self.changes
		} else {
			&mut self.log
		};
		entries.push_back(entry);
		while size(entries) > ENTRIES {
			entries.pop_front();
			self.dropped += 1;
		}
	}

	fn absorb(&mut self, turns: &[NativeMessage]) {
		let mut asked = VecDeque::new();
		for message in turns {
			match message {
				NativeMessage::Assistant {
					text, tool_calls, ..
				} => {
					self.turns += 1;
					if let Some(text) = text {
						self.add(false, json!({"said": clip(text, 2 * EXCERPT)}));
					}
					asked = tool_calls.iter().collect();
				}
				NativeMessage::Tool { envelope, .. } => {
					let Some(call) = asked.pop_front() else {
						continue;
					};
					let entry = json!({
						"tool": clip(&call.name, EXCERPT),
						"arguments": short(&call.arguments, ARGUMENTS),
						"result": short(&envelope.content, OUTCOME),
					});
					self.add(is_change(&call.name), entry);
				}
				NativeMessage::Data { envelope, .. } => {
					let told = short(&envelope.content, 2 * OUTCOME);
					self.add(false, json!({"source": envelope.source, "told": told}));
				}
				NativeMessage::ProviderActivity { items } => {
					self.add(false, json!({"provider_activity": items.len()}));
				}
				// `fold` keeps the first. A Run of this harness has neither of the others.
				NativeMessage::Human { .. }
				| NativeMessage::StepState { .. }
				| NativeMessage::Exposure { .. } => {}
			}
		}
	}

	pub(super) fn envelope(&self) -> Envelope {
		let content = json!({
			"message": "Your older turns were folded into this. Files, Artifacts and Messages are unchanged: read them again when you need more. Do not repeat a change that is listed.",
			"turns": self.turns,
			"changes": self.changes,
			"log": self.log,
			"older_entries_dropped": self.dropped,
		});
		Envelope {
			revision: Some(self.compactions),
			..brief::envelope(Source::ExecutionSummary, json!("aidash"), content)
		}
	}
}

/// The turns of a conversation: each answer of the model with the results of its calls, and what
/// was told before it. What follows the last one is no turn yet.
fn turns(history: &[NativeMessage]) -> Vec<Range<usize>> {
	let mut turns = Vec::new();
	let mut start = 0;
	for (index, message) in history.iter().enumerate() {
		if let NativeMessage::Assistant { tool_calls, .. } = message {
			let end = index + 1 + tool_calls.len();
			turns.push(start..end);
			start = end;
		}
	}
	turns
}

fn is_human(message: &NativeMessage) -> bool {
	matches!(message, NativeMessage::Human { .. })
}

/// Keep both ends of a result that is larger than `most`. It still answers its call.
fn cut(content: &mut Value, most: usize) {
	let text = content.to_string();
	if text.len() <= most {
		return;
	}
	// Quoting the text again can double it.
	let head = &text[..text.floor_char_boundary(most / 4)];
	let tail = &text[text.ceil_char_boundary(text.len() - most / 8)..];
	*content = json!({
		"status": content["status"],
		"data": {
			"message": "The result was too large for the prompt. Ask for a smaller part.",
			"cut_from_bytes": text.len(),
			"beginning": head,
			"end": tail,
		},
	});
}

impl Progress {
	/// Where the turns begin that stay as they are.
	fn kept_from(&self, keep: &Keep) -> usize {
		let turns = turns(&self.history);
		let mut from = turns.last().map_or(0, |turn| turn.end);
		let mut bytes = 0;
		for (count, turn) in turns.into_iter().rev().take(keep.most_turns).enumerate() {
			bytes += size(&&self.history[turn.clone()]);
			if count >= keep.least_turns && bytes > keep.bytes {
				break;
			}
			from = turn.start;
		}
		from
	}

	/// Fold everything before `from`. What a person answered stays as they said it: a summary is
	/// data, and only their own words may instruct the Agent.
	fn fold(&mut self, from: usize) {
		let kept = self.history.split_off(from);
		let old = std::mem::replace(&mut self.history, kept);
		let summary = self.summary.get_or_insert_default();
		summary.absorb(&old);
		summary.compactions += 1;
		let answers: Vec<_> = old.into_iter().filter(is_human).collect();
		let gone = from - answers.len();
		self.history.splice(0..0, answers);
		// Every open lookup belongs to the newest turn, which is never folded.
		for (index, _) in &mut self.lookups {
			*index -= gone;
		}
		self.prompt_tokens = None;
	}

	/// Fold the older turns of a large conversation.
	pub(super) fn compact(&mut self, context_window: usize) {
		// Leave the Model room for an answer and for what the next turn brings.
		let large = LARGE_PROMPT.min(context_window as u64 / 8 * 5);
		let large_bytes = large as usize * BYTES_PER_TOKEN;
		let bytes = size(&self.history);
		if self.prompt_tokens.is_none_or(|tokens| tokens < large) && bytes < large_bytes {
			return;
		}
		let from = self.kept_from(&ROUTINE);
		let gain: usize = self.history[..from]
			.iter()
			.filter(|message| !is_human(message))
			.map(size)
			.sum();
		if gain < large_bytes / LEAST_GAIN {
			return;
		}
		self.fold(from);
		tracing::info!(
			before = bytes,
			after = size(&self.history),
			"folded the older turns of a Run"
		);
	}

	/// Make the conversation smaller than the one that a provider refused, for the `tried`th time
	/// in this step. `false` if nothing is left to take away.
	pub(super) fn shrink(&mut self, tried: usize) -> bool {
		let whole = |progress: &Self| size(&progress.history) + size(&progress.summary);
		let before = whole(self);
		for (keep, older, newest) in AFTER_REFUSAL.iter().skip(tried) {
			let from = self.kept_from(keep);
			if self.history[..from]
				.iter()
				.any(|message| !is_human(message))
			{
				self.fold(from);
			}
			let newest_from = turns(&self.history).last().map_or(0, |turn| turn.start);
			for (index, message) in self.history.iter_mut().enumerate() {
				if let NativeMessage::Tool { envelope, .. } = message {
					let most = if index < newest_from { older } else { newest };
					cut(&mut envelope.content, *most);
				}
			}
			let after = whole(self);
			if after < before {
				tracing::warn!(
					before,
					after,
					"a provider refused the prompt of a Run as too large"
				);
				return true;
			}
		}
		false
	}
}
