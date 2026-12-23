//! The opt-in External Agent tool's input and authorization evidence (ADR 0169).

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
	Error, Result, TaskModel, offering::Offering, registry::EntityRef, subnodes::Allowance,
};

pub mod direction;
pub mod permission;
pub mod sign_in;

pub const POLL: &str = "external_agent_poll";
pub const JOBS_PATH: &str = "/v3/external-agent-jobs";
pub const TOOL: &str = "external_agent_delegate";
pub const PROVIDER: &str = "core.external_agent@1";
pub const GROUP: &str = "external_agent";

/// The human request kind that asks the requester to sign in to an external harness
/// in their own real browser (ADR 0187).
pub const SIGN_IN_REQUEST_KIND: &str = "EXTERNAL_AGENT_SIGN_IN";
/// How long an External Agent sign-in waits for the requester, matching Browser Handover.
pub const SIGN_IN_SECONDS: i64 = 1800;

/// Tenant Secret name used by Claude Code in API-key Gateway mode (Cloud / Dedicated).
pub const CLAUDE_API_KEY_SECRET: &str = "anthropic_api_key";
/// Upstream origin sealed onto `anthropic_api_key` Tenant Secrets.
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

/// The fixed set of account-backed harnesses supported by this tool.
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

/// How an ACP Runner mounts and shares a Profile's master `/profile` directory (ADR 0193, ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcpProfileMode {
	/// Ephemeral read/copy snapshot of master `/profile` for concurrent ACP Pods.
	EphemeralSnapshot,
	/// Serialized write lock on master `/profile` reserved for sign-in or token refresh.
	MasterSerialized,
}

impl AcpProfileMode {
	/// Whether a later Pod can continue a session that ran in this mode. The
	/// master profile outlives its Pod, and a snapshot does not (ADR 0252 §3).
	pub const fn keeps_sessions(self) -> bool {
		matches!(self, Self::MasterSerialized)
	}
}

/// Ownership scope of a Secret referenced by an External Agent signal (ADR 0188, ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretOwnerScope {
	Personal,
	Tenant,
}

/// Deterministic identity of an External Agent credential profile (ADR 0252).
#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub struct AcpProfileKey {
	pub tenant: String,
	pub requester_subject: String,
	pub harness: Harness,
}

fn validate_profile_segment(value: &str, field: &str) -> Result<()> {
	if value.is_empty()
		|| value.trim().is_empty()
		|| value.trim() != value
		|| value.chars().any(char::is_control)
	{
		return Err(Error::Invalid(format!(
			"ACP profile {field} must be non-blank without surrounding whitespace or control characters."
		)));
	}
	Ok(())
}

fn encode_scope_segment(value: &str) -> String {
	let mut out = String::with_capacity(value.len());
	for ch in value.chars() {
		match ch {
			'%' => out.push_str("%25"),
			':' => out.push_str("%3A"),
			_ => out.push(ch),
		}
	}
	out
}

impl AcpProfileKey {
	/// Construct and validate a profile key, rejecting blank identifiers and the placeholder pair.
	pub fn new(
		tenant: impl Into<String>,
		requester_subject: impl Into<String>,
		harness: Harness,
	) -> Result<Self> {
		let key = Self {
			tenant: tenant.into(),
			requester_subject: requester_subject.into(),
			harness,
		};
		key.validate()?;
		Ok(key)
	}

	/// Verify that tenant and requester subject are concrete identifiers.
	///
	/// Only the exact pair older code wrote in place of a real profile is a
	/// placeholder. Either word alone is a legal Tenant or subject name.
	pub fn validate(&self) -> Result<()> {
		validate_profile_segment(&self.tenant, "tenant")?;
		validate_profile_segment(&self.requester_subject, "requester_subject")?;
		if self.tenant == "requester" && self.requester_subject == "external_agent" {
			return Err(Error::Invalid(
				"ACP profile must not use the placeholder pair (\"requester\", \"external_agent\")."
					.into(),
			));
		}
		Ok(())
	}

	/// Canonical deterministic, collision-free scope key for coordinator and outage indexing.
	pub fn scope_key(&self) -> String {
		format!(
			"acp:{}:{}:{}",
			encode_scope_segment(&self.tenant),
			encode_scope_segment(&self.requester_subject),
			self.harness.as_str()
		)
	}
}

/// What is known about whether an Operation's prompt left the host (ADR 0252 §4).
///
/// A boolean cannot separate "proven not sent" from "not observed", and only
/// the first one makes an automatic retry safe.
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

