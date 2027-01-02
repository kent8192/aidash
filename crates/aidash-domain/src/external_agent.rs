//! An External Agent: a vendor's own harness behind an ACP adapter, as a peer or the Goal judge of
//! a Shared Task (ADR 0291).
//!
//! Each turn is a paid call like one of a Model. What the Agent then does outside follows the same
//! operations and consents as for everyone else.

use crate::agent_engine::AgentEngine;
use crate::budgets::{Reservation, ReservationState};
use crate::consent::WorkspaceConnection;
use crate::ids::{AttemptId, ConnectionId, TenantId};
use crate::offering::Offering;
use crate::registry::EntityRef;
use crate::task::{RunAuthority, Task, TaskRun};
use crate::tenant::Tenant;
use crate::text::text_enum;
use crate::workspace::Workspace;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod sign_in;

/// How long a person has to sign in to a harness.
pub const SIGN_IN_SECONDS: i64 = 1800;

/// Upstream origin of Claude Code's API-key requests.
pub const CLAUDE_API_ORIGIN: &str = "https://api.anthropic.com";
/// Cluster-internal Egress Gateway header carrying the HMAC-signed per-operation token.
pub const GATEWAY_HEADER: &str = "x-aidash-external-agent-gateway";
/// Cluster-internal Egress Gateway path prefix for per-operation API-key requests.
pub const GATEWAY_PATH_PREFIX: &str = "/v3/external-agent-gateway/";

text_enum! {
	/// The harnesses that the ACP adapter supports.
	pub enum Harness {
		ClaudeCode => "claude_code",
		Codex => "codex",
		Antigravity => "antigravity",
	}
}

/// How a harness's personal subscription credentials are kept away from arbitrary code (ADR 0295 OA2, ADR 0298).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OauthIsolation {
	/// The harness talks to the Egress gateway with a per-operation token; the OAuth token stays
	/// outside the turn Pod.
	Broker,
	/// The harness runs in a separate Authentication environment container inside the Execution
	/// Pod (`shareProcessNamespace: false`) and delegates all subprocesses over a local socket to
	/// the Sandbox container (ADR 0298).
	DelegatedSandbox,
	/// Neither a broker nor a separate-authentication delegation path is verified for this harness.
	None,
}

/// Deployment facts that credential isolation depends on (ADR 0295 OA6/OA7, ADR 0298).
/// Closed by default so callers must pass real Deployment state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct IsolationFacts {
	pub has_gateway: bool,
	/// Whether Runner Execution Pods + External Agent jobs are enabled for 2-container delegated
	/// sandbox execution (ADR 0298).
	#[serde(default)]
	pub has_delegated_sandbox: bool,
}

impl Harness {
	/// How personal subscription OAuth credentials can be isolated for this harness (ADR 0295 OA2, ADR 0298).
	pub const fn oauth_isolation(self) -> OauthIsolation {
		match self {
			Self::ClaudeCode | Self::Codex => OauthIsolation::Broker,
			Self::Antigravity => OauthIsolation::DelegatedSandbox,
		}
	}

	/// Exact pinned adapter version verified with the Egress broker or delegated sandbox (ADR 0295 OA7, ADR 0298).
	/// Checked against `runner/acp/package.json` and `runner/acp.Dockerfile` by `static_checks.py`.
	pub const fn verified_adapter(self) -> &'static str {
		match self {
			Self::ClaudeCode => "0.120.1",
			Self::Codex => "2.18.0",
			Self::Antigravity => "1.6.7-6098544143237120",
		}
	}

	/// Vendor hosts permitted only on the ACP harness credential (`aidash-harness-v1`),
	/// never on sandbox credentials (`aidash-run-v1`) (ADR 0295 EG27).
	pub const fn vendor_hosts(self) -> &'static [&'static str] {
		match self {
			Self::ClaudeCode => &["api.anthropic.com", "claude.ai", "platform.claude.com"],
			Self::Codex => &["chatgpt.com", "auth.openai.com", "api.openai.com"],
			Self::Antigravity => &[
				"accounts.google.com",
				"oauth2.googleapis.com",
				"www.googleapis.com",
				"antigravity.google",
				"businessaicode.googleapis.com",
				"cloudcode-pa.googleapis.com",
				"daily-cloudcode-pa.googleapis.com",
				"aicode.googleapis.com",
				"cloudresourcemanager.googleapis.com",
			],
		}
	}
}

