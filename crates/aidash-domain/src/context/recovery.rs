//! Typed context-recovery outcomes and per-episode rejection history.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Why a Run paused instead of sending or acting on a provider request.
/// Each reason is final for its step; none of them is retried as transport.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, thiserror::Error,
)]
#[schemars(rename = "ContextRecoveryFailure")]
#[serde(rename_all = "snake_case")]
pub enum Failure {
	#[error(
		"The provider rejected the minimum request. Reduce instructions, tools or pinned context."
	)]
	ContextUnreducible,
	#[error("The context Summary Stage is unavailable or not approved for this Run")]
	SummaryUnavailable,
	#[error("The Summary Allowance is exhausted")]
	SummaryAllowanceExhausted,
	#[error("The context summary was invalid or did not reduce the context")]
	SummaryInvalid,
	#[error("The provider still reported a context overflow after bounded recovery")]
	OverflowRetriesExhausted,
	#[error(
		"The context retry allowance was exhausted. Reduce the input or change the model before resuming."
	)]
	ContextRetryExhausted,
	#[error("The model reached its context window while generating. No tool calls were executed.")]
	ModelContextWindowExceeded,
	#[error("The provider truncated its output; no tool call from it was dispatched")]
	OutputTruncated,
	#[error("The provider refused the request")]
	Refused,
}

impl Failure {
	pub const TASK_INTERVENTIONS: &[&str] = &["context_unreducible", "context_retry_exhausted"];
	/// Stable event and metric label.
	pub fn label(self) -> &'static str {
		match self {
			Self::ContextUnreducible => "context_unreducible",
			Self::SummaryUnavailable => "summary_unavailable",
			Self::SummaryAllowanceExhausted => "summary_allowance_exhausted",
			Self::SummaryInvalid => "summary_invalid",
			Self::OverflowRetriesExhausted => "overflow_retries_exhausted",
			Self::ContextRetryExhausted => "context_retry_exhausted",
			Self::ModelContextWindowExceeded => "model_context_window_exceeded",
			Self::OutputTruncated => "output_truncated",
			Self::Refused => "refused",
		}
	}
}

/// Only a confirmed default renews on accepted ordinary inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SummaryScope {
	UntilAccepted,
	Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryAllowance {
	pub scope: SummaryScope,
	pub limit: u32,
}

/// A snapshot of a single pause. A manual grant admits only the next dispatch
/// at precisely this consumption count, even across worker replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SummaryExhaustion {
	pub pause_id: uuid::Uuid,
	pub scope: SummaryScope,
	pub used: u64,
	pub limit: u32,
	pub last_reduction_tokens: Option<u64>,
	pub needed_tokens: u64,
}

impl SummaryAllowance {
	pub fn permits(self, used: u64, grant: Option<SummaryExhaustion>) -> bool {
		used < u64::from(self.limit)
			|| (self.scope == SummaryScope::UntilAccepted
				&& grant.is_some_and(|g| {
					g.scope == self.scope && g.limit == self.limit && g.used == used
				}))
	}
}

/// Internal recovery data. Only the content-free diagnostics cross the control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryBlock {
	pub details: SummaryExhaustion,
	pub retry_through: Option<u64>,
}

/// Digest of the actual projection sent at the last accepted inference.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InputAnchor {
	pub tokens: u64,
	pub head: String,
	pub history: String,
	pub entries: usize,
	pub media: Vec<crate::media::MediaKey>,
	pub volatile: String,
	#[serde(default)]
	pub harness: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputRejection {
	ContextOverflow,
	ProviderInputTooLarge,
	BrokerRequestBodyTooLarge,
}

impl InputRejection {
	pub fn label(self) -> &'static str {
		match self {
			Self::ContextOverflow => "context_overflow",
			Self::ProviderInputTooLarge => "provider_input_too_large",
			Self::BrokerRequestBodyTooLarge => "broker_request_body_too_large",
		}
	}
	/// The intake instruction can outweigh the messages omitted by a
	/// half batch. For a byte limit, plan the smallest nonempty prefix
	/// before deciding no smaller request is available.
	pub fn human_retry_count(self, supplied: usize) -> usize {
		if self.is_payload() {
			supplied.min(1)
		} else {
			supplied.div_euclid(2).max(1).min(supplied)
		}
	}

	pub fn is_payload(self) -> bool {
		self != Self::ContextOverflow
	}
}

