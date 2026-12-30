//! Six orthogonal typed contracts derived from canonical Run state (ADR 0227 §2).
//!
//! Each contract answers exactly one question for the subsystem that owns it.
//! Downstream consumers match exhaustively on these types instead of reading
//! raw `phase`, `control`, `pending` JSON, or diagnostic `causes` columns.
use super::{ApprovalRef, FailureTarget, RecoveryState, RunState, TerminalKind, WaitingState};
use crate::{ControlSource, Run, RunControl, intervention};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 1. Execution lifecycle: active, ending (Settle Wait / Failure Delivery / Cancel requested),
///    or terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionLifecycle {
	Active,
	Ending(EndingState),
	Terminal(TerminalOutcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndingState {
	SettleWait { request_id: Uuid },
	FailureDelivery { target: FailureTarget },
	CancelRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalOutcome {
	Completed,
	Failed,
	Cancelled,
}

impl ExecutionLifecycle {
	pub fn is_terminal(self) -> bool {
		matches!(self, Self::Terminal(_))
	}

	pub fn is_ending(self) -> bool {
		matches!(self, Self::Ending(_))
	}

	pub fn is_settle_wait(self) -> bool {
		matches!(self, Self::Ending(EndingState::SettleWait { .. }))
	}
}

/// 2. Scheduling: who can run next and under what trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulingContract {
	WorkerNow,
	Deadline { wake_at: DateTime<Utc> },
	Activation(ActivationTrigger),
	CardWriter { request_id: Uuid },
	None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationTrigger {
	TaskWait {
		wake_at: DateTime<Utc>,
		cursor: i64,
		team_wait: bool,
	},
	Operation {
		operation_id: Uuid,
		wake_at: DateTime<Utc>,
	},
	ExternalAgentAllowance {
		resets_at: Option<DateTime<Utc>>,
	},
	/// The shared Outage says whose turn it is; `wake_at` is only the safety net (#1709).
	Outage {
		outage_id: String,
		started_at: DateTime<Utc>,
		wake_at: DateTime<Utc>,
	},
	/// The Run's own subscription to a profile hold decides, never a clock
	/// (ADR 0252 §6).
	ProfileHold {
		hold_id: Uuid,
		hold_generation: u64,
	},
	Dependencies {
		wake_at: DateTime<Utc>,
	},
	HumanRequest {
		request_id: Uuid,
		answer_by: Option<DateTime<Utc>>,
	},
	Approval {
		request_id: Option<Uuid>,
		approval_id: Option<Uuid>,
		expires_at: Option<DateTime<Utc>>,
	},
	Reconciliation {
		request_id: Uuid,
	},
	CompletionReview {
		review_id: Uuid,
	},
}

/// 3. Input admission: accept, defer, or refuse new `RunInput`
///    (preserving ADR 0118: locally paused Runs accept messages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAdmission {
	Accept,
	Defer(InputDeferral),
	Refuse(InputRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDeferral {
	UnfencedWorkerLease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRefusal {
	TaskTerminal,
	RunTerminal,
	CancelRequested,
	Finalizing,
	FailureDelivery,
	SettleWait,
}

/// Context for deriving [`ProgressContract`] beyond the Run row alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressContext {
	pub conducted_child: bool,
	/// True when the Deployment's identity refresher is actively scheduled to
	/// retry an `IdentityStatusUnavailable` pause (ADR 0132, ADR 0227 §3).
	pub identity_refresh_scheduled: bool,
	/// True when an explicit opt-in account restoration is actively eligible
	/// to resume an `AccountSuspended` pause (ADR 0132, ADR 0227 §3).
	pub account_recovery_scheduled: bool,
}

/// 4. Progress / intervention: whether an active automatic recovery condition
///    currently holds, or which resolvers can act (not mutually exclusive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressContract {
	AutoRecovering(AutoRecovery),
	NeedsIntervention {
		kind: intervention::Kind,
		origin: ControlSource,
		protection: intervention::Protection,
		resolvers: Vec<intervention::Resolver>,
	},
	/// Owned by Tenant Deletion during grace period (ADR 0060; excluded from `run_interventions`).
	TenantDeletionOwned {
		deletion_id: Uuid,
	},
	Ending,
	Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoRecovery {
	Executing,
	ScheduledRetry,
	BoundedWait,
	IdentityRefreshScheduled,
	AccountRecoveryScheduled,
}

impl ProgressContract {
	pub fn has_active_auto_recovery(&self) -> bool {
		matches!(self, Self::AutoRecovering(_))
	}

	pub fn resolvers(&self) -> &[intervention::Resolver] {
		match self {
			Self::NeedsIntervention { resolvers, .. } => resolvers.as_slice(),
			_ => &[],
		}
	}

	pub fn intervention_kind(&self) -> Option<intervention::Kind> {
		match self {
			Self::NeedsIntervention { kind, .. } => Some(*kind),
			_ => None,
		}
	}
}

/// 5. Settlement: whether a `Terminal Cause` is fixed and held work awaits
///    Settle or Failure Delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementContract {
	None,
	AwaitingSettle {
		request_id: Uuid,
		terminal_cause: Option<TerminalKind>,
	},
	AwaitingFailureDelivery {
		target: FailureTarget,
		terminal_cause: Option<TerminalKind>,
	},
	Settled {
		terminal_cause: Option<TerminalKind>,
	},
}

/// External facts evaluated with canonical Run state for [`HandoffReadiness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandoffContext {
	pub external_operation_pending: bool,
	pub authority_allows: bool,
	pub human_parent: bool,
}

/// 6. Handoff readiness: whether the current writer can be safely replaced or migrated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffReadiness {
	Ready,
	Blocked(HandoffBlock),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffBlock {
	Terminal,
	Ending,
	CancelRequested,
	TenantDeletion,
	LeaseHeld,
	ExternalOperationPending,
	AuthorityDenied,
	ProtectedStop(intervention::Protection),
	UnsupportedWaitState,
}

impl super::machine::RunSlot {
	pub fn execution_lifecycle(&self) -> ExecutionLifecycle {
		derive_lifecycle(&self.state, self.control)
	}

	pub fn scheduling(&self) -> SchedulingContract {
		derive_scheduling(&self.state, &self.recovery, self.control)
	}

	pub fn input_admission(
		&self,
		task_terminal: bool,
		ledger_ready: bool,
		leased: bool,
	) -> InputAdmission {
		derive_input_admission(
			&self.state,
			self.control,
			task_terminal,
			ledger_ready,
			leased,
		)
	}

	pub fn progress(&self, context: ProgressContext) -> ProgressContract {
		derive_progress(
			&self.state,
			&self.recovery,
			self.control,
			self.control_source,
			self.tenant_deletion,
			self.active_intervention,
			context,
		)
	}

	pub fn settlement(&self) -> SettlementContract {
		derive_settlement(&self.state, self.causes.ended_by())
	}

	pub fn handoff_readiness(&self, context: HandoffContext) -> HandoffReadiness {
		derive_handoff_readiness(
			&self.state,
			&self.recovery,
			self.control,
			self.control_source,
			self.tenant_deletion,
			self.lease_owner,
			self.active_intervention,
			context,
		)
	}
}

impl Run {
	pub fn execution_lifecycle(&self) -> ExecutionLifecycle {
		derive_lifecycle(&self.state, self.control)
	}

	pub fn scheduling(&self) -> SchedulingContract {
		derive_scheduling(&self.state, &self.recovery, self.control)
	}

	pub fn input_admission(
		&self,
		task_terminal: bool,
		ledger_ready: bool,
		leased: bool,
	) -> InputAdmission {
		derive_input_admission(
			&self.state,
			self.control,
			task_terminal,
			ledger_ready,
			leased,
		)
	}

	pub fn settlement(&self) -> SettlementContract {
		derive_settlement(&self.state, self.causes.ended_by())
	}

	pub fn handoff_readiness(&self, context: HandoffContext) -> HandoffReadiness {
		derive_handoff_readiness(
			&self.state,
			&self.recovery,
			self.control,
			self.control_source,
			None,
			self.lease_owner,
			None,
			context,
		)
	}
}

pub fn derive_lifecycle(state: &RunState, control: RunControl) -> ExecutionLifecycle {
	match state {
		RunState::Completed(_) => ExecutionLifecycle::Terminal(TerminalOutcome::Completed),
		RunState::Failed(_) => ExecutionLifecycle::Terminal(TerminalOutcome::Failed),
		RunState::Cancelled(_) => ExecutionLifecycle::Terminal(TerminalOutcome::Cancelled),
		RunState::Waiting(wait) => match wait.as_ref() {
			WaitingState::Settle { request_id, .. } => {
				ExecutionLifecycle::Ending(EndingState::SettleWait {
					request_id: *request_id,
				})
			}
			WaitingState::FailureDelivery { target, .. } => {
				ExecutionLifecycle::Ending(EndingState::FailureDelivery { target: *target })
			}
			_ if control == RunControl::Cancelled => {
				ExecutionLifecycle::Ending(EndingState::CancelRequested)
			}
			_ => ExecutionLifecycle::Active,
		},
		_ if control == RunControl::Cancelled => {
			ExecutionLifecycle::Ending(EndingState::CancelRequested)
		}
		_ => ExecutionLifecycle::Active,
	}
}

/// Whether a `WaitingState::FailureDelivery` row is immediately eligible
/// without waiting for `wake_at`.
///
/// Stopping a Run (`RunControl::Cancelled`) expedites its initial delivery
/// attempt (`last_delivery_error.is_none()`). Once an attempt fails and records
/// `last_delivery_error`, subsequent retries obey `wake_at` backoff so a
/// refused or failing delivery cannot starve unrelated Runs (#2268).
pub fn failure_delivery_immediate(control: RunControl, last_delivery_error: Option<&str>) -> bool {
	control == RunControl::Cancelled && last_delivery_error.is_none()
}

pub fn derive_scheduling(
	state: &RunState,
	recovery: &RecoveryState,
	control: RunControl,
) -> SchedulingContract {
	if let RunState::Waiting(wait) = state
		&& let WaitingState::Settle { request_id, .. } = wait.as_ref()
	{
		// A Run in Settle Wait belongs exclusively to its Card Writer, even if cancelled.
		return SchedulingContract::CardWriter {
			request_id: *request_id,
		};
	}
	if state.phase().is_terminal() || control == RunControl::Paused {
		return SchedulingContract::None;
	}
	if let RunState::Waiting(wait) = state
		&& let WaitingState::FailureDelivery {
			wake_at,
			last_delivery_error,
			..
		} = wait.as_ref()
	{
		return if failure_delivery_immediate(control, last_delivery_error.as_deref()) {
			SchedulingContract::WorkerNow
		} else {
			SchedulingContract::Deadline { wake_at: *wake_at }
		};
	}
	if control == RunControl::Cancelled {
		return SchedulingContract::WorkerNow;
	}
	match state {
		RunState::Waiting(wait) => match wait.as_ref() {
			WaitingState::Outage {
				outage_id: Some(outage_id),
				started_at,
				wake_at,
				..
			} => SchedulingContract::Activation(ActivationTrigger::Outage {
				outage_id: outage_id.clone(),
				started_at: *started_at,
				wake_at: *wake_at,
			}),
			WaitingState::Outage { wake_at, .. }
			| WaitingState::Timer { wake_at, .. }
			| WaitingState::FailureDelivery { wake_at, .. } => {
				SchedulingContract::Deadline { wake_at: *wake_at }
			}
			WaitingState::TaskWait {
				wake_at, cursor, ..
			} => SchedulingContract::Activation(ActivationTrigger::TaskWait {
				wake_at: *wake_at,
				cursor: *cursor,
				team_wait: recovery.team_wait,
			}),
			WaitingState::Operation {
				operation_id,
				wake_at,
				..
			} => SchedulingContract::Activation(ActivationTrigger::Operation {
				operation_id: *operation_id,
				wake_at: *wake_at,
			}),
			WaitingState::ExternalAgentAllowance { resets_at, .. } => {
				SchedulingContract::Activation(ActivationTrigger::ExternalAgentAllowance {
					resets_at: *resets_at,
				})
			}
			WaitingState::ProfileHold {
				hold_id,
				hold_generation,
				..
			} => SchedulingContract::Activation(ActivationTrigger::ProfileHold {
				hold_id: *hold_id,
				hold_generation: *hold_generation,
			}),
			WaitingState::Dependencies { wake_at, .. } => {
				SchedulingContract::Activation(ActivationTrigger::Dependencies {
					wake_at: *wake_at,
				})
			}
			WaitingState::Human {
				request_id,
				answer_by,
				..
			} => SchedulingContract::Activation(ActivationTrigger::HumanRequest {
				request_id: *request_id,
				answer_by: *answer_by,
			}),
			WaitingState::Approval { approval, .. } => {
				let (request_id, approval_id, expires_at) = match approval {
					ApprovalRef::Capability { approval_id } => (None, Some(*approval_id), None),
					ApprovalRef::Home {
						request_id,
						expires_at,
						..
					} => (Some(*request_id), None, Some(*expires_at)),
				};
				SchedulingContract::Activation(ActivationTrigger::Approval {
					request_id,
					approval_id,
					expires_at,
				})
			}
			WaitingState::Reconciliation { request_id, .. } => {
				SchedulingContract::Activation(ActivationTrigger::Reconciliation {
					request_id: *request_id,
				})
			}
			WaitingState::Settle { request_id, .. } => SchedulingContract::CardWriter {
				request_id: *request_id,
			},
			WaitingState::CompletionReview { review_id, .. } => {
				SchedulingContract::Activation(ActivationTrigger::CompletionReview {
					review_id: *review_id,
				})
			}
		},
		_ => match &recovery.retry {
			Some(retry) => SchedulingContract::Deadline { wake_at: retry.at },
			None => SchedulingContract::WorkerNow,
		},
	}
}

pub fn derive_input_admission(
	state: &RunState,
	control: RunControl,
	task_terminal: bool,
	ledger_ready: bool,
	leased: bool,
) -> InputAdmission {
	if task_terminal {
		return InputAdmission::Refuse(InputRefusal::TaskTerminal);
	}
	match derive_lifecycle(state, control) {
		ExecutionLifecycle::Terminal(_) => {
			return InputAdmission::Refuse(InputRefusal::RunTerminal);
		}
		ExecutionLifecycle::Ending(EndingState::SettleWait { .. }) => {
			return InputAdmission::Refuse(InputRefusal::SettleWait);
		}
		ExecutionLifecycle::Ending(EndingState::FailureDelivery { .. }) => {
			return InputAdmission::Refuse(InputRefusal::FailureDelivery);
		}
		ExecutionLifecycle::Ending(EndingState::CancelRequested) => {
			return InputAdmission::Refuse(InputRefusal::CancelRequested);
		}
		ExecutionLifecycle::Active => {}
	}
	if matches!(state, RunState::ToolCall(tool) if tool.finalizing)
		|| matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::CompletionReview { .. }))
	{
		return InputAdmission::Refuse(InputRefusal::Finalizing);
	}
	if !ledger_ready && leased {
		return InputAdmission::Defer(InputDeferral::UnfencedWorkerLease);
	}
	// ADR 0118: locally paused Runs continue to accept RunInput.
	InputAdmission::Accept
}

