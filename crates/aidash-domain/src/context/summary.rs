//! Execution Summary: the bounded, structured, merge-only Summary Stage output.
use super::{ContextEvent, HistoryEntry};
use crate::agent_result::{Recorded, payload};
use crate::registry::EntityRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const SUMMARY_VERSION: u8 = 1;
const MAX_ITEM_ID: usize = 64;
/// Characters of a person's request or response a summary copies.
const MAX_PERSON_TEXT: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryItem {
	pub id: String,
	pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedItem {
	pub id: String,
	pub resolved_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
	/// Path, artifact ID or record reference exactly as it appeared in history.
	pub reference: String,
	/// Revision or digest when history stated one; otherwise empty.
	pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerificationRef {
	/// Tool call ID or evidence reference from history. Never a model claim.
	pub reference: String,
	pub outcome: String,
}

/// Model-generated part of an Execution Summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryContent {
	pub intent: String,
	pub constraints: Vec<SummaryItem>,
	pub decisions: Vec<String>,
	pub unresolved: Vec<SummaryItem>,
	/// Previous constraints or unresolved items explicitly closed by this merge.
	pub resolved: Vec<ResolvedItem>,
	pub artifacts: Vec<ArtifactRef>,
	pub verification: Vec<VerificationRef>,
}

/// Model-authored labels and prose. Evidence and the intent are copied by code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryDraft {
	retained: Vec<String>,
	labels: Vec<CallLabel>,
	prose: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallLabel {
	call_id: String,
	label: String,
}

/// Exact Context Journal range included in the summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummarySource {
	pub from_seq: u64,
	pub through_seq: u64,
	/// Inclusive journal sequence ranges absorbed by this summary and every
	/// summary it merged. Entries pruned between them were never absorbed.
	pub absorbed: Vec<[u64; 2]>,
	/// Digest of the projection entries absorbed by the latest merge.
	pub entries_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryLink {
	pub through_seq: u64,
	pub digest: String,
}

impl SummarySource {
	/// Whether the journal entry at `seq` was included in the summary.
	pub fn absorbs(&self, seq: u64) -> bool {
		self.absorbed
			.iter()
			.any(|[from, through]| (*from..=*through).contains(&seq))
	}
}

/// Sources whose authority the summarized text depends on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryDependencies {
	pub message_ids: BTreeSet<crate::ids::MessageId>,
	pub tool_call_ids: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SummaryProvider {
	pub model: EntityRef,
	pub definition_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionSummary {
	pub version: u8,
	pub content: SummaryContent,
	pub source: SummarySource,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub previous: Option<SummaryLink>,
	pub dependencies: SummaryDependencies,
	pub policy_version: String,
	pub provider: SummaryProvider,
	pub digest: String,
}

/// Why a summary candidate was not adopted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
	#[error("summary output is not valid structured JSON")]
	Malformed,
	#[error("summary intent is empty")]
	EmptyGoal,
	#[error("summary changed the previous intent")]
	ChangedGoal,
	#[error("summary item IDs must be unique, non-empty and at most 64 bytes")]
	InvalidItem,
	#[error("summary dropped previous item {0} without resolving it")]
	DroppedItem(String),
	#[error("summary changed previous item {0} without resolving it")]
	ChangedItem(String),
	#[error("summary resolved item {0} without a tool call from this merge as evidence")]
	UnprovenResolution(String),
	#[error("summary resolved item {0} but kept it active")]
	ResolvedItemActive(String),
	#[error("summary dropped or changed previous resolution {0}")]
	DroppedResolution(String),
	#[error("summary verification {0} names no tool call from its history")]
	UnprovenVerification(String),
	#[error("summary verification {0} states an outcome its tool result does not")]
	UnprovenOutcome(String),
	#[error("summary dropped or changed previous verification {0}")]
	DroppedVerification(String),
	#[error("summary dropped or changed previous decision {0}")]
	DroppedDecision(usize),
	#[error("summary artifact {0} does not appear in its history")]
	UnprovenArtifact(String),
	#[error("summary dropped previous artifact {0} without a newer revision from its history")]
	DroppedArtifact(String),
	#[error("summary exceeds its {0}-token bound")]
	Oversized(u32),
	#[error("summary did not reduce the complete request")]
	NotReduced,
}

impl Rejection {
	pub fn label(&self) -> &'static str {
		match self {
			Self::Malformed => "malformed",
			Self::EmptyGoal => "empty_goal",
			Self::ChangedGoal => "changed_goal",
			Self::InvalidItem => "invalid_item",
			Self::DroppedItem(_) => "dropped_item",
			Self::ChangedItem(_) => "changed_item",
			Self::UnprovenResolution(_) => "unproven_resolution",
			Self::ResolvedItemActive(_) => "resolved_item_active",
			Self::DroppedResolution(_) => "dropped_resolution",
			Self::UnprovenVerification(_) => "unproven_verification",
			Self::UnprovenOutcome(_) => "unproven_outcome",
			Self::DroppedVerification(_) => "dropped_verification",
			Self::DroppedDecision(_) => "dropped_decision",
			Self::UnprovenArtifact(_) => "unproven_artifact",
			Self::DroppedArtifact(_) => "dropped_artifact",
			Self::Oversized(_) => "oversized",
			Self::NotReduced => "not_reduced",
		}
	}
}

