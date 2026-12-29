//! An ACP adapter runs one ordinary Participant (ADR 0280). The adapter uses
//! the same Workspace Connection and external action records as its peers.

use crate::{
	Error, ForbiddenReason, Result,
	external_operations::{DispatchChecks, DispatchPermit, ExternalOperation, OperationState},
	ids::{ConnectionId, OperationId, WorkspaceId},
	offering::Offering,
	registry::EntityRef,
	task::Task,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod sign_in;

/// How long the Owner has to sign in to the Workspace Connection.
pub const SIGN_IN_SECONDS: i64 = 1800;

/// Workspace Secret name used by Claude Code in API-key Gateway mode (Cloud / Dedicated).
pub const CLAUDE_API_KEY_SECRET: &str = "anthropic_api_key";
/// Upstream origin sealed onto `anthropic_api_key` Workspace Secrets.
pub const CLAUDE_API_ORIGIN: &str = "https://api.anthropic.com";
/// Cluster-internal Egress Gateway header carrying the HMAC-signed per-operation token.
pub const GATEWAY_HEADER: &str = "x-aidash-external-agent-gateway";
/// Cluster-internal Egress Gateway path prefix for per-operation Claude API requests.
pub const GATEWAY_PATH_PREFIX: &str = "/v3/external-agent-gateway/";

/// How Claude Code authenticates in the current Deployment Offering (ADR 0187).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeAuthMode {
	SubscriptionOAuth,
	ApiKeyGateway,
}

impl ClaudeAuthMode {
	/// Selects the Claude Code authentication policy for `offering`.
	pub const fn for_offering(offering: crate::offering::Offering) -> Self {
		match offering {
			crate::offering::Offering::SelfHosted => Self::SubscriptionOAuth,
			crate::offering::Offering::Cloud | crate::offering::Offering::Dedicated => {
				Self::ApiKeyGateway
			}
		}
	}
}

/// The fixed set of account-backed harnesses supported by the ACP adapter.
#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
	ClaudeCode,
	Codex,
	Antigravity,
}

impl Harness {
	/// Canonical snake_case identifier matching the serde wire representation.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::ClaudeCode => "claude_code",
			Self::Codex => "codex",
			Self::Antigravity => "antigravity",
		}
	}
}

/// How an External Agent authenticates in the current Deployment Offering (ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentAuthMode {
	SubscriptionOAuth,
	ApiKeyGateway,
}

impl ExternalAgentAuthMode {
	/// Selects the authentication policy for `harness` in `offering`.
	pub const fn for_harness_and_offering(harness: Harness, offering: Offering) -> Self {
		match harness {
			Harness::ClaudeCode => match ClaudeAuthMode::for_offering(offering) {
				ClaudeAuthMode::SubscriptionOAuth => Self::SubscriptionOAuth,
				ClaudeAuthMode::ApiKeyGateway => Self::ApiKeyGateway,
			},
			Harness::Codex | Harness::Antigravity => Self::SubscriptionOAuth,
		}
	}
}

/// Each ACP Run uses a private copy of the Connection's credential profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcpProfileMode {
	/// Session changes stay in this Run.
	EphemeralSnapshot,
	/// Serialized write lock on master `/profile` reserved for sign-in or token refresh.
	MasterSerialized,
}

/// One account on one Workspace Connection. No other account may stand in for it.
#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AcpProfileKey {
	pub workspace_id: WorkspaceId,
	pub connection_id: ConnectionId,
	pub harness: Harness,
}

impl AcpProfileKey {
	pub fn scope_key(&self) -> String {
		format!(
			"acp:{}:{}:{}",
			self.workspace_id,
			self.connection_id,
			self.harness.as_str()
		)
	}

	fn matches(&self, operation: &ExternalOperation) -> bool {
		self.workspace_id == operation.key.workspace_id
			&& self.connection_id == operation.key.connection_id
	}
}

/// The Agent version and Connection pinned at admission. Credentials stay at the gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalAgentSnapshot {
	pub entry: EntityRef,
	pub profile: AcpProfileKey,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guidance: Option<String>,
}

impl ExternalAgentSnapshot {
	pub const fn auth_mode(&self, offering: Offering) -> ExternalAgentAuthMode {
		ExternalAgentAuthMode::for_harness_and_offering(self.profile.harness, offering)
	}