pub fn infer_paused_kind(
	recovery: &RecoveryState,
	control_source: ControlSource,
	active_intervention: Option<intervention::Kind>,
) -> intervention::Kind {
	if let Some(kind) = active_intervention {
		return kind;
	}
	match control_source {
		ControlSource::DeploymentAdministrator => intervention::Kind::SafetyStop,
		ControlSource::Tenant => intervention::Kind::ManualPause,
		ControlSource::System => {
			if recovery.account_suspension_epoch.is_some() {
				intervention::Kind::AccountSuspended
			} else if let Some(reason) = recovery.context_reason {
				reason.into()
			} else if recovery.semantic_reason.is_some() {
				intervention::Kind::SemanticRecovery
			} else if recovery.paused_call.is_some() {
				intervention::Kind::AuthorityPause
			} else if recovery
				.repeated_refusal
				.as_ref()
				.is_some_and(|refusal| refusal.count >= 3)
			{
				intervention::Kind::RepeatPause
			} else if recovery
				.conductor_refusals
				.as_ref()
				.is_some_and(|refusals| {
					refusals.count >= crate::conductor_request::REFUSALS_BEFORE_INTERVENTION
				}) {
				intervention::Kind::ConductorRequestsUnresolved
			} else {
				intervention::Kind::BudgetStop
			}
		}
	}
}