impl SummaryContent {
	/// Stable identifiers the model must retain when merging a prior summary.
	pub fn retained_ids(previous: Option<&ExecutionSummary>) -> Vec<String> {
		let Some(previous) = previous else {
			return vec![];
		};
		let content = &previous.content;
		content
			.constraints
			.iter()
			.map(|item| format!("constraint:{}", item.id))
			.chain(
				content
					.unresolved
					.iter()
					.map(|item| format!("unresolved:{}", item.id)),
			)
			.chain(
				content
					.resolved
					.iter()
					.map(|item| format!("resolved:{}", item.id)),
			)
			.chain((0..content.decisions.len()).map(|i| format!("decision:{i}")))
			.chain((0..content.artifacts.len()).map(|i| format!("artifact:{i}")))
			.chain((0..content.verification.len()).map(|i| format!("verification:{i}")))
			.collect()
	}

	/// Construct the summary from source events, accepting model prose and
	/// per-call labels only. Unsupported labels are ignored; omitting an earlier
	/// item rejects the merge so no accumulated state is silently lost.
	pub fn from_draft(
		text: &str,
		intent: &str,
		previous: Option<&ExecutionSummary>,
		absorbed: &[HistoryEntry],
	) -> Result<Self, Rejection> {
		let draft: SummaryDraft =
			serde_json::from_str(text.trim()).map_err(|_| Rejection::Malformed)?;
		for id in Self::retained_ids(previous) {
			if !draft.retained.contains(&id) {
				return Err(Rejection::DroppedItem(id));
			}
		}
		let mut content = previous
			.map(|item| item.content.clone())
			.unwrap_or_else(|| Self {
				intent: intent.to_owned(),
				constraints: vec![],
				decisions: vec![],
				unresolved: vec![],
				resolved: vec![],
				artifacts: vec![],
				verification: vec![],
			});
		if content.intent.trim().is_empty() {
			return Err(Rejection::EmptyGoal);
		}
		if !draft.prose.trim().is_empty() {
			content.decisions.push(draft.prose);
		}
		let mut large_results: Option<(u64, u64)> = None;
		for entry in absorbed {
			match &entry.event {
				ContextEvent::Human {
					request, response, ..
				} => {
					let response = match response {
						Value::String(text) => text.clone(),
						other => other.to_string(),
					};
					for (kind, text) in [("request", request.clone()), ("response", response)] {
						if text.trim().is_empty() {
							continue;
						}
						// The Human event stays verbatim in the projection; a long
						// text is copied as a bounded excerpt and its Journal
						// sequence, so it cannot outgrow the summary.
						let text = if text.chars().count() > MAX_PERSON_TEXT {
							let excerpt: String = text.chars().take(MAX_PERSON_TEXT).collect();
							format!(
								"{excerpt}… [full {kind} in Context Journal sequence {}]",
								entry.seq
							)
						} else {
							text
						};
						content.constraints.push(SummaryItem {
							id: format!("journal-{}-{kind}", entry.seq),
							text,
						});
					}
				}
				ContextEvent::Tool { call, result, .. } if can_support_summary(call) => {
					if let Some(label) = draft.labels.iter().find(|item| {
						item.call_id == call.id
							&& !item.label.trim().is_empty()
							&& item.label.len() <= 256
					}) {
						content
							.decisions
							.push(format!("{}: {}", call.id, label.label));
					}
					// A running command reports a null `exit_code`, and `holds`
					// matches only a string or a number: any other field is no
					// outcome.
					let data = payload(result);
					let outcome = ["exit_code", "status", "error"]
						.iter()
						.find_map(|key| {
							data.get(*key)
								.filter(|value| value.is_string() || value.is_number())
						})
						.unwrap_or(data);
					let text = match outcome {
						Value::String(value) => value.clone(),
						_ => outcome.to_string(),
					};
					let short = !text.is_empty() && text.len() <= 128;
					if short {
						if failed_result(result) {
							content
								.decisions
								.push(format!("{} outcome: {}", call.id, text));
						} else {
							content.verification.push(VerificationRef {
								reference: call.id.clone(),
								outcome: text,
							});
						}
					}
					// An error whose quoted words were cut is short by its status alone.
					if !short || crate::agent_result::has_offloaded_quote(result) {
						large_results = Some(match large_results {
							Some((first, _)) => (first, entry.seq),
							None => (entry.seq, entry.seq),
						});
					}
				}
				_ => {}
			}
		}
		if let Some((first, last)) = large_results {
			content.decisions.push(format!(
				"Full tool results remain in Context Journal sequences {first} through {last}."
			));
		}
		let encoded = serde_json::to_string(&content).map_err(|_| Rejection::Malformed)?;
		// This is constructed state, not provider output. Validate the merge
		// without applying the model's output-token limit to its JSON bytes.
		Self::parse(&encoded, previous, absorbed, u32::MAX)
	}

