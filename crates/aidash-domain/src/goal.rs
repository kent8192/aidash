//! Task completion conditions and the evidence returned by the Goal judge.

use crate::{
	Error, Result,
	model::{ModelConfig, ModelFamily},
	registry::EntityRef,
	settlement::{AdoptedVerdictRef, AttemptId, EvidenceFingerprint, Sha256Digest},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub mod budget;
pub mod evidence;
pub mod investigation;
pub mod machine;
pub mod scope;
pub mod settlement;

pub const MAX_GOAL_CHARACTERS: usize = 4_000;
pub const MAX_REASON_CHARACTERS: usize = 2_000;
pub const MAX_GOAL_JUDGE_MODELS: usize = 3;
pub const NO_DISTINCT_JUDGE_FAMILY_REASON: &str = "require_distinct_judge_family is enabled, and no configured Goal judge model has a known Model Family distinct from the working model.";

/// Tenant Execution settings for Goal judgment (ADR 0270).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalJudgePolicy {
	#[serde(default)]
	pub models: Vec<EntityRef>,
	#[serde(default)]
	pub require_distinct_judge_family: bool,
}

impl GoalJudgePolicy {
	pub fn validate(&self) -> Result<()> {
		if self.models.len() > MAX_GOAL_JUDGE_MODELS {
			return Err(Error::Invalid(format!(
				"At most {MAX_GOAL_JUDGE_MODELS} Goal judge models may be configured"
			)));
		}
		let mut seen = std::collections::BTreeSet::new();
		for model in &self.models {
			if model.id.trim().is_empty() || model.version.trim().is_empty() {
				return Err(Error::Invalid(
					"Each Goal judge model must name an id and version".into(),
				));
			}
			if !seen.insert((model.id.as_str(), model.version.as_str())) {
				return Err(Error::Invalid(format!(
					"Duplicate Goal judge model {}@{}",
					model.id, model.version
				)));
			}
		}
		Ok(())
	}

	/// Decode either a legacy single `EntityRef` JSON value or the current
	/// `GoalJudgePolicy` object (ADR 0270).
	pub fn from_stored_json(value: Option<Value>) -> Result<Self> {
		let Some(value) = value else {
			return Ok(Self::default());
		};
		if value.is_null() {
			return Ok(Self::default());
		}
		if let Some(obj) = value.as_object()
			&& !obj.contains_key("models")
			&& !obj.contains_key("require_distinct_judge_family")
			&& obj.contains_key("id")
			&& obj.contains_key("version")
		{
			let legacy: EntityRef = serde_json::from_value(value)?;
			return Ok(Self {
				models: vec![legacy],
				require_distinct_judge_family: false,
			});
		}
		Ok(serde_json::from_value(value)?)
	}
}