#[allow(clippy::too_many_arguments)]
pub fn derive_progress(
	state: &RunState,
	recovery: &RecoveryState,
	control: RunControl,
	control_source: ControlSource,
	tenant_deletion: Option<Uuid>,
	active_intervention: Option<intervention::Kind>,
	context: ProgressContext,
) -> ProgressContract {
	match derive_lifecycle(state, control) {
		ExecutionLifecycle::Terminal(_) => return ProgressContract::Terminal,
		ExecutionLifecycle::Ending(_) => return ProgressContract::Ending,
		ExecutionLifecycle::Active => {}
	}
	if let Some(deletion_id) = tenant_deletion {
		// ADR 0060: Tenant Deletion owns progress responsibility during grace period.
		return ProgressContract::TenantDeletionOwned { deletion_id };
	}
	if control == RunControl::Paused {
		let kind = infer_paused_kind(recovery, control_source, active_intervention);
		if kind == intervention::Kind::IdentityStatusUnavailable
			&& context.identity_refresh_scheduled
		{
			return ProgressContract::AutoRecovering(AutoRecovery::IdentityRefreshScheduled);
		}
		if kind == intervention::Kind::AccountSuspended && context.account_recovery_scheduled {
			return ProgressContract::AutoRecovering(AutoRecovery::AccountRecoveryScheduled);
		}
		let summary = kind.summary(Uuid::nil(), context.conducted_child);
		return ProgressContract::NeedsIntervention {
			kind: summary.kind,
			origin: summary.origin,
			protection: summary.protection,
			resolvers: summary.resolvers,
		};
	}
	match intervention::Recovery::waiting(state) {
		intervention::Recovery::NeedsDecision(kind) => {
			let summary = kind.summary(Uuid::nil(), context.conducted_child);
			ProgressContract::NeedsIntervention {
				kind: summary.kind,
				origin: summary.origin,
				protection: summary.protection,
				resolvers: summary.resolvers,
			}
		}
		intervention::Recovery::Automatic => {
			if recovery.retry.is_some() {
				ProgressContract::AutoRecovering(AutoRecovery::ScheduledRetry)
			} else if matches!(state, RunState::Waiting(_)) {
				ProgressContract::AutoRecovering(AutoRecovery::BoundedWait)
			} else {
				ProgressContract::AutoRecovering(AutoRecovery::Executing)
			}
		}
	}
}

