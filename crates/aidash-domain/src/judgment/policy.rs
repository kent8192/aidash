//! Which model judges a Task's submissions.
use crate::{
	Error, Result,
	model::{ModelConfig, ModelFamily},
	registry::EntityRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const MAX_GOAL_JUDGE_MODELS: usize = 3;
pub const NO_DISTINCT_JUDGE_FAMILY_REASON: &str = "require_distinct_judge_family is enabled, and no configured Goal judge model has a known Model Family distinct from the working model.";

/// The models a Workspace lets judge its Tasks, in order of preference (ADR 0270).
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

/// Select the Goal judge model using ordered candidates and the Workspace's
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

#[cfg(test)]
mod tests {
	use super::*;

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
	fn a_policy_names_up_to_three_distinct_models() {
		let models = |ids: &[&str]| GoalJudgePolicy {
			models: ids
				.iter()
				.map(|id| EntityRef {
					id: (*id).into(),
					version: "1".into(),
				})
				.collect(),
			require_distinct_judge_family: false,
		};
		assert!(models(&[]).validate().is_ok());
		assert!(models(&["a", "b", "c"]).validate().is_ok());
		assert!(models(&["a", "a"]).validate().is_err());
		assert!(models(&["a", "b", "c", "d"]).validate().is_err());
		assert!(models(&[" "]).validate().is_err());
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

		// Participants of two families rule out both, so the third is picked.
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
}
