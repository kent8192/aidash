//! Pure domain contracts, total ordering, and host validation gate for
//! Dreaming Memory Reconciliation (ADR 0262).
use super::{
	Learning, TimeRange,
	documents::{MemoryScope, ProvenanceRef},
};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Default minimum confidence (in millionths) required for automatic
/// Fact Supersession or Verified counter-evidence attachment.
pub const DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS: u32 = 850_000;

/// Namespace UUID for deterministic host-assigned Episode Fact identities.
const FACT_ID_NAMESPACE: Uuid = Uuid::from_u128(0x7c8d_3b4a_9c1e_4f20_a8b5_1d3e_9f42_0252);

/// Cap reconciliation calls to 25% of a scope's daily Dreaming allowance so
/// reconciliation never starves Phase 1 extraction (minimum 1 when limit >= 1).
pub fn reconciliation_call_budget(daily_limit: i64) -> i64 {
	if daily_limit <= 0 {
		0
	} else {
		(daily_limit / 4).max(1)
	}
}

/// Deterministic host identity for one structured Episode Fact extracted from
/// `(source_id, source_revision, scope, ordinal, text)`. A source revision can be
/// extracted again, so the text keeps a verdict on one fact from reaching another
/// one that took its place.
pub fn episode_fact_id(
	source_id: Uuid,
	source_revision: i64,
	scope: &MemoryScope,
	ordinal: usize,
	text: &str,
) -> Uuid {
	let scope_key = serde_json::to_string(scope).unwrap_or_default();
	let name = format!("{source_id}:{source_revision}:{scope_key}:{ordinal}:{text}");
	Uuid::new_v5(&FACT_ID_NAMESPACE, name.as_bytes())
}

/// Canonical order-independent key for a pair of Episode Fact identities.
pub fn pair_key(a: Uuid, b: Uuid) -> String {
	if a <= b {
		format!("{a}:{b}")
	} else {
		format!("{b}:{a}")
	}
}

/// Enforcement mode for Memory Reconciliation on a Dreaming route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationMode {
	#[default]
	Enforce,
	Shadow,
}

impl ReconciliationMode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Enforce => "enforce",
			Self::Shadow => "shadow",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"enforce" => Ok(Self::Enforce),
			"shadow" => Ok(Self::Shadow),
			_ => Err(Error::Invalid("invalid reconciliation mode".into())),
		}
	}
}

/// Persisted kind of Fact Supersession.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum VerdictKind {
	Supersede,
	Duplicate,
}

impl VerdictKind {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Supersede => "supersede",
			Self::Duplicate => "duplicate",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"supersede" => Ok(Self::Supersede),
			"duplicate" => Ok(Self::Duplicate),
			_ => Err(Error::Invalid("invalid supersession verdict kind".into())),
		}
	}
}

/// Role of a provenance tuple attached to a Fact Supersession.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceRole {
	Winner,
	Loser,
	Support,
}

impl ProvenanceRole {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Winner => "winner",
			Self::Loser => "loser",
			Self::Support => "support",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"winner" => Ok(Self::Winner),
			"loser" => Ok(Self::Loser),
			"support" => Ok(Self::Support),
			_ => Err(Error::Invalid(
				"invalid supersession provenance role".into(),
			)),
		}
	}
}

/// Typed, non-free-text reason code persisted on verdicts and counter-evidence.
/// Avoiding free-text rationale prevents erased source text from leaking into
/// reconciliation metadata.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
	NewerSourceRevision,
	ExplicitReversal,
	SemanticDuplicate,
	VerifiedConflict,
	InsufficientEvidence,
	UncoveredCondition,
	AuthorityHierarchyBlocked,
	CrossNodeDifference,
	TemporalOrderInvalid,
	PinnedByHuman,
}