pub fn derive_settlement(
	state: &RunState,
	terminal_cause: Option<TerminalKind>,
) -> SettlementContract {
	match state {
		RunState::Completed(_) | RunState::Failed(_) | RunState::Cancelled(_) => {
			SettlementContract::Settled { terminal_cause }
		}
		RunState::Waiting(wait) => match wait.as_ref() {
			WaitingState::Settle { request_id, .. } => SettlementContract::AwaitingSettle {
				request_id: *request_id,
				terminal_cause,
			},
			WaitingState::FailureDelivery { target, .. } => {
				SettlementContract::AwaitingFailureDelivery {
					target: *target,
					terminal_cause,
				}
			}
			_ => SettlementContract::None,
		},
		_ => SettlementContract::None,
	}
}

#[allow(clippy::too_many_arguments)]
pub fn derive_handoff_readiness(
	state: &RunState,
	recovery: &RecoveryState,
	control: RunControl,
	control_source: ControlSource,
	tenant_deletion: Option<Uuid>,
	lease_owner: Option<Uuid>,
	active_intervention: Option<intervention::Kind>,
	context: HandoffContext,
) -> HandoffReadiness {
	match derive_lifecycle(state, control) {
		ExecutionLifecycle::Terminal(_) => {
			return HandoffReadiness::Blocked(HandoffBlock::Terminal);
		}
		ExecutionLifecycle::Ending(
			EndingState::SettleWait { .. } | EndingState::FailureDelivery { .. },
		) => {
			return HandoffReadiness::Blocked(HandoffBlock::Ending);
		}
		ExecutionLifecycle::Ending(EndingState::CancelRequested) => {
			return HandoffReadiness::Blocked(HandoffBlock::CancelRequested);
		}
		ExecutionLifecycle::Active => {}
	}
	if tenant_deletion.is_some() {
		return HandoffReadiness::Blocked(HandoffBlock::TenantDeletion);
	}
	if lease_owner.is_some() {
		return HandoffReadiness::Blocked(HandoffBlock::LeaseHeld);
	}
	if context.external_operation_pending {
		return HandoffReadiness::Blocked(HandoffBlock::ExternalOperationPending);
	}
	if !context.authority_allows {
		return HandoffReadiness::Blocked(HandoffBlock::AuthorityDenied);
	}
	if control == RunControl::Paused {
		let kind = infer_paused_kind(recovery, control_source, active_intervention);
		let protection = kind.summary(Uuid::nil(), false).protection;
		if protection.protects(context.human_parent) {
			return HandoffReadiness::Blocked(HandoffBlock::ProtectedStop(protection));
		}
	}
	if matches!(
		state,
		RunState::Waiting(wait)
			if matches!(
				wait.as_ref(),
				WaitingState::Operation { .. }
					| WaitingState::Reconciliation { .. }
					| WaitingState::Approval { .. }
					| WaitingState::CompletionReview { .. }
			)
	) {
		return HandoffReadiness::Blocked(HandoffBlock::UnsupportedWaitState);
	}
	HandoffReadiness::Ready
}