	/// Send an ACP prompt under this profile. The operation itself checks the
	/// Participant, its lease and claim, Connection scope and exact consent.
	pub fn dispatch(
		&self,
		task: &Task,
		operation: &mut ExternalOperation,
		checks: DispatchChecks<'_>,
		now: DateTime<Utc>,
	) -> Result<DispatchPermit> {
		task.require_active()?;
		if !self.profile.matches(operation)
			|| task.workspace_id != operation.key.workspace_id
			|| task.id != operation.key.task_id
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if self.entry.id.is_empty()
			|| self.entry.version.is_empty()
			|| self.entry.is_latest()
			|| self.entry.id != checks.dispatcher.agent_id
			|| self.entry.version != checks.dispatcher.agent_version
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		operation.dispatch(checks, now)
	}
}

/// A Runner observation. Even an unqueued prompt cannot undo a recorded dispatch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchProof {
	/// The prompt was proven never queued, or the host refused to dispatch it.
	ProvenUnqueued,
	/// The Runner reported that it queued the prompt.
	Queued,
	/// No observation exists, for example because the Runner's reply was lost.
	#[default]
	Unknown,
}

impl DispatchProof {
	/// Reads the Runner's `prompt_queued` fact. An absent fact proves nothing.
	pub const fn from_observation(prompt_queued: Option<bool>) -> Self {
		match prompt_queued {
			Some(false) => Self::ProvenUnqueued,
			Some(true) => Self::Queued,
			None => Self::Unknown,
		}
	}
}

/// A failure report is about one exact operation. It cannot settle that operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalAgentSignal {
	pub operation_id: OperationId,
	pub profile: AcpProfileKey,
	#[serde(default)]
	pub dispatch: DispatchProof,
	pub failure: ExternalAgentFailure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalAgentFailure {
	SignInRequired {
		credential_generation: u64,
	},
	ApiKeyRequired {
		secret_name: String,
		reason: String,
	},
	ApiKeyRejected {
		secret_name: String,
		reason: String,
	},
	AllowanceExhausted {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		resets_at: Option<DateTime<Utc>>,
		reason: String,
	},
	RateLimited {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		retry_after: Option<DateTime<Utc>>,
		reason: String,
	},
	SignInDeclined {
		reason: String,
	},
	UnknownDisconnect {
		exchange_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		session_id: Option<String>,
		detail: String,
	},
}

/// What to do about the prompt. Only a fresh dispatch permit can send it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalRecovery {
	AwaitDecision,
	HoldForSignIn,
	HoldForApiKey,
	HoldForAllowance,
	Recheck,
	/// Check the original operation for a verifiable receipt (ADR 0283).
	Reconcile,
	Ended,
}

impl ExternalAgentSignal {
	pub fn recovery(&self, operation: &ExternalOperation) -> Result<SignalRecovery> {
		if self.operation_id != operation.id || !self.profile.matches(operation) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(match operation.state {
			OperationState::DispatchedOutcomeUnknown => SignalRecovery::Reconcile,
			OperationState::Succeeded
			| OperationState::FailedAfterSend
			| OperationState::Stopped => SignalRecovery::Ended,
			OperationState::ConsentPending | OperationState::PayloadConflict => {
				SignalRecovery::AwaitDecision
			}
			OperationState::DefinitelyNotSent if operation.is_stopped() => SignalRecovery::Ended,
			OperationState::Reserved if self.dispatch != DispatchProof::ProvenUnqueued => {
				SignalRecovery::Reconcile
			}
			OperationState::Reserved | OperationState::DefinitelyNotSent => match self.failure {
				ExternalAgentFailure::SignInRequired { .. } => SignalRecovery::HoldForSignIn,
				ExternalAgentFailure::ApiKeyRequired { .. } => SignalRecovery::HoldForApiKey,
				ExternalAgentFailure::AllowanceExhausted { .. } => SignalRecovery::HoldForAllowance,
				ExternalAgentFailure::RateLimited { .. }
				| ExternalAgentFailure::UnknownDisconnect { .. } => SignalRecovery::Recheck,
				ExternalAgentFailure::ApiKeyRejected { .. }
				| ExternalAgentFailure::SignInDeclined { .. } => SignalRecovery::Ended,
			},
		})
	}
}

#[cfg(test)]
mod tests;
