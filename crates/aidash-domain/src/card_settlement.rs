//! Card Settlement and Failure Delivery state machines (ADR 0228 §1.2).
//!
//! Connects cleanly to PR 2's [`SettlementContract`] and `WaitingState::Settle`
//! / `WaitingState::FailureDelivery` without merging either protocol into the
//! Run machine itself.
use crate::{
	ControlSource, Error, Result, RunControl, TaskStatus, intervention,
	run_state::{FailureTarget, SettlementContract, TerminalCause, TerminalKind, TerminalOutcome},
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod dispatch;
pub use dispatch::{
	CardDispatchScheduler, DispatchKind, FIRST_BACKOFF_MS, MAX_BACKOFF_MS, SLOW_WAIT_MS,
	TURN_REQUESTS, TURN_TIME_MS,
};

#[cfg(test)]
mod tests;

/// Non-transient failures before the Card Writer stops retrying a Settle Request.
pub const GIVE_UP_AFTER: u32 = 3;
/// Maximum persisted error text length.
pub const MAX_ERROR_CHARS: usize = 512;
/// Default retry delay when a Failure Delivery attempt fails.
pub const FAILURE_RETRY_SECONDS: i64 = 5;

pub fn truncate_error(error: &str) -> String {
	error.chars().take(MAX_ERROR_CHARS).collect()
}

/// Lifecycle of one `settle_requests` row driven serially by the Card Writer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettleRequestState {
	Queued,
	Applying,
	WaitingBackoff {
		retry_at: DateTime<Utc>,
		transient: bool,
	},
	GivingUp,
	Settled,
	HandedBack {
		reason: HandBackReason,
	},
	SettleFailed {
		last_error: String,
	},
}

impl SettleRequestState {
	pub const fn is_terminal(&self) -> bool {
		matches!(
			self,
			Self::Settled | Self::HandedBack { .. } | Self::SettleFailed { .. }
		)
	}
}

/// Why the Card Writer returned a Settle Request to the worker path instead of settling it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandBackReason {
	AuthorityChanged,
	ControlCancelled,
	OwnerChanged,
	RunLeftSettleWait,
	FailTaskWriteFailed,
}

/// Canonical state of one Settle Request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleRequestSlot {
	pub run_id: Uuid,
	pub request_id: Uuid,
	pub card_id: Uuid,
	pub control_revision: i64,
	pub attempts: u32,
	pub failures: u32,
	pub last_error: Option<String>,
	pub backoff_ms: u64,
	pub state: SettleRequestState,
}

impl SettleRequestSlot {
	pub fn new(run_id: Uuid, request_id: Uuid, card_id: Uuid, control_revision: i64) -> Self {
		Self {
			run_id,
			request_id,
			card_id,
			control_revision,
			attempts: 0,
			failures: 0,
			last_error: None,
			backoff_ms: FIRST_BACKOFF_MS,
			state: SettleRequestState::Queued,
		}
	}

	#[allow(clippy::too_many_arguments)]
	pub fn from_persisted(
		run_id: Uuid,
		request_id: Uuid,
		card_id: Uuid,
		control_revision: i64,
		attempts: u32,
		failures: u32,
		last_error: Option<String>,
		failed_at: Option<DateTime<Utc>>,
	) -> Self {
		let state = if failed_at.is_some() {
			SettleRequestState::SettleFailed {
				last_error: last_error.clone().unwrap_or_else(|| "unknown".into()),
			}
		} else {
			SettleRequestState::Queued
		};
		Self {
			run_id,
			request_id,
			card_id,
			control_revision,
			attempts,
			failures,
			last_error,
			backoff_ms: FIRST_BACKOFF_MS,
			state,
		}
	}
}