/// Closed Application/Domain signal mapped from Runner observations (ADR 0252).
///
/// Every variant carries its [`DispatchProof`], so a later stage cannot open a
/// hold or retry the prompt without it. A signal stored before the field
/// existed reads as [`DispatchProof::Unknown`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExternalAgentSignal {
	SignInRequired {
		profile: AcpProfileKey,
		credential_generation: u64,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	ApiKeyRequired {
		profile: AcpProfileKey,
		secret_name: String,
		reason: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	ApiKeyRejected {
		profile: AcpProfileKey,
		secret_name: String,
		owner_scope: SecretOwnerScope,
		reason: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	AllowanceExhausted {
		profile: AcpProfileKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		resets_at: Option<DateTime<Utc>>,
		reason: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	RateLimited {
		profile: AcpProfileKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		retry_after: Option<DateTime<Utc>>,
		reason: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	/// The requester refused the sign-in that this Operation asked for. Only the
	/// host establishes this. It says nothing about the account or the work, so
	/// nothing runs again and no Circuit Breaker counts it.
	SignInDeclined {
		profile: AcpProfileKey,
		reason: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
	UnknownDisconnect {
		profile: AcpProfileKey,
		exchange_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		session_id: Option<String>,
		detail: String,
		#[serde(default)]
		dispatch: DispatchProof,
	},
}

impl ExternalAgentSignal {
	/// Profile key scoped by this signal.
	pub fn profile(&self) -> &AcpProfileKey {
		match self {
			Self::SignInRequired { profile, .. }
			| Self::ApiKeyRequired { profile, .. }
			| Self::ApiKeyRejected { profile, .. }
			| Self::AllowanceExhausted { profile, .. }
			| Self::RateLimited { profile, .. }
			| Self::SignInDeclined { profile, .. }
			| Self::UnknownDisconnect { profile, .. } => profile,
		}
	}

	/// What is known about whether the failed turn's prompt left the host.
	pub const fn dispatch(&self) -> DispatchProof {
		match self {
			Self::SignInRequired { dispatch, .. }
			| Self::ApiKeyRequired { dispatch, .. }
			| Self::ApiKeyRejected { dispatch, .. }
			| Self::AllowanceExhausted { dispatch, .. }
			| Self::RateLimited { dispatch, .. }
			| Self::SignInDeclined { dispatch, .. }
			| Self::UnknownDisconnect { dispatch, .. } => *dispatch,
		}
	}

	/// Whether the failed turn may run again without a person's decision.
	///
	/// No External Agent Operation declares an idempotency guarantee today, so
	/// the verdict rests on the dispatch proof alone.
	pub fn replayability(&self) -> OperationReplayability {
		evaluate_replayability(ReplayEvaluationInput {
			failure: ReplayableFailureKind::from_signal(self),
			dispatch: self.dispatch(),
			idempotency_guaranteed: false,
			side_effects_structurally_impossible: false,
			history_complete: false,
		})
	}

	/// The only way to choose between a hold, a retry and reconciliation.
	///
	/// Releasing a hold runs the turn again, so a hold needs the same proof as
	/// a retry.
	pub fn recovery(&self) -> SignalRecovery {
		if !self.replayability().is_safe() {
			return SignalRecovery::Reconcile;
		}
		match self {
			Self::SignInRequired { .. } => SignalRecovery::Hold(ProfileHoldKind::SignIn),
			Self::ApiKeyRequired { .. } => SignalRecovery::Hold(ProfileHoldKind::ApiKey),
			Self::AllowanceExhausted { .. } => {
				SignalRecovery::Hold(ProfileHoldKind::AllowanceOutage)
			}
			Self::RateLimited { .. } | Self::UnknownDisconnect { .. } => SignalRecovery::Retry,
			Self::ApiKeyRejected { .. } | Self::SignInDeclined { .. } => SignalRecovery::Fail,
		}
	}
}

/// How the host continues after an [`ExternalAgentSignal`] (ADR 0252 §4, §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignalRecovery {
	/// Wait on the profile, then run the turn again.
	Hold(ProfileHoldKind),
	/// Run the turn again without a hold.
	Retry,
	/// The prompt may have had effects, so a person decides.
	Reconcile,
	/// Running the turn again cannot help until someone changes the profile.
	Fail,
}

/// External Agent failure kinds governed by unified Operation replayability (ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReplayableFailureKind {
	UnknownDisconnect,
	SignInRequired,
	ApiKeyRequired,
	ApiKeyRejected,
	AllowanceExhausted,
	RateLimited,
	SignInDeclined,
}

impl ReplayableFailureKind {
	/// Every signal has a failure kind, so none can skip the replay check.
	pub const fn from_signal(signal: &ExternalAgentSignal) -> Self {
		match signal {
			ExternalAgentSignal::UnknownDisconnect { .. } => Self::UnknownDisconnect,
			ExternalAgentSignal::SignInRequired { .. } => Self::SignInRequired,
			ExternalAgentSignal::ApiKeyRequired { .. } => Self::ApiKeyRequired,
			ExternalAgentSignal::ApiKeyRejected { .. } => Self::ApiKeyRejected,
			ExternalAgentSignal::AllowanceExhausted { .. } => Self::AllowanceExhausted,
			ExternalAgentSignal::RateLimited { .. } => Self::RateLimited,
			ExternalAgentSignal::SignInDeclined { .. } => Self::SignInDeclined,
		}
	}
}

/// Closed human reconciliation choices for an uncertain External Agent Operation (ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationChoice {
	Retry,
	AcceptPartial,
	Fail,
}

/// All allowed reconciliation choices presented to a person.
pub const RECONCILIATION_CHOICES: [ReconciliationChoice; 3] = [
	ReconciliationChoice::Retry,
	ReconciliationChoice::AcceptPartial,
	ReconciliationChoice::Fail,
];

impl ReconciliationChoice {
	/// Read a person's answer, either the bare choice or `{"choice": …}`.
	pub fn from_response(response: &serde_json::Value) -> Result<Self> {
		read_choice(response)
			.ok_or_else(|| Error::Invalid("Choose one of: retry, accept_partial, fail.".into()))
	}
}

/// The `kind` in the prompt of a `CONFIRMATION` that offers these choices.
pub const RECONCILIATION_PROMPT_KIND: &str = "external_agent_reconciliation";

/// Whether a stored request prompt asks for a [`ReconciliationChoice`].
pub fn asks_reconciliation(prompt: &str) -> bool {
	serde_json::from_str::<serde_json::Value>(prompt)
		.is_ok_and(|prompt| prompt["kind"] == RECONCILIATION_PROMPT_KIND)
}

/// Physical facts and structural guarantees fed into replayability classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReplayEvaluationInput {
	pub failure: ReplayableFailureKind,
	/// Physical Runner fact about whether the prompt left the host.
	pub dispatch: DispatchProof,
	/// True only when the delegated action is structurally idempotent across retry.
	pub idempotency_guaranteed: bool,
	/// True only when execution constraints make external side effects impossible.
	pub side_effects_structurally_impossible: bool,
	/// Completeness of `recover_history` transcript inspection. Recorded as evidence
	/// only and never treated as proof of zero external side effects (ADR 0187).
	pub history_complete: bool,
}

/// Why an External Agent Operation may retry automatically without human reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SafeRetryReason {
	PrePromptFailure,
	IdempotencyGuaranteed,
	SideEffectsStructurallyImpossible,
}

