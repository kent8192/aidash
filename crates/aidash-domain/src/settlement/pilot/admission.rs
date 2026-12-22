//! The one admission decision of a Work Queue, and the clearance only it gives.
//! Kept in its own module so that not even the gate can build a clearance.

use super::{
	super::record::NonEmptyReason,
	PilotGateConfig, PilotInterventionReason, PilotVerificationOutcome, UnverifiableReason,
	receipt::{ConsumerReceipt, PilotDelivery, PilotEndpoints, QueueId},
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchRole {
	/// The current pilot sample, which must always proceed past the Pilot Gate.
	PilotSample,
	/// Consumer work needed to verify the sample; the Pilot Gate never blocks it.
	PilotVerifierConsumer,
	/// Ordinary bulk item gated until pilot verification clears above threshold.
	BulkItem,
}

/// Facts the queue owns that stop an item whatever its role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueConditions {
	pub closed: bool,
	pub breaker_held: bool,
	/// An input of this item carries an unresolved Deliverable Taint.
	pub item_tainted: bool,
}

/// Live state of an activated gate. `delivery` is the sample's current
/// delivered result, or `None` when there is none that may count as proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::settlement) struct ActiveGateInput<'a> {
	pub config: PilotGateConfig,
	pub endpoints: &'a PilotEndpoints,
	pub config_generation: u64,
	pub delivery: Option<&'a PilotDelivery>,
	pub verification: &'a PilotVerificationOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::settlement) struct QueueAdmissionInput<'a> {
	pub queue: &'a QueueId,
	pub item_id: &'a str,
	pub role: DispatchRole,
	pub conditions: QueueConditions,
	/// Cumulative items submitted across waves (prevents small-wave bypass).
	pub cumulative_submitted_items: u32,
	/// `None` while the queue has no `PilotGateActivated` event, so records from
	/// before the gate replay under the rules they were written with.
	pub gate: Option<ActiveGateInput<'a>>,
}

/// Why one item was admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PilotClearanceBasis {
	/// The queue has no activated Pilot Gate.
	BeforeActivation,
	/// Item is the pilot sample or its verifying consumer.
	PilotPath,
	/// Allowance for this evaluation only, while cumulative submissions stay at
	/// or below the threshold.
	WithinCumulativeThreshold { threshold: u32 },
	/// Verified against exactly the current binding.
	Verified(Box<ConsumerReceipt>),
	/// Waived for the current configuration generation.
	Waived {
		waived_by: String,
		reason: NonEmptyReason,
	},
}

/// Live clearance for one dispatch, bound to the queue, item, configuration
/// generation and cumulative scale it was decided for. Never persisted.
///
/// Only [`super::PilotGate::admission`] returns one, and what it is decided from
/// stays inside this crate:
///
/// ```compile_fail
/// use aidash_domain::settlement::{PilotClearance, PilotClearanceBasis};
/// let _ = PilotClearance { basis: PilotClearanceBasis::PilotPath, ..todo!() };
/// ```
///
/// ```compile_fail
/// use aidash_domain::settlement::PilotClearance;
/// fn wire<T: serde::de::DeserializeOwned>() {}
/// wire::<PilotClearance>();
/// ```
///
/// ```compile_fail
/// use aidash_domain::settlement::evaluate_queue_admission;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PilotClearance {
	queue: QueueId,
	item_id: String,
	config_generation: Option<u64>,
	cumulative_submitted_items: u32,
	basis: PilotClearanceBasis,
}

impl PilotClearance {
	fn grant(input: &QueueAdmissionInput<'_>, basis: PilotClearanceBasis) -> Self {
		Self {
			queue: input.queue.clone(),
			item_id: input.item_id.to_owned(),
			config_generation: input.gate.map(|gate| gate.config_generation),
			cumulative_submitted_items: input.cumulative_submitted_items,
			basis,
		}
	}

	pub fn queue(&self) -> &QueueId {
		&self.queue
	}

	pub fn item_id(&self) -> &str {
		&self.item_id
	}

	/// `None` before the gate is activated.
	pub fn config_generation(&self) -> Option<u64> {
		self.config_generation
	}

	pub fn cumulative_submitted_items(&self) -> u32 {
		self.cumulative_submitted_items
	}

	pub fn basis(&self) -> &PilotClearanceBasis {
		&self.basis
	}
}