/// Events accepted by [`settle_next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleRequestEvent {
	/// Begin applying the oldest queued Settle Request under the Card head lock.
	BeginApply {
		settlement: SettlementContract,
		run_control: RunControl,
		run_control_revision: i64,
		task_owner_matches: bool,
	},
	/// Commit completed the Task and Run together.
	Succeeded,
	/// An attempt failed; transient errors retry indefinitely with backoff,
	/// non-transient errors enter `GivingUp` at [`GIVE_UP_AFTER`].
	Failed { error: String, transient: bool },
	/// Entering `GivingUp` succeeded in failing the Task and marking `SettleFailed`.
	FailTaskSucceeded,
	/// Entering `GivingUp` could not fail the Task, so responsibility returns to a worker.
	FailTaskFailed { error: String },
	/// Backoff expired and the request is eligible for another turn.
	BackoffElapsed,
}

/// Explicit typed effect produced by [`settle_next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleRequestEffect {
	None,
	ApplyCompletion,
	ForgetRequest,
	HandBackToWorker {
		request_id: Uuid,
		reason: HandBackReason,
		mark_failed: bool,
	},
	WaitBackoff {
		delay_ms: u64,
		transient: bool,
	},
	AttemptFailTask {
		request_id: Uuid,
		reason: String,
	},
	CompleteSettleFailed {
		request_id: Uuid,
		terminal_cause: TerminalCause,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleRequestTransition {
	pub slot: SettleRequestSlot,
	pub effect: SettleRequestEffect,
}

/// Pure transition function for Card Settlement requests.
pub fn settle_next(
	mut slot: SettleRequestSlot,
	event: SettleRequestEvent,
	now: DateTime<Utc>,
) -> Result<SettleRequestTransition> {
	let effect = match event {
		SettleRequestEvent::BeginApply {
			settlement,
			run_control,
			run_control_revision,
			task_owner_matches,
		} => {
			if slot.state != SettleRequestState::Queued {
				return Err(Error::Conflict(format!(
					"cannot begin settle request in state {:?}",
					slot.state
				)));
			}
			let awaiting_this = matches!(
				settlement,
				SettlementContract::AwaitingSettle { request_id, .. }
					if request_id == slot.request_id
			);
			if !awaiting_this {
				let reason = HandBackReason::RunLeftSettleWait;
				slot.state = SettleRequestState::HandedBack { reason };
				SettleRequestEffect::ForgetRequest
			} else if run_control != RunControl::Active {
				let reason = if run_control == RunControl::Cancelled {
					HandBackReason::ControlCancelled
				} else {
					HandBackReason::AuthorityChanged
				};
				slot.state = SettleRequestState::HandedBack { reason };
				SettleRequestEffect::HandBackToWorker {
					request_id: slot.request_id,
					reason,
					mark_failed: false,
				}
			} else if !task_owner_matches {
				let reason = HandBackReason::OwnerChanged;
				slot.state = SettleRequestState::HandedBack { reason };
				SettleRequestEffect::HandBackToWorker {
					request_id: slot.request_id,
					reason,
					mark_failed: false,
				}
			} else if run_control_revision != slot.control_revision {
				let reason = HandBackReason::AuthorityChanged;
				slot.state = SettleRequestState::HandedBack { reason };
				SettleRequestEffect::HandBackToWorker {
					request_id: slot.request_id,
					reason,
					mark_failed: false,
				}
			} else {
				slot.state = SettleRequestState::Applying;
				SettleRequestEffect::ApplyCompletion
			}
		}
		SettleRequestEvent::Succeeded => {
			if slot.state != SettleRequestState::Applying {
				return Err(Error::Conflict(format!(
					"cannot succeed settle request in state {:?}",
					slot.state
				)));
			}
			slot.state = SettleRequestState::Settled;
			slot.backoff_ms = FIRST_BACKOFF_MS;
			SettleRequestEffect::ForgetRequest
		}
		SettleRequestEvent::Failed { error, transient } => {
			if !matches!(
				slot.state,
				SettleRequestState::Queued | SettleRequestState::Applying
			) {
				return Err(Error::Conflict(format!(
					"cannot fail settle request in state {:?}",
					slot.state
				)));
			}
			let text = truncate_error(&error);
			slot.last_error = Some(text.clone());
			if transient {
				slot.attempts = slot.attempts.saturating_add(1);
				let delay_ms = slot.backoff_ms;
				slot.backoff_ms = (slot.backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
				slot.state = SettleRequestState::WaitingBackoff {
					retry_at: now + Duration::milliseconds(delay_ms as i64),
					transient: true,
				};
				SettleRequestEffect::WaitBackoff {
					delay_ms,
					transient: true,
				}
			} else {
				slot.failures = slot.failures.saturating_add(1);
				if slot.failures >= GIVE_UP_AFTER {
					slot.state = SettleRequestState::GivingUp;
					SettleRequestEffect::AttemptFailTask {
						request_id: slot.request_id,
						reason: format!("settle_failed: {text}"),
					}
				} else {
					let delay_ms = slot.backoff_ms;
					slot.backoff_ms = (slot.backoff_ms.saturating_mul(2)).min(MAX_BACKOFF_MS);
					slot.state = SettleRequestState::WaitingBackoff {
						retry_at: now + Duration::milliseconds(delay_ms as i64),
						transient: false,
					};
					SettleRequestEffect::WaitBackoff {
						delay_ms,
						transient: false,
					}
				}
			}
		}
		SettleRequestEvent::FailTaskSucceeded => {
			if slot.state != SettleRequestState::GivingUp {
				return Err(Error::Conflict(format!(
					"cannot finalize settle failure in state {:?}",
					slot.state
				)));
			}
			slot.state = SettleRequestState::SettleFailed {
				last_error: slot.last_error.clone().unwrap_or_else(|| "unknown".into()),
			};
			SettleRequestEffect::CompleteSettleFailed {
				request_id: slot.request_id,
				terminal_cause: TerminalCause::new(TerminalKind::SettleFailed),
			}
		}
		SettleRequestEvent::FailTaskFailed { error } => {
			if slot.state != SettleRequestState::GivingUp {
				return Err(Error::Conflict(format!(
					"cannot hand back settle request in state {:?}",
					slot.state
				)));
			}
			slot.last_error = Some(truncate_error(&error));
			let reason = HandBackReason::FailTaskWriteFailed;
			slot.state = SettleRequestState::HandedBack { reason };
			SettleRequestEffect::HandBackToWorker {
				request_id: slot.request_id,
				reason,
				mark_failed: true,
			}
		}
		SettleRequestEvent::BackoffElapsed => {
			if !matches!(slot.state, SettleRequestState::WaitingBackoff { .. }) {
				return Err(Error::Conflict(format!(
					"cannot wake settle request in state {:?}",
					slot.state
				)));
			}
			slot.state = SettleRequestState::Queued;
			SettleRequestEffect::None
		}
	};
	Ok(SettleRequestTransition { slot, effect })
}

/// Lifecycle of one Run in `WaitingState::FailureDelivery`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureDeliveryState {
	Waiting {
		target: FailureTarget,
		wake_at: DateTime<Utc>,
		last_delivery_error: Option<String>,
	},
	Claimed {
		target: FailureTarget,
		worker: Uuid,
		lease_until: DateTime<Utc>,
		last_delivery_error: Option<String>,
	},
	/// Authority Pause during Failure Delivery: preserves the saved terminal
	/// `target` while blocking worker claims until authority resumes.
	Paused {
		target: FailureTarget,
		wake_at: DateTime<Utc>,
		last_delivery_error: Option<String>,
		source: ControlSource,
		kind: intervention::Kind,
	},
	Delivered {
		target: FailureTarget,
		outcome: TerminalOutcome,
	},
}

impl FailureDeliveryState {
	pub fn target(&self) -> FailureTarget {
		match self {
			Self::Waiting { target, .. }
			| Self::Claimed { target, .. }
			| Self::Paused { target, .. }
			| Self::Delivered { target, .. } => *target,
		}
	}

	pub const fn is_terminal(&self) -> bool {
		matches!(self, Self::Delivered { .. })
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDeliverySlot {
	pub run_id: Uuid,
	pub state: FailureDeliveryState,
}

impl FailureDeliverySlot {
	pub fn from_settlement(
		settlement: SettlementContract,
		run_id: Uuid,
		control: RunControl,
		control_source: ControlSource,
		wake_at: DateTime<Utc>,
		last_delivery_error: Option<String>,
		pause_kind: Option<intervention::Kind>,
	) -> Result<Self> {
		let SettlementContract::AwaitingFailureDelivery { target, .. } = settlement else {
			return Err(Error::Conflict(
				"Run is not awaiting Failure Delivery".into(),
			));
		};
		let state = if control == RunControl::Paused {
			let kind = pause_kind.unwrap_or(match control_source {
				ControlSource::DeploymentAdministrator => intervention::Kind::SafetyStop,
				ControlSource::Tenant => intervention::Kind::ManualPause,
				ControlSource::System => intervention::Kind::AuthorityPause,
			});
			FailureDeliveryState::Paused {
				target,
				wake_at,
				last_delivery_error,
				source: control_source,
				kind,
			}
		} else {
			FailureDeliveryState::Waiting {
				target,
				wake_at,
				last_delivery_error,
			}
		};
		Ok(Self { run_id, state })
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureDeliveryEvent {
	Claim {
		worker: Uuid,
		lease_until: DateTime<Utc>,
		run_control: RunControl,
	},
	Complete {
		worker: Uuid,
		status: TaskStatus,
	},
	Fail {
		worker: Uuid,
		error: String,
		retry_delay_secs: i64,
	},
	PauseAuthority {
		source: ControlSource,
		kind: intervention::Kind,
	},
	ResumeAuthority,
	LeaseExpired,
	CancelRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FailureDeliveryEffects {
	pub claimed_by: Option<Uuid>,
	pub release_lease: Option<Uuid>,
	pub delivered: Option<TerminalOutcome>,
	pub cancel_subnodes: bool,
	pub retry_at: Option<DateTime<Utc>>,
	pub open_intervention: Option<intervention::Kind>,
	pub resolve_intervention: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDeliveryTransition {
	pub slot: FailureDeliverySlot,
	pub effects: FailureDeliveryEffects,
}

/// Pure transition function for Failure Delivery.
pub fn failure_delivery_next(
	mut slot: FailureDeliverySlot,
	event: FailureDeliveryEvent,
	now: DateTime<Utc>,
) -> Result<FailureDeliveryTransition> {
	let mut effects = FailureDeliveryEffects::default();
	match event {
		FailureDeliveryEvent::Claim {
			worker,
			lease_until,
			run_control,
		} => {
			if run_control == RunControl::Paused {
				return Err(Error::Conflict(
					"cannot claim Failure Delivery while paused".into(),
				));
			}
			let FailureDeliveryState::Waiting {
				target,
				wake_at,
				last_delivery_error,
			} = slot.state.clone()
			else {
				return Err(Error::Conflict(format!(
					"cannot claim Failure Delivery in state {:?}",
					slot.state
				)));
			};
			if wake_at > now
				&& !crate::run_state::failure_delivery_immediate(
					run_control,
					last_delivery_error.as_deref(),
				) {
				return Err(Error::Conflict(
					"Failure Delivery retry deadline has not elapsed".into(),
				));
			}
			slot.state = FailureDeliveryState::Claimed {
				target,
				worker,
				lease_until,
				last_delivery_error,
			};
			effects.claimed_by = Some(worker);
		}
		FailureDeliveryEvent::Complete { worker, status } => {
			let FailureDeliveryState::Claimed {
				target,
				worker: holder,
				..
			} = slot.state
			else {
				return Err(Error::Conflict(format!(
					"cannot complete Failure Delivery in state {:?}",
					slot.state
				)));
			};
			if holder != worker {
				return Err(Error::Conflict("Failure Delivery lease lost".into()));
			}
			let outcome = match status {
				TaskStatus::Completed => TerminalOutcome::Completed,
				TaskStatus::Failed => TerminalOutcome::Failed,
				TaskStatus::Cancelled | TaskStatus::Abandoned => TerminalOutcome::Cancelled,
				TaskStatus::Open
				| TaskStatus::Claimed
				| TaskStatus::Running
				| TaskStatus::Blocked => {
					return Err(Error::Invalid(
						"terminal delivery returned an executable task".into(),
					));
				}
			};
			slot.state = FailureDeliveryState::Delivered { target, outcome };
			effects.release_lease = Some(worker);
			effects.delivered = Some(outcome);
			effects.cancel_subnodes = outcome == TerminalOutcome::Cancelled;
			effects.resolve_intervention = true;
		}
		FailureDeliveryEvent::Fail {
			worker,
			error,
			retry_delay_secs,
		} => {
			let FailureDeliveryState::Claimed {
				target,
				worker: holder,
				..
			} = slot.state
			else {
				return Err(Error::Conflict(format!(
					"cannot retry Failure Delivery in state {:?}",
					slot.state
				)));
			};
			if holder != worker {
				return Err(Error::Conflict("Failure Delivery lease lost".into()));
			}
			let wake_at = now + Duration::seconds(retry_delay_secs.max(1));
			slot.state = FailureDeliveryState::Waiting {
				target,
				wake_at,
				last_delivery_error: Some(truncate_error(&error)),
			};
			effects.release_lease = Some(worker);
			effects.retry_at = Some(wake_at);
		}
		FailureDeliveryEvent::PauseAuthority { source, kind } => match slot.state.clone() {
			FailureDeliveryState::Waiting {
				target,
				wake_at,
				last_delivery_error,
			} => {
				slot.state = FailureDeliveryState::Paused {
					target,
					wake_at,
					last_delivery_error,
					source,
					kind,
				};
				effects.open_intervention = Some(kind);
			}
			FailureDeliveryState::Claimed {
				target,
				worker,
				last_delivery_error,
				..
			} => {
				slot.state = FailureDeliveryState::Paused {
					target,
					wake_at: now,
					last_delivery_error,
					source,
					kind,
				};
				effects.release_lease = Some(worker);
				effects.open_intervention = Some(kind);
			}
			FailureDeliveryState::Paused { .. } => {
				return Err(Error::Conflict("Failure Delivery already paused".into()));
			}
			FailureDeliveryState::Delivered { .. } => {
				return Err(Error::Conflict("Failure Delivery already delivered".into()));
			}
		},
		FailureDeliveryEvent::ResumeAuthority => {
			let FailureDeliveryState::Paused {
				target,
				last_delivery_error,
				..
			} = slot.state.clone()
			else {
				return Err(Error::Conflict("Failure Delivery is not paused".into()));
			};
			slot.state = FailureDeliveryState::Waiting {
				target,
				wake_at: now,
				last_delivery_error,
			};
			effects.resolve_intervention = true;
		}
		FailureDeliveryEvent::LeaseExpired => {
			let FailureDeliveryState::Claimed {
				target,
				worker,
				lease_until,
				last_delivery_error,
			} = slot.state.clone()
			else {
				return Err(Error::Conflict("Failure Delivery is not claimed".into()));
			};
			if now < lease_until {
				return Err(Error::Conflict(
					"Failure Delivery lease has not expired".into(),
				));
			}
			slot.state = FailureDeliveryState::Waiting {
				target,
				wake_at: now,
				last_delivery_error,
			};
			effects.release_lease = Some(worker);
		}
		FailureDeliveryEvent::CancelRequested => match slot.state.clone() {
			// A repeated stop must not reset the backoff of a failed delivery.
			FailureDeliveryState::Waiting {
				target,
				last_delivery_error: None,
				..
			} => {
				slot.state = FailureDeliveryState::Waiting {
					target,
					wake_at: now,
					last_delivery_error: None,
				};
			}
			FailureDeliveryState::Waiting { .. }
			| FailureDeliveryState::Claimed { .. }
			| FailureDeliveryState::Paused { .. } => {}
			FailureDeliveryState::Delivered { .. } => {
				return Err(Error::Conflict("Failure Delivery already delivered".into()));
			}
		},
	}
	Ok(FailureDeliveryTransition { slot, effects })
}
