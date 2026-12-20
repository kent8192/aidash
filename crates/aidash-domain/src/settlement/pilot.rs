//! Deadlock-free Pilot Gate, consumer-authority verification receipts, and
//! unified Work Queue admission decisions (ADR 0238, #1846, #1849).

use super::{
	lineage::DeliverableId,
	record::{NonEmptyReason, Sha256Digest},
};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Authority under which a [`ConsumerReceipt`] verified readability.
///
/// Host-admin BlobStore access is intentionally unrepresentable here:
///
/// ```compile_fail
/// use aidash_domain::settlement::VerificationAuthority;
/// let _ = VerificationAuthority::HostAdmin;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationAuthority {
	IntendedConsumerRole { role: String },
	ConsumerDelegatedVerifier { consumer_role: String },
}

/// Post-settlement proof that an intended consumer read a Deliverable and
/// matched its SHA-256 digest under consumer authority.
///
/// Cannot be constructed directly without validation:
///
/// ```compile_fail
/// use aidash_domain::settlement::ConsumerReceipt;
/// let _ = ConsumerReceipt { deliverable_id: todo!(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsumerReceipt {
	deliverable_id: DeliverableId,
	producer: String,
	consumer: String,
	tools_fingerprint: String,
	destination: String,
	config_generation: u64,
	verified_digest: Sha256Digest,
	authority: VerificationAuthority,
	verified_at: DateTime<Utc>,
}