/// What was rejected, without retaining prompts or media bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RejectedInput {
	pub cause: InputRejection,
	pub shape: InputShape,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InputShape {
	pub projection: String,
	pub text_bytes: usize,
	pub compactions: u32,
	pub media: Vec<crate::media::MediaKey>,
	pub media_bytes: usize,
	pub selected: usize,
	pub older: usize,
	pub human_through: Option<i64>,
	#[serde(default)]
	pub loaded_capabilities: usize,
}

impl RejectedInput {
	pub fn rejection_class(&self) -> &'static str {
		self.cause.label()
	}
	pub fn minimal(&self) -> bool {
		self.cause != InputRejection::BrokerRequestBodyTooLarge
			&& self.shape.selected == 0
			&& self.shape.older == 0
			&& self.shape.human_through.is_none()
			&& self.shape.loaded_capabilities == 0
	}
}

impl InputShape {
	pub fn reduced_from(&self, rejection: &RejectedInput) -> bool {
		let previous = &rejection.shape;
		let fewer = self.media.len() < previous.media.len() || self.selected < previous.selected;
		// Changing volatile bookkeeping alone does not justify another attempt.
		let smaller = self.compactions > previous.compactions
			&& self.text_bytes < previous.text_bytes
			&& self.projection != previous.projection;
		// Emergency eviction of dynamically loaded capabilities shrinks the
		// Request Head even after history compaction has nothing left to drop (ADR 0272).
		let fewer_loaded = self.loaded_capabilities < previous.loaded_capabilities
			&& self.text_bytes < previous.text_bytes
			&& self.projection != previous.projection;
		// A shorter admitted human Run Message prefix is a real reduction even
		// when it drops only a text message after the last attachment. The media
		// intake instruction the retry adds can be longer than that message, so
		// text counts only for a payload limit. The prefix only gets shorter, so
		// this cannot repeat.
		let shorter_human = previous.human_through.is_some_and(|before| {
			self.human_through.is_none_or(|now| now < before)
				&& self.media.len() <= previous.media.len()
				&& self.media_bytes <= previous.media_bytes
		});
		if rejection.cause.is_payload() {
			(fewer && self.media_bytes < previous.media_bytes)
				|| ((smaller || fewer_loaded) && self.media_bytes <= previous.media_bytes)
				|| (shorter_human
					&& (self.text_bytes < previous.text_bytes
						|| self.media_bytes < previous.media_bytes))
		} else {
			fewer
				|| ((smaller || fewer_loaded) && self.media.len() <= previous.media.len())
				|| shorter_human
		}
	}
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ContextRecoveryState")]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryState {
	pub input_seq: i64,
	pub retry_limit: u8,
	pub rejected: Vec<RejectedInput>,
}
impl RecoveryState {
	pub fn is_initial(&self) -> bool {
		self.rejected.is_empty()
	}
	pub fn inference_accepted(&mut self) {
		*self = Self::default();
	}
	pub fn permits(&self, shape: &InputShape) -> bool {
		self.rejected
			.last()
			.is_none_or(|last| shape.reduced_from(last))
			&& !self.rejected.iter().any(|old| {
				old.shape.projection == shape.projection
					&& old.shape.media == shape.media
					&& old.shape.selected == shape.selected
			})
	}
	/// An episode permits one original request and the pinned number of retries.
	pub fn retries_left(&self) -> usize {
		usize::from(self.retry_limit).saturating_sub(self.rejected.len().saturating_sub(1))
	}

	/// Collapse intermediate stages when there are only enough attempts for
	/// a single item and a mandatory-only request. Never authorize extra calls.
	pub fn prefix(&self, count: usize, reduced_history: bool) -> usize {
		let Some(last) = self.rejected.last() else {
			return count;
		};
		let last = &last.shape;
		let remaining = self.retries_left();
		let prior = count.min(last.selected);
		if last.human_through.is_some() {
			return prior;
		}
		if (last.older > 0 || reduced_history) && (remaining > 2 || prior <= 1) {
			return prior;
		}
		match prior {
			0 | 1 => 0,
			_ if remaining <= 2 => 1,
			_ => prior / 2,
		}
	}
}

/// Pipeline stage that produced a Compaction Attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionStage")]
#[serde(rename_all = "snake_case")]
pub enum Stage {
	Prune,
	Summary,
}

impl Stage {
	pub fn label(self) -> &'static str {
		match self {
			Self::Prune => "prune",
			Self::Summary => "summary",
		}
	}
}

