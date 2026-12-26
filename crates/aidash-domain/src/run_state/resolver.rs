//! Mandatory typed WaitResolver and RunControlState invariant (ADR 0226, ADR 0231).
//!
//! Every non-terminal Run is either immediately runnable or suspended with a
//! concrete, typed [`WaitResolver`] naming the mechanism that can advance or
//! terminate it. A `Paused` Run without a [`PauseOwner`] is unrepresentable.
use super::{ApprovalRef, FailureTarget, RecoveryState, RunState, WaitingState};
use crate::{
	Error, Result, Run, RunControl, RunPhase,
	conductor_request::ConductorRequestId,
	external_agent::{ProfileHoldKind, ProfileWaitSubscription},
	intervention,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Automatic recovery mechanisms that may hold a Run `PAUSED` without opening
/// a `run_interventions` row (ADR 0132, ADR 0227 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IdentityAutoRecoveryKind {
	/// The deployment's identity status refresher is actively retrying the origin.
	IdentityRefresh,
	/// An explicit opt-in account restoration is actively eligible to resume the Run.
	AccountRecovery,
}

/// Who owns progress responsibility while a Run is `PAUSED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "owner", rename_all = "snake_case")]
pub enum PauseOwner {
	/// Backed by an open `run_interventions` row (and `card_intervention_requests`
	/// when the Run is a conducted child).
	Intervention { kind: intervention::Kind },
	/// Backed by an actively scheduled ADR 0132 identity/account recovery loop.
	IdentityAutoRecovery { kind: IdentityAutoRecoveryKind },
	/// Owned by an active Tenant Deletion during its grace period (ADR 0060).
	TenantDeletion { deletion_id: Uuid },
}

impl PauseOwner {
	/// Deletion takes ownership even if an earlier Intervention remains open.
	pub fn from_persisted(
		deletion: Option<Uuid>,
		intervention: Option<intervention::Kind>,
	) -> Option<Self> {
		deletion
			.map(|deletion_id| Self::TenantDeletion { deletion_id })
			.or_else(|| intervention.map(|kind| Self::Intervention { kind }))
	}
}

/// Control state of a Run that makes a resolver-less `Paused` state unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "control", rename_all = "snake_case")]
pub enum RunControlState {
	Active,
	Paused(PauseOwner),
	Cancelled,
}

impl RunControlState {
	pub fn as_control(self) -> RunControl {
		match self {
			Self::Active => RunControl::Active,
			Self::Paused(_) => RunControl::Paused,
			Self::Cancelled => RunControl::Cancelled,
		}
	}

	pub fn pause_owner(self) -> Option<PauseOwner> {
		match self {
			Self::Paused(owner) => Some(owner),
			Self::Active | Self::Cancelled => None,
		}
	}

	/// Build a validated [`RunControlState`] from persisted `(control, pause_owner)`.
	/// Rejects any `Paused` Run without an explicit [`PauseOwner`] and any
	/// non-`Paused` Run carrying a stale [`PauseOwner`].
	pub fn from_parts(control: RunControl, pause_owner: Option<PauseOwner>) -> Result<Self> {
		match (control, pause_owner) {
			(RunControl::Active, None) => Ok(Self::Active),
			(RunControl::Cancelled, None) => Ok(Self::Cancelled),
			(RunControl::Paused, Some(owner)) => Ok(Self::Paused(owner)),
			(RunControl::Paused, None) => Err(Error::Invalid(
				"paused Run must carry a typed PauseOwner (ADR 0231)".into(),
			)),
			(RunControl::Active | RunControl::Cancelled, Some(_)) => Err(Error::Invalid(
				"only a paused Run may carry a PauseOwner".into(),
			)),
		}
	}
}

/// Typed interpretation of [`WaitingState::ExternalAgentAllowance`]'s reset boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "allowance", rename_all = "snake_case")]
pub enum AllowanceWait {
	/// Automatically wakes at the provider-reported reset deadline.
	Until { resets_at: DateTime<Utc> },
	/// No reset deadline exists; backed by an open `ExternalAgentAllowance` Intervention.
	AwaitingIntervention,
}

impl AllowanceWait {
	pub fn from_resets_at(resets_at: Option<DateTime<Utc>>) -> Self {
		match resets_at {
			Some(resets_at) => Self::Until { resets_at },
			None => Self::AwaitingIntervention,
		}
	}
}

