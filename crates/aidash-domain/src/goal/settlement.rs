//! Shared crash-safe settlement contract for Standalone and Work Queue judges (ADR 0238).

use super::{
	Judgment,
	evidence::{
		JudgmentValidityFingerprint, feed_bytes, feed_i64, feed_str, feed_u64, finalize_hex,
	},
	scope::GoalRevision,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Default maximum physical JSON parse attempts per logical judgment (1 initial + 1 retry).
pub const DEFAULT_MAX_PARSE_ATTEMPTS: u8 = 2;

/// Identifies the work unit that owns a logical Goal judgment.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JudgmentSubject {
	StandaloneRun {
		run_id: Uuid,
	},
	WorkQueueItem {
		item_task_id: Uuid,
		item_attempt: u32,
		judge_generation: u64,
	},
}

/// Revision-bound replay key shared across Standalone Home, Federation, and completion checks.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct LogicalJudgmentKey {
	pub subject: JudgmentSubject,
	pub response_epoch: i64,
	pub goal_revision: GoalRevision,
	pub validity: JudgmentValidityFingerprint,
}

impl LogicalJudgmentKey {
	/// Deterministic SHA-256 hex digest binding subject, epoch, `goal_revision`,
	/// and validity fingerprint without hashing raw Goal text.
	pub fn canonical_digest(&self) -> String {
		let mut hasher = Sha256::new();
		feed_bytes(&mut hasher, b"aidash-logical-judgment-key-v1");
		match &self.subject {
			JudgmentSubject::StandaloneRun { run_id } => {
				hasher.update([0]);
				hasher.update(run_id.as_bytes());
			}
			JudgmentSubject::WorkQueueItem {
				item_task_id,
				item_attempt,
				judge_generation,
			} => {
				hasher.update([1]);
				hasher.update(item_task_id.as_bytes());
				hasher.update(item_attempt.to_be_bytes());
				feed_u64(&mut hasher, *judge_generation);
			}
		}
		feed_i64(&mut hasher, self.response_epoch);
		feed_u64(&mut hasher, self.goal_revision.get());
		feed_str(&mut hasher, self.validity.as_str());
		finalize_hex(hasher)
	}
}

/// Classified provider failure for retry routing and outage backoff selection.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureKind {
	Outage,
	Transient,
	Refused,
	InvalidConfiguration,
}

impl ProviderFailureKind {
	pub const fn is_retryable(self) -> bool {
		matches!(self, Self::Outage | Self::Transient)
	}

	pub const fn routes_to_outage_backoff(self) -> bool {
		matches!(self, Self::Outage)
	}
}

/// Provenance of a durable judgment verdict.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerdictSource {
	Model {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		call_id: Option<Uuid>,
	},
	HostDeterministic,
}

/// Durable parsed verdict tied to the exact validity fingerprint it judged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecordedVerdict {
	pub attempt_index: u8,
	pub judgment: Judgment,
	pub source: VerdictSource,
	pub key: LogicalJudgmentKey,
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub targets: BTreeSet<String>,
}

/// Six-state observation of physical settlement durability (ADR 0238).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SettlementObservation {
	/// Durable state proves no physical attempt was dispatched.
	NotStarted,
	/// Dispatch was authorized or crashed between reply and storage; auto-resend is forbidden.
	InFlightUnknown { attempt_index: u8 },
	/// An unparseable JSON reply was confirmed and settled.
	/// `parse_attempts` counts malformed replies observed for this logical
	/// judgment including this one, independent of prior provider failures.
	/// Legacy records omit this field (`0`), which reconciles conservatively
	/// as `attempt_index + 1` so no extra retry is invented.
	MalformedResponse {
		attempt_index: u8,
		#[serde(default)]
		parse_attempts: u8,
		detail: String,
	},
	/// A valid verdict is durable; retries may only apply it.
	VerdictRecorded(RecordedVerdict),
	/// A typed provider failure occurred.
	ProviderFailure {
		attempt_index: u8,
		kind: ProviderFailureKind,
		retryable: bool,
	},
	/// The prompt exceeded the judge model's context window.
	ContextOverflow { attempt_index: u8 },
}

