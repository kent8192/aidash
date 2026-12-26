//! Closing Extraction selects citable evidence from the retained Journal.
use crate::context::{ContextEvent, HistoryEntry};
use std::ops::RangeInclusive;

use super::{
	Bounds, Content, EntityCanonicalizationCounts, Evidence, Learning, RawEntity, TimeRange,
	Verification,
	extraction::{Claim, DropReason, Dropped, ExtractedKind, admit_content},
	journal_coverage::Coverage,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Temporary native request capture. The serialized body retains the provider's
/// exact request rather than rebuilding it from a rendered projection.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct WireRequest {
	#[serde(default)]
	pub provider: String,
	pub wire: crate::model::WireApi,
	pub body: String,
	pub session: Option<String>,
}

impl WireRequest {
	/// Both message content and Responses tool output can carry encoded media.
	/// A replayed `reasoning` item has parts of its own types; its closed shape
	/// leaves no field for media.
	pub fn text_only(body: &serde_json::Value) -> bool {
		["messages", "input"]
			.into_iter()
			.filter_map(|field| body[field].as_array())
			.flatten()
			.all(|item| {
				if item["type"] == "reasoning" {
					return crate::provider::reasoning::responses_item_is_closed(item);
				}
				[&item["content"], &item["output"]]
					.into_iter()
					.filter_map(serde_json::Value::as_array)
					.flatten()
					.all(|part| {
						matches!(
							part["type"].as_str(),
							Some("text" | "input_text" | "output_text")
						)
					})
			})
	}

	/// A replay can learn only from source results actually present in the
	/// prefix. An offload marker or missing tool output requires reconstruction.
	pub fn has_tool_results(&self, ids: &[&str]) -> bool {
		let Ok(body) = serde_json::from_str::<serde_json::Value>(&self.body) else {
			return false;
		};
		if !Self::text_only(&body) {
			return false;
		}
		let (field, id_field, output_field, text_type) = match self.wire {
			crate::model::WireApi::Chat => ("messages", "tool_call_id", "content", "text"),
			crate::model::WireApi::Responses => ("input", "call_id", "output", "input_text"),
		};
		let Some(items) = body[field].as_array() else {
			return false;
		};
		ids.iter().all(|id| {
			items.iter().any(|item| {
				if item[id_field].as_str() != Some(*id) {
					return false;
				}
				// A request with cache breakpoints sends a result as one text
				// part: every result on Responses, the marked one on Chat.
				let text = match item[output_field].as_array().map(Vec::as_slice) {
					Some([part]) if part["type"] == text_type => &part["text"],
					_ => &item[output_field],
				};
				let Some(text) = text.as_str() else {
					return false;
				};
				!text.is_empty()
					&& !serde_json::from_str::<serde_json::Value>(text).is_ok_and(|result| {
						ContextEvent::is_elided_result(&result)
							|| ContextEvent::is_withheld_result(&result)
					})
			})
		})
	}

