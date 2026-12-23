//! What an extraction model may claim, and how the host turns it into memory content.
//!
//! The model contract is narrower than stored [`Content`]: it offers only world
//! facts and experiences, never a Derived Fact, and it carries no verification
//! or evidence identities. The host sets verification, substitutes the supplied
//! evidence the model selected by position, and drops a fact it cannot admit
//! without losing the rest of the batch (#1163). Batch-local causal references
//! are resolved only to host-issued admitted identities.
use super::{
	Bounds, Content, ContentValidationError, Entity, EntityCanonicalizationCounts, Evidence, Kind,
	Learning, Link, LinkKind, RawEntity, TimeRange, Verification,
};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
	Retain,
	RunCandidate,
	OffloadedRange,
	VersionedSource,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CausalRelation {
	pub cause: usize,
	pub effect: usize,
	pub weight: f64,
}

/// The kinds an extraction may produce. Derived Facts (observations and mental
/// models) come only from consolidation, which cites admitted facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExtractedKind {
	World,
	Experience,
}
impl From<ExtractedKind> for Kind {
	fn from(kind: ExtractedKind) -> Self {
		match kind {
			ExtractedKind::World => Kind::World,
			ExtractedKind::Experience => Kind::Experience,
		}
	}
}

/// One fact as the extraction model returns it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtractedFact {
	pub text: String,
	pub kind: ExtractedKind,
	pub learning: Learning,
	pub occurred: Option<TimeRange>,
	pub entities: Vec<RawEntity>,
	/// Zero-based positions in the evidence list supplied with the request.
	pub evidence: Vec<usize>,
}

/// The extraction model's whole answer.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Extraction {
	pub facts: Vec<ExtractedFact>,
	pub causal: Vec<CausalRelation>,
	#[serde(default)]
	pub topic_slug: Option<String>,
	#[serde(default)]
	pub title: Option<String>,
	#[serde(default)]
	pub summary: Option<String>,
}

/// Why the host did not admit a fact. It never quotes the fact, so it is safe
/// to log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
	/// The answer holds more facts than one call may return.
	FactBoundExceeded,
	MissingEvidence,
	/// A position outside the supplied evidence.
	InvalidEvidenceIndex(usize),
	/// A Journal citation outside the retained eligible ranges.
	CitationOutOfRange,
	Content(ContentValidationError),
}
impl std::fmt::Display for DropReason {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::FactBoundExceeded => f.write_str("answer exceeds its fact bound"),
			Self::MissingEvidence => f.write_str("fact cites no evidence"),
			Self::InvalidEvidenceIndex(position) => {
				write!(f, "fact cites evidence {position}, which was not supplied")
			}
			Self::CitationOutOfRange => {
				f.write_str("fact cites Journal events outside the retained eligible ranges")
			}
			Self::Content(error) => error.fmt(f),
		}
	}
}

/// A fact the host did not admit, with the position the model gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
	pub index: usize,
	pub reason: DropReason,
}

/// What a model claims in one fact, apart from its evidence. Both extraction
/// contracts reduce to it.
pub(super) struct Claim {
	pub text: String,
	pub kind: ExtractedKind,
	pub learning: Learning,
	pub occurred: Option<TimeRange>,
	pub entities: Vec<RawEntity>,
}

/// Turn a claim into storable content without links, repairing its entities
/// first. The caller sets the verification and has resolved the evidence.
pub(super) fn admit_content(
	claim: Claim,
	verification: Verification,
	evidence: Vec<Evidence>,
	bounds: &Bounds,
) -> std::result::Result<(Content, EntityCanonicalizationCounts), DropReason> {
	let (entities, counts) = Entity::canonicalize_batch(claim.entities, bounds.max_entities);
	let content = Content {
		mental_model: None,
		text: claim.text,
		kind: claim.kind.into(),
		learning: claim.learning,
		verification,
		occurred: claim.occurred,
		entities,
		evidence,
		links: vec![],
	};
	content
		.validate_detailed(bounds)
		.map_err(DropReason::Content)?;
	Ok((content, counts))
}

/// The facts of one extraction the host can store, as unverified [`Content`]
/// without links, and the causal relations among them renumbered to their new
/// positions.
#[derive(Debug, Clone)]
pub struct Admitted {
	pub facts: Vec<Content>,
	pub causal: Vec<CausalRelation>,
	dropped: Vec<Dropped>,
	/// Entity repairs across the admitted facts.
	pub canonicalization: EntityCanonicalizationCounts,
	pub topic_slug: Option<String>,
	pub title: Option<String>,
	pub summary: Option<String>,
}