/// Unified replayability verdict across disconnect, sign-in, allowance, and rate-limit failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum OperationReplayability {
	SafeToAutoRetry {
		reason: SafeRetryReason,
	},
	RequiresHumanReconciliation {
		failure: ReplayableFailureKind,
		choices: [ReconciliationChoice; 3],
	},
}

impl OperationReplayability {
	pub const fn is_safe(&self) -> bool {
		matches!(self, Self::SafeToAutoRetry { .. })
	}
}

/// Classify whether an interrupted External Agent Operation may auto-retry.
///
/// `input.history_complete` is intentionally never consulted as proof of safety:
/// ADR 0187 treats `recover_history` as inspection evidence, never proof of zero
/// external side effects. [`DispatchProof::Unknown`] is treated like `Queued`.
pub fn evaluate_replayability(input: ReplayEvaluationInput) -> OperationReplayability {
	if input.dispatch == DispatchProof::ProvenUnqueued {
		return OperationReplayability::SafeToAutoRetry {
			reason: SafeRetryReason::PrePromptFailure,
		};
	}
	if input.idempotency_guaranteed {
		return OperationReplayability::SafeToAutoRetry {
			reason: SafeRetryReason::IdempotencyGuaranteed,
		};
	}
	if input.side_effects_structurally_impossible {
		return OperationReplayability::SafeToAutoRetry {
			reason: SafeRetryReason::SideEffectsStructurallyImpossible,
		};
	}
	OperationReplayability::RequiresHumanReconciliation {
		failure: input.failure,
		choices: RECONCILIATION_CHOICES,
	}
}