/// How an External Agent signs in to its vendor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAgentAuthMode {
	/// With the subscription of the one person a Personal Tenant belongs to, via the Egress broker.
	SubscriptionOAuth,
	/// With the API key of a Connection, which the Egress gateway attaches and meters.
	ApiKeyGateway,
}

impl ExternalAgentAuthMode {
	/// Every API-key turn requires the Egress gateway so no credential enters the Pod.
	/// A Connection of the Tenant Registry serves every harness in every Tenant. Without one, only
	/// the person of a Personal Tenant can pay, and only on harnesses with verified OAuth isolation
	/// (Egress broker or 2-container delegated sandbox) on a SelfHosted Deployment
	/// (ADR 0295 OA1/OA2/OA5/OA6, ADR 0298).
	pub fn select(
		harness: Harness,
		connection: Option<ConnectionId>,
		tenant: &Tenant,
		offering: Offering,
		facts: IsolationFacts,
	) -> Result<Self> {
		if connection.is_some() {
			if !facts.has_gateway {
				return Err(Error::ForbiddenBecause(
					ForbiddenReason::CredentialsNotIsolated,
				));
			}
			return Ok(Self::ApiKeyGateway);
		}
		match harness.oauth_isolation() {
			OauthIsolation::Broker => {
				if !facts.has_gateway {
					return Err(Error::ForbiddenBecause(
						ForbiddenReason::CredentialsNotIsolated,
					));
				}
				tenant.require_personal_account()?;
				// Where Aidash runs the Deployment, personal subscriptions never run
				// (ADR 0187 / ADR 0295 / docs/plan-connections.md).
				match offering {
					Offering::Cloud | Offering::Dedicated => {
						Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
					}
					Offering::SelfHosted => Ok(Self::SubscriptionOAuth),
				}
			}
			OauthIsolation::DelegatedSandbox => {
				if !facts.has_delegated_sandbox {
					return Err(Error::ForbiddenBecause(
						ForbiddenReason::CredentialsNotIsolated,
					));
				}
				tenant.require_personal_account()?;
				match offering {
					Offering::Cloud | Offering::Dedicated => {
						Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
					}
					Offering::SelfHosted => Ok(Self::SubscriptionOAuth),
				}
			}
			OauthIsolation::None => Err(Error::ForbiddenBecause(
				ForbiddenReason::CredentialsNotIsolated,
			)),
		}
	}
}

/// The account that the person of a Personal Tenant has with one harness. All of their Workspaces
/// use it, and no other account may stand in for it.
///
/// Only [`of`](Self::of) makes one, so a Shared Tenant can neither sign in nor start a Run with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
pub struct AcpProfileKey {
	tenant_id: TenantId,
	harness: Harness,
}

impl AcpProfileKey {
	pub fn of(tenant: &Tenant, harness: Harness) -> Result<Self> {
		tenant.require_personal_account()?;
		Ok(Self {
			tenant_id: tenant.id,
			harness,
		})
	}

	pub fn tenant_id(self) -> TenantId {
		self.tenant_id
	}

	pub fn harness(self) -> Harness {
		self.harness
	}

	/// What a lock or a hold on the account is kept under.
	pub fn scope_key(self) -> String {
		format!("acp:{}:{}", self.tenant_id, self.harness)
	}
}

/// The Agent version and what it runs on, pinned at admission. Credentials stay at the gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalAgentSnapshot {
	pub entry: EntityRef,
	pub harness: Harness,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	/// `None` uses the account behind [`AcpProfileKey`].
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub connection_id: Option<ConnectionId>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guidance: Option<String>,
}

