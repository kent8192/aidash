//! What the Goal judge says about one submission.
//!
//! It finds the Goal met, reports defects someone can act on, or asks a person for what it could
//! not find out. A gap by itself is none of the first two.
use crate::artifact::ArtifactVersionRef;
use crate::candidate::CompletionCandidate;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const MAX_TEXT_CHARS: usize = 2_000;
const MAX_DEFECTS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verdict {
	/// The whole Goal is met by the submitted answer and versions.
	#[serde(rename = "accepted")]
	Met { reason: String },
	#[serde(rename = "defect_reported")]
	Defect { defects: Vec<Defect> },
	/// A person has to supply something before anyone can tell.
	#[serde(rename = "needs_human_decision")]
	NeedsHuman { question: String, reason: String },
}

/// One thing that keeps the Goal from being met, in terms a peer can act on without asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Defect {
	/// The condition of the Goal that is not met.
	pub unmet_condition: String,
	pub affected: Affected,
	/// How to see it.
	pub reproduction: String,
	/// What would fix it. It names nobody to do it.
	pub correction: String,
}

/// Where a defect is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "in", rename_all = "snake_case", deny_unknown_fields)]
pub enum Affected {
	Answer,
	Artifact {
		version: ArtifactVersionRef,
		/// Such as a page or a line.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		location: Option<String>,
	},
}

impl Defect {
	pub fn artifacts(&self) -> &[ArtifactVersionRef] {
		match &self.affected {
			Affected::Answer => &[],
			Affected::Artifact { version, .. } => std::slice::from_ref(version),
		}
	}

	/// The Board entry.
	pub fn body(&self) -> String {
		let affected = match &self.affected {
			Affected::Answer => "the answer".to_owned(),
			Affected::Artifact { version, location } => {
				let place = location
					.as_deref()
					.map(|place| format!(", {place}"))
					.unwrap_or_default();
				format!(
					"Artifact {} version {}{place}",
					version.artifact_id, version.version
				)
			}
		};
		format!(
			"Unmet condition: {}\nAffected: {affected}\nTo reproduce: {}\nCorrection: {}",
			self.unmet_condition, self.reproduction, self.correction
		)
	}
}

fn has_text(text: &str) -> bool {
	!text.trim().is_empty() && text.chars().count() <= MAX_TEXT_CHARS
}

impl Verdict {
	/// Read the judge's reply. The request names no response format, which not every provider
	/// supports, so a reply in one Markdown code fence is read too.
	pub fn parse(text: &str) -> Result<Self> {
		let verdict: Self = serde_json::from_str(strip_code_fence(text))?;
		verdict.validate()?;
		Ok(verdict)
	}

	fn validate(&self) -> Result<()> {
		let is_complete = match self {
			Self::Met { reason } => has_text(reason),
			Self::NeedsHuman { question, reason } => has_text(question) && has_text(reason),
			Self::Defect { defects } => {
				(1..=MAX_DEFECTS).contains(&defects.len())
					&& defects.iter().all(|d| {
						[&d.unmet_condition, &d.reproduction, &d.correction]
							.into_iter()
							.all(|text| has_text(text))
					})
			}
		};
		if is_complete {
			return Ok(());
		}
		Err(Error::Invalid(
			"a verdict gives its reason in 1 to 2000 characters, and a defect its unmet condition, \
			 how to reproduce it and a correction"
				.into(),
		))
	}

	/// Whether it speaks of `candidate` and of nothing else.
	pub(super) fn validate_for(&self, candidate: &CompletionCandidate) -> Result<()> {
		self.validate()?;
		let Self::Defect { defects } = self else {
			return Ok(());
		};
		let is_submitted =
			|version: &ArtifactVersionRef| candidate.artifact_versions.contains(version);
		if defects.iter().flat_map(Defect::artifacts).all(is_submitted) {
			return Ok(());
		}
		Err(Error::Invalid(
			"a defect is in the answer or in a submitted Artifact version".into(),
		))
	}
}

/// The body of a reply wrapped in a single ```` ``` ```` or ```` ```json ```` fence.
fn strip_code_fence(text: &str) -> &str {
	let trimmed = text.trim();
	let Some(rest) = trimmed.strip_prefix("```") else {
		return trimmed;
	};
	let Some(body) = rest.strip_suffix("```") else {
		return trimmed;
	};
	// The opening fence's line may name a language.
	body.split_once('\n').map_or(body, |(_, body)| body).trim()
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
	use serde_json::json;

	#[rstest]
	#[case::bare("{}")]
	#[case::fenced("```\n{}\n```")]
	#[case::fenced_json("```json\n{}\n```")]
	fn a_verdict_is_read_bare_or_in_one_fence(#[case] shape: &str) {
		let verdict =
			json!({"verdict": "accepted", "reason": "All 3 pages are there."}).to_string();
		assert_eq!(
			Verdict::parse(&shape.replace("{}", &verdict)).unwrap(),
			Verdict::Met {
				reason: "All 3 pages are there.".into()
			}
		);
		assert!(Verdict::parse(&format!("Sure: {verdict}")).is_err());
	}

	#[test]
	fn a_defect_says_what_is_unmet_where_how_to_see_it_and_what_to_do() {
		let defect = |field: &str, value: serde_json::Value| {
			let mut defect = json!({
				"unmet_condition": "Every page is summarized.",
				"affected": {"in": "answer"},
				"reproduction": "Compare the page list with the source's 12 pages.",
				"correction": "Add page 7."
			});
			defect[field] = value;
			json!({"verdict": "defect_reported", "defects": [defect]}).to_string()
		};
		assert!(Verdict::parse(&defect("affected", json!({"in": "answer"}))).is_ok());
		for field in ["unmet_condition", "reproduction", "correction"] {
			assert!(
				Verdict::parse(&defect(field, json!(" "))).is_err(),
				"{field}"
			);
		}
		assert!(Verdict::parse(r#"{"verdict": "defect_reported", "defects": []}"#).is_err());
	}

	#[test]
	fn a_verdict_outside_the_three_or_without_a_bounded_reason_is_refused() {
		for reply in [
			json!({"verdict": "impossible", "reason": "no"}),
			json!({"verdict": "accepted"}),
			json!({"verdict": "accepted", "reason": "x".repeat(2_001)}),
			json!({"verdict": "accepted", "reason": "Done", "confidence": 1}),
			json!({"verdict": "needs_human_decision", "reason": "The scan is locked."}),
		] {
			assert!(Verdict::parse(&reply.to_string()).is_err(), "{reply}");
		}
	}
}