	/// Replay the model-visible prefix on a compatible route. Exactly one user
	/// item is appended. The salt, tools, session and reasoning stay as they
	/// were. The caller rechecks the original source and route first.
	pub fn append_user(
		&self,
		wire: crate::model::WireApi,
		provider: &str,
		model: &str,
		instruction: &str,
	) -> crate::Result<Option<serde_json::Value>> {
		use crate::model::WireApi;
		if self.wire != wire
			|| self.provider != provider
			|| self.body.len() > MAX_WIRE_REQUEST_BYTES
		{
			return Ok(None);
		}
		let mut body: serde_json::Value = serde_json::from_str(&self.body)?;
		if body["model"].as_str() != Some(model) || !Self::text_only(&body) {
			return Ok(None);
		}
		let (field, appended) = match wire {
			WireApi::Chat => {
				if body["response_format"].is_object() {
					return Ok(None);
				}
				(
					"messages",
					serde_json::json!({"role":"user","content":instruction}),
				)
			}
			WireApi::Responses => {
				if body["text"]["format"].is_object() {
					return Ok(None);
				}
				(
					"input",
					serde_json::json!({"role":"user","content":[{"type":"input_text","text":instruction}]}),
				)
			}
		};
		let Some(messages) = body
			.get_mut(field)
			.and_then(serde_json::Value::as_array_mut)
		else {
			return Ok(None);
		};
		messages.push(appended);
		// Older captures carry a top-level output limit. It applied to the
		// previous turn, never to Closing Extraction (ADR 0245). Keep all
		// nested tool policy and model-visible input intact.
		let fields = body
			.as_object_mut()
			.expect("request with a model and input");
		for key in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
			fields.remove(key);
		}
		// Upgrade missing opt-outs. Existing controls are left for the
		// transport to compare with the currently authorized route.
		if provider == "openrouter" {
			fields
				.entry("plugins")
				.or_insert_with(crate::tool::provider_tools::compression_disabled);
			let (key, value) = match wire {
				WireApi::Chat => ("transforms", serde_json::json!([])),
				WireApi::Responses => ("truncation", serde_json::json!("disabled")),
			};
			fields.entry(key).or_insert(value);
		}
		Ok(Some(body))
	}
}

#[derive(Clone)]
pub struct ReplayRequest {
	pub body: serde_json::Value,
	pub session: Option<String>,
}

/// A bound on one temporarily retained request. A larger request uses the
/// Journal fallback.
pub const MAX_WIRE_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// The entries are in Journal order. Gaps, covered entries and ineligible
/// results interrupt a citable range even when both adjacent entries qualify.
pub fn eligible_ranges(entries: &[HistoryEntry], coverage: &Coverage) -> Vec<RangeInclusive<u64>> {
	let final_turn = entries
		.iter()
		.rfind(|entry| matches!(entry.event, ContextEvent::Assistant { .. }))
		.map(|entry| entry.seq);
	let mut ranges: Vec<RangeInclusive<u64>> = Vec::new();
	for entry in entries {
		if !eligible(entry, final_turn) || coverage.covers(entry.seq) {
			continue;
		}
		match ranges.last_mut() {
			Some(range) if range.end().checked_add(1) == Some(entry.seq) => {
				*range = *range.start()..=entry.seq;
			}
			_ => ranges.push(entry.seq..=entry.seq),
		}
	}
	ranges
}

fn eligible(entry: &HistoryEntry, final_turn: Option<u64>) -> bool {
	match &entry.event {
		ContextEvent::Tool { call, result, .. } => {
			!call.name.starts_with("memory_")
				&& !call.name.starts_with("journal_")
				&& super::citable_tool_result(result)
		}
		ContextEvent::Assistant { text, calls, .. } => {
			final_turn == Some(entry.seq) && !text.trim().is_empty() && calls.is_empty()
		}
		_ => false,
	}
}