impl ReasonCode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::NewerSourceRevision => "newer_source_revision",
			Self::ExplicitReversal => "explicit_reversal",
			Self::SemanticDuplicate => "semantic_duplicate",
			Self::VerifiedConflict => "verified_conflict",
			Self::InsufficientEvidence => "insufficient_evidence",
			Self::UncoveredCondition => "uncovered_condition",
			Self::AuthorityHierarchyBlocked => "authority_hierarchy_blocked",
			Self::CrossNodeDifference => "cross_node_difference",
			Self::TemporalOrderInvalid => "temporal_order_invalid",
			Self::PinnedByHuman => "pinned_by_human",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"newer_source_revision" => Ok(Self::NewerSourceRevision),
			"explicit_reversal" => Ok(Self::ExplicitReversal),
			"semantic_duplicate" => Ok(Self::SemanticDuplicate),
			"verified_conflict" => Ok(Self::VerifiedConflict),
			"insufficient_evidence" => Ok(Self::InsufficientEvidence),
			"uncovered_condition" => Ok(Self::UncoveredCondition),
			"authority_hierarchy_blocked" => Ok(Self::AuthorityHierarchyBlocked),
			"cross_node_difference" => Ok(Self::CrossNodeDifference),
			"temporal_order_invalid" => Ok(Self::TemporalOrderInvalid),
			"pinned_by_human" => Ok(Self::PinnedByHuman),
			_ => Err(Error::Invalid("invalid reconciliation reason code".into())),
		}
	}
}

/// Source authority hierarchy preventing lower-authority automated facts from
/// silently superseding human or published facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceAuthority {
	External,
	Run,
	Message,
	Drive,
	Deliverable,
	HumanResponse,
}

impl SourceAuthority {
	pub fn from_source_kind(kind: &str) -> Self {
		match kind {
			"response" | "human_response" => Self::HumanResponse,
			"deliverable" => Self::Deliverable,
			"drive" => Self::Drive,
			"message" => Self::Message,
			"run" => Self::Run,
			_ => Self::External,
		}
	}

	pub fn rank(self) -> u8 {
		match self {
			Self::External => 0,
			Self::Run => 1,
			Self::Message => 2,
			Self::Drive | Self::Deliverable => 3,
			Self::HumanResponse => 4,
		}
	}

	/// Automated lower-authority sources (`run`, `external`) cannot automatically
	/// supersede higher-authority human or published sources.
	pub fn can_supersede(self, target: Self) -> bool {
		self.rank() >= target.rank()
	}
}

/// One eligible structured Episode Fact evaluated during Memory Reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeFactRecord {
	pub fact_id: Uuid,
	pub document_id: Uuid,
	pub topic: String,
	pub text: String,
	pub learning: Learning,
	pub occurred: Option<TimeRange>,
	pub effective_at: DateTime<Utc>,
	pub source_kind: String,
	pub canonical_source_key: Option<String>,
	pub origin_node: Option<String>,
	pub scope: MemoryScope,
	pub case_id: Uuid,
	pub run_id: Option<Uuid>,
	pub sources: BTreeSet<ProvenanceRef>,
}

/// Host-confirmed Verified amendment eligible only for counter-evidence flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedAmendmentRef {
	pub amendment_id: Uuid,
	pub document_id: Uuid,
	pub topic: String,
	pub wording: String,
	pub applicability: String,
}

/// Condition or exception clause quoted from the older Episode Fact and checked
/// by the host against the loser's literal text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConditionCheck {
	pub quoted_span: String,
	pub covered_or_overridden: bool,
}

/// Raw structured decision returned by the reconciliation judge model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelDecision {
	Supersede {
		winner_fact_id: Uuid,
		loser_fact_id: Uuid,
		reason_code: ReasonCode,
		confidence_millionths: u32,
		loser_conditions: Vec<ConditionCheck>,
	},
	Duplicate {
		canonical_fact_id: Uuid,
		duplicate_fact_id: Uuid,
		reason_code: ReasonCode,
		confidence_millionths: u32,
		mutually_equivalent: bool,
		loser_conditions: Vec<ConditionCheck>,
	},
	VerifiedConflict {
		amendment_id: Uuid,
		fact_id: Uuid,
		reason_code: ReasonCode,
		confidence_millionths: u32,
	},
	Unresolved {
		first_fact_id: Uuid,
		second_fact_id: Uuid,
		reason_code: ReasonCode,
	},
}