/// Which timer-driven mechanism wakes a [`WaitResolver::Timer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimerWaitKind {
	Outage,
	Timer,
	FailureDelivery(FailureTarget),
	ExternalAgentAllowance,
	Retry,
	PlacementCapacity,
}

/// Which `human_requests` flow backs a [`WaitResolver::HumanRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HumanWaitKind {
	Question,
	Reconciliation,
	HomeApproval,
}

/// Which activation watch backs a [`WaitResolver::ActivationWatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "watch", rename_all = "snake_case")]
pub enum ActivationWatchKind {
	TaskWait {
		cursor: i64,
		team_wait: bool,
	},
	Dependencies,
	/// A `task_plan_observe` wait on a registered Duty observation. The Duty
	/// fires on its own schedule, so unlike a plain `task_wait` it wakes the
	/// Run without anybody else acting. Only an explicit registration makes a
	/// watch this kind; a `task_wait` without one stays a generic watch.
	DutyObservation {
		observation: Uuid,
		cursor: i64,
	},
}

/// Concrete mechanism responsible for advancing or terminating a suspended Run.
///
/// Aligned 1-to-1 with ADR 0226–0228 durable tables, timers and handoffs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitResolver {
	Timer {
		wake_at: DateTime<Utc>,
		timer: TimerWaitKind,
	},
	HumanRequest {
		request_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		answer_by: Option<DateTime<Utc>>,
		human: HumanWaitKind,
	},
	CapabilityApproval {
		approval_id: Uuid,
	},
	Operation {
		operation_id: Uuid,
		wake_at: DateTime<Utc>,
	},
	ActivationWatch {
		wake_at: DateTime<Utc>,
		watch: ActivationWatchKind,
	},
	CardSettle {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		request_id: Option<Uuid>,
	},
	Intervention {
		intervention: intervention::Kind,
	},
	IdentityAutoRecovery {
		recovery: IdentityAutoRecoveryKind,
	},
	TenantDeletion {
		deletion_id: Uuid,
	},
	/// A Participant waits for the Conductor to decide its open Conductor
	/// Request (ADR 0240 §2). Only the Conductor moves it on.
	AwaitingConductorDecision {
		request_id: ConductorRequestId,
	},
	/// The Conductor decided the Participant's request and the host owes the
	/// reply: the durable `PendingDelivery` record is the resolver until the
	/// reply reaches the Participant's authorized Run (ADR 0240 §2).
	PendingConductorDelivery {
		request_id: ConductorRequestId,
	},
	/// A subscription to a Coordinator-owned profile hold (ADR 0252 §6). The
	/// hold outlives this Run, so cancelling the Run strands no other waiter.
	ProfileHold {
		hold_id: Uuid,
		hold_generation: u64,
		hold: ProfileHoldKind,
	},
	/// An authorized person must approve or request changes before committing
	/// the Fold into Space Base and publishing Drive deliverables (ADR 0271).
	CompletionReview {
		review_id: Uuid,
	},
}

/// Content-free resolver projection safe for lists, WaitGraph and cross-Node views.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitResolverSummary {
	Timer {
		wake_at: DateTime<Utc>,
		timer: TimerWaitKind,
	},
	HumanRequest {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		answer_by: Option<DateTime<Utc>>,
		human: HumanWaitKind,
	},
	CapabilityApproval,
	Operation {
		wake_at: DateTime<Utc>,
	},
	/// A generic activation watch: a `task_wait` (its 1-hour ceiling
	/// included) or Task Plan dependencies.
	ActivationWatch {
		wake_at: DateTime<Utc>,
		team_wait: bool,
	},
	/// A watch on a registered Duty observation (`task_plan_observe`).
	DutyObservation {
		wake_at: DateTime<Utc>,
	},
	CardSettle,
	Intervention {
		intervention: intervention::Kind,
	},
	IdentityAutoRecovery {
		recovery: IdentityAutoRecoveryKind,
	},
	TenantDeletion,
	AwaitingConductorDecision,
	PendingConductorDelivery,
	ProfileHold {
		hold: ProfileHoldKind,
	},
	CompletionReview,
}

impl From<&ProfileWaitSubscription> for WaitResolver {
	fn from(wait: &ProfileWaitSubscription) -> Self {
		Self::ProfileHold {
			hold_id: wait.hold_id,
			hold_generation: wait.hold_generation,
			hold: wait.kind,
		}
	}
}

