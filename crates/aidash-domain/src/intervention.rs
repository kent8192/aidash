//! Run-owned progress decisions (ADR 0227). An origin is provenance, never permission.
use crate::{ControlSource, RunState, WaitingState, context::recovery::Failure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
	Open,
	Resolved,
	Superseded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "InterventionKind")]
pub enum Kind {
	ContextUnreducible,
	SummaryAllowanceExhausted,
	ContextRecovery,
	RepeatPause,
	AuthorityPause,
	MediaRoute,
	OutageExhausted,
	ExternalAgentAllowance,
	SemanticRecovery,
	ManualPause,
	SafetyStop,
	BudgetStop,
	AccountSuspended,
	IdentityStatusUnavailable,
	IdentityDisabled,
	/// The Root Conductor ended two turns in a row leaving the same Conductor
	/// Requests undecided (ADR 0240 §6). A person guides or resumes it, or
	/// replaces the Conductor.
	ConductorRequestsUnresolved,
	/// Serial Fold Verification failed 3 consecutive times after up to 2
	/// reconciliation Stints (ADR 0271). All Task Layer files are preserved.
	FoldVerificationFailed,
}

impl From<Failure> for Kind {
	fn from(reason: Failure) -> Self {
		match reason {
			Failure::ContextUnreducible => Self::ContextUnreducible,
			Failure::SummaryAllowanceExhausted => Self::SummaryAllowanceExhausted,
			_ => Self::ContextRecovery,
		}
	}
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "InterventionProtection")]
pub enum Protection {
	None,
	Human,
	Safety,
	Budget,
}

impl Protection {
	pub fn protects(self, human_parent: bool) -> bool {
		match self {
			Self::Human => !human_parent,
			Self::Safety | Self::Budget => true,
			Self::None => false,
		}
	}
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "InterventionResolver")]
pub enum Resolver {
	RunControl,
	BudgetAuthority,
	SendInput,
	Conductor,
	DeclineCall,
	Recompact,
	AccountAdministrator,
}

/// The only representation for lists, other Nodes and team notices.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[schemars(rename = "InterventionSummary")]
pub struct Summary {
	pub intervention_id: Uuid,
	pub kind: Kind,
	pub origin: ControlSource,
	pub protection: Protection,
	pub resolvers: Vec<Resolver>,
}

/// Never serialize a private record into a list or team message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intervention {
	pub run_id: Uuid,
	pub generation: i64,
	pub state: State,
	pub summary: Summary,
	pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
	Automatic,
	NeedsDecision(Kind),
}
impl Recovery {
	pub fn waiting(state: &RunState) -> Self {
		if let RunState::Waiting(wait) = state
			&& matches!(
				**wait,
				WaitingState::ExternalAgentAllowance {
					resets_at: None,
					..
				}
			) {
			Self::NeedsDecision(Kind::ExternalAgentAllowance)
		} else {
			Self::Automatic
		}
	}
	pub fn identity(kind: Kind, eligible_retry: bool) -> Self {
		if eligible_retry {
			Self::Automatic
		} else {
			Self::NeedsDecision(kind)
		}
	}
}

impl Kind {
	pub fn summary(self, intervention_id: Uuid, conducted_child: bool) -> Summary {
		use Resolver::*;
		let (origin, protection) = match self {
			Self::ManualPause => (ControlSource::Tenant, Protection::Human),
			Self::SafetyStop => (ControlSource::DeploymentAdministrator, Protection::Safety),
			Self::BudgetStop => (ControlSource::System, Protection::Budget),
			_ => (ControlSource::System, Protection::None),
		};
		let mut resolvers = match self {
			Self::ExternalAgentAllowance => vec![SendInput],
			Self::BudgetStop => vec![BudgetAuthority, RunControl],
			Self::AuthorityPause => vec![RunControl, DeclineCall],
			Self::SummaryAllowanceExhausted => vec![RunControl, Recompact],
			Self::AccountSuspended | Self::IdentityDisabled => {
				vec![AccountAdministrator, RunControl]
			}
			_ => vec![RunControl],
		};
		if conducted_child && protection == Protection::None {
			resolvers.push(Conductor);
		}
		Summary {
			intervention_id,
			kind: self,
			origin,
			protection,
			resolvers,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn current_recovery_condition_controls_visibility() {
		for kind in [Kind::AccountSuspended, Kind::IdentityStatusUnavailable] {
			assert_eq!(
				Recovery::identity(kind, false),
				Recovery::NeedsDecision(kind)
			);
			assert_eq!(Recovery::identity(kind, true), Recovery::Automatic);
		}
		let allowance = |resets_at| {
			RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
				resets_at,
				resume: Default::default(),
			}))
		};
		assert_eq!(
			Recovery::waiting(&allowance(None)),
			Recovery::NeedsDecision(Kind::ExternalAgentAllowance)
		);
		assert_eq!(
			Recovery::waiting(&allowance(Some(chrono::Utc::now()))),
			Recovery::Automatic
		);
	}

	#[test]
	fn budget_origin_does_not_grant_a_conductor_control() {
		let budget = Kind::BudgetStop.summary(Uuid::new_v4(), true);
		assert_eq!(budget.origin, ControlSource::System);
		assert_eq!(budget.protection, Protection::Budget);
		assert!(budget.protection.protects(false));
		assert!(budget.resolvers.contains(&Resolver::BudgetAuthority));
		assert!(!budget.resolvers.contains(&Resolver::Conductor));
		assert!(Protection::Human.protects(false));
		assert!(!Protection::Human.protects(true));
		assert!(Protection::Safety.protects(true));
		let system = Kind::ContextUnreducible.summary(Uuid::new_v4(), true);
		assert!(system.resolvers.contains(&Resolver::Conductor));
		assert!(!system.protection.protects(false));
		assert!(
			!Kind::ContextUnreducible
				.summary(Uuid::new_v4(), false)
				.resolvers
				.contains(&Resolver::Conductor)
		);
	}
}