impl Extraction {
	/// The strict structured-output request for this contract. Strict schemas
	/// require every property, so optional values are nullable instead.
	pub fn response_format() -> Value {
		let string = json!({"type":"string"});
		let nullable_string = json!({"anyOf":[{"type":"string"},{"type":"null"}]});
		let time = json!({"type":"string","format":"date-time"});
		json!({"type":"json_schema","json_schema":{"name":"memory_extraction","strict":true,"schema":{
			"type":"object","additionalProperties":false,
			"required":["facts","causal","topic_slug","title","summary"],
			"properties":{
				"facts":{"type":"array","items":{
					"type":"object","additionalProperties":false,
					"required":["text","kind","learning","occurred","entities","evidence"],
					"properties":{
						"text":string,
						"kind":{"type":"string","enum":["world","experience"]},
						"learning":{"type":"string","enum":["fact","preference","procedure","failure"]},
						"occurred":{"anyOf":[
							{"type":"object","additionalProperties":false,"required":["start","end"],"properties":{"start":time,"end":time}},
							{"type":"null"}
						]},
						"entities":{"type":"array","items":{
							"type":"object","additionalProperties":false,
							"required":["name","category","aliases"],
							"properties":{"name":string,"category":string,"aliases":{"type":"array","items":string}}
						}},
						"evidence":{"type":"array","items":{"type":"integer"}}
					}
				}},
				"causal":{"type":"array","items":{
					"type":"object","additionalProperties":false,
					"required":["cause","effect","weight"],
					"properties":{"cause":{"type":"integer"},"effect":{"type":"integer"},"weight":{"type":"number"}}
				}},
				"topic_slug":nullable_string,
				"title":nullable_string,
				"summary":nullable_string
			}
		}}})
	}

	/// Turn the model's answer into storable content. A fact that cites no
	/// supplied evidence or breaks a content rule is dropped on its own. The
	/// whole answer is refused only when it exceeds the candidate limit or a
	/// causal relation names a fact the answer does not have.
	pub fn admit(self, evidence: &[Evidence], bounds: &Bounds) -> Result<Admitted> {
		if self.facts.len() > bounds.max_candidates {
			return Err(Error::Invalid("extractor exceeded candidate limit".into()));
		}
		let mut seen = BTreeSet::new();
		for relation in &self.causal {
			if relation.cause >= self.facts.len()
				|| relation.effect >= self.facts.len()
				|| relation.cause == relation.effect
				|| !relation.weight.is_finite()
				|| relation.weight <= 0.
				|| relation.weight > 1.
				|| !seen.insert((relation.cause, relation.effect))
			{
				return Err(Error::Invalid(
					"extractor invented a causal target or repeated an edge".into(),
				));
			}
		}
		let mut facts = Vec::with_capacity(self.facts.len());
		let mut dropped = Vec::new();
		let mut canonicalization = EntityCanonicalizationCounts::default();
		// The new position of each kept fact, by the model's position.
		let mut positions = vec![None; self.facts.len()];
		for (index, fact) in self.facts.into_iter().enumerate() {
			match fact.content(evidence, bounds) {
				Ok((content, counts)) => {
					canonicalization.merge(counts);
					positions[index] = Some(facts.len());
					facts.push(content);
				}
				Err(reason) => dropped.push(Dropped { index, reason }),
			}
		}
		let causal = self
			.causal
			.into_iter()
			.filter_map(|relation| {
				Some(CausalRelation {
					cause: positions[relation.cause]?,
					effect: positions[relation.effect]?,
					weight: relation.weight,
				})
			})
			.collect();
		Ok(Admitted {
			facts,
			causal,
			dropped,
			canonicalization,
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
		})
	}
}

impl ExtractedFact {
	fn content(
		self,
		supplied: &[Evidence],
		bounds: &Bounds,
	) -> std::result::Result<(Content, EntityCanonicalizationCounts), DropReason> {
		if self.evidence.is_empty() {
			return Err(DropReason::MissingEvidence);
		}
		let mut evidence = Vec::with_capacity(self.evidence.len());
		for position in self.evidence {
			let proof = supplied
				.get(position)
				.ok_or(DropReason::InvalidEvidenceIndex(position))?;
			if !evidence.contains(proof) {
				evidence.push(proof.clone());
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
			Verification::Unverified,
			evidence,
			bounds,
		)
	}
}

impl Admitted {
	pub fn dropped(&self) -> &[Dropped] {
		&self.dropped
	}

	/// Bind the batch's causal relations to the host-issued identities of its
	/// kept facts, in order.
	pub fn resolve(mut self, ids: &[Uuid], bounds: &Bounds) -> Result<Vec<Content>> {
		if ids.len() != self.facts.len()
			|| ids.len() > bounds.max_candidates
			|| ids.iter().any(Uuid::is_nil)
			|| ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
			|| self.causal.len()
				> bounds
					.max_candidates
					.checked_mul(bounds.max_links)
					.ok_or_else(|| Error::Invalid("causal link bound overflow".into()))?
		{
			return Err(Error::Invalid(
				"invalid extraction batch identities or size".into(),
			));
		}
		for relation in self.causal {
			self.facts[relation.effect].links.push(Link {
				target: ids[relation.cause],
				revision: 1,
				kind: LinkKind::CausedBy,
				weight: relation.weight,
			});
			self.facts[relation.cause].links.push(Link {
				target: ids[relation.effect],
				revision: 1,
				kind: LinkKind::Causes,
				weight: relation.weight,
			});
		}
		for fact in &self.facts {
			fact.validate(bounds)?;
		}
		Ok(self.facts)
	}
}