impl WaitResolver {
	/// Total mapping from any [`WaitingState`] to its concrete [`WaitResolver`].
	pub fn from_waiting(wait: &WaitingState, team_wait: bool) -> Self {
		match wait {
			WaitingState::Outage { wake_at, .. } => Self::Timer {
				wake_at: *wake_at,
				timer: TimerWaitKind::Outage,
			},
			WaitingState::Timer { wake_at, .. } => Self::Timer {
				wake_at: *wake_at,
				timer: TimerWaitKind::Timer,
			},
			WaitingState::FailureDelivery {
				target, wake_at, ..
			} => Self::Timer {
				wake_at: *wake_at,
				timer: TimerWaitKind::FailureDelivery(*target),
			},
			WaitingState::ExternalAgentAllowance { resets_at, .. } => {
				match AllowanceWait::from_resets_at(*resets_at) {
					AllowanceWait::Until { resets_at } => Self::Timer {
						wake_at: resets_at,
						timer: TimerWaitKind::ExternalAgentAllowance,
					},
					AllowanceWait::AwaitingIntervention => Self::Intervention {
						intervention: intervention::Kind::ExternalAgentAllowance,
					},
				}
			}
			WaitingState::ProfileHold {
				hold_id,
				hold_generation,
				hold,
				..
			} => Self::ProfileHold {
				hold_id: *hold_id,
				hold_generation: *hold_generation,
				hold: *hold,
			},
			WaitingState::Human {
				request_id,
				answer_by,
				..
			} => Self::HumanRequest {
				request_id: *request_id,
				answer_by: *answer_by,
				human: HumanWaitKind::Question,
			},
			WaitingState::Reconciliation { request_id, .. } => Self::HumanRequest {
				request_id: *request_id,
				answer_by: None,
				human: HumanWaitKind::Reconciliation,
			},
			WaitingState::Approval { approval, .. } => match approval {
				ApprovalRef::Capability { approval_id } => Self::CapabilityApproval {
					approval_id: *approval_id,
				},
				ApprovalRef::Home {
					request_id,
					expires_at,
					..
				} => Self::HumanRequest {
					request_id: *request_id,
					answer_by: Some(*expires_at),
					human: HumanWaitKind::HomeApproval,
				},
			},
			WaitingState::Operation {
				operation_id,
				wake_at,
				..
			} => Self::Operation {
				operation_id: *operation_id,
				wake_at: *wake_at,
			},
			WaitingState::TaskWait {
				wake_at, cursor, ..
			} => Self::ActivationWatch {
				wake_at: *wake_at,
				watch: ActivationWatchKind::TaskWait {
					cursor: *cursor,
					team_wait,
				},
			},
			WaitingState::Dependencies { wake_at, .. } => Self::ActivationWatch {
				wake_at: *wake_at,
				watch: ActivationWatchKind::Dependencies,
			},
			// Settle Wait is owned by the Card Writer's Settle Request (ADR 0222).
			WaitingState::Settle { request_id, .. } => Self::CardSettle {
				request_id: Some(*request_id),
			},
			WaitingState::CompletionReview { review_id, .. } => Self::CompletionReview {
				review_id: *review_id,
			},
		}
	}

	/// [`Self::from_waiting`] with the Run's recovery state: a Participant's
	/// Task Wait gated on a Conductor Request is owned by that request (ADR
	/// 0240 §2), not by the activation watch it parks in.
	pub fn from_recovered_waiting(wait: &WaitingState, recovery: &RecoveryState) -> Self {
		match (wait, &recovery.conductor_request) {
			(WaitingState::TaskWait { .. }, Some(gate)) => gate.resolver(),
			_ => Self::from_waiting(wait, recovery.team_wait),
		}
	}

	pub fn from_pause_owner(owner: PauseOwner) -> Self {
		match owner {
			PauseOwner::Intervention { kind } => Self::Intervention { intervention: kind },
			PauseOwner::IdentityAutoRecovery { kind } => {
				Self::IdentityAutoRecovery { recovery: kind }
			}
			PauseOwner::TenantDeletion { deletion_id } => Self::TenantDeletion { deletion_id },
		}
	}