/// A Compaction Attempt recorded before provider I/O.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionAttempt")]
#[serde(deny_unknown_fields)]
pub struct Attempt {
	pub id: uuid::Uuid,
	pub run_id: uuid::Uuid,
	pub stage: Stage,
	pub policy_version: String,
	/// Exact provider pin, `id@version#definition-digest`.
	pub provider: String,
	pub source_from_seq: u64,
	pub source_through_seq: u64,
	pub base_revision: i64,
	pub observed_input_seq: i64,
	pub before_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionOutcome")]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Adopted,
	/// Valid, but the complete request still does not fit.
	Insufficient,
	/// Provider unavailable or the stage is not approved for this Run.
	Unavailable,
	/// Malformed, empty, dropped items, oversized or not reducing.
	Invalid,
	/// Authority changed before adoption.
	Unauthorized,
	/// Interrupted before settlement, found by a later attempt or lease recovery.
	Abandoned,
}

impl Outcome {
	pub fn label(self) -> &'static str {
		match self {
			Self::Adopted => "applied",
			Self::Insufficient => "insufficient",
			Self::Unavailable => "unavailable",
			Self::Invalid => "invalid",
			Self::Unauthorized => "unauthorized",
			Self::Abandoned => "abandoned",
		}
	}
}

/// How an Attempt ended. Only `Adopted` changes the saved Context Projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CompactionSettlement")]
#[serde(deny_unknown_fields)]
pub struct Settlement {
	pub outcome: Outcome,
	/// Short machine label for invalid candidates, such as `dropped_item`.
	pub reason: Option<String>,
	pub candidate_digest: Option<String>,
	pub after_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn byte_rejections_plan_the_smallest_nonempty_human_prefix() {
		for cause in [
			InputRejection::BrokerRequestBodyTooLarge,
			InputRejection::ProviderInputTooLarge,
		] {
			assert_eq!(cause.human_retry_count(8), 1);
			assert_eq!(cause.human_retry_count(0), 0);
		}
		assert_eq!(InputRejection::ContextOverflow.human_retry_count(8), 4);
	}

	#[test]
	fn a_shorter_human_prefix_is_a_reduction_but_the_same_prefix_is_not() {
		let previous = InputShape {
			projection: "both".into(),
			text_bytes: 200,
			media_bytes: 1024,
			human_through: Some(2),
			..Default::default()
		};
		for cause in [
			InputRejection::ContextOverflow,
			InputRejection::ProviderInputTooLarge,
		] {
			let rejection = RejectedInput {
				cause,
				shape: previous.clone(),
			};
			// The image-bearing first message alone, without the trailing text.
			let shorter = InputShape {
				projection: "first".into(),
				text_bytes: 150,
				human_through: None,
				..previous.clone()
			};
			assert!(shorter.reduced_from(&rejection), "{cause:?}");
			// The intake instruction outweighs a short trailing message. A
			// payload limit counts those bytes, a context window need not.
			let instructed = InputShape {
				text_bytes: 600,
				..shorter.clone()
			};
			assert_eq!(
				instructed.reduced_from(&rejection),
				!cause.is_payload(),
				"{cause:?}"
			);
			let same = InputShape {
				projection: "again".into(),
				..previous.clone()
			};
			assert!(!same.reduced_from(&rejection), "{cause:?}");
			let heavier = InputShape {
				media_bytes: 2048,
				..shorter.clone()
			};
			assert!(!heavier.reduced_from(&rejection), "{cause:?}");
		}
	}

	#[test]
	fn evicting_loaded_capabilities_counts_as_a_reduction_and_blocks_minimal_until_zero() {
		let before = InputShape {
			projection: "loaded-2".into(),
			text_bytes: 5_000,
			loaded_capabilities: 2,
			..Default::default()
		};
		for cause in [
			InputRejection::ContextOverflow,
			InputRejection::ProviderInputTooLarge,
			InputRejection::BrokerRequestBodyTooLarge,
		] {
			let rejection = RejectedInput {
				cause,
				shape: before.clone(),
			};
			assert!(!rejection.minimal(), "{cause:?}");
			let evicted = InputShape {
				projection: "loaded-1".into(),
				text_bytes: 3_500,
				loaded_capabilities: 1,
				..before.clone()
			};
			assert!(evicted.reduced_from(&rejection), "{cause:?}");
			let minimal = RejectedInput {
				cause,
				shape: InputShape {
					projection: "loaded-0".into(),
					text_bytes: 2_000,
					loaded_capabilities: 0,
					..before.clone()
				},
			};
			assert_eq!(
				minimal.minimal(),
				cause != InputRejection::BrokerRequestBodyTooLarge,
				"{cause:?}"
			);
		}
	}