/// Authorization path backing an External Agent execution (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExternalAgentAuthorizationBasis {
	ToolDelegation,
	DirectSeat {
		seat_id: String,
		topology_revision: u64,
	},
}

/// Pinned execution target snapshot for an External Agent Run (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExternalAgentSnapshot {
	pub entry: EntityRef,
	pub harness: Harness,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub guidance: Option<String>,
	pub auth_mode: ExternalAgentAuthMode,
	pub authorization: ExternalAgentAuthorizationBasis,
}

/// Discriminated Run target replacing implicit internal-Agent assumptions (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunTarget {
	InternalAgent { entry: EntityRef },
	ExternalAgent(ExternalAgentSnapshot),
}

/// Discriminated Topology seat specification replacing `Team.external: bool` (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeatSpec {
	InternalAgent {
		agent: EntityRef,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		model: Option<TaskModel>,
		allowance: Allowance,
	},
	ExternalAgent {
		entry: EntityRef,
		harness: Harness,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		model: Option<String>,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		guidance: Option<String>,
		auth_mode: ExternalAgentAuthMode,
	},
}

impl SeatSpec {
	/// Pinned Registry entry identity for this seat (internal `agent` or `external_agent`).
	pub fn entry(&self) -> &EntityRef {
		match self {
			Self::InternalAgent { agent, .. } => agent,
			Self::ExternalAgent { entry, .. } => entry,
		}
	}

	/// Optional Aidash TaskModel (always `None` for External Agent seats).
	pub fn model(&self) -> Option<&TaskModel> {
		match self {
			Self::InternalAgent { model, .. } => model.as_ref(),
			Self::ExternalAgent { .. } => None,
		}
	}

	/// Mutable optional Aidash TaskModel for applying a Card's reasoning effort.
	pub fn model_mut(&mut self) -> Option<&mut TaskModel> {
		match self {
			Self::InternalAgent { model, .. } => model.as_mut(),
			Self::ExternalAgent { .. } => None,
		}
	}

	/// Subnode allowance granted to this seat (empty for External Agent seats).
	pub fn allowance(&self) -> Allowance {
		match self {
			Self::InternalAgent { allowance, .. } => allowance.clone(),
			Self::ExternalAgent { .. } => Allowance::default(),
		}
	}

	/// Build the pinned `ExternalAgentSnapshot` for a direct seat at `topology_revision`.
	pub fn external_snapshot(
		&self,
		seat_id: &str,
		topology_revision: u64,
	) -> Option<ExternalAgentSnapshot> {
		match self {
			Self::InternalAgent { .. } => None,
			Self::ExternalAgent {
				entry,
				harness,
				model,
				guidance,
				auth_mode,
			} => Some(ExternalAgentSnapshot {
				entry: entry.clone(),
				harness: *harness,
				model: model.clone(),
				guidance: guidance.clone(),
				auth_mode: *auth_mode,
				authorization: ExternalAgentAuthorizationBasis::DirectSeat {
					seat_id: seat_id.to_owned(),
					topology_revision,
				},
			}),
		}
	}
}

/// Distinct hold kinds scoped per `(AcpProfileKey, ProfileHoldKind)` (ADR 0252).
#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProfileHoldKind {
	SignIn,
	ApiKey,
	AllowanceOutage,
}

/// Resolution outcome for a generation-scoped profile hold (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileHoldResolution {
	Released {
		credential_generation: u64,
	},
	/// One waiter may try the account. The hold stays open for everyone else.
	Trial {
		credential_generation: u64,
	},
	Declined {
		reason: String,
	},
	Expired {
		reason: String,
	},
}

/// What a person decides about a profile hold that nothing resolves by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HoldChoice {
	/// Let one waiter try the account again.
	Retry,
	/// Refuse the work of every waiter.
	Decline,
}

/// The `kind` in the prompt of a `CONFIRMATION` about an open profile hold.
pub const HOLD_PROMPT_KIND: &str = "external_agent_profile_hold";

/// The prompt of the one request that a profile hold shows to a person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldPrompt {
	pub kind: String,
	pub hold_id: Uuid,
	pub hold_generation: u64,
	pub hold: ProfileHoldKind,
	pub profile: AcpProfileKey,
	pub detail: String,
	pub choices: [HoldChoice; 2],
}

impl HoldPrompt {
	pub fn new(
		hold_id: Uuid,
		hold_generation: u64,
		hold: ProfileHoldKind,
		profile: AcpProfileKey,
		detail: String,
	) -> Self {
		Self {
			kind: HOLD_PROMPT_KIND.into(),
			hold_id,
			hold_generation,
			hold,
			profile,
			detail,
			choices: [HoldChoice::Retry, HoldChoice::Decline],
		}
	}

