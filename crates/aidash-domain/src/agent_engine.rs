//! What an Agent runs on: a Model of the Tenant Registry, or an External Agent behind its ACP
//! adapter (ADR 0291).
//!
//! Agents on either are equal peers in a Task, and either can judge its Goal. Who pays follows the
//! Tenant: one person's own subscription serves only their Personal Tenant, whichever engine it is
//! for. A Shared Tenant uses the Connections of its Registry.
use crate::external_agent::{ExternalAgentAuthMode, Harness, IsolationFacts};
use crate::ids::ConnectionId;
use crate::offering::Offering;
use crate::run_activity::HarnessKind;
use crate::task::RunKind;
use crate::tenant::Tenant;
use crate::{Error, ForbiddenReason, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentEngine {
	/// Aidash's own loop over a Model, whose definition names its payer.
	InternalModel { model_id: Uuid },
	/// A vendor's harness in a Pod of its own.
	ExternalAcp {
		harness: Harness,
		/// The harness's own name for a model. `None` leaves the choice to the harness.
		#[serde(default)]
		model: Option<String>,
		/// The Connection whose API key pays. `None` is the subscription of the one person a
		/// Personal Tenant belongs to. Clients tell the two apart by the `null`, so it is written.
		#[serde(default)]
		connection_id: Option<ConnectionId>,
	},
}

impl AgentEngine {
	pub fn harness_kind(&self) -> HarnessKind {
		match self {
			Self::InternalModel { .. } => HarnessKind::InternalModel,
			Self::ExternalAcp { harness, .. } => (*harness).into(),
		}
	}

	/// Whether a Run on this engine may have `role`. Dreaming learns on a Model of the Registry
	/// alone.
	pub fn require_role(&self, role: RunKind) -> Result<()> {
		match (self, role) {
			(Self::ExternalAcp { .. }, RunKind::Dreaming) => {
				Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
			}
			(Self::InternalModel { .. }, _)
			| (Self::ExternalAcp { .. }, RunKind::Participant | RunKind::GoalJudge) => Ok(()),
		}
	}

	/// How the harness signs in for an Agent of `tenant`, or why it cannot. `None` for a Model.
	///
	/// Ask it when somebody saves the Agent, and again before each Run starts.
	pub fn auth_mode(
		&self,
		tenant: &Tenant,
		offering: Offering,
		facts: IsolationFacts,
	) -> Result<Option<ExternalAgentAuthMode>> {
		match self {
			Self::InternalModel { .. } => Ok(None),
			Self::ExternalAcp {
				harness,
				connection_id,
				..
			} => ExternalAgentAuthMode::select(*harness, *connection_id, tenant, offering, facts)
				.map(Some),
		}
	}
}

#[cfg(test)]
mod tests;