/// What a turn rests on, read again before each one.
#[derive(Debug, Clone, Copy)]
pub struct TurnChecks<'a> {
	pub tenant: &'a Tenant,
	pub workspace: &'a Workspace,
	pub offering: Offering,
	pub isolation: IsolationFacts,
	/// The call that the gateway would pay for, if the Agent names a Connection.
	pub gateway: Option<GatewayCall<'a>>,
	pub task: &'a Task,
	pub run: &'a TaskRun,
	pub authority: &'a RunAuthority,
}

/// A harness's call of its model, to which the Egress gateway attaches the key of a Connection.
#[derive(Debug, Clone, Copy)]
pub struct GatewayCall<'a> {
	/// The Connection that the Agent names, as the Workspace may use it now.
	pub connection: WorkspaceConnection<'a>,
	/// The host that gets the key: the vendor's own, or that of a gateway the Tenant uses.
	pub destination: &'a str,
	/// The name that the use of a model has among the permitted operations.
	pub operation: &'a str,
}

impl ExternalAgentSnapshot {
	pub fn engine(&self) -> AgentEngine {
		AgentEngine::ExternalAcp {
			harness: self.harness,
			model: self.model.clone(),
			connection_id: self.connection_id,
		}
	}

	/// Whether the next prompt of the Run may leave, and how the harness signs in for it.
	pub fn admit_turn(
		&self,
		checks: TurnChecks<'_>,
		now: DateTime<Utc>,
	) -> Result<ExternalAgentAuthMode> {
		let TurnChecks {
			tenant,
			workspace,
			offering,
			isolation,
			gateway,
			task,
			run,
			authority,
		} = checks;
		task.require_active()?;
		run.admits(authority, now)?;
		if workspace.tenant_id != tenant.id
			|| task.workspace_id != workspace.id
			|| run.workspace_id != workspace.id
			|| run.task_id != task.id
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if self.entry.id.is_empty()
			|| self.entry.version.is_empty()
			|| self.entry.is_latest()
			|| self.entry.id != run.agent_id
			|| self.entry.version != run.agent_version
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		self.engine().require_role(run.role_kind)?;
		let mode = ExternalAgentAuthMode::select(
			self.harness,
			self.connection_id,
			tenant,
			offering,
			isolation,
		)?;
		if let Some(pays) = self.connection_id {
			let call = gateway
				.filter(|call| {
					call.connection.workspace_id() == workspace.id
						&& call.connection.scope().connection_id == pays
				})
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
			call.connection
				.scope()
				.allows(call.operation, call.destination)?;
		}
		Ok(mode)
	}
}

/// What the Runner knows about whether a prompt left.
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

/// A failure report about one turn. It cannot settle what the turn cost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalAgentSignal {
	/// The attempt that the turn was reserved under.
	pub attempt_id: AttemptId,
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
		reason: String,
	},
	ApiKeyRejected {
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

/// What to do about the turn. A new prompt always needs another
/// [`ExternalAgentSnapshot::admit_turn`] and an attempt of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalRecovery {
	HoldForSignIn,
	HoldForApiKey,
	HoldForAllowance,
	Recheck,
	/// The prompt may have left. Look for its receipt before anything is sent again (ADR 0286).
	Reconcile,
	Ended,
}

impl ExternalAgentSignal {
	/// `reservation` is the one that the turn was sent under. Only what is known not to have left
	/// can be held or tried again.
	pub fn recovery(&self, reservation: &Reservation) -> Result<SignalRecovery> {
		if self.attempt_id != reservation.attempt_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(match reservation.state {
			ReservationState::Completed => SignalRecovery::Ended,
			ReservationState::Unknown => SignalRecovery::Reconcile,
			ReservationState::Dispatched if self.dispatch != DispatchProof::ProvenUnqueued => {
				SignalRecovery::Reconcile
			}
			ReservationState::Dispatched | ReservationState::Rejected => match self.failure {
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