	/// Read a stored request prompt. Any other prompt is not a hold request.
	pub fn parse(prompt: &str) -> Option<Self> {
		serde_json::from_str::<Self>(prompt)
			.ok()
			.filter(|prompt| prompt.kind == HOLD_PROMPT_KIND)
	}
}

impl HoldChoice {
	/// Read a person's answer, either the bare choice or `{"choice": …}`.
	pub fn from_response(response: &serde_json::Value) -> Result<Self> {
		read_choice(response).ok_or_else(|| Error::Invalid("Choose one of: retry, decline.".into()))
	}
}

/// A choice given as the bare token or as the only field of an object.
fn read_choice<T: serde::de::DeserializeOwned>(response: &serde_json::Value) -> Option<T> {
	let choice = match response.as_object() {
		Some(object) if object.len() == 1 => object.get("choice")?,
		Some(_) => return None,
		None => response,
	};
	serde_json::from_value(choice.clone()).ok()
}

/// Per-Run durable wait subscription referencing a Coordinator-owned profile hold (ADR 0231, ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProfileWaitSubscription {
	pub hold_id: Uuid,
	pub profile: AcpProfileKey,
	pub kind: ProfileHoldKind,
	pub hold_generation: u64,
	pub credential_generation: u64,
}

/// The source Aidash must read back under the Run's authority. The model
/// names the source; the dispatch host checks it against the original.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DirectionSource {
	ThreadMessage { id: Uuid },
	CorrectionRequest,
	AgentInstruction,
}

/// An exact version of a file the Run asks to send with the work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Material {
	File {
		file_id: Uuid,
		expected_digest: String,
	},
	Scratch {
		path: String,
		expected_digest: String,
	},
	/// A file of a message the Run received as input. Only the host selects it,
	/// for a direct seat.
	#[schemars(skip)]
	Attachment {
		attachment_id: Uuid,
		message_id: Uuid,
		expected_digest: String,
	},
	/// A Drive file a Work Queue item declares as input. Only the host selects it,
	/// for a direct seat.
	#[schemars(skip)]
	Drive {
		node: String,
		path: String,
		expected_digest: String,
	},
}

impl Material {
	/// Whether an Agent may name this source itself.
	pub fn selectable(&self) -> bool {
		matches!(self, Self::File { .. } | Self::Scratch { .. })
	}
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
	pub source: DirectionSource,
	/// The exact words in the source that direct the work to an external harness.
	pub direction: String,
	pub harness: Harness,
	/// An exact model advertised by the selected harness. Follow any named
	/// model. Omission uses the signed-in harness's current model.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	/// The latest recorded exchange of this delegation, for further work in
	/// this Task before delivery. A Correction Request starts a fresh session.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub continue_from_exchange: Option<Uuid>,
	/// Explain your choice of harness and model for this delegation.
	pub selection_reason: String,
	/// State the subtask, requested result, and checks to run.
	pub prompt: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub materials: Vec<Material>,
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::offering::Offering;
	use rstest::rstest;
	use std::collections::BTreeSet;

	fn sample_profile() -> AcpProfileKey {
		AcpProfileKey::new("brave-otter-123", "alice", Harness::ClaudeCode).unwrap()
	}

	#[rstest]
	#[case(Offering::SelfHosted, ClaudeAuthMode::SubscriptionOAuth)]
	#[case(Offering::Cloud, ClaudeAuthMode::ApiKeyGateway)]
	#[case(Offering::Dedicated, ClaudeAuthMode::ApiKeyGateway)]
	fn claude_auth_mode_follows_offering_policy(
		#[case] offering: Offering,
		#[case] expected: ClaudeAuthMode,
	) {
		assert_eq!(ClaudeAuthMode::for_offering(offering), expected);
	}