	/// Whether progress depends on a human or Conductor decision rather than an
	/// automatic timer, operation, scheduled recovery loop or host delivery. An
	/// allowance outage ends by itself; a sign-in or a missing API key does not.
	pub fn requires_decision(&self) -> bool {
		match self {
			Self::Intervention { .. }
			| Self::HumanRequest { .. }
			| Self::CapabilityApproval { .. }
			| Self::AwaitingConductorDecision { .. }
			| Self::CompletionReview { .. }
			| Self::ProfileHold {
				hold: ProfileHoldKind::SignIn | ProfileHoldKind::ApiKey,
				..
			} => true,
			Self::Timer { .. }
			| Self::Operation { .. }
			| Self::ActivationWatch { .. }
			| Self::CardSettle { .. }
			| Self::IdentityAutoRecovery { .. }
			| Self::TenantDeletion { .. }
			| Self::PendingConductorDelivery { .. }
			| Self::ProfileHold {
				hold: ProfileHoldKind::AllowanceOutage,
				..
			} => false,
		}
	}

	/// The same watch, backed by the registered Duty observation
	/// `observation` (`task_plan_observe`). Only a `task_wait` watch can be;
	/// every other resolver is returned unchanged.
	pub fn observing_duty(self, observation: Uuid) -> Self {
		match self {
			Self::ActivationWatch {
				wake_at,
				watch: ActivationWatchKind::TaskWait { cursor, .. },
			} => Self::ActivationWatch {
				wake_at,
				watch: ActivationWatchKind::DutyObservation {
					observation,
					cursor,
				},
			},
			other => other,
		}
	}

	/// Content-free projection safe to expose across Nodes, lists and WaitGraph.
	pub fn summary(&self) -> WaitResolverSummary {
		match self {
			Self::Timer { wake_at, timer } => WaitResolverSummary::Timer {
				wake_at: *wake_at,
				timer: *timer,
			},
			Self::HumanRequest {
				answer_by, human, ..
			} => WaitResolverSummary::HumanRequest {
				answer_by: *answer_by,
				human: *human,
			},
			Self::CapabilityApproval { .. } => WaitResolverSummary::CapabilityApproval,
			Self::Operation { wake_at, .. } => WaitResolverSummary::Operation { wake_at: *wake_at },
			Self::ActivationWatch { wake_at, watch } => match watch {
				ActivationWatchKind::TaskWait { team_wait, .. } => {
					WaitResolverSummary::ActivationWatch {
						wake_at: *wake_at,
						team_wait: *team_wait,
					}
				}
				ActivationWatchKind::Dependencies => WaitResolverSummary::ActivationWatch {
					wake_at: *wake_at,
					team_wait: false,
				},
				ActivationWatchKind::DutyObservation { .. } => {
					WaitResolverSummary::DutyObservation { wake_at: *wake_at }
				}
			},
			Self::CardSettle { .. } => WaitResolverSummary::CardSettle,
			Self::Intervention { intervention } => WaitResolverSummary::Intervention {
				intervention: *intervention,
			},
			Self::IdentityAutoRecovery { recovery } => WaitResolverSummary::IdentityAutoRecovery {
				recovery: *recovery,
			},
			Self::TenantDeletion { .. } => WaitResolverSummary::TenantDeletion,
			Self::AwaitingConductorDecision { .. } => {
				WaitResolverSummary::AwaitingConductorDecision
			}
			Self::PendingConductorDelivery { .. } => WaitResolverSummary::PendingConductorDelivery,
			Self::ProfileHold { hold, .. } => WaitResolverSummary::ProfileHold { hold: *hold },
			Self::CompletionReview { .. } => WaitResolverSummary::CompletionReview,
		}
	}
}

/// Exhaustive partition of every Run state (ADR 0231 §1).
///
/// Every non-terminal Run is either immediately `Runnable` or `Suspended` with
/// a mandatory [`WaitResolver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "activity", rename_all = "snake_case")]
pub enum RunActivity {
	Runnable,
	Suspended(WaitResolver),
	Terminal { phase: RunPhase },
}