#[derive(Debug, Clone)]
pub struct JudgeCandidateModel {
	pub reference: EntityRef,
	pub config: ModelConfig,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum JudgeSelection {
	Selected {
		reference: EntityRef,
		config: ModelConfig,
		same_family_judge: bool,
	},
	Hold {
		reason: &'static str,
	},
}

/// Select the Goal judge model using ordered candidates and the Tenant's
/// `require_distinct_judge_family` policy (ADR 0270).
///
/// An unknown (`None`) family on either the working side or a candidate never
/// satisfies a distinct-family check.
pub fn select_goal_judge(
	working_families: &[Option<ModelFamily>],
	candidates: &[JudgeCandidateModel],
	working_fallback: Option<&JudgeCandidateModel>,
	require_distinct_judge_family: bool,
) -> Option<JudgeSelection> {
	let is_distinct = |cand_family: Option<ModelFamily>| -> bool {
		let Some(cand) = cand_family else {
			return false;
		};
		!working_families.is_empty()
			&& working_families
				.iter()
				.all(|wf| wf.as_ref().is_some_and(|w| w != &cand))
	};
	if let Some(distinct) = candidates
		.iter()
		.find(|candidate| is_distinct(candidate.config.model_family()))
	{
		return Some(JudgeSelection::Selected {
			reference: distinct.reference.clone(),
			config: distinct.config.clone(),
			same_family_judge: false,
		});
	}
	if require_distinct_judge_family {
		return Some(JudgeSelection::Hold {
			reason: NO_DISTINCT_JUDGE_FAMILY_REASON,
		});
	}
	candidates
		.first()
		.or(working_fallback)
		.map(|fallback| JudgeSelection::Selected {
			reference: fallback.reference.clone(),
			config: fallback.config.clone(),
			same_family_judge: true,
		})
}

pub fn validate_goal(goal: Option<&str>) -> Result<()> {
	if goal.is_some_and(|goal| goal.trim().is_empty()) {
		return Err(Error::Invalid("Goal must contain text".into()));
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
	ObservationGap,
	Impossible,
}

impl Verdict {
	/// Its name in stored and served JSON.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Met => "met",
			Self::NotYet => "not_yet",
			Self::ObservationGap => "observation_gap",
			Self::Impossible => "impossible",
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
	pub verdict: Verdict,
	pub reason: String,
	/// Absent on historical receipts. Required on new not_yet judgments.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unmet_criterion: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub correction: Option<String>,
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
		match (&judgment.verdict, &judgment.unmet_criterion, &judgment.correction) {
			(Verdict::NotYet, Some(criterion), Some(fix))
				if [criterion, fix].into_iter().all(|text| !text.trim().is_empty() && text.chars().count() <= MAX_REASON_CHARACTERS) => {}
			(Verdict::NotYet, ..) => return Err(Error::Invalid("not_yet requires a concrete unmet_criterion and actionable correction. Use observation_gap for missing observations alone.".into())),
			(_, None, None) => {}
			_ => return Err(Error::Invalid("Only not_yet accepts correction fields".into())),
		}
		Ok(judgment)
	}

	pub fn feedback(&self) -> String {
		match (&self.unmet_criterion, &self.correction) {
			(Some(criterion), Some(fix)) => format!(
				"{}\nUnmet criterion: {criterion}\nCorrection: {fix}",
				self.reason
			),
			_ => self.reason.clone(),
		}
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
	#[serde(default)]
	pub same_family_judge: bool,
	pub cost_nanocredits: Option<i64>,
	pub judged_at: DateTime<Utc>,
	/// Digest of the evidence and the answer the judge was shown. Peers that
	/// predate it send none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub input_digest: Option<Sha256Digest>,
	/// Given by the Home that stores the verdict, never by its sender.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub identity: Option<VerdictIdentity>,
}

/// What a stored verdict was judged for: one attempt at one Goal revision
/// (ADR 0253).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerdictIdentity {
	pub verdict_id: Uuid,
	pub attempt_id: AttemptId,
	pub goal_revision: scope::GoalRevision,
	pub evidence_fingerprint: EvidenceFingerprint,
}

impl VerdictRecord {
	/// Bind the verdict to the attempt and Goal revision the Home judged it
	/// for. The fingerprint covers what the judge saw; without a digest from
	/// the judge it covers the verdict itself, which is all the Home received.
	pub fn identified(
		&self,
		verdict_id: Uuid,
		attempt_id: AttemptId,
		goal_revision: scope::GoalRevision,
	) -> Result<Self> {
		use evidence::{feed_bytes, feed_i64, feed_str, feed_u64, finalize_hex};
		use sha2::{Digest, Sha256};
		let mut hasher = Sha256::new();
		feed_bytes(&mut hasher, b"aidash-verdict-evidence-v1");
		feed_u64(&mut hasher, goal_revision.get());
		hasher.update(attempt_id.as_uuid().as_bytes());
		feed_str(&mut hasher, &self.goal);
		match &self.input_digest {
			Some(digest) => {
				hasher.update([1]);
				feed_str(&mut hasher, digest.as_str());
			}
			None => {
				hasher.update([0]);
				hasher.update(self.run_id.as_bytes());
				feed_i64(&mut hasher, self.response_epoch);
				feed_str(&mut hasher, &serde_json::to_string(&self.judgment)?);
			}
		}
		Ok(Self {
			identity: Some(VerdictIdentity {
				verdict_id,
				attempt_id,
				goal_revision,
				evidence_fingerprint: EvidenceFingerprint::new(Sha256Digest::parse(
					&finalize_hex(hasher),
				)?),
			}),
			..self.clone()
		})
	}