	#[rstest]
	#[case(
		Harness::ClaudeCode,
		Offering::SelfHosted,
		ExternalAgentAuthMode::SubscriptionOAuth
	)]
	#[case(
		Harness::ClaudeCode,
		Offering::Cloud,
		ExternalAgentAuthMode::ApiKeyGateway
	)]
	#[case(
		Harness::ClaudeCode,
		Offering::Dedicated,
		ExternalAgentAuthMode::ApiKeyGateway
	)]
	#[case(
		Harness::Codex,
		Offering::SelfHosted,
		ExternalAgentAuthMode::SubscriptionOAuth
	)]
	#[case(
		Harness::Codex,
		Offering::Cloud,
		ExternalAgentAuthMode::SubscriptionOAuth
	)]
	#[case(
		Harness::Antigravity,
		Offering::Dedicated,
		ExternalAgentAuthMode::SubscriptionOAuth
	)]
	fn external_agent_auth_mode_follows_harness_and_offering(
		#[case] harness: Harness,
		#[case] offering: Offering,
		#[case] expected: ExternalAgentAuthMode,
	) {
		assert_eq!(
			ExternalAgentAuthMode::for_harness_and_offering(harness, offering),
			expected
		);
	}

	#[test]
	fn an_agent_can_neither_select_nor_see_the_sources_of_the_host() {
		let id = Uuid::from_u128(1);
		let digest = "0".repeat(64);
		let agent = [
			Material::File {
				file_id: id,
				expected_digest: digest.clone(),
			},
			Material::Scratch {
				path: "out/a.md".into(),
				expected_digest: digest.clone(),
			},
		];
		let host = [
			Material::Attachment {
				attachment_id: id,
				message_id: id,
				expected_digest: digest.clone(),
			},
			Material::Drive {
				node: "acme".into(),
				path: "a.pdf".into(),
				expected_digest: digest,
			},
		];
		assert!(agent.iter().all(Material::selectable));
		assert!(!host.iter().any(Material::selectable));
		let schema = serde_json::to_string(&schemars::schema_for!(Material)).unwrap();
		assert!(schema.contains("file_id") && schema.contains("scratch"));
		assert!(
			!schema.contains("attachment_id") && !schema.contains("drive"),
			"{schema}"
		);
	}

	#[test]
	fn claude_gateway_constants_match_contract() {
		assert_eq!(CLAUDE_API_KEY_SECRET, "anthropic_api_key");
		assert_eq!(CLAUDE_API_ORIGIN, "https://api.anthropic.com");
		assert_eq!(GATEWAY_HEADER, "x-aidash-external-agent-gateway");
		assert_eq!(GATEWAY_PATH_PREFIX, "/v3/external-agent-gateway/");
	}

	#[test]
	fn acp_profile_key_rejects_blank_and_placeholder_values_and_round_trips() {
		for (tenant, subject) in [
			("", "alice"),
			("   ", "alice"),
			("tenant-a", ""),
			("tenant-a", "   "),
			(" tenant-a", "alice"),
			("tenant-a", "alice\n"),
			("requester", "external_agent"),
		] {
			assert!(
				AcpProfileKey::new(tenant, subject, Harness::Codex).is_err(),
				"expected rejection for ({tenant:?}, {subject:?})"
			);
		}
		// Either word alone is an ordinary name; only the pair is a placeholder.
		for (tenant, subject) in [
			("requester", "alice"),
			("tenant-a", "requester"),
			("external_agent", "alice"),
			("tenant-a", "external_agent"),
			("external_agent", "requester"),
		] {
			assert!(
				AcpProfileKey::new(tenant, subject, Harness::Codex).is_ok(),
				"expected ({tenant:?}, {subject:?}) to be accepted"
			);
		}
		let plain = sample_profile();
		assert_eq!(plain.scope_key(), "acp:brave-otter-123:alice:claude_code");

		let colon_left = AcpProfileKey::new("a:b", "c", Harness::Codex).unwrap();
		let colon_right = AcpProfileKey::new("a", "b:c", Harness::Codex).unwrap();
		assert_ne!(colon_left.scope_key(), colon_right.scope_key());

		let encoded = serde_json::to_value(&plain).unwrap();
		let decoded: AcpProfileKey = serde_json::from_value(encoded).unwrap();
		assert_eq!(decoded, plain);

		let ordered: BTreeSet<AcpProfileKey> =
			[colon_left, colon_right, plain].into_iter().collect();
		assert_eq!(ordered.len(), 3);
	}

	#[rstest::rstest]
	#[case(serde_json::json!("retry"), Some(ReconciliationChoice::Retry))]
	#[case(serde_json::json!("accept_partial"), Some(ReconciliationChoice::AcceptPartial))]
	#[case(serde_json::json!("fail"), Some(ReconciliationChoice::Fail))]
	#[case(serde_json::json!({"choice": "retry"}), Some(ReconciliationChoice::Retry))]
	#[case(serde_json::json!({"choice": "accept_partial"}), Some(ReconciliationChoice::AcceptPartial))]
	#[case(serde_json::json!({"choice": "fail"}), Some(ReconciliationChoice::Fail))]
	#[case(serde_json::json!({"choice": "ignore"}), None)]
	#[case(serde_json::json!({"choice": "retry", "extra": true}), None)]
	#[case(serde_json::json!({}), None)]
	#[case(serde_json::json!(true), None)]
	fn reconciliation_answers_are_closed(
		#[case] input: serde_json::Value,
		#[case] expected: Option<ReconciliationChoice>,
	) {
		assert_eq!(ReconciliationChoice::from_response(&input).ok(), expected);
	}

	#[test]
	fn a_hold_request_is_recognized_and_its_answers_are_closed() {
		let prompt = HoldPrompt::new(
			Uuid::from_u128(1),
			2,
			ProfileHoldKind::ApiKey,
			AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap(),
			"Add the key.".into(),
		);
		let stored = serde_json::to_string(&prompt).unwrap();
		assert_eq!(HoldPrompt::parse(&stored), Some(prompt));
		assert_eq!(HoldPrompt::parse("Continue?"), None);
		assert!(!asks_reconciliation(&stored));
		for (answer, expected) in [
			(serde_json::json!("retry"), Some(HoldChoice::Retry)),
			(
				serde_json::json!({"choice": "decline"}),
				Some(HoldChoice::Decline),
			),
			(serde_json::json!({"choice": "retry", "also": 1}), None),
			(serde_json::json!("fail"), None),
			(serde_json::json!(true), None),
		] {
			assert_eq!(HoldChoice::from_response(&answer).ok(), expected);
		}
	}

	#[test]
	fn external_agent_signal_all_variants_round_trip() {
		let profile = sample_profile();
		let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
		let exchange_id = Uuid::from_u128(42);
		let signals = [
			(
				"sign_in_required",
				ExternalAgentSignal::SignInRequired {
					profile: profile.clone(),
					credential_generation: 3,
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"api_key_required",
				ExternalAgentSignal::ApiKeyRequired {
					profile: profile.clone(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					reason: "missing key".into(),
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"api_key_rejected",
				ExternalAgentSignal::ApiKeyRejected {
					profile: profile.clone(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					owner_scope: SecretOwnerScope::Personal,
					reason: "401 unauthorized".into(),
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"allowance_exhausted",
				ExternalAgentSignal::AllowanceExhausted {
					profile: profile.clone(),
					resets_at: Some(now),
					reason: "quota exhausted".into(),
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"rate_limited",
				ExternalAgentSignal::RateLimited {
					profile: profile.clone(),
					retry_after: Some(now),
					reason: "429".into(),
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"sign_in_declined",
				ExternalAgentSignal::SignInDeclined {
					profile: profile.clone(),
					reason: "declined".into(),
					dispatch: DispatchProof::Queued,
				},
			),
			(
				"unknown_disconnect",
				ExternalAgentSignal::UnknownDisconnect {
					profile: profile.clone(),
					exchange_id,
					session_id: Some("sess-1".into()),
					detail: "eof".into(),
					dispatch: DispatchProof::Queued,
				},
			),
		];
		for (expected_kind, signal) in signals {
			assert_eq!(signal.profile(), &profile);
			let json = serde_json::to_value(&signal).unwrap();
			assert_eq!(json["kind"], expected_kind);
			assert_eq!(json["dispatch"], "queued");
			let mut stored = json.clone();
			let decoded: ExternalAgentSignal = serde_json::from_value(json).unwrap();
			assert_eq!(decoded, signal);
			assert_eq!(decoded.recovery(), SignalRecovery::Reconcile);

			// A signal stored without the proof must not look safe to replay.
			stored.as_object_mut().unwrap().remove("dispatch");
			let unproven: ExternalAgentSignal = serde_json::from_value(stored).unwrap();
			assert_eq!(unproven.dispatch(), DispatchProof::Unknown);
			assert_eq!(unproven.recovery(), SignalRecovery::Reconcile);
		}
	}

	#[rstest]
	#[case(None, DispatchProof::Unknown)]
	#[case(Some(true), DispatchProof::Queued)]
	#[case(Some(false), DispatchProof::ProvenUnqueued)]
	fn a_missing_observation_is_not_proof(
		#[case] observed: Option<bool>,
		#[case] expected: DispatchProof,
	) {
		assert_eq!(DispatchProof::from_observation(observed), expected);
	}

	#[rstest]
	#[case(
		DispatchProof::ProvenUnqueued,
		SignalRecovery::Hold(ProfileHoldKind::SignIn)
	)]
	#[case(DispatchProof::Queued, SignalRecovery::Reconcile)]
	#[case(DispatchProof::Unknown, SignalRecovery::Reconcile)]
	fn a_hold_opens_only_for_a_prompt_that_was_never_sent(
		#[case] dispatch: DispatchProof,
		#[case] expected: SignalRecovery,
	) {
		let signal = ExternalAgentSignal::SignInRequired {
			profile: sample_profile(),
			credential_generation: 1,
			dispatch,
		};
		assert_eq!(signal.recovery(), expected);
	}

	#[rstest]
	#[case(ReplayableFailureKind::UnknownDisconnect)]
	#[case(ReplayableFailureKind::SignInRequired)]
	#[case(ReplayableFailureKind::ApiKeyRequired)]
	#[case(ReplayableFailureKind::ApiKeyRejected)]
	#[case(ReplayableFailureKind::AllowanceExhausted)]
	#[case(ReplayableFailureKind::RateLimited)]
	#[case(ReplayableFailureKind::SignInDeclined)]
	fn replayability_never_treats_complete_history_as_proof_of_no_side_effects(
		#[case] failure: ReplayableFailureKind,
	) {
		for dispatch in [DispatchProof::Queued, DispatchProof::Unknown] {
			assert_eq!(
				evaluate_replayability(ReplayEvaluationInput {
					failure,
					dispatch,
					idempotency_guaranteed: false,
					side_effects_structurally_impossible: false,
					history_complete: true,
				}),
				OperationReplayability::RequiresHumanReconciliation {
					failure,
					choices: [
						ReconciliationChoice::Retry,
						ReconciliationChoice::AcceptPartial,
						ReconciliationChoice::Fail,
					],
				}
			);
		}
		assert_eq!(
			evaluate_replayability(ReplayEvaluationInput {
				failure,
				dispatch: DispatchProof::ProvenUnqueued,
				idempotency_guaranteed: false,
				side_effects_structurally_impossible: false,
				history_complete: false,
			}),
			OperationReplayability::SafeToAutoRetry {
				reason: SafeRetryReason::PrePromptFailure,
			}
		);
		assert_eq!(
			evaluate_replayability(ReplayEvaluationInput {
				failure,
				dispatch: DispatchProof::Queued,
				idempotency_guaranteed: true,
				side_effects_structurally_impossible: false,
				history_complete: false,
			}),
			OperationReplayability::SafeToAutoRetry {
				reason: SafeRetryReason::IdempotencyGuaranteed,
			}
		);
		assert_eq!(
			evaluate_replayability(ReplayEvaluationInput {
				failure,
				dispatch: DispatchProof::Queued,
				idempotency_guaranteed: false,
				side_effects_structurally_impossible: true,
				history_complete: false,
			}),
			OperationReplayability::SafeToAutoRetry {
				reason: SafeRetryReason::SideEffectsStructurallyImpossible,
			}
		);
	}

	#[test]
	fn run_target_seat_spec_and_wait_subscription_round_trip() {
		let entry = EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		};
		let target = RunTarget::ExternalAgent(ExternalAgentSnapshot {
			entry: entry.clone(),
			harness: Harness::ClaudeCode,
			model: Some("sonnet".into()),
			guidance: Some("Stay focused.".into()),
			auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
			authorization: ExternalAgentAuthorizationBasis::DirectSeat {
				seat_id: "worker".into(),
				topology_revision: 2,
			},
		});
		let decoded_target: RunTarget =
			serde_json::from_value(serde_json::to_value(&target).unwrap()).unwrap();
		assert_eq!(decoded_target, target);

		let seat = SeatSpec::ExternalAgent {
			entry,
			harness: Harness::Codex,
			model: None,
			guidance: None,
			auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
		};
		let decoded_seat: SeatSpec =
			serde_json::from_value(serde_json::to_value(&seat).unwrap()).unwrap();
		assert_eq!(decoded_seat, seat);

		let sub = ProfileWaitSubscription {
			hold_id: Uuid::from_u128(9),
			profile: sample_profile(),
			kind: ProfileHoldKind::SignIn,
			hold_generation: 2,
			credential_generation: 1,
		};
		let decoded_sub: ProfileWaitSubscription =
			serde_json::from_value(serde_json::to_value(&sub).unwrap()).unwrap();
		assert_eq!(decoded_sub, sub);

		let res = ProfileHoldResolution::Released {
			credential_generation: 2,
		};
		let decoded_res: ProfileHoldResolution =
			serde_json::from_value(serde_json::to_value(&res).unwrap()).unwrap();
		assert_eq!(decoded_res, res);
	}
}
