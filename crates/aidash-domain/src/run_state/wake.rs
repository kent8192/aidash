//! Explicit wake classification and effective `next_wake_at` derived from the
//! persisted Run envelope (ADR 0257). Domain `due()` remains authoritative; this
//! helper mirrors the intrinsic schedule so Phase 1 SQL indexes stay a sound
//! superset without hiding repair or immediately runnable work.
use super::{ApprovalRef, RecoveryState, RunMetadata, RunPhase, RunState, WaitingState, decode};
use crate::RunControl;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Explicit scheduling classification stored on `task_executions.wake_kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WakeKind {
	/// Immediately eligible once no live lease holds the Run.
	Immediate,
	/// Governed by `next_wake_at` (plus any event/input wake producers).
	Timed,
	/// No timer deadline; wakes only on producer events or inputs.
	EventOnly,
	/// Malformed, unmigrated, or undecodable state requiring immediate repair.
	Repair,
}

impl WakeKind {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Immediate => "immediate",
			Self::Timed => "timed",
			Self::EventOnly => "event_only",
			Self::Repair => "repair",
		}
	}
}

/// Persisted intrinsic wake schedule for a `task_executions` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakeSchedule {
	pub kind: WakeKind,
	pub next_wake_at: Option<DateTime<Utc>>,
}

impl WakeSchedule {
	pub const IMMEDIATE: Self = Self {
		kind: WakeKind::Immediate,
		next_wake_at: None,
	};
	pub const EVENT_ONLY: Self = Self {
		kind: WakeKind::EventOnly,
		next_wake_at: None,
	};
	pub const REPAIR: Self = Self {
		kind: WakeKind::Repair,
		next_wake_at: None,
	};

	pub const fn timed(at: DateTime<Utc>) -> Self {
		Self {
			kind: WakeKind::Timed,
			next_wake_at: Some(at),
		}
	}
}

/// Earliest non-null floor across `recovery.retry.at` and `recovery.placement.due()`.
fn floor_deadline(recovery: &RecoveryState) -> Option<DateTime<Utc>> {
	match (
		recovery.retry.as_ref().map(|r| r.at),
		recovery.placement.as_ref().map(|p| p.due()),
	) {
		(Some(retry), Some(placement)) => Some(retry.max(placement)),
		(Some(retry), None) => Some(retry),
		(None, Some(placement)) => Some(placement),
		(None, None) => None,
	}
}

fn with_floor(base: Option<DateTime<Utc>>, floor: Option<DateTime<Utc>>) -> WakeSchedule {
	match base {
		None => WakeSchedule::EVENT_ONLY,
		Some(at) => WakeSchedule::timed(floor.map_or(at, |f| at.max(f))),
	}
}

/// Computes the intrinsic `(wake_kind, next_wake_at)` for a Run row using only
/// fields stored on `task_executions`.
///
/// External tables (`core_records` capability approvals, `human_requests`,
/// `core_operations`, `task_dependencies`, and `run_activations` coalesced
/// events, and the `external_agent_profile_waits` of a hold or an outage) are
/// folded in by the database trigger or producer obligations.
pub fn wake_schedule(metadata: &RunMetadata, pending: &Value, context: &Value) -> WakeSchedule {
	if metadata.phase.is_terminal()
		|| metadata.control == RunControl::Paused
		|| metadata.revision >= i64::MAX - 2
		// The Card Writer owns a Run in Settle Wait, even a cancelled one
		// (`SchedulingContract::CardWriter`).
		|| (metadata.phase == RunPhase::Waiting && pending["data"]["reason"] == "settle")
	{
		return WakeSchedule::EVENT_ONLY;
	}
	if !pending.is_object() || !context.is_object() {
		return WakeSchedule::REPAIR;
	}
	let Ok((state, recovery)) = decode(metadata.phase, pending.clone()) else {
		return WakeSchedule::REPAIR;
	};
	let floor = floor_deadline(&recovery);
	if metadata.control == RunControl::Cancelled {
		if let RunState::Waiting(wait) = &state
			&& let WaitingState::FailureDelivery {
				wake_at,
				last_delivery_error,
				..
			} = wait.as_ref()
			&& !super::contracts::failure_delivery_immediate(
				metadata.control,
				last_delivery_error.as_deref(),
			) {
			return with_floor(Some(*wake_at), floor);
		}
		return WakeSchedule::IMMEDIATE;
	}
	let remote = context["binding_snapshot"]["remote"] == true;
	let home_poll_at = metadata.updated_at + recovery.home_poll.delay();

	match (&metadata.phase, state) {
		(RunPhase::Ready | RunPhase::Thinking | RunPhase::ToolCall, _) => {
			floor.map_or(WakeSchedule::IMMEDIATE, WakeSchedule::timed)
		}
		(_, RunState::Waiting(wait)) => match wait.as_ref() {
			WaitingState::Outage { wake_at, .. }
			| WaitingState::Timer { wake_at, .. }
			| WaitingState::FailureDelivery { wake_at, .. }
			| WaitingState::Operation { wake_at, .. }
			| WaitingState::Dependencies { wake_at, .. } => with_floor(Some(*wake_at), floor),
			// A page of wait events is still unread, so the Run continues at once.
			WaitingState::TaskWait { .. } if recovery.wait_continuation.is_some() => {
				floor.map_or(WakeSchedule::IMMEDIATE, WakeSchedule::timed)
			}
			WaitingState::TaskWait { wake_at, .. } => {
				let base = if remote {
					(*wake_at).min(home_poll_at)
				} else {
					*wake_at
				};
				with_floor(Some(base), floor)
			}
			WaitingState::ExternalAgentAllowance { resets_at, .. } => with_floor(*resets_at, floor),
			WaitingState::Human { answer_by, .. } => {
				let base = if remote {
					Some(home_poll_at)
				} else {
					*answer_by
				};
				with_floor(base, floor)
			}
			WaitingState::Reconciliation { .. } => {
				let base = remote.then_some(home_poll_at);
				with_floor(base, floor)
			}
			WaitingState::Approval {
				approval: ApprovalRef::Home { expires_at, .. },
				..
			} => {
				let base = if remote { home_poll_at } else { *expires_at };
				with_floor(Some(base), floor)
			}
			WaitingState::Approval {
				approval: ApprovalRef::Capability { .. },
				..
			}
			| WaitingState::ProfileHold { .. }
			| WaitingState::Settle { .. } => WakeSchedule::EVENT_ONLY,
			// A decision may have already woken the Run when the final
			// target fence found concurrent work. Retry the same decision.
			WaitingState::CompletionReview { .. } => {
				floor.map_or(WakeSchedule::EVENT_ONLY, WakeSchedule::timed)
			}
		},
		_ => WakeSchedule::REPAIR,
	}
}

#[cfg(test)]
mod tests;