pub fn contains(ranges: &[RangeInclusive<u64>], from: u64, through: u64) -> bool {
	from > 0
		&& from <= through
		&& ranges
			.iter()
			.any(|range| range.contains(&from) && range.contains(&through))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Citation {
	pub from_seq: u64,
	pub through_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
	pub text: String,
	pub kind: ExtractedKind,
	pub learning: Learning,
	pub occurred: Option<TimeRange>,
	pub entities: Vec<RawEntity>,
	pub evidence: Vec<Citation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
	pub facts: Vec<Fact>,
	pub more: bool,
	#[serde(default)]
	pub topic_slug: Option<String>,
	#[serde(default)]
	pub title: Option<String>,
	#[serde(default)]
	pub summary: Option<String>,
}

pub struct Admitted {
	pub facts: Vec<Content>,
	dropped: Vec<Dropped>,
	/// Entity repairs across the admitted facts.
	pub canonicalization: EntityCanonicalizationCounts,
	pub more: bool,
	pub topic_slug: Option<String>,
	pub title: Option<String>,
	pub summary: Option<String>,
}

impl Admitted {
	pub fn dropped(&self) -> &[Dropped] {
		&self.dropped
	}
}

impl Fact {
	fn content(
		self,
		run: Uuid,
		ranges: &[RangeInclusive<u64>],
		bounds: &Bounds,
	) -> std::result::Result<(Content, EntityCanonicalizationCounts), DropReason> {
		if self.evidence.is_empty() {
			return Err(DropReason::MissingEvidence);
		}
		// Cite each exact range once. Overlapping and adjacent ranges stay as
		// the model cited them.
		let mut evidence = Vec::with_capacity(self.evidence.len());
		for citation in self.evidence {
			if !contains(ranges, citation.from_seq, citation.through_seq) {
				return Err(DropReason::CitationOutOfRange);
			}
			let proof = Evidence::JournalRange {
				run_id: run,
				from_seq: citation.from_seq,
				through_seq: citation.through_seq,
			};
			if !evidence.contains(&proof) {
				evidence.push(proof);
			}
		}
		admit_content(
			Claim {
				text: self.text,
				kind: self.kind,
				learning: self.learning,
				occurred: self.occurred,
				entities: self.entities,
			},
			Verification::Recorded,
			evidence,
			bounds,
		)
	}
}

impl Answer {
	pub const MAX_FACTS: usize = 16;
	pub const MAX_CALLS: usize = 4;

	pub fn response_format() -> serde_json::Value {
		let mut format = super::extraction::Extraction::response_format();
		let definition = &mut format["json_schema"];
		definition["name"] = serde_json::json!("closing_extraction");
		let schema = &mut definition["schema"];
		schema["required"] = serde_json::json!(["facts", "more", "topic_slug", "title", "summary"]);
		schema["properties"]
			.as_object_mut()
			.expect("extraction properties")
			.remove("causal");
		schema["properties"]["more"] = serde_json::json!({"type":"boolean"});
		schema["properties"]["facts"]["maxItems"] = serde_json::json!(Self::MAX_FACTS);
		schema["properties"]["facts"]["items"]["properties"]["evidence"]["items"] = serde_json::json!({
			"type": "object",
			"additionalProperties": false,
			"required": ["from_seq", "through_seq"],
			"properties": {
				"from_seq": {"type":"integer","minimum":1},
				"through_seq": {"type":"integer","minimum":1}
			}
		});
		format
	}

	/// Keep every independently supported fact and bind its citations to the
	/// actual Run. A model cannot cite a source outside the eligible range.
	pub fn admit(self, run: Uuid, ranges: &[RangeInclusive<u64>], bounds: &Bounds) -> Admitted {
		let mut facts = Vec::new();
		let mut dropped = Vec::new();
		let mut canonicalization = EntityCanonicalizationCounts::default();
		for (index, fact) in self.facts.into_iter().enumerate() {
			let admitted = if index >= Self::MAX_FACTS.min(bounds.max_units) {
				Err(DropReason::FactBoundExceeded)
			} else {
				fact.content(run, ranges, bounds)
			};
			match admitted {
				Ok((content, counts)) => {
					canonicalization.merge(counts);
					facts.push(content);
				}
				Err(reason) => dropped.push(Dropped { index, reason }),
			}
		}
		Admitted {
			facts,
			dropped,
			canonicalization,
			more: self.more,
			topic_slug: self
				.topic_slug
				.as_deref()
				.and_then(super::dreaming::normalize_slug),
			title: self
				.title
				.as_deref()
				.and_then(super::dreaming::sanitize_title),
			summary: self
				.summary
				.as_deref()
				.and_then(super::dreaming::sanitize_summary),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{memory::journal_coverage::CompletedPart, provider::ToolCall};
	use serde_json::json;

	fn tool(seq: u64, name: &str, result: serde_json::Value) -> HistoryEntry {
		HistoryEntry::new(
			seq,
			ContextEvent::tool(
				ToolCall {
					id: format!("call_{seq}"),
					name: name.into(),
					arguments: json!({}),
				},
				json!(crate::agent_result::AgentResult::from_transport(result)),
			),
		)
	}

	#[test]
	fn closing_citations_cannot_span_covered_or_excluded_results() {
		let entries = [
			tool(1, "file_read", json!({"text": "an admitted result"})),
			tool(2, "memory_recall", json!({"text": "memory"})),
			tool(3, "file_read", json!({"error": "not found"})),
			tool(4, "journal_read", json!({"text": "already seen"})),
			tool(5, "file_read", json!({"text": "covered result"})),
			tool(6, "file_read", json!({"text": "a fact"})),
			HistoryEntry::new(
				7,
				ContextEvent::Assistant {
					provider_activity: vec![],
					epoch: 1,
					text: "the final answer".into(),
					calls: vec![],
					reasoning: None,
				},
			),
		];
		let coverage = Coverage::from_parts([CompletedPart {
			from: 5,
			through: 5,
			digest: "input",
			max_part_bytes: 256,
			part_count: 1,
			part: 0,
		}]);
		assert_eq!(
			eligible_ranges(&entries, &Coverage::default()),
			[1..=1, 5..=7]
		);
		let ranges = eligible_ranges(&entries, &coverage);
		assert_eq!(ranges, [1..=1, 6..=7]);
		assert!(contains(&ranges, 6, 7));
		assert!(contains(&ranges, 7, 7));
		assert!(!contains(&ranges, 1, 6));
		assert!(!contains(&ranges, 3, 3));
	}

	fn bounds() -> Bounds {
		serde_json::from_value(json!({
			"max_unit_bytes":1024, "max_input_bytes":4096, "max_units":32, "max_candidates":8,
			"max_entities":4, "max_evidence":2, "max_links":4, "max_graph_hops":2,
			"max_graph_visits":8, "max_results":4, "max_context_tokens":4096,
			"max_model_calls":4, "max_retries":2, "max_call_seconds":30
		}))
		.unwrap()
	}

	fn fact(text: &str, entities: serde_json::Value, ranges: &[(u64, u64)]) -> Fact {
		let evidence: Vec<_> = ranges
			.iter()
			.map(|(from, through)| json!({"from_seq":from,"through_seq":through}))
			.collect();
		serde_json::from_value(json!({
			"text":text,"kind":"world","learning":"fact","occurred":null,
			"entities":entities,"evidence":evidence
		}))
		.unwrap()
	}

	fn admit(facts: Vec<Fact>) -> Admitted {
		Answer {
			facts,
			more: false,
			topic_slug: None,
			title: None,
			summary: None,
		}
		.admit(Uuid::from_u128(7), &[1..=9], &bounds())
	}

	#[test]
	fn a_closing_fact_survives_repairable_entities() {
		let admitted = admit(vec![fact(
			"Kestrel is a device",
			json!([
				{"name":"Kestrel","category":"device","aliases":["KESTREL"," ","K-1"]},
				{"name":"","category":"device"}
			]),
			&[(1, 2)],
		)]);

		assert!(admitted.dropped().is_empty());
		assert_eq!(
			json!(admitted.facts[0].entities),
			json!([{"name":"Kestrel","category":"device","aliases":["K-1"]}])
		);
		assert_eq!(
			admitted.canonicalization,
			EntityCanonicalizationCounts {
				dropped_empty_entities: 1,
				dropped_empty_aliases: 1,
				deduped_aliases: 1,
				..Default::default()
			}
		);
	}

	/// Each unusable fact is dropped with its own reason, the rest are kept,
	/// and the drops leave the Episode incomplete.
	#[test]
	fn closing_drops_name_their_reason_and_keep_the_other_facts() {
		use crate::memory::{ContentValidationError as Invalid, dreaming::Episode};
		let none = || json!([]);
		let mut inverted = fact("inverted", none(), &[(1, 1)]);
		inverted.occurred = serde_json::from_value(
			json!({"start":"2026-01-02T00:00:00Z","end":"2026-01-01T00:00:00Z"}),
		)
		.unwrap();
		let admitted = admit(vec![
			fact(
				"kept",
				json!([{"name":"K","category":"c","aliases":["k"]}]),
				&[(1, 1)],
			),
			fact("no citation", none(), &[]),
			fact("outside", none(), &[(1, 1), (9, 10)]),
			fact(" ", none(), &[(1, 1)]),
			fact(&"x".repeat(1024), none(), &[(1, 1)]),
			fact("many citations", none(), &[(1, 1), (2, 2), (3, 3)]),
			inverted,
			fact("also kept", none(), &[(9, 9)]),
		]);

		assert_eq!(
			admitted.dropped(),
			[
				(1, DropReason::MissingEvidence),
				(2, DropReason::CitationOutOfRange),
				(3, DropReason::Content(Invalid::EmptyText)),
				(4, DropReason::Content(Invalid::UnitBytesExceeded)),
				(5, DropReason::Content(Invalid::TooManyEvidence)),
				(6, DropReason::Content(Invalid::InvertedTimeRange)),
			]
			.map(|(index, reason)| Dropped { index, reason })
		);
		assert!(
			admitted
				.facts
				.iter()
				.all(|fact| fact.verification == Verification::Recorded)
		);
		let incomplete = !admitted.dropped().is_empty();
		let mut episode = Episode::default();
		episode.merge(admitted.facts, incomplete);
		assert_eq!(episode.status(), "partial");
		let texts: Vec<_> = episode.facts.iter().map(|fact| &fact.text).collect();
		assert_eq!(texts, ["kept", "also kept"]);

		let repaired = admit(vec![fact(
			"kept",
			json!([{"name":"K","category":"c","aliases":["k"]}]),
			&[(1, 1)],
		)]);
		let incomplete = !repaired.dropped().is_empty();
		let mut episode = Episode::default();
		episode.merge(repaired.facts, incomplete);
		assert_eq!(episode.status(), "complete");
	}

	#[test]
	fn facts_beyond_the_closing_bound_are_dropped() {
		let facts = (0..Answer::MAX_FACTS + 1)
			.map(|index| fact(&format!("fact {index}"), json!([]), &[(1, 1)]))
			.collect();
		let admitted = admit(facts);
		assert_eq!(admitted.facts.len(), Answer::MAX_FACTS);
		assert_eq!(
			admitted.dropped(),
			[Dropped {
				index: Answer::MAX_FACTS,
				reason: DropReason::FactBoundExceeded
			}]
		);
	}

	/// `max_evidence` is 2, so repeated citations must not count against it.
	#[test]
	fn only_exactly_repeated_citations_are_removed() {
		let ranges = |ranges: &[(u64, u64)]| {
			admit(vec![fact("a fact", json!([]), ranges)])
				.facts
				.remove(0)
				.evidence
				.into_iter()
				.map(|evidence| match evidence {
					Evidence::JournalRange {
						from_seq,
						through_seq,
						..
					} => (from_seq, through_seq),
					other => panic!("unexpected evidence {other:?}"),
				})
				.collect::<Vec<_>>()
		};
		assert_eq!(ranges(&[(3, 4), (1, 2), (3, 4), (1, 2)]), [(3, 4), (1, 2)]);
		assert_eq!(ranges(&[(1, 3), (2, 4)]), [(1, 3), (2, 4)]);
		assert_eq!(ranges(&[(1, 2), (3, 4)]), [(1, 2), (3, 4)]);
	}

	#[test]
	fn mcp_error_results_cannot_support_memory() {
		let entries = [
			tool(
				1,
				"read_document",
				json!({"is_error":true,"content":[{"type":"text","text":"Access denied"}]}),
			),
			tool(
				2,
				"read_document",
				json!({"isError":true,"content":[{"type":"text","text":"Document missing"}]}),
			),
			tool(
				3,
				"read_document",
				json!({"isError":false,"content":[{"type":"text","text":"Document text"}]}),
			),
		];
		assert_eq!(eligible_ranges(&entries, &Coverage::default()), [3..=3]);
	}

	#[test]
	fn media_bearing_prefixes_are_ineligible_even_with_all_the_text_tool_results() {
		use crate::model::WireApi;
		for (wire, mut body) in [
			(
				WireApi::Chat,
				json!({"messages":[
					{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]},
					{"role":"tool","tool_call_id":"read","content":"text"}
				]}),
			),
			(
				WireApi::Chat,
				json!({"messages":[
					{"role":"user","content":[{"type":"input_audio","input_audio":{"format":"wav","data":"AA=="}}]},
					{"role":"tool","tool_call_id":"read","content":"text"}
				]}),
			),
			(
				WireApi::Responses,
				json!({"input":[
					{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]},
					{"type":"function_call_output","call_id":"read","output":"text"}
				]}),
			),
			(
				WireApi::Responses,
				json!({"input":[
					{"type":"function_call_output","call_id":"page","output":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]},
					{"type":"function_call_output","call_id":"read","output":"text"}
				]}),
			),
		] {
			body["model"] = json!("example");
			let stored = WireRequest {
				provider: "openrouter".into(),
				wire,
				body: body.to_string(),
				session: None,
			};
			assert!(!stored.has_tool_results(&["read"]));
			assert!(
				stored
					.append_user(wire, "openrouter", "example", "extract")
					.unwrap()
					.is_none()
			);
		}
	}

	#[test]
	fn replay_inserts_one_message_without_rewriting_the_provider_prefix() {
		use crate::model::WireApi;
		let mut original = json!({
			"model": "example",
			"messages": [
				{"role":"system","content":"salted instructions"},
				{"role":"tool","tool_call_id":"c","content":"data"}
			],
			"prompt_cache_key": "session",
			"tools": [{"type": "function"}],
			"max_tokens": 16384
		});
		let wire = WireRequest {
			provider: "openrouter".into(),
			wire: WireApi::Chat,
			body: original.to_string(),
			session: None,
		};
		assert!(wire.has_tool_results(&["c"]));
		assert!(!wire.has_tool_results(&["unseen"]));
		assert!(
			wire.append_user(
				WireApi::Chat,
				"openrouter",
				"different-model",
				"extract facts"
			)
			.unwrap()
			.is_none()
		);
		let mut appended = wire
			.append_user(WireApi::Chat, "openrouter", "example", "extract facts")
			.unwrap()
			.unwrap();
		assert_eq!(
			appended["messages"].as_array_mut().unwrap().pop(),
			Some(json!({"role":"user","content":"extract facts"}))
		);
		assert_eq!(wire.body, original.to_string());
		original.as_object_mut().unwrap().remove("max_tokens");
		original["transforms"] = json!([]);
		original["plugins"] = json!([{"id":"context-compression","enabled":false}]);
		assert_eq!(appended, original);
	}

	/// A request with cache breakpoints sends a result as one text part; it
	/// still counts as the result the Journal cites.
	#[test]
	fn marked_results_stay_replayable_on_both_wires() {
		use crate::model::WireApi;
		for (wire, part) in [
			(
				WireApi::Responses,
				json!({"type":"input_text","text":"data","prompt_cache_breakpoint":{"mode":"explicit"}}),
			),
			(
				WireApi::Chat,
				json!({"type":"text","text":"data","cache_control":{"type":"ephemeral"}}),
			),
		] {
			let stored = |output: serde_json::Value| WireRequest {
				provider: "openrouter".into(),
				wire,
				body: match wire {
					WireApi::Responses => json!({"model":"example","input":[
						{"type":"function_call_output","call_id":"read","output":output}
					]}),
					WireApi::Chat => json!({"model":"example","messages":[
						{"role":"tool","tool_call_id":"read","content":output}
					]}),
				}
				.to_string(),
				session: None,
			};
			let mut empty = part.clone();
			empty["text"] = json!("");
			assert!(stored(json!([part])).has_tool_results(&["read"]));
			assert!(!stored(json!([part, part])).has_tool_results(&["read"]));
			assert!(!stored(json!([])).has_tool_results(&["read"]));
			assert!(!stored(json!([empty])).has_tool_results(&["read"]));
		}
	}

	/// Claude and Gemini return reasoning items whose parts are not message
	/// text. They replay as they are; anything outside their shape does not.
	#[test]
	fn replayed_reasoning_items_keep_the_prefix_and_carry_no_media() {
		use crate::model::WireApi;
		let stored = |reasoning: &serde_json::Value| WireRequest {
			provider: "openrouter".into(),
			wire: WireApi::Responses,
			body: json!({"model":"example","input":[
				reasoning,
				{"type":"function_call","call_id":"read","name":"file_read","arguments":"{}"},
				{"type":"function_call_output","call_id":"read","output":"data"}
			]})
			.to_string(),
			session: None,
		};
		for reasoning in [
			json!({"type":"reasoning","id":"rs_1","summary":[],"content":[{"type":"reasoning_text","text":"thought"}],"signature":"sig","format":"anthropic-claude-v1"}),
			json!({"type":"reasoning","id":"rs_2","summary":[{"type":"summary_text","text":"summary"}],"encrypted_content":"opaque","format":"google-gemini-v1"}),
		] {
			let wire = stored(&reasoning);
			assert!(wire.has_tool_results(&["read"]), "{reasoning}");
			let replay = wire
				.append_user(WireApi::Responses, "openrouter", "example", "extract")
				.unwrap()
				.unwrap();
			assert_eq!(replay["input"][0], reasoning);
		}
		for (field, value) in [
			(
				"content",
				json!([{"type":"input_image","image_url":"data:image/png;base64,AA=="}]),
			),
			("image_url", json!("data:image/png;base64,AA==")),
		] {
			let mut open = json!({"type":"reasoning","id":"rs_1","summary":[]});
			open[field] = value;
			assert!(!stored(&open).has_tool_results(&["read"]), "{open}");
		}
	}

	#[test]
	fn legacy_responses_replay_preserves_reasoning_and_drops_the_output_cap() {
		use crate::model::WireApi;
		for provider in ["openrouter", "chatgpt"] {
			let captured = json!({
				"model":"example", "input":[{"role":"developer","content":"original"}],
				"max_output_tokens": 8192, "reasoning":{"effort":"high"}
			});
			let wire: WireRequest = serde_json::from_value(json!({
				"provider":provider, "wire":"responses", "body":captured.to_string(), "session":"saved"
			}))
			.unwrap();
			let replay = wire
				.append_user(WireApi::Responses, provider, "example", "extract facts")
				.unwrap()
				.unwrap();
			assert!(replay.get("max_output_tokens").is_none());
			assert_eq!(replay["input"][0], captured["input"][0]);
			assert_eq!(replay["input"][1]["content"][0]["text"], "extract facts");
			assert_eq!(replay["reasoning"], captured["reasoning"]);
			if provider == "openrouter" {
				assert_eq!(replay["truncation"], "disabled");
				assert_eq!(
					replay["plugins"],
					json!([{"id":"context-compression","enabled":false}])
				);
			} else {
				assert!(replay.get("plugins").is_none() && replay.get("truncation").is_none());
			}
		}
	}
}