	#[test]
	fn a_manual_summary_grant_applies_to_one_exact_pause_and_never_renews_a_run_limit() {
		let allowance = SummaryAllowance {
			scope: SummaryScope::UntilAccepted,
			limit: 2,
		};
		let grant = SummaryExhaustion {
			pause_id: uuid::Uuid::from_u128(1),
			scope: allowance.scope,
			limit: 2,
			used: 2,
			last_reduction_tokens: Some(120),
			needed_tokens: 500,
		};
		assert!(allowance.permits(1, None));
		assert!(!allowance.permits(2, None));
		assert!(allowance.permits(2, Some(grant)));
		assert!(!allowance.permits(3, Some(grant)));
		assert!(!allowance.permits(2, Some(SummaryExhaustion { limit: 3, ..grant })));
		let run = SummaryAllowance {
			scope: SummaryScope::Run,
			limit: 2,
		};
		let run_grant = SummaryExhaustion {
			scope: SummaryScope::Run,
			..grant
		};
		assert!(!allowance.permits(2, Some(run_grant)));
		assert!(!run.permits(2, Some(run_grant)));
	}

	#[test]
	fn a_recovered_episode_skips_identical_requests_and_reserves_a_mandatory_only_attempt() {
		let original = InputShape {
			projection: "original".into(),
			text_bytes: 2000,
			selected: 8,
			..Default::default()
		};
		let mut episode = RecoveryState {
			input_seq: 10,
			retry_limit: 3,
			..Default::default()
		};
		assert_eq!(episode.prefix(8, false), 8);
		assert!(episode.permits(&original));
		let rejection = |shape| RejectedInput {
			cause: InputRejection::ContextOverflow,
			shape,
		};
		episode.rejected.push(rejection(original.clone()));
		assert_eq!(episode.retries_left(), 3);
		assert_eq!(episode.prefix(8, true), 8);
		assert_eq!(episode.prefix(8, false), 4);

		let compacted = InputShape {
			projection: "small".into(),
			text_bytes: 1200,
			compactions: 1,
			..original.clone()
		};
		assert!(episode.permits(&compacted));
		episode.rejected.push(rejection(compacted.clone()));
		let persisted = serde_json::to_string(&episode).unwrap();
		let mut restored: RecoveryState = serde_json::from_str(&persisted).unwrap();
		assert_eq!(restored.retries_left(), 2);
		assert_eq!(restored.prefix(8, false), 1);
		let repeated = InputShape {
			text_bytes: 900,
			compactions: 2,
			..original.clone()
		};
		assert!(!restored.permits(&repeated));
		let one = InputShape {
			selected: 1,
			..compacted.clone()
		};
		assert!(restored.permits(&one));
		restored.rejected.push(rejection(one));
		assert_eq!(restored.prefix(8, false), 0);
		let mandatory = InputShape {
			selected: 0,
			..compacted
		};
		assert!(restored.permits(&mandatory));
		restored.rejected.push(rejection(mandatory));
		assert_eq!(restored.retries_left(), 0);
		assert_eq!(restored.prefix(8, false), 0);
		restored.inference_accepted();
		assert!(restored.is_initial());
		assert!(restored.permits(&original));
		assert_eq!(restored.input_seq, 0);
	}

	#[test]
	fn a_payload_retry_must_reduce_bytes_and_keeps_the_human_prefix_policy_separate() {
		let prior = InputShape {
			selected: 3,
			human_through: Some(8),
			media_bytes: 200,
			text_bytes: 400,
			..Default::default()
		};
		for (cause, label) in [
			(InputRejection::ContextOverflow, "context_overflow"),
			(
				InputRejection::BrokerRequestBodyTooLarge,
				"broker_request_body_too_large",
			),
			(
				InputRejection::ProviderInputTooLarge,
				"provider_input_too_large",
			),
		] {
			let rejected = RejectedInput {
				cause,
				shape: prior.clone(),
			};
			assert_eq!(rejected.rejection_class(), label);
			let episode = RecoveryState {
				retry_limit: 2,
				rejected: vec![rejected],
				..Default::default()
			};
			assert_eq!(episode.prefix(6, false), 3);
			let reduced = InputShape {
				selected: 2,
				..prior.clone()
			};
			assert_eq!(
				episode.permits(&reduced),
				cause == InputRejection::ContextOverflow
			);
			assert!(episode.permits(&InputShape {
				media_bytes: 100,
				..reduced
			}));
		}
	}
}
