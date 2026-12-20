//! Task completion conditions and the evidence returned by the Goal judge.

use crate::{Error, Result, registry::EntityRef};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod budget;
pub mod evidence;
pub mod machine;
pub mod scope;
pub mod settlement;

pub const MAX_GOAL_CHARACTERS: usize = 4_000;
pub const MAX_REASON_CHARACTERS: usize = 2_000;

pub fn validate_goal(goal: Option<&str>) -> Result<()> {
	if goal.is_some_and(|goal| goal.trim().is_empty()) {
		return Err(Error::Invalid("Goal must contain text".into()));
	}
	Ok(())
}

pub fn validate_goal_window(goal: &str, context_window: usize) -> Result<()> {
	let limit = context_window / 10;
	let estimate = crate::context::estimated_tokens(goal);
	if estimate > limit {
		return Err(Error::Invalid(format!(
			"Goal estimates at {estimate} tokens, exceeding the judge model limit of {limit} tokens (10% of its context window)"
		)));
	}
	Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskOutcome {
	Done,
	CouldNot,
}

impl TaskOutcome {
	pub fn from_stored(value: &str) -> Option<Self> {
		match value {
			"done" => Some(Self::Done),
			"could_not" => Some(Self::CouldNot),
			_ => None,
		}
	}

	pub fn as_str(self) -> &'static str {
		match self {
			Self::Done => "done",
			Self::CouldNot => "could_not",
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutcomeDeclaration {
	pub outcome: TaskOutcome,
	#[schemars(length(max = 2000))]
	pub reason: Option<String>,
}

impl OutcomeDeclaration {
	pub fn validate(&self) -> Result<()> {
		if self.outcome == TaskOutcome::CouldNot
			&& self
				.reason
				.as_deref()
				.is_none_or(|reason| reason.trim().is_empty())
		{
			return Err(Error::Invalid("could_not requires a reason".into()));
		}
		if self
			.reason
			.as_ref()
			.is_some_and(|reason| reason.chars().count() > MAX_REASON_CHARACTERS)
		{
			return Err(Error::Invalid(
				"Outcome reason can contain at most 2,000 characters".into(),
			));
		}
		Ok(())
	}
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
	Met,
	NotYet,
	Impossible,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
	pub verdict: Verdict,
	pub reason: String,
}

impl Judgment {
	/// Parse the judge's reply. The request names no response format, which not every provider
	/// supports, so a reply wrapped in one Markdown code fence is accepted too.
	pub fn parse(text: &str) -> Result<Self> {
		let judgment: Self = serde_json::from_str(strip_code_fence(text))?;
		if judgment.reason.trim().is_empty()
			|| judgment.reason.chars().count() > MAX_REASON_CHARACTERS
		{
			return Err(Error::Invalid(
				"Goal verdict reason must contain 1–2,000 characters".into(),
			));
		}
		Ok(judgment)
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct VerdictRecord {
	pub run_id: Uuid,
	pub response_epoch: i64,
	pub goal: String,
	pub judgment: Judgment,
	pub model: Option<EntityRef>,
	pub cost_nanocredits: Option<i64>,
	pub judged_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Edit {
	pub goal: Option<String>,
	pub edited_by: String,
	pub edited_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct JudgingProgress {
	pub consecutive_not_yet: u8,
	pub last: Option<Box<VerdictRecord>>,
}

impl JudgingProgress {
	pub fn is_empty(&self) -> bool {
		self.consecutive_not_yet == 0 && self.last.is_none()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn goal_limit_uses_the_token_estimate_and_model_window() {
		assert!(validate_goal_window("界", 30).is_ok());
		assert!(validate_goal_window("界", 29).is_err());
		assert!(validate_goal(None).is_ok());
	}

	#[test]
	fn verdict_requires_a_supported_verdict_and_a_bounded_reason() {
		let reason = "界".repeat(2_000);
		let ready = serde_json::json!({"verdict": "not_yet", "reason": reason});
		assert_eq!(
			Judgment::parse(&ready.to_string()).unwrap().verdict,
			Verdict::NotYet
		);
		for invalid in [
			serde_json::json!({"verdict": "success", "reason": "Done"}),
			serde_json::json!({"verdict": "met", "reason": "界".repeat(2_001)}),
			serde_json::json!({"verdict": "met", "reason": "Done", "confidence": 1}),
		] {
			assert!(Judgment::parse(&invalid.to_string()).is_err());
		}
	}

	#[test]
	fn a_verdict_in_a_code_fence_is_read() {
		let verdict = r#"{"verdict": "met", "reason": "Done"}"#;
		for reply in [
			format!("```json\n{verdict}\n```"),
			format!("```\n{verdict}\n```"),
			format!("  {verdict}\n"),
		] {
			assert_eq!(Judgment::parse(&reply).unwrap().verdict, Verdict::Met);
		}
		assert!(Judgment::parse(&format!("Sure: {verdict}")).is_err());
	}
}