impl SettlementObservation {
	pub(super) fn attempt_index(&self) -> Option<u8> {
		match self {
			Self::NotStarted => None,
			Self::VerdictRecorded(receipt) => Some(receipt.attempt_index),
			Self::InFlightUnknown { attempt_index }
			| Self::MalformedResponse { attempt_index, .. }
			| Self::ProviderFailure { attempt_index, .. }
			| Self::ContextOverflow { attempt_index } => Some(*attempt_index),
		}
	}
}

/// Action permitted after inspecting durable settlement state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettlementDirective {
	AuthorizeDispatch {
		next_attempt_index: u8,
	},
	RequireIntervention {
		attempt_index: u8,
	},
	RetryParse {
		next_attempt_index: u8,
		detail: String,
	},
	FailJudgment {
		attempt_index: u8,
		reason: String,
	},
	RecheckRecorded(RecordedVerdict),
	RetryProviderFailure {
		next_attempt_index: u8,
		kind: ProviderFailureKind,
	},
	HoldForContextOverflow {
		attempt_index: u8,
	},
}

/// Reconcile a physical settlement observation without issuing duplicate model calls.
pub fn reconcile_settlement(
	observation: &SettlementObservation,
	max_parse_attempts: u8,
) -> SettlementDirective {
	match observation {
		SettlementObservation::NotStarted => SettlementDirective::AuthorizeDispatch {
			next_attempt_index: 0,
		},
		SettlementObservation::InFlightUnknown { attempt_index } => {
			SettlementDirective::RequireIntervention {
				attempt_index: *attempt_index,
			}
		}
		SettlementObservation::MalformedResponse {
			attempt_index,
			parse_attempts,
			detail,
		} => {
			let physical_attempts = attempt_index.saturating_add(1);
			// Omitted (`0`) or out-of-range parse counts fall back
			// conservatively to `physical_attempts` so legacy or invalid
			// payloads never gain an extra retry.
			let effective_parse_attempts =
				if *parse_attempts == 0 || *parse_attempts > physical_attempts {
					physical_attempts
				} else {
					*parse_attempts
				};
			match (effective_parse_attempts < max_parse_attempts)
				.then(|| attempt_index.checked_add(1))
				.flatten()
			{
				Some(next_attempt_index) => SettlementDirective::RetryParse {
					next_attempt_index,
					detail: detail.clone(),
				},
				None => SettlementDirective::FailJudgment {
					attempt_index: *attempt_index,
					reason: format!("Malformed judge response exhausted parse retries: {detail}"),
				},
			}
		}
		SettlementObservation::VerdictRecorded(verdict) => {
			SettlementDirective::RecheckRecorded(verdict.clone())
		}
		SettlementObservation::ProviderFailure {
			attempt_index,
			kind,
			retryable,
		} => {
			if *retryable && kind.is_retryable() {
				match attempt_index.checked_add(1) {
					Some(next_attempt_index) => SettlementDirective::RetryProviderFailure {
						next_attempt_index,
						kind: *kind,
					},
					None => SettlementDirective::FailJudgment {
						attempt_index: *attempt_index,
						reason: format!(
							"Provider failure exhausted attempt index space ({kind:?})"
						),
					},
				}
			} else {
				SettlementDirective::FailJudgment {
					attempt_index: *attempt_index,
					reason: format!("Non-retryable judge provider failure ({kind:?})"),
				}
			}
		}
		SettlementObservation::ContextOverflow { attempt_index } => {
			SettlementDirective::HoldForContextOverflow {
				attempt_index: *attempt_index,
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::goal::Verdict;

	fn sample_key(run_id: Uuid, epoch: i64, rev: u64, validity: &str) -> LogicalJudgmentKey {
		LogicalJudgmentKey {
			subject: JudgmentSubject::StandaloneRun { run_id },
			response_epoch: epoch,
			goal_revision: GoalRevision(rev),
			validity: JudgmentValidityFingerprint::parse(validity).unwrap(),
		}
	}

	#[test]
	fn logical_key_digest_distinguishes_goal_revisions() {
		let run = Uuid::from_u128(1);
		let rev1 = sample_key(run, 1, 1, "same-evidence");
		let rev3 = sample_key(run, 1, 3, "same-evidence");
		assert_ne!(rev1.canonical_digest(), rev3.canonical_digest());
		assert_eq!(
			rev1.canonical_digest(),
			sample_key(run, 1, 1, "same-evidence").canonical_digest()
		);
	}

	#[test]
	fn reconcile_enforces_no_auto_resend_single_parse_retry_and_apply_only_replay() {
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::NotStarted,
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::AuthorizeDispatch {
				next_attempt_index: 0
			}
		);
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::InFlightUnknown { attempt_index: 0 },
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::RequireIntervention { attempt_index: 0 }
		);
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::MalformedResponse {
					attempt_index: 0,
					parse_attempts: 1,
					detail: "bad json".into(),
				},
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::RetryParse {
				next_attempt_index: 1,
				detail: "bad json".into(),
			}
		);
		assert!(matches!(
			reconcile_settlement(
				&SettlementObservation::MalformedResponse {
					attempt_index: 1,
					parse_attempts: 2,
					detail: "bad json again".into(),
				},
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::FailJudgment {
				attempt_index: 1,
				..
			}
		));
		// A provider outage on attempt 0 does not consume parse retry budget.
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::ProviderFailure {
					attempt_index: 0,
					kind: ProviderFailureKind::Outage,
					retryable: true,
				},
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::RetryProviderFailure {
				next_attempt_index: 1,
				kind: ProviderFailureKind::Outage,
			}
		);
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::MalformedResponse {
					attempt_index: 1,
					parse_attempts: 1,
					detail: "first malformed after outage".into(),
				},
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::RetryParse {
				next_attempt_index: 2,
				detail: "first malformed after outage".into(),
			}
		);
		assert!(matches!(
			reconcile_settlement(
				&SettlementObservation::MalformedResponse {
					attempt_index: 2,
					parse_attempts: 2,
					detail: "second malformed after outage".into(),
				},
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::FailJudgment {
				attempt_index: 2,
				..
			}
		));
		let recorded = RecordedVerdict {
			attempt_index: 0,
			judgment: Judgment {
				unmet_criterion: None,
				correction: None,
				verdict: Verdict::Met,
				reason: "verified".into(),
			},
			source: VerdictSource::Model {
				call_id: Some(Uuid::from_u128(7)),
			},
			key: sample_key(Uuid::from_u128(1), 1, 1, "v1"),
			targets: BTreeSet::new(),
		};
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::VerdictRecorded(recorded.clone()),
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::RecheckRecorded(recorded)
		);
		let provider_failure = SettlementObservation::ProviderFailure {
			attempt_index: 0,
			kind: ProviderFailureKind::Refused,
			retryable: true,
		};
		let provider_failure_json = serde_json::to_value(&provider_failure).unwrap();
		assert_eq!(provider_failure_json["state"], "provider_failure");
		assert_eq!(provider_failure_json["kind"], "refused");
		assert_eq!(
			serde_json::from_value::<SettlementObservation>(provider_failure_json).unwrap(),
			provider_failure
		);
		assert!(matches!(
			reconcile_settlement(&provider_failure, DEFAULT_MAX_PARSE_ATTEMPTS),
			SettlementDirective::FailJudgment { .. }
		));
		assert_eq!(
			reconcile_settlement(
				&SettlementObservation::ContextOverflow { attempt_index: 0 },
				DEFAULT_MAX_PARSE_ATTEMPTS
			),
			SettlementDirective::HoldForContextOverflow { attempt_index: 0 }
		);
	}
}