impl RunActivity {
	/// Whether the Run is suspended on something other than a person's answer.
	pub fn waits_on_system(&self) -> bool {
		match self {
			Self::Runnable | Self::Terminal { .. } => false,
			Self::Suspended(resolver) => match resolver {
				WaitResolver::HumanRequest { .. }
				| WaitResolver::CapabilityApproval { .. }
				| WaitResolver::CompletionReview { .. } => false,
				// Another job can end it as well: a sign-in, a new key or a reset allowance.
				WaitResolver::ProfileHold { .. }
				| WaitResolver::Timer { .. }
				| WaitResolver::Operation { .. }
				| WaitResolver::ActivationWatch { .. }
				| WaitResolver::CardSettle { .. }
				| WaitResolver::Intervention { .. }
				| WaitResolver::IdentityAutoRecovery { .. }
				| WaitResolver::TenantDeletion { .. }
				| WaitResolver::AwaitingConductorDecision { .. }
				| WaitResolver::PendingConductorDelivery { .. } => true,
			},
		}
	}

	/// Derive the authoritative activity and blocking [`WaitResolver`].
	///
	/// Precedence when states overlap (ADR 0231 §1):
	/// `Terminal > CardSettle > TenantDeletion > Paused > Cancelled > FailureDelivery >
	/// WaitingState > PlacementCapacity > Retry > Runnable`.
	pub fn derive(
		state: &RunState,
		recovery: &RecoveryState,
		control: RunControlState,
		settle_request: Option<Option<Uuid>>,
	) -> Self {
		let phase = state.phase();
		if phase.is_terminal() {
			return Self::Terminal { phase };
		}
		if let Some(request_id) = settle_request {
			return Self::Suspended(WaitResolver::CardSettle { request_id });
		}
		if let RunControlState::Paused(owner) = control {
			return Self::Suspended(WaitResolver::from_pause_owner(owner));
		}
		if control == RunControlState::Cancelled {
			if let RunState::Waiting(wait) = state
				&& let WaitingState::FailureDelivery {
					last_delivery_error,
					..
				} = wait.as_ref()
				&& !crate::run_state::failure_delivery_immediate(
					RunControl::Cancelled,
					last_delivery_error.as_deref(),
				) {
				return Self::Suspended(WaitResolver::from_recovered_waiting(wait, recovery));
			}
			return Self::Runnable;
		}
		if let RunState::Waiting(wait) = state {
			return Self::Suspended(WaitResolver::from_recovered_waiting(wait, recovery));
		}
		if let Some(placement) = &recovery.placement {
			return Self::Suspended(WaitResolver::Timer {
				wake_at: placement.due(),
				timer: TimerWaitKind::PlacementCapacity,
			});
		}
		if let Some(retry) = &recovery.retry {
			return Self::Suspended(WaitResolver::Timer {
				wake_at: retry.at,
				timer: TimerWaitKind::Retry,
			});
		}
		Self::Runnable
	}

	pub fn resolver(&self) -> Option<&WaitResolver> {
		match self {
			Self::Suspended(resolver) => Some(resolver),
			Self::Runnable | Self::Terminal { .. } => None,
		}
	}
}

impl WaitingState {
	pub fn allowance_wait(&self) -> Option<AllowanceWait> {
		match self {
			Self::ExternalAgentAllowance { resets_at, .. } => {
				Some(AllowanceWait::from_resets_at(*resets_at))
			}
			_ => None,
		}
	}

	pub fn resolver(&self, team_wait: bool) -> WaitResolver {
		WaitResolver::from_waiting(self, team_wait)
	}
}

impl Run {
	/// Derive [`RunActivity`] from this Run and its explicitly loaded [`PauseOwner`].
	///
	/// Settle Wait is read from the state, with the ID of the one Settle
	/// Request that may end it (ADR 0227 §1).
	///
	/// Fails with [`Error::Invalid`] if the Run is `Paused` without a [`PauseOwner`].
	pub fn activity(&self, pause_owner: Option<PauseOwner>) -> Result<RunActivity> {
		if self.phase().is_terminal() {
			return Ok(RunActivity::Terminal {
				phase: self.phase(),
			});
		}
		if let Some((request, _)) = self.state.settle_wait() {
			// Card Settle Wait takes precedence even over an overlaid Pause
			// whose owner has not yet been materialized (ADR 0222 / ADR 0231).
			if self.control != RunControl::Paused && pause_owner.is_some() {
				return Err(Error::Invalid(
					"only a paused Run may carry a PauseOwner".into(),
				));
			}
			return Ok(RunActivity::Suspended(WaitResolver::CardSettle {
				request_id: Some(request),
			}));
		}
		let control = RunControlState::from_parts(self.control, pause_owner)?;
		Ok(RunActivity::derive(
			&self.state,
			&self.recovery,
			control,
			None,
		))
	}
}

#[cfg(test)]
mod tests;