/// Complete structured response expected from the reconciliation judge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JudgeBatchOutput {
	pub decisions: Vec<ModelDecision>,
}

impl JudgeBatchOutput {
	/// Strict structured-output JSON schema for reconciliation model calls.
	pub fn response_format() -> Value {
		let uuid_str = json!({"type": "string"});
		let reason_enum = json!({
			"type": "string",
			"enum": [
				"newer_source_revision",
				"explicit_reversal",
				"semantic_duplicate",
				"verified_conflict",
				"insufficient_evidence",
				"uncovered_condition",
				"authority_hierarchy_blocked",
				"cross_node_difference",
				"temporal_order_invalid"
			]
		});
		let condition_array = json!({
			"type": "array",
			"items": {
				"type": "object",
				"additionalProperties": false,
				"required": ["quoted_span", "covered_or_overridden"],
				"properties": {
					"quoted_span": {"type": "string"},
					"covered_or_overridden": {"type": "boolean"}
				}
			}
		});
		json!({
			"type": "json_schema",
			"json_schema": {
				"name": "memory_reconciliation",
				"strict": true,
				"schema": {
					"type": "object",
					"additionalProperties": false,
					"required": ["decisions"],
					"properties": {
						"decisions": {
							"type": "array",
							"items": {
								"anyOf": [
									{
										"type": "object",
										"additionalProperties": false,
										"required": ["kind", "winner_fact_id", "loser_fact_id", "reason_code", "confidence_millionths", "loser_conditions"],
										"properties": {
											"kind": {"const": "supersede"},
											"winner_fact_id": uuid_str,
											"loser_fact_id": uuid_str,
											"reason_code": reason_enum,
											"confidence_millionths": {"type": "integer"},
											"loser_conditions": condition_array
										}
									},
									{
										"type": "object",
										"additionalProperties": false,
										"required": ["kind", "canonical_fact_id", "duplicate_fact_id", "reason_code", "confidence_millionths", "mutually_equivalent", "loser_conditions"],
										"properties": {
											"kind": {"const": "duplicate"},
											"canonical_fact_id": uuid_str,
											"duplicate_fact_id": uuid_str,
											"reason_code": reason_enum,
											"confidence_millionths": {"type": "integer"},
											"mutually_equivalent": {"type": "boolean"},
											"loser_conditions": condition_array
										}
									},
									{
										"type": "object",
										"additionalProperties": false,
										"required": ["kind", "amendment_id", "fact_id", "reason_code", "confidence_millionths"],
										"properties": {
											"kind": {"const": "verified_conflict"},
											"amendment_id": uuid_str,
											"fact_id": uuid_str,
											"reason_code": reason_enum,
											"confidence_millionths": {"type": "integer"}
										}
									},
									{
										"type": "object",
										"additionalProperties": false,
										"required": ["kind", "first_fact_id", "second_fact_id", "reason_code"],
										"properties": {
											"kind": {"const": "unresolved"},
											"first_fact_id": uuid_str,
											"second_fact_id": uuid_str,
											"reason_code": reason_enum
										}
									}
								]
							}
						}
					}
				}
			}
		})
	}
}

/// Host-validated Fact Supersession ready for fenced persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSupersession {
	pub winner_fact_id: Uuid,
	pub winner_document_id: Uuid,
	pub winner_topic: String,
	pub winner_sources: BTreeSet<ProvenanceRef>,
	pub loser_fact_id: Uuid,
	pub loser_document_id: Uuid,
	pub loser_topic: String,
	pub loser_sources: BTreeSet<ProvenanceRef>,
	pub kind: VerdictKind,
	pub reason_code: ReasonCode,
	pub stage: u8,
	pub confidence_millionths: u32,
}

/// Host-validated counter-evidence targeting a host-confirmed Verified amendment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCounterEvidence {
	pub amendment_id: Uuid,
	pub document_id: Uuid,
	pub fact_id: Uuid,
	pub fact_document_id: Uuid,
	pub fact_sources: BTreeSet<ProvenanceRef>,
	pub reason_code: ReasonCode,
	pub stage: u8,
	pub confidence_millionths: u32,
}

