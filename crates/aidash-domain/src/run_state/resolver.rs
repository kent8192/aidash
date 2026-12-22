//! Mandatory typed WaitResolver and RunControlState invariant (ADR 0226, ADR 0231).
//!
//! Every non-terminal Run is either immediately runnable or suspended with a
//! concrete, typed [`WaitResolver`] naming the mechanism that can advance or
//! terminate it. A `Paused` Run without a [`PauseOwner`] is unrepresentable.
use super::{ApprovalRef, FailureTarget, RecoveryState, RunState, WaitingState};
use crate::{
	Error, Result, Run, RunControl, RunPhase,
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
	TaskWait { cursor: i64, team_wait: bool },
	Dependencies,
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
	/// A subscription to a Coordinator-owned profile hold (ADR 0252 §6). The
	/// hold outlives this Run, so cancelling the Run strands no other waiter.
	ProfileHold {
		hold_id: Uuid,
		hold_generation: u64,
		hold: ProfileHoldKind,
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
	ActivationWatch {
		wake_at: DateTime<Utc>,
		team_wait: bool,
	},
	CardSettle,
	Intervention {
		intervention: intervention::Kind,
	},
	IdentityAutoRecovery {
		recovery: IdentityAutoRecoveryKind,
	},
	TenantDeletion,
	ProfileHold {
		hold: ProfileHoldKind,
	},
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
	/// automatic timer, operation or scheduled recovery loop. An allowance
	/// outage ends by itself; a sign-in or a missing API key does not.
	pub fn requires_decision(&self) -> bool {
		matches!(
			self,
			Self::Intervention { .. }
				| Self::HumanRequest { .. }
				| Self::CapabilityApproval { .. }
				| Self::ProfileHold {
					hold: ProfileHoldKind::SignIn | ProfileHoldKind::ApiKey,
					..
				}
		)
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
			Self::ActivationWatch { wake_at, watch } => WaitResolverSummary::ActivationWatch {
				wake_at: *wake_at,
				team_wait: matches!(
					watch,
					ActivationWatchKind::TaskWait {
						team_wait: true,
						..
					}
				),
			},
			Self::CardSettle { .. } => WaitResolverSummary::CardSettle,
			Self::Intervention { intervention } => WaitResolverSummary::Intervention {
				intervention: *intervention,
			},
			Self::IdentityAutoRecovery { recovery } => WaitResolverSummary::IdentityAutoRecovery {
				recovery: *recovery,
			},
			Self::TenantDeletion { .. } => WaitResolverSummary::TenantDeletion,
			Self::ProfileHold { hold, .. } => WaitResolverSummary::ProfileHold { hold: *hold },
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
				WaitResolver::HumanRequest { .. } | WaitResolver::CapabilityApproval { .. } => {
					false
				}
				// Another job can end it as well: a sign-in, a new key or a reset allowance.
				WaitResolver::ProfileHold { .. }
				| WaitResolver::Timer { .. }
				| WaitResolver::Operation { .. }
				| WaitResolver::ActivationWatch { .. }
				| WaitResolver::CardSettle { .. }
				| WaitResolver::Intervention { .. }
				| WaitResolver::IdentityAutoRecovery { .. }
				| WaitResolver::TenantDeletion { .. } => true,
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
			return Self::Runnable;
		}
		if let RunState::Waiting(wait) = state {
			return Self::Suspended(WaitResolver::from_waiting(wait, recovery.team_wait));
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
	/// Fails with [`Error::Invalid`] if the Run is `Paused` without a [`PauseOwner`].
	pub fn activity(
		&self,
		pause_owner: Option<PauseOwner>,
		settle_wait: bool,
	) -> Result<RunActivity> {
		if self.phase().is_terminal() {
			return Ok(RunActivity::Terminal {
				phase: self.phase(),
			});
		}
		let control = RunControlState::from_parts(self.control, pause_owner)?;
		let settle_request = settle_wait.then_some(None);
		Ok(RunActivity::derive(
			&self.state,
			&self.recovery,
			control,
			settle_request,
		))
	}
}

#[cfg(test)]
mod tests;
