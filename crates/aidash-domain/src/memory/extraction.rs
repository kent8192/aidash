//! What a model may claim when it learns from shared items, and how that becomes notes.
//!
//! The contract has no place for a status, a score or a source of the model's own: it names one of
//! the items it was given by position, and a fact that names none is dropped without losing the
//! rest (#1163).
use super::{NoteContent, SourceItem};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How many notes one answer can add.
pub const MAX_FACTS: usize = 50;

/// What a fact is about. It becomes a tag to search by and nothing more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExtractedKind {
	/// How things are.
	World,
	/// What happened when something was tried.
	Experience,
}

impl ExtractedKind {
	const fn tag(self) -> &'static str {
		match self {
			Self::World => "world",
			Self::Experience => "experience",
		}
	}
}

/// What a reader can use a fact for. Also only a tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Learning {
	Fact,
	Preference,
	Procedure,
	Failure,
}

impl Learning {
	const fn tag(self) -> &'static str {
		match self {
			Self::Fact => "fact",
			Self::Preference => "preference",
			Self::Procedure => "procedure",
			Self::Failure => "failure",
		}
	}
}

/// One fact as the model returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtractedFact {
	pub title: String,
	pub text: String,
	#[serde(default)]
	pub tags: std::collections::BTreeSet<String>,
	pub kind: ExtractedKind,
	pub learning: Learning,
	/// The zero-based position of the one item it comes from. A fact from two items would outlive
	/// the first of them to go, so it cannot be said.
	pub source: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Improvement {
	pub kind: String,
	pub target: String,
	pub replacement: String,
	pub rationale: String,
	pub benefit: String,
}
/// An inference names the exact note revisions supplied to this Run by position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Conclusion {
	pub title: String,
	pub text: String,
	pub support: Vec<usize>,
	pub proposed_goal: String,
	#[serde(default)]
	pub improvement: Option<Improvement>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchHints {
	pub observation: usize,
	pub description: String,
	pub keywords: Vec<String>,
	pub original: String,
	pub english: String,
}
/// The model's whole answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Extraction {
	pub facts: Vec<ExtractedFact>,
	#[serde(default)]
	pub hints: Vec<SearchHints>,
	#[serde(default)]
	pub conclusions: Vec<Conclusion>,
}

/// Why a fact did not become a note. It never quotes the fact, so it is safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DropReason {
	#[error("the answer holds more facts than one call can add")]
	TooMany,
	#[error("the fact names an item that was not supplied")]
	UnknownSource,
	#[error("the fact has no usable title or text")]
	Content,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admitted {
	/// What to save, each with the item it comes from.
	pub notes: Vec<(NoteContent, SourceItem)>,
	/// The position of each dropped fact in the answer, with the reason.
	pub dropped: Vec<(usize, DropReason)>,
}

impl Extraction {
	/// The strict structured-output request for this contract.
	pub fn response_format() -> Value {
		let string = json!({"type": "string"});
		json!({"type": "json_schema", "json_schema": {
			"name": "memory_extraction",
			"strict": true,
			"schema": {
				"type": "object",
				"additionalProperties": false,
				"required": ["facts","conclusions","hints"],
				"properties": {"hints":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["observation","description","keywords","original","english"],"properties":{"observation":{"type":"integer"},"description":string,"keywords":{"type":"array","items":string},"original":string,"english":string}}},"conclusions":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["title","text","support","proposed_goal","improvement"],"properties":{"title":string,"text":string,"support":{"type":"array","items":{"type":"integer"}},"proposed_goal":string,"improvement":{"type":"object","additionalProperties":false,"required":["kind","target","replacement","rationale","benefit"],"properties":{"kind":{"type":"string","enum":["none","agent","new_agent","skill","duty"]},"target":string,"replacement":string,"rationale":string,"benefit":string}}}}},"facts": {"type": "array", "items": {
					"type": "object",
					"additionalProperties": false,
					"required": ["title", "text", "kind", "learning", "source","tags"],
					"properties": {
						"title": string,
						"text": string,
						"kind": {"type": "string", "enum": ["world", "experience"]},
						"learning": {
							"type": "string",
							"enum": ["fact", "preference", "procedure", "failure"],
						},
						"source": {"type": "integer"},"tags":{"type":"array","items":string},
					},
				}}},
			},
		}})
	}

	/// The notes to save. `supplied` are the items the model was given, in that order.
	pub fn admit(self, supplied: &[SourceItem]) -> Admitted {
		let mut admitted = Admitted::default();
		for (position, fact) in self.facts.into_iter().enumerate() {
			let result = if position >= MAX_FACTS {
				Err(DropReason::TooMany)
			} else {
				fact.note(supplied)
			};
			match result {
				Ok(note) => admitted.notes.push(note),
				Err(reason) => admitted.dropped.push((position, reason)),
			}
		}
		admitted
	}
}

impl ExtractedFact {
	fn note(self, supplied: &[SourceItem]) -> Result<(NoteContent, SourceItem), DropReason> {
		let source = *supplied.get(self.source).ok_or(DropReason::UnknownSource)?;
		let content = NoteContent {
			title: self.title.split_whitespace().collect::<Vec<_>>().join(" "),
			body: self.text,
			tags: [self.kind.tag().to_owned(), self.learning.tag().to_owned()]
				.into_iter()
				.chain(self.tags.into_iter().take(18))
				.collect(),
		};
		content.validate().map_err(|_| DropReason::Content)?;
		Ok((content, source))
	}
}