/// Host-validated Unresolved pair recorded to prevent redundant judge calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUnresolved {
	pub pair_key: String,
	pub first_fact_id: Uuid,
	pub second_fact_id: Uuid,
	pub first_topic: String,
	pub second_topic: String,
	pub reason_code: ReasonCode,
	pub stage: u8,
}

/// Output of the deterministic host validation gate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidatedBatch {
	pub supersessions: Vec<ValidatedSupersession>,
	pub counter_evidence: Vec<ValidatedCounterEvidence>,
	pub unresolved: Vec<ValidatedUnresolved>,
}

/// Detects exception or applicability qualifiers in English and Japanese prose.
pub fn has_exception_marker(text: &str) -> bool {
	let lower = text.to_lowercase();
	[
		"except ",
		"unless ",
		"however",
		"only when",
		"only if",
		"provided that",
		"but ",
		"ただし",
		"除く",
		"例外",
		"場合のみ",
		"限り",
		"除いて",
	]
	.iter()
	.any(|marker| lower.contains(marker))
}

fn conditions_pass(loser_text: &str, conditions: &[ConditionCheck]) -> bool {
	let lower_loser = loser_text.to_lowercase();
	if has_exception_marker(loser_text) && conditions.is_empty() {
		return false;
	}
	conditions.iter().all(|c| {
		let span = c.quoted_span.trim();
		c.covered_or_overridden && !span.is_empty() && lower_loser.contains(&span.to_lowercase())
	})
}

fn cross_node_supersede_allowed(
	scope: &MemoryScope,
	winner: &EpisodeFactRecord,
	loser: &EpisodeFactRecord,
) -> bool {
	if !matches!(scope, MemoryScope::Tenant) {
		return true;
	}
	if winner.origin_node == loser.origin_node && winner.origin_node.is_some() {
		return true;
	}
	if winner.canonical_source_key.is_some()
		&& winner.canonical_source_key == loser.canonical_source_key
	{
		return true;
	}
	// A Tenant-published source (no single Node origin) may supersede older facts.
	winner.origin_node.is_none() && matches!(winner.scope, MemoryScope::Tenant)
}

fn total_order_key(f: &EpisodeFactRecord) -> (DateTime<Utc>, Uuid) {
	(f.effective_at, f.fact_id)
}

fn duplicate_rank_key(f: &EpisodeFactRecord) -> (u8, DateTime<Utc>, Uuid) {
	(
		SourceAuthority::from_source_kind(&f.source_kind).rank(),
		f.effective_at,
		f.fact_id,
	)
}