	/// Bound accumulated, expendable history in the same byte unit as context
	/// fitting. Retained facts and Journal pointers remain even if they alone
	/// exceed the budget; the caller still checks overall request reduction.
	pub fn trim_history(&mut self, budget_bytes: usize) -> Result<(), Rejection> {
		loop {
			let size = serde_json::to_string(self)
				.map_err(|_| Rejection::Malformed)?
				.len();
			if size <= budget_bytes {
				return Ok(());
			}
			if let Some(index) = self.decisions.iter().position(|decision| {
				!decision.starts_with("Full tool results remain in Context Journal sequences ")
			}) {
				self.decisions.remove(index);
			} else if !self.verification.is_empty() {
				self.verification.remove(0);
			} else {
				return Ok(());
			}
		}
	}
	/// Parse provider text and enforce the merge contract against the previous
	/// summary and the `absorbed` history. Size reduction of the complete
	/// request is checked by the caller.
	pub fn parse(
		text: &str,
		previous: Option<&ExecutionSummary>,
		absorbed: &[HistoryEntry],
		max_tokens: u32,
	) -> Result<Self, Rejection> {
		let content: Self = serde_json::from_str(text.trim()).map_err(|_| Rejection::Malformed)?;
		if content.intent.trim().is_empty() {
			return Err(Rejection::EmptyGoal);
		}
		// The intent is accumulated state the absorbed events no longer show;
		// a later merge copies it verbatim.
		if previous.is_some_and(|previous| previous.content.intent != content.intent) {
			return Err(Rejection::ChangedGoal);
		}
		let mut ids = BTreeSet::new();
		for item in content.constraints.iter().chain(&content.unresolved) {
			if item.id.trim().is_empty()
				|| item.id.len() > MAX_ITEM_ID
				|| item.text.trim().is_empty()
				|| !ids.insert(item.id.as_str())
			{
				return Err(Rejection::InvalidItem);
			}
		}
		// Only tool calls this merge absorbs are evidence; model text never is.
		let evidence: BTreeMap<&str, &Value> = absorbed
			.iter()
			.filter_map(|entry| match &entry.event {
				ContextEvent::Tool { call, result, .. } if can_support_summary(call) => {
					Some((call.id.as_str(), result))
				}
				_ => None,
			})
			.collect();
		let resolved = content
			.resolved
			.iter()
			.map(|item| {
				if item.resolved_by.trim().is_empty() {
					Err(Rejection::InvalidItem)
				} else if evidence
					.get(item.resolved_by.as_str())
					.is_none_or(|result| failed_result(result))
					&& !previous.is_some_and(|previous| previous.content.resolved.contains(item))
				{
					// A carried resolution was proven when it was merged; a
					// failed call proves nothing.
					Err(Rejection::UnprovenResolution(item.id.clone()))
				} else {
					Ok(item.id.as_str())
				}
			})
			.collect::<Result<BTreeSet<_>, _>>()?;
		// A resolution closes its item. The model view omits `resolved`, so a
		// resolved ID left active could carry rewritten requirement text.
		if let Some(id) = resolved.iter().find(|id| ids.contains(**id)) {
			return Err(Rejection::ResolvedItemActive((*id).to_owned()));
		}
		// Resolutions accumulate: a retired ID stays retired, so it can never
		// return as an active item with new text.
		if let Some(dropped) = previous.and_then(|previous| {
			previous
				.content
				.resolved
				.iter()
				.find(|item| !content.resolved.contains(item))
		}) {
			return Err(Rejection::DroppedResolution(dropped.id.clone()));
		}
		// A verification names an absorbed tool call and quotes a complete value
		// of its result as the outcome, or is carried unchanged from the
		// previous summary, which validated it when it was merged. A model claim
		// such as "tests passed" is never an outcome by itself, and a failed
		// call verifies nothing whatever its result text says.
		for verification in &content.verification {
			if previous.is_some_and(|previous| previous.content.verification.contains(verification))
			{
				continue;
			}
			let Some(result) = evidence.get(verification.reference.as_str()) else {
				return Err(Rejection::UnprovenVerification(
					verification.reference.clone(),
				));
			};
			let data = payload(result);
			let written = data.to_string();
			if failed_result(result)
				|| (!holds(data, &verification.outcome) && written != verification.outcome)
			{
				return Err(Rejection::UnprovenOutcome(verification.reference.clone()));
			}
		}
		// The checked events left the projection with the earlier merge, so a
		// previous verification is its only model-visible record: keep it.
		if let Some(previous) = previous
			&& let Some(dropped) = previous
				.content
				.verification
				.iter()
				.find(|verification| !content.verification.contains(verification))
		{
			return Err(Rejection::DroppedVerification(dropped.reference.clone()));
		}
		// Like a verification, an earlier decision left the projection with the
		// merge that recorded it: the summary is its only model-visible record.
		if let Some(previous) = previous
			&& let Some(index) = previous
				.content
				.decisions
				.iter()
				.position(|decision| !content.decisions.contains(decision))
		{
			return Err(Rejection::DroppedDecision(index));
		}
		// An artifact is carried unchanged from the previous summary, or one
		// absorbed event states its reference and any revision; the model never
		// invents a path, ID or revision.
		let mut updated = BTreeSet::new();
		for artifact in &content.artifacts {
			if artifact.reference.trim().is_empty() {
				return Err(Rejection::InvalidItem);
			}
			if previous.is_some_and(|previous| previous.content.artifacts.contains(artifact)) {
				continue;
			}
			if !absorbed.iter().any(|entry| states(&entry.event, artifact)) {
				return Err(Rejection::UnprovenArtifact(artifact.reference.clone()));
			}
			// Only a stated revision supersedes; a bare mention keeps the
			// previous revision.
			if !artifact.revision.is_empty() {
				updated.insert(artifact.reference.as_str());
			}
		}
		// A previous artifact stays unless this merge's history states a newer
		// revision of the same reference.
		if let Some(previous) = previous
			&& let Some(dropped) = previous.content.artifacts.iter().find(|artifact| {
				!content.artifacts.contains(artifact)
					&& !updated.contains(artifact.reference.as_str())
			}) {
			return Err(Rejection::DroppedArtifact(dropped.reference.clone()));
		}
		if let Some(previous) = previous {
			// A retained item keeps its list and exact text; only an explicit
			// resolution, which removes the item, may close it.
			for (current, items) in [
				(&content.constraints, &previous.content.constraints),
				(&content.unresolved, &previous.content.unresolved),
			] {
				for item in items {
					if resolved.contains(item.id.as_str()) {
						continue;
					}
					if !ids.contains(item.id.as_str()) {
						return Err(Rejection::DroppedItem(item.id.clone()));
					}
					if !current.contains(item) {
						return Err(Rejection::ChangedItem(item.id.clone()));
					}
				}
			}
		}
		if super::estimated_tokens(
			&serde_json::to_string(&content).map_err(|_| Rejection::Malformed)?,
		) > max_tokens as usize
		{
			return Err(Rejection::Oversized(max_tokens));
		}
		Ok(content)
	}