/// Single authoritative Work Queue admission result unifying Breaker Hold,
/// Deliverable Taint, Pilot Gate, and `WaitResolver` escalation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueAdmissionDecision {
	Admit(PilotClearance),
	QueueClosed,
	HeldByBreaker,
	HeldByTaint,
	/// Waiting for pilot completion or verification without occupying an item
	/// execution slot.
	HoldWaitingForPilot {
		wake_conductor_on_pilot_end: bool,
	},
	/// A pilot sample failed and the next one is under way.
	HoldForPilotRepair {
		attempt: u32,
		max_attempts: u32,
	},
	/// Transiently unverifiable: re-evaluated later without Deliverable Taint.
	HoldUnverifiable {
		reason: UnverifiableReason,
		deadline_at: DateTime<Utc>,
	},
	/// Waits for an operator to retry, waive or close.
	RequireIntervention {
		reason: PilotInterventionReason,
	},
}

const WAIT_FOR_PILOT: QueueAdmissionDecision = QueueAdmissionDecision::HoldWaitingForPilot {
	wake_conductor_on_pilot_end: true,
};

/// Whether `receipt` proves exactly the live binding. The destructuring makes a
/// new binding field a compile error here instead of a silent omission.
fn proves(
	receipt: &ConsumerReceipt,
	input: &QueueAdmissionInput<'_>,
	gate: &ActiveGateInput<'_>,
) -> bool {
	let super::PilotBinding {
		route: super::PilotRoute {
			queue,
			endpoints,
			config_generation,
		},
		delivery,
	} = receipt.binding();
	queue == input.queue
		&& endpoints == gate.endpoints
		&& *config_generation == gate.config_generation
		&& gate.delivery == Some(delivery)
}

/// Pure single-source admission evaluation shared by dispatch, readmission,
/// Breaker resume, cross-queue Pass, and `WaitResolver` derivation.
///
/// A Breaker Hold comes first and stops the pilot sample too. Passing time only
/// ever turns a hold into an Intervention, never into an admission.
pub(in crate::settlement) fn evaluate_queue_admission(
	input: &QueueAdmissionInput<'_>,
	now: DateTime<Utc>,
) -> QueueAdmissionDecision {
	let admit = |basis| QueueAdmissionDecision::Admit(PilotClearance::grant(input, basis));
	if input.conditions.closed {
		return QueueAdmissionDecision::QueueClosed;
	}
	if input.conditions.breaker_held {
		return QueueAdmissionDecision::HeldByBreaker;
	}
	if input.conditions.item_tainted {
		return QueueAdmissionDecision::HeldByTaint;
	}
	let Some(gate) = &input.gate else {
		return admit(PilotClearanceBasis::BeforeActivation);
	};
	match input.role {
		DispatchRole::PilotSample | DispatchRole::PilotVerifierConsumer => {
			return admit(PilotClearanceBasis::PilotPath);
		}
		DispatchRole::BulkItem => {}
	}
	if input.cumulative_submitted_items <= gate.config.bulk_threshold {
		return admit(PilotClearanceBasis::WithinCumulativeThreshold {
			threshold: gate.config.bulk_threshold,
		});
	}
	match gate.verification {
		PilotVerificationOutcome::PendingPilot => WAIT_FOR_PILOT,
		PilotVerificationOutcome::Verified { receipt } => {
			if proves(receipt, input, gate) {
				admit(PilotClearanceBasis::Verified(receipt.clone()))
			} else {
				WAIT_FOR_PILOT
			}
		}
		PilotVerificationOutcome::ExplicitWaiver {
			config_generation,
			waived_by,
			reason,
		} => {
			if *config_generation == gate.config_generation {
				admit(PilotClearanceBasis::Waived {
					waived_by: waived_by.clone(),
					reason: reason.clone(),
				})
			} else {
				WAIT_FOR_PILOT
			}
		}
		PilotVerificationOutcome::RepairableFailure { attempts, .. } => {
			if *attempts >= gate.config.max_repair_attempts {
				QueueAdmissionDecision::RequireIntervention {
					reason: PilotInterventionReason::RepairBudgetExhausted,
				}
			} else {
				QueueAdmissionDecision::HoldForPilotRepair {
					attempt: *attempts,
					max_attempts: gate.config.max_repair_attempts,
				}
			}
		}
		PilotVerificationOutcome::Unverifiable {
			reason,
			deadline_at,
			..
		} => {
			if now >= *deadline_at {
				QueueAdmissionDecision::RequireIntervention {
					reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
				}
			} else {
				QueueAdmissionDecision::HoldUnverifiable {
					reason: *reason,
					deadline_at: *deadline_at,
				}
			}
		}
		PilotVerificationOutcome::InterventionRequired { reason } => {
			QueueAdmissionDecision::RequireIntervention { reason: *reason }
		}
	}
}