/// Validate a judge batch against all ADR 0262 deterministic invariants.
///
/// Invalid references or unknown IDs fail the entire batch. Valid references
/// that violate threshold, ordering, authority, cross-Node, pin, or exception
/// rules are deterministically downgraded to `Unresolved` instead of silently
/// dropping valid facts.
pub fn validate_batch(
	scope: &MemoryScope,
	facts: &[EpisodeFactRecord],
	amendments: &[VerifiedAmendmentRef],
	pinned_fact_ids: &BTreeSet<Uuid>,
	stage: u8,
	threshold_millionths: u32,
	output: JudgeBatchOutput,
) -> Result<ValidatedBatch> {
	if !(1..=1_000_000).contains(&threshold_millionths) || stage == 0 {
		return Err(Error::Invalid(
			"invalid reconciliation threshold or stage".into(),
		));
	}
	let by_id: BTreeMap<Uuid, &EpisodeFactRecord> = facts.iter().map(|f| (f.fact_id, f)).collect();
	if by_id.len() != facts.len() {
		return Err(Error::Invalid("duplicate episode fact ID in batch".into()));
	}
	let by_amendment: BTreeMap<Uuid, &VerifiedAmendmentRef> =
		amendments.iter().map(|a| (a.amendment_id, a)).collect();

	let mut result = ValidatedBatch::default();
	let mut seen_pairs = BTreeSet::new();
	let mut seen_counter = BTreeSet::new();

	fn record_unresolved(
		result: &mut ValidatedBatch,
		seen_pairs: &mut BTreeSet<String>,
		a: &EpisodeFactRecord,
		b: &EpisodeFactRecord,
		reason: ReasonCode,
		stage: u8,
	) {
		let key = pair_key(a.fact_id, b.fact_id);
		if seen_pairs.insert(key.clone()) {
			let (first, second) = if a.fact_id <= b.fact_id {
				(a, b)
			} else {
				(b, a)
			};
			result.unresolved.push(ValidatedUnresolved {
				pair_key: key,
				first_fact_id: first.fact_id,
				second_fact_id: second.fact_id,
				first_topic: first.topic.clone(),
				second_topic: second.topic.clone(),
				reason_code: reason,
				stage,
			});
		}
	}

	for decision in output.decisions {
		match decision {
			ModelDecision::Supersede {
				winner_fact_id,
				loser_fact_id,
				reason_code,
				confidence_millionths,
				loser_conditions,
			} => {
				if winner_fact_id == loser_fact_id || confidence_millionths > 1_000_000 {
					return Err(Error::Invalid(
						"invalid supersede target or confidence".into(),
					));
				}
				let winner = by_id
					.get(&winner_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown winner_fact_id".into()))?;
				let loser = by_id
					.get(&loser_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown loser_fact_id".into()))?;
				if pinned_fact_ids.contains(&loser.fact_id) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::PinnedByHuman,
						stage,
					);
					continue;
				}
				if confidence_millionths < threshold_millionths {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::InsufficientEvidence,
						stage,
					);
					continue;
				}
				if total_order_key(winner) <= total_order_key(loser) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::TemporalOrderInvalid,
						stage,
					);
					continue;
				}
				let winner_auth = SourceAuthority::from_source_kind(&winner.source_kind);
				let loser_auth = SourceAuthority::from_source_kind(&loser.source_kind);
				if !winner_auth.can_supersede(loser_auth) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::AuthorityHierarchyBlocked,
						stage,
					);
					continue;
				}
				if !cross_node_supersede_allowed(scope, winner, loser) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::CrossNodeDifference,
						stage,
					);
					continue;
				}
				if !conditions_pass(&loser.text, &loser_conditions) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::UncoveredCondition,
						stage,
					);
					continue;
				}
				let key = pair_key(winner.fact_id, loser.fact_id);
				if seen_pairs.insert(key) {
					result.supersessions.push(ValidatedSupersession {
						winner_fact_id: winner.fact_id,
						winner_document_id: winner.document_id,
						winner_topic: winner.topic.clone(),
						winner_sources: winner.sources.clone(),
						loser_fact_id: loser.fact_id,
						loser_document_id: loser.document_id,
						loser_topic: loser.topic.clone(),
						loser_sources: loser.sources.clone(),
						kind: VerdictKind::Supersede,
						reason_code,
						stage,
						confidence_millionths,
					});
				}
			}
			ModelDecision::Duplicate {
				canonical_fact_id,
				duplicate_fact_id,
				reason_code,
				confidence_millionths,
				mutually_equivalent,
				loser_conditions,
			} => {
				if canonical_fact_id == duplicate_fact_id || confidence_millionths > 1_000_000 {
					return Err(Error::Invalid(
						"invalid duplicate target or confidence".into(),
					));
				}
				let first = by_id
					.get(&canonical_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown canonical_fact_id".into()))?;
				let second = by_id
					.get(&duplicate_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown duplicate_fact_id".into()))?;
				// Deterministic representative selection: highest authority, then latest (effective_at, fact_id).
				let (winner, loser) = if duplicate_rank_key(first) >= duplicate_rank_key(second) {
					(first, second)
				} else {
					(second, first)
				};
				if pinned_fact_ids.contains(&loser.fact_id) {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::PinnedByHuman,
						stage,
					);
					continue;
				}
				if !mutually_equivalent || confidence_millionths < threshold_millionths {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::InsufficientEvidence,
						stage,
					);
					continue;
				}
				if winner.occurred != loser.occurred {
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::UncoveredCondition,
						stage,
					);
					continue;
				}
				if !conditions_pass(&loser.text, &loser_conditions)
					|| (has_exception_marker(&winner.text) && !has_exception_marker(&loser.text))
				{
					record_unresolved(
						&mut result,
						&mut seen_pairs,
						winner,
						loser,
						ReasonCode::UncoveredCondition,
						stage,
					);
					continue;
				}
				let key = pair_key(winner.fact_id, loser.fact_id);
				if seen_pairs.insert(key) {
					result.supersessions.push(ValidatedSupersession {
						winner_fact_id: winner.fact_id,
						winner_document_id: winner.document_id,
						winner_topic: winner.topic.clone(),
						winner_sources: winner.sources.clone(),
						loser_fact_id: loser.fact_id,
						loser_document_id: loser.document_id,
						loser_topic: loser.topic.clone(),
						loser_sources: loser.sources.clone(),
						kind: VerdictKind::Duplicate,
						reason_code,
						stage,
						confidence_millionths,
					});
				}
			}
			ModelDecision::VerifiedConflict {
				amendment_id,
				fact_id,
				reason_code,
				confidence_millionths,
			} => {
				if confidence_millionths > 1_000_000 {
					return Err(Error::Invalid("invalid counter-evidence confidence".into()));
				}
				let amendment = by_amendment
					.get(&amendment_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown amendment_id".into()))?;
				let fact = by_id
					.get(&fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown fact_id".into()))?;
				if confidence_millionths >= threshold_millionths
					&& seen_counter.insert((amendment.amendment_id, fact.fact_id))
				{
					result.counter_evidence.push(ValidatedCounterEvidence {
						amendment_id: amendment.amendment_id,
						document_id: amendment.document_id,
						fact_id: fact.fact_id,
						fact_document_id: fact.document_id,
						fact_sources: fact.sources.clone(),
						reason_code,
						stage,
						confidence_millionths,
					});
				}
			}
			ModelDecision::Unresolved {
				first_fact_id,
				second_fact_id,
				reason_code,
			} => {
				if first_fact_id == second_fact_id {
					return Err(Error::Invalid(
						"unresolved decision cannot reference one fact".into(),
					));
				}
				let first = by_id
					.get(&first_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown first_fact_id".into()))?;
				let second = by_id
					.get(&second_fact_id)
					.copied()
					.ok_or_else(|| Error::Invalid("unknown second_fact_id".into()))?;
				record_unresolved(
					&mut result,
					&mut seen_pairs,
					first,
					second,
					reason_code,
					stage,
				);
			}
		}
	}

	Ok(result)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::memory::documents::PersonalOwner;
	use crate::nodes::NodeName;
	use chrono::Duration;

	fn sample_fact(
		id: u128,
		text: &str,
		offset_secs: i64,
		source_kind: &str,
		origin_node: Option<&str>,
		canonical_source_key: Option<&str>,
		scope: MemoryScope,
	) -> EpisodeFactRecord {
		let base = DateTime::from_timestamp(1_766_000_000, 0).unwrap();
		EpisodeFactRecord {
			fact_id: Uuid::from_u128(id),
			document_id: Uuid::from_u128(id + 1000),
			topic: "topics/default.md".into(),
			text: text.into(),
			learning: Learning::Fact,
			occurred: None,
			effective_at: base + Duration::seconds(offset_secs),
			source_kind: source_kind.into(),
			canonical_source_key: canonical_source_key.map(str::to_owned),
			origin_node: origin_node.map(str::to_owned),
			scope,
			case_id: Uuid::from_u128(id + 2000),
			run_id: Some(Uuid::from_u128(id + 3000)),
			sources: BTreeSet::from([ProvenanceRef {
				source_id: Uuid::from_u128(id + 4000),
				source_revision: 1,
				grant_id: None,
			}]),
		}
	}

	#[test]
	fn exception_marker_without_quoted_condition_downgrades_to_unresolved() {
		let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		let old = sample_fact(
			1,
			"Timeout is 30s, except 120s for bulk exports",
			0,
			"run",
			None,
			None,
			scope.clone(),
		);
		let new = sample_fact(2, "Timeout is 60s", 60, "run", None, None, scope.clone());
		let out = validate_batch(
			&scope,
			&[old.clone(), new.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: new.fact_id,
					loser_fact_id: old.fact_id,
					reason_code: ReasonCode::ExplicitReversal,
					confidence_millionths: 950_000,
					loser_conditions: vec![],
				}],
			},
		)
		.unwrap();
		assert!(out.supersessions.is_empty());
		assert_eq!(out.unresolved.len(), 1);
		assert_eq!(
			out.unresolved[0].reason_code,
			ReasonCode::UncoveredCondition
		);
	}

	#[test]
	fn invented_condition_quote_is_rejected_into_unresolved() {
		let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		let old = sample_fact(
			1,
			"本番デプロイは2名承認が必要。ただし緊急復旧時は1名でよい。",
			0,
			"drive",
			None,
			Some("drive:policy"),
			scope.clone(),
		);
		let new = sample_fact(
			2,
			"本番デプロイは緊急時も含め常に2名承認が必要。",
			100,
			"drive",
			None,
			Some("drive:policy"),
			scope.clone(),
		);
		let bad = validate_batch(
			&scope,
			&[old.clone(), new.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: new.fact_id,
					loser_fact_id: old.fact_id,
					reason_code: ReasonCode::NewerSourceRevision,
					confidence_millionths: 950_000,
					loser_conditions: vec![ConditionCheck {
						quoted_span: "存在しない引用".into(),
						covered_or_overridden: true,
					}],
				}],
			},
		)
		.unwrap();
		assert!(bad.supersessions.is_empty());
		assert_eq!(
			bad.unresolved[0].reason_code,
			ReasonCode::UncoveredCondition
		);

		let good = validate_batch(
			&scope,
			&[old.clone(), new.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: new.fact_id,
					loser_fact_id: old.fact_id,
					reason_code: ReasonCode::NewerSourceRevision,
					confidence_millionths: 950_000,
					loser_conditions: vec![ConditionCheck {
						quoted_span: "ただし緊急復旧時は1名でよい".into(),
						covered_or_overridden: true,
					}],
				}],
			},
		)
		.unwrap();
		assert_eq!(good.supersessions.len(), 1);
		assert!(good.unresolved.is_empty());
	}

	#[test]
	fn older_historical_source_cannot_supersede_newer_source() {
		let scope = MemoryScope::Node(NodeName::derived("eng"));
		let older_v1 = sample_fact(
			1,
			"v1",
			10,
			"drive",
			Some("eng"),
			Some("drive:doc"),
			scope.clone(),
		);
		let newer_v2 = sample_fact(
			2,
			"v2",
			200,
			"drive",
			Some("eng"),
			Some("drive:doc"),
			scope.clone(),
		);
		let out = validate_batch(
			&scope,
			&[older_v1.clone(), newer_v2.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: older_v1.fact_id,
					loser_fact_id: newer_v2.fact_id,
					reason_code: ReasonCode::NewerSourceRevision,
					confidence_millionths: 990_000,
					loser_conditions: vec![],
				}],
			},
		)
		.unwrap();
		assert!(out.supersessions.is_empty());
		assert_eq!(
			out.unresolved[0].reason_code,
			ReasonCode::TemporalOrderInvalid
		);
	}

	#[test]
	fn automated_run_cannot_supersede_human_or_drive_fact() {
		let scope = MemoryScope::Node(NodeName::derived("eng"));
		let drive = sample_fact(
			1,
			"Retry limit is 3",
			0,
			"drive",
			Some("eng"),
			None,
			scope.clone(),
		);
		let run = sample_fact(
			2,
			"Retry limit is 5",
			100,
			"run",
			Some("eng"),
			None,
			scope.clone(),
		);
		let out = validate_batch(
			&scope,
			&[drive.clone(), run.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: run.fact_id,
					loser_fact_id: drive.fact_id,
					reason_code: ReasonCode::ExplicitReversal,
					confidence_millionths: 950_000,
					loser_conditions: vec![],
				}],
			},
		)
		.unwrap();
		assert!(out.supersessions.is_empty());
		assert_eq!(
			out.unresolved[0].reason_code,
			ReasonCode::AuthorityHierarchyBlocked
		);
	}

	#[test]
	fn tenant_cross_node_guard_blocks_unrelated_nodes_but_allows_same_canonical_source() {
		let sales = sample_fact(
			1,
			"Quote approval above 1M",
			0,
			"drive",
			Some("sales"),
			Some("drive:sales-policy"),
			MemoryScope::Node(NodeName::derived("sales")),
		);
		let eng = sample_fact(
			2,
			"Quote approval above 500K",
			100,
			"drive",
			Some("eng"),
			Some("drive:eng-policy"),
			MemoryScope::Node(NodeName::derived("eng")),
		);
		let blocked = validate_batch(
			&MemoryScope::Tenant,
			&[sales.clone(), eng.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: eng.fact_id,
					loser_fact_id: sales.fact_id,
					reason_code: ReasonCode::ExplicitReversal,
					confidence_millionths: 950_000,
					loser_conditions: vec![],
				}],
			},
		)
		.unwrap();
		assert!(blocked.supersessions.is_empty());
		assert_eq!(
			blocked.unresolved[0].reason_code,
			ReasonCode::CrossNodeDifference
		);

		let shared_v2 = sample_fact(
			3,
			"Shared policy v2",
			200,
			"drive",
			Some("eng"),
			Some("drive:sales-policy"),
			MemoryScope::Node(NodeName::derived("eng")),
		);
		let allowed = validate_batch(
			&MemoryScope::Tenant,
			&[sales.clone(), shared_v2.clone()],
			&[],
			&BTreeSet::new(),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![ModelDecision::Supersede {
					winner_fact_id: shared_v2.fact_id,
					loser_fact_id: sales.fact_id,
					reason_code: ReasonCode::NewerSourceRevision,
					confidence_millionths: 950_000,
					loser_conditions: vec![],
				}],
			},
		)
		.unwrap();
		assert_eq!(allowed.supersessions.len(), 1);
	}

	#[test]
	fn human_undo_pin_blocks_resupersession_and_verified_amendment_gets_counter_evidence_only() {
		let scope = MemoryScope::Personal(PersonalOwner::Subject("alice".into()));
		let old = sample_fact(1, "Use tabs", 0, "run", None, None, scope.clone());
		let new = sample_fact(2, "Use spaces", 100, "run", None, None, scope.clone());
		let amendment = VerifiedAmendmentRef {
			amendment_id: Uuid::from_u128(99),
			document_id: Uuid::from_u128(999),
			topic: "topics/style.md".into(),
			wording: "Always use tabs".into(),
			applicability: "Rust files".into(),
		};
		let out = validate_batch(
			&scope,
			&[old.clone(), new.clone()],
			std::slice::from_ref(&amendment),
			&BTreeSet::from([old.fact_id]),
			1,
			DEFAULT_CONFIDENCE_THRESHOLD_MILLIONTHS,
			JudgeBatchOutput {
				decisions: vec![
					ModelDecision::Supersede {
						winner_fact_id: new.fact_id,
						loser_fact_id: old.fact_id,
						reason_code: ReasonCode::ExplicitReversal,
						confidence_millionths: 980_000,
						loser_conditions: vec![],
					},
					ModelDecision::VerifiedConflict {
						amendment_id: amendment.amendment_id,
						fact_id: new.fact_id,
						reason_code: ReasonCode::VerifiedConflict,
						confidence_millionths: 910_000,
					},
				],
			},
		)
		.unwrap();
		assert!(out.supersessions.is_empty());
		assert_eq!(out.unresolved[0].reason_code, ReasonCode::PinnedByHuman);
		assert_eq!(out.counter_evidence.len(), 1);
		assert_eq!(out.counter_evidence[0].amendment_id, amendment.amendment_id);
	}

	#[test]
	fn reconciliation_budget_caps_at_quarter_of_daily_calls() {
		assert_eq!(reconciliation_call_budget(0), 0);
		assert_eq!(reconciliation_call_budget(1), 1);
		assert_eq!(reconciliation_call_budget(3), 1);
		assert_eq!(reconciliation_call_budget(32), 8);
	}
}