	/// OpenRouter structured-output request for the content schema.
	pub fn response_format() -> Value {
		json!({"type":"json_schema","json_schema":{"name":"execution_summary","strict":true,"schema":{
			"type":"object","additionalProperties":false,
			"required":["retained","labels","prose"],
			"properties":{
				"retained":{"type":"array","items":{"type":"string"}},
				"labels":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["call_id","label"],"properties":{"call_id":{"type":"string"},"label":{"type":"string"}}}},
				"prose":{"type":"string"}
			}
		}}})
	}
}

/// Events the Summary Stage may absorb: tool results, whose sources the
/// summary tracks as dependencies, and the Native `Assistant` event that
/// opens their Model Turn, which is absorbed whole. Human answers,
/// corrections, continuation markers and media observations, whose source
/// messages a summary could not recheck, always stay verbatim in the
/// projection.
pub fn absorbable(event: &ContextEvent) -> bool {
	matches!(
		event,
		ContextEvent::Tool { .. } | ContextEvent::Assistant { .. }
	)
}

/// A successful Memory Lookup proves only that the Run read suggestions.
/// Copying one into a summary must never turn it into evidence (ADR 0282).
fn can_support_summary(call: &crate::provider::ToolCall) -> bool {
	call.name != crate::tool::BuiltinTool::MemoryLookup.name()
}