impl ConsumerReceipt {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		deliverable_id: DeliverableId,
		producer: impl Into<String>,
		consumer: impl Into<String>,
		tools_fingerprint: impl Into<String>,
		destination: impl Into<String>,
		config_generation: u64,
		verified_digest: Sha256Digest,
		authority: VerificationAuthority,
		verified_at: DateTime<Utc>,
	) -> Result<Self> {
		let producer = producer.into();
		let consumer = consumer.into();
		let tools_fingerprint = tools_fingerprint.into();
		let destination = destination.into();
		if [
			producer.as_str(),
			consumer.as_str(),
			tools_fingerprint.as_str(),
			destination.as_str(),
		]
		.iter()
		.any(|field| field.trim().is_empty())
		{
			return Err(Error::Invalid(
				"ConsumerReceipt requires non-empty producer, consumer, tools_fingerprint, and destination"
					.into(),
			));
		}
		match &authority {
			VerificationAuthority::IntendedConsumerRole { role }
			| VerificationAuthority::ConsumerDelegatedVerifier {
				consumer_role: role,
			} if role.trim().is_empty() => {
				return Err(Error::Invalid(
					"ConsumerReceipt authority role must not be empty".into(),
				));
			}
			_ => {}
		}
		Ok(Self {
			deliverable_id,
			producer,
			consumer,
			tools_fingerprint,
			destination,
			config_generation,
			verified_digest,
			authority,
			verified_at,
		})
	}

	pub fn deliverable_id(&self) -> DeliverableId {
		self.deliverable_id
	}

	pub fn producer(&self) -> &str {
		&self.producer
	}

	pub fn consumer(&self) -> &str {
		&self.consumer
	}

	pub fn tools_fingerprint(&self) -> &str {
		&self.tools_fingerprint
	}

	pub fn destination(&self) -> &str {
		&self.destination
	}

	pub fn config_generation(&self) -> u64 {
		self.config_generation
	}

	pub fn verified_digest(&self) -> &Sha256Digest {
		&self.verified_digest
	}

	pub fn authority(&self) -> &VerificationAuthority {
		&self.authority
	}

	pub fn verified_at(&self) -> DateTime<Utc> {
		self.verified_at
	}

	/// Check whether this receipt matches the live queue binding. Any change
	/// to producer, consumer, tools, destination, or config_generation requires
	/// fresh verification.
	pub fn matches_binding(
		&self,
		producer: &str,
		consumer: &str,
		tools_fingerprint: &str,
		destination: &str,
		config_generation: u64,
	) -> bool {
		self.producer == producer
			&& self.consumer == consumer
			&& self.tools_fingerprint == tools_fingerprint
			&& self.destination == destination
			&& self.config_generation == config_generation
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiableReason {
	PermissionPending,
	SilentNode,
	PublicationPending,
	TemporaryStorageUnavailable,
}

/// Latest verification status for a queue's Pilot Gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PilotVerificationOutcome {
	PendingPilot,
	Verified {
		receipt: ConsumerReceipt,
	},
	RepairableFailure {
		attempts: u32,
		reason: NonEmptyReason,
	},
	Unverifiable {
		attempts: u32,
		first_observed_at: DateTime<Utc>,
		reason: UnverifiableReason,
	},
	ExplicitWaiver {
		config_generation: u64,
		waived_by: String,
		reason: NonEmptyReason,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchRole {
	/// A pilot sample item that must always proceed past Pilot Gate.
	PilotSample,
	/// Consumer work needed to verify a pilot delivery; must never be blocked by Pilot Gate.
	PilotVerifierConsumer,
	/// Ordinary bulk item gated until pilot verification clears above threshold.
	BulkItem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PilotGateConfig {
	/// Cumulative item count above which bulk dispatch requires pilot verification.
	pub bulk_threshold: u32,
	/// Maximum bounded repair attempts before escalating to an explicit Intervention.
	pub max_repair_attempts: u32,
	/// Maximum seconds an Unverifiable check may wait before escalating to an Intervention.
	pub unverifiable_deadline_secs: i64,
}

impl Default for PilotGateConfig {
	fn default() -> Self {
		Self {
			bulk_threshold: 10,
			max_repair_attempts: 3,
			unverifiable_deadline_secs: 900,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueAdmissionInput {
	pub breaker_held: bool,
	pub config: PilotGateConfig,
	/// Cumulative items submitted to this queue across waves (prevents small-wave bypass).
	pub cumulative_submitted_items: u32,
	pub producer: String,
	pub consumer: String,
	pub tools_fingerprint: String,
	pub destination: String,
	pub config_generation: u64,
	pub verification: PilotVerificationOutcome,
	pub role: DispatchRole,
}

/// Live clearance returned by [`evaluate_queue_admission`] for bulk dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PilotClearance {
	/// Item is a pilot sample or its verifying consumer (prevents wave-manifest deadlock).
	PilotPath,
	/// Non-persisted per-evaluation allowance while cumulative submissions remain at or below threshold.
	WithinCumulativeThreshold {
		cumulative_submitted_items: u32,
		threshold: u32,
	},
	/// Verified against the current `(producer, consumer, tools, destination, config_generation)`.
	Verified(ConsumerReceipt),
	/// Explicitly waived for the current `config_generation` with a recorded reason.
	Waived {
		config_generation: u64,
		waived_by: String,
		reason: NonEmptyReason,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PilotInterventionReason {
	RepairBudgetExhausted,
	UnverifiableDeadlineExceeded,
}

/// Single authoritative Work Queue admission result unifying Breaker Hold,
/// Pilot Gate, and WaitResolver escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueAdmissionDecision {
	Admit(PilotClearance),
	HeldByBreaker,
	/// Waiting for pilot completion/verification without occupying an item execution slot.
	HoldWaitingForPilot {
		wake_conductor_on_pilot_end: bool,
	},
	HoldForPilotRepair {
		attempt: u32,
		max_attempts: u32,
	},
	/// Transiently unverifiable: schedules re-evaluation without creating Deliverable Taint.
	HoldUnverifiable {
		reason: UnverifiableReason,
		deadline_at: DateTime<Utc>,
	},
	/// Bounded repair or unverifiable deadline exhausted: escalate into WaitResolver Intervention.
	RequireIntervention {
		reason: PilotInterventionReason,
	},
}

/// Pure single-source admission evaluation shared by dispatch, readmission,
/// Breaker resume, cross-queue Pass, and WaitResolver derivation.
pub fn evaluate_queue_admission(
	input: &QueueAdmissionInput,
	now: DateTime<Utc>,
) -> QueueAdmissionDecision {
	if input.breaker_held {
		return QueueAdmissionDecision::HeldByBreaker;
	}
	match input.role {
		DispatchRole::PilotSample | DispatchRole::PilotVerifierConsumer => {
			return QueueAdmissionDecision::Admit(PilotClearance::PilotPath);
		}
		DispatchRole::BulkItem => {}
	}
	if input.cumulative_submitted_items <= input.config.bulk_threshold {
		return QueueAdmissionDecision::Admit(PilotClearance::WithinCumulativeThreshold {
			cumulative_submitted_items: input.cumulative_submitted_items,
			threshold: input.config.bulk_threshold,
		});
	}
	match &input.verification {
		PilotVerificationOutcome::PendingPilot => QueueAdmissionDecision::HoldWaitingForPilot {
			wake_conductor_on_pilot_end: true,
		},
		PilotVerificationOutcome::Verified { receipt } => {
			if receipt.matches_binding(
				&input.producer,
				&input.consumer,
				&input.tools_fingerprint,
				&input.destination,
				input.config_generation,
			) {
				QueueAdmissionDecision::Admit(PilotClearance::Verified(receipt.clone()))
			} else {
				// Configuration, consumer, tools, or destination changed: require fresh pilot verification.
				QueueAdmissionDecision::HoldWaitingForPilot {
					wake_conductor_on_pilot_end: true,
				}
			}
		}
		PilotVerificationOutcome::ExplicitWaiver {
			config_generation,
			waived_by,
			reason,
		} => {
			if *config_generation == input.config_generation {
				QueueAdmissionDecision::Admit(PilotClearance::Waived {
					config_generation: *config_generation,
					waived_by: waived_by.clone(),
					reason: reason.clone(),
				})
			} else {
				QueueAdmissionDecision::HoldWaitingForPilot {
					wake_conductor_on_pilot_end: true,
				}
			}
		}
		PilotVerificationOutcome::RepairableFailure { attempts, .. } => {
			if *attempts >= input.config.max_repair_attempts {
				QueueAdmissionDecision::RequireIntervention {
					reason: PilotInterventionReason::RepairBudgetExhausted,
				}
			} else {
				QueueAdmissionDecision::HoldForPilotRepair {
					attempt: *attempts,
					max_attempts: input.config.max_repair_attempts,
				}
			}
		}
		PilotVerificationOutcome::Unverifiable {
			first_observed_at,
			reason,
			..
		} => {
			let deadline_at =
				*first_observed_at + Duration::seconds(input.config.unverifiable_deadline_secs);
			if now >= deadline_at {
				QueueAdmissionDecision::RequireIntervention {
					reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
				}
			} else {
				QueueAdmissionDecision::HoldUnverifiable {
					reason: *reason,
					deadline_at,
				}
			}
		}
	}
}