	/// Adopt this verdict for `attempt_id` at `goal_revision`. A verdict that
	/// is not final, or was judged for another attempt or an earlier Goal,
	/// settles nothing.
	pub fn adopt(
		&self,
		attempt_id: AttemptId,
		goal_revision: scope::GoalRevision,
	) -> Result<AdoptedVerdictRef> {
		let identity = self
			.identity
			.as_ref()
			.filter(|identity| {
				matches!(self.judgment.verdict, Verdict::Met | Verdict::Impossible)
					&& identity.attempt_id == attempt_id
					&& identity.goal_revision == goal_revision
			})
			.ok_or_else(|| {
				Error::Conflict("Completion requires a current terminal Goal verdict".into())
			})?;
		Ok(AdoptedVerdictRef::new(
			identity.verdict_id,
			identity.attempt_id,
			identity.goal_revision.get(),
			identity.evidence_fingerprint.clone(),
		)?
		.with_same_family_judge(self.same_family_judge))
	}
}

/// Digest of what a judge is shown for one answer.
pub fn judge_input_digest(
	evidence: &evidence::Evidence,
	answer: &str,
	goal_revision: scope::GoalRevision,
) -> Result<Sha256Digest> {
	Sha256Digest::parse(
		evidence::JudgmentValidityFingerprint::compute(&evidence::ValidityFingerprintInput {
			goal_revision,
			generation: 0,
			revision: 0,
			participant_run_id: None,
			participant_attempt: None,
			evidence,
			attachment_digests: &evidence.attachment_digests,
			submitted_content: answer,
		})
		.as_str(),
	)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct Edit {
	pub goal: Option<String>,
	pub edited_by: String,
	pub edited_at: DateTime<Utc>,
}

/// Run-owned until Home accepts the verdict and the Run adopts its identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingJudgment {
	pub key: settlement::LogicalJudgmentKey,
	pub attempt_index: u8,
	pub outcome: JudgmentOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentOutcome {
	InFlightUnknown,
	/// Settled without a verdict: an unparseable reply, or a provider refusal.
	Malformed,
	Recorded(Box<VerdictRecord>),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct JudgingProgress {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub pending: Option<Box<PendingJudgment>>,
	pub consecutive_not_yet: u8,
	/// Host checkpoint only. Keep the legacy count readable by older peers.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub budget: Option<Box<budget::NotYetBudget>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub pending_goal_request: Option<Uuid>,
	pub last: Option<Box<VerdictRecord>>,
}

impl JudgingProgress {
	pub fn is_empty(&self) -> bool {
		self.pending.is_none()
			&& self.consecutive_not_yet == 0
			&& self.last.is_none()
			&& self.budget.is_none()
			&& self.pending_goal_request.is_none()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn goals_are_independent_of_model_windows() {
		assert!(validate_goal(Some(" ")).is_err());
		assert!(validate_goal(Some(&"界".repeat(40000))).is_ok());
		assert!(validate_goal(None).is_ok());
	}

	#[test]
	fn verdict_requires_a_supported_verdict_and_a_bounded_reason() {
		let reason = "界".repeat(2_000);
		let ready = serde_json::json!({"verdict": "not_yet", "reason": reason, "unmet_criterion":"report totals", "correction":"add the missing sum"});
		assert_eq!(
			Judgment::parse(&ready.to_string()).unwrap().verdict,
			Verdict::NotYet
		);
		assert!(
			Judgment::parse(r#"{"verdict":"observation_gap","reason":"Cannot observe reads"}"#)
				.is_ok()
		);
		for invalid in [
			serde_json::json!({"verdict":"not_yet","reason":"missing reads"}),
			serde_json::json!({"verdict":"not_yet","reason":"missing reads","unmet_criterion":" ", "correction":"read"}),
			serde_json::json!({"verdict":"not_yet","reason":"incomplete","unmet_criterion":"totals", "correction":" "}),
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

	fn catalog_model(id: &str, version: &str, model_id: &str) -> JudgeCandidateModel {
		JudgeCandidateModel {
			reference: EntityRef {
				id: id.into(),
				version: version.into(),
			},
			config: ModelConfig::from_stored(serde_json::json!({
				"provider": "openrouter",
				"provider_credential": "openrouter",
				"model_id": model_id,
				"endpoint": "https://openrouter.ai/api/v1",
				"context_window": 128_000,
				"provider_max_output_tokens": 4096,
				"modalities": ["text"],
				"cost": {}
			}))
			.unwrap(),
		}
	}

	fn keyless_model(id: &str, model_family: Option<&str>) -> JudgeCandidateModel {
		let mut raw = serde_json::json!({
			"provider": "openai_compatible",
			"model_id": id,
			"endpoint": "http://127.0.0.1:1/v1",
			"context_window": 128_000,
			"provider_max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {}
		});
		if let Some(family) = model_family {
			raw["model_family"] = serde_json::json!(family);
		}
		JudgeCandidateModel {
			reference: EntityRef {
				id: id.into(),
				version: "1.0.0".into(),
			},
			config: ModelConfig::from_stored(raw).unwrap(),
		}
	}

	#[test]
	fn goal_judge_policy_decodes_legacy_and_validates_ordered_models() {
		assert_eq!(
			GoalJudgePolicy::from_stored_json(None).unwrap(),
			GoalJudgePolicy::default()
		);
		let legacy = GoalJudgePolicy::from_stored_json(Some(serde_json::json!({
			"id": "judge-a",
			"version": "1.0.0"
		})))
		.unwrap();
		assert_eq!(
			legacy.models,
			vec![EntityRef {
				id: "judge-a".into(),
				version: "1.0.0".into(),
			}]
		);
		assert!(!legacy.require_distinct_judge_family);

		let new_obj = GoalJudgePolicy::from_stored_json(Some(serde_json::json!({
			"models": [
				{"id": "judge-a", "version": "1.0.0"},
				{"id": "judge-b", "version": "2.0.0"}
			],
			"require_distinct_judge_family": true
		})))
		.unwrap();
		assert_eq!(new_obj.models.len(), 2);
		assert!(new_obj.require_distinct_judge_family);

		let dup = GoalJudgePolicy {
			models: vec![
				EntityRef {
					id: "j".into(),
					version: "1".into(),
				},
				EntityRef {
					id: "j".into(),
					version: "1".into(),
				},
			],
			require_distinct_judge_family: false,
		};
		assert!(dup.validate().is_err());

		let too_many = GoalJudgePolicy {
			models: (0..4)
				.map(|i| EntityRef {
					id: format!("j-{i}"),
					version: "1".into(),
				})
				.collect(),
			require_distinct_judge_family: false,
		};
		assert!(too_many.validate().is_err());
	}

	#[test]
	fn select_goal_judge_failover_and_distinct_family_hold_vs_fallback() {
		let claude_opus = catalog_model("claude-opus", "1.0.0", "anthropic/claude-opus-4.1");
		let claude_sonnet = catalog_model("claude-sonnet", "1.0.0", "anthropic/claude-sonnet-4.5");
		let gpt_primary = catalog_model("gpt", "1.0.0", "openai/gpt-6.3-astra");
		let gemini = catalog_model("gemini", "1.0.0", "google/gemini-3-flash");
		let candidates = vec![claude_opus.clone(), gpt_primary.clone()];

		// Anthropic worker picks GPT secondary with same_family_judge = false.
		let sel = select_goal_judge(
			&[claude_sonnet.config.model_family()],
			&candidates,
			Some(&claude_sonnet),
			true,
		);
		assert!(matches!(
			sel,
			Some(JudgeSelection::Selected {
				ref reference,
				same_family_judge: false,
				..
			}) if reference == &gpt_primary.reference
		));

		// OpenAI worker picks Claude primary with same_family_judge = false.
		let sel = select_goal_judge(
			&[gpt_primary.config.model_family()],
			&candidates,
			Some(&gpt_primary),
			true,
		);
		assert!(matches!(
			sel,
			Some(JudgeSelection::Selected {
				ref reference,
				same_family_judge: false,
				..
			}) if reference == &claude_opus.reference
		));

		// Multi-family Work Queue participants skip both Claude and GPT and pick Gemini.
		let sel = select_goal_judge(
			&[
				claude_sonnet.config.model_family(),
				gpt_primary.config.model_family(),
			],
			&[claude_opus.clone(), gpt_primary.clone(), gemini.clone()],
			None,
			true,
		);
		assert!(matches!(
			sel,
			Some(JudgeSelection::Selected {
				ref reference,
				same_family_judge: false,
				..
			}) if reference == &gemini.reference
		));

		// Same-vendor only candidates: Hold when required, fallback with same_family_judge=true when optional.
		let hold = select_goal_judge(
			&[claude_sonnet.config.model_family()],
			std::slice::from_ref(&claude_opus),
			Some(&claude_sonnet),
			true,
		);
		assert!(matches!(
			hold,
			Some(JudgeSelection::Hold {
				reason: NO_DISTINCT_JUDGE_FAMILY_REASON,
			})
		));

		let fallback = select_goal_judge(
			&[claude_sonnet.config.model_family()],
			std::slice::from_ref(&claude_opus),
			Some(&claude_sonnet),
			false,
		);
		assert!(matches!(
			fallback,
			Some(JudgeSelection::Selected {
				ref reference,
				same_family_judge: true,
				..
			}) if reference == &claude_opus.reference
		));

		// Undeclared Keyless never satisfies distinct-family on either side.
		let undeclared = keyless_model("local-anon", None);
		assert!(matches!(
			select_goal_judge(
				&[undeclared.config.model_family()],
				std::slice::from_ref(&gpt_primary),
				Some(&undeclared),
				true,
			),
			Some(JudgeSelection::Hold {
				reason: NO_DISTINCT_JUDGE_FAMILY_REASON,
			})
		));
		assert!(matches!(
			select_goal_judge(
				&[claude_sonnet.config.model_family()],
				std::slice::from_ref(&undeclared),
				Some(&claude_sonnet),
				true,
			),
			Some(JudgeSelection::Hold {
				reason: NO_DISTINCT_JUDGE_FAMILY_REASON,
			})
		));

		// Declared Keyless with distinct family satisfies the check.
		let qwen_local = keyless_model("local-qwen", Some("qwen"));
		assert!(matches!(
			select_goal_judge(
				&[claude_sonnet.config.model_family()],
				std::slice::from_ref(&qwen_local),
				Some(&claude_sonnet),
				true,
			),
			Some(JudgeSelection::Selected {
				ref reference,
				same_family_judge: false,
				..
			}) if reference == &qwen_local.reference
		));
	}

	#[test]
	fn verdict_record_defaults_and_preserves_same_family_judge_on_adopt() {
		let legacy_json = serde_json::json!({
			"run_id": Uuid::new_v4(),
			"response_epoch": 1,
			"goal": "Ship it",
			"judgment": {"verdict": "met", "reason": "Done"},
			"judged_at": "2026-01-01T00:00:00Z",
			"cost_nanocredits": 10,
			"model": {"id": "judge", "version": "1.0.0"}
		});
		let decoded: VerdictRecord = serde_json::from_value(legacy_json).unwrap();
		assert!(!decoded.same_family_judge);

		let attempt_id = AttemptId::new();
		let record = VerdictRecord {
			same_family_judge: true,
			..decoded
		}
		.identified(Uuid::new_v4(), attempt_id, scope::GoalRevision(1))
		.unwrap();
		let adopted = record.adopt(attempt_id, scope::GoalRevision(1));
		assert!(adopted.unwrap().same_family_judge());
	}
}