/// A call that did not succeed: its stored result holds no `data`.
fn failed_result(result: &Value) -> bool {
	Recorded::read(result).and_then(Recorded::data).is_none()
}

/// Whether one absorbed tool event states `artifact`: a complete scalar in its
/// call arguments or result equals the reference and, when one is given,
/// another equals the revision. A value that merely contains one, such as
/// `src/parser.rs.bak` for `src/parser.rs`, is no evidence, and a failed call
/// produced nothing even though its arguments name the artifact.
fn states(event: &ContextEvent, artifact: &ArtifactRef) -> bool {
	let ContextEvent::Tool { call, result, .. } = event else {
		return false;
	};
	if !can_support_summary(call) || failed_result(result) {
		return false;
	}
	let stated = |value: &str| holds(&call.arguments, value) || holds(payload(result), value);
	stated(&artifact.reference) && (artifact.revision.is_empty() || stated(&artifact.revision))
}

fn holds(value: &Value, scalar: &str) -> bool {
	match value {
		Value::String(text) => text == scalar,
		Value::Number(number) => number.to_string() == scalar,
		Value::Array(values) => values.iter().any(|value| holds(value, scalar)),
		Value::Object(fields) => fields.values().any(|value| holds(value, scalar)),
		Value::Bool(_) | Value::Null => false,
	}
}

pub fn entries_digest(entries: &[HistoryEntry]) -> String {
	crate::registry::rules::digest(&json!(entries))
}

impl ExecutionSummary {
	/// Compose an adopted summary from validated content. `absorbed` must be
	/// non-empty and strictly ordered; the merged range starts at the previous
	/// summary.
	pub fn merge(
		content: SummaryContent,
		previous: Option<&ExecutionSummary>,
		absorbed: &[HistoryEntry],
		mut dependencies: SummaryDependencies,
		policy_version: &str,
		provider: SummaryProvider,
	) -> crate::Result<Self> {
		let (Some(first), Some(last)) = (absorbed.first(), absorbed.last()) else {
			return Err(crate::Error::Invalid(
				"summary merge requires absorbed history".into(),
			));
		};
		if absorbed.windows(2).any(|pair| pair[0].seq >= pair[1].seq) {
			return Err(crate::Error::Invalid(
				"summary merge requires strictly ordered history".into(),
			));
		}
		if let Some(previous) = previous {
			if first.seq <= previous.source.through_seq {
				return Err(crate::Error::Invalid(
					"summary merge overlaps the previous summary range".into(),
				));
			}
			dependencies
				.message_ids
				.extend(previous.dependencies.message_ids.iter().copied());
			dependencies
				.tool_call_ids
				.extend(previous.dependencies.tool_call_ids.iter().cloned());
		}
		let mut ranges = previous.map_or_else(Vec::new, |p| p.source.absorbed.clone());
		for entry in absorbed {
			match ranges.last_mut() {
				Some(range) if range[1] + 1 == entry.seq => range[1] = entry.seq,
				_ => ranges.push([entry.seq, entry.seq]),
			}
		}
		let mut summary = Self {
			version: SUMMARY_VERSION,
			content,
			source: SummarySource {
				from_seq: previous.map_or(first.seq, |p| p.source.from_seq),
				through_seq: last.seq,
				absorbed: ranges,
				entries_digest: entries_digest(absorbed),
			},
			previous: previous.map(|p| SummaryLink {
				through_seq: p.source.through_seq,
				digest: p.digest.clone(),
			}),
			dependencies,
			policy_version: policy_version.into(),
			provider,
			digest: String::new(),
		};
		summary.digest = crate::registry::rules::digest(&serde_json::to_value(&summary)?);
		Ok(summary)
	}

	/// Provider-visible form. Provenance and authority data stay out of it.
	pub fn model_view(&self) -> Value {
		let content = &self.content;
		json!({
			"intent": content.intent,
			"constraints": content.constraints,
			"decisions": content.decisions,
			"unresolved": content.unresolved,
			"artifacts": content.artifacts,
			"verification": content.verification,
			"covers_history_seq": [self.source.from_seq, self.source.through_seq],
		})
	}
}

#[cfg(test)]
mod tests;
