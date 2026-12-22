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
	if matches!(value, "requester" | "external_agent") {
		return Err(Error::Invalid(format!(
			"ACP profile {field} must not use placeholder literal {value:?}."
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
	/// Construct and validate a profile key, rejecting blank or placeholder identifiers.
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

	/// Verify that tenant and requester subject are concrete, non-placeholder identifiers.
	pub fn validate(&self) -> Result<()> {
		validate_profile_segment(&self.tenant, "tenant")?;
		validate_profile_segment(&self.requester_subject, "requester_subject")?;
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

/// Closed Application/Domain signal mapped from Runner observations (ADR 0252).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExternalAgentSignal {
	SignInRequired {
		profile: AcpProfileKey,
		credential_generation: u64,
	},
	ApiKeyRequired {
		profile: AcpProfileKey,
		secret_name: String,
		reason: String,
	},
	ApiKeyRejected {
		profile: AcpProfileKey,
		secret_name: String,
		owner_scope: SecretOwnerScope,
		reason: String,
	},
	AllowanceExhausted {
		profile: AcpProfileKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		resets_at: Option<DateTime<Utc>>,
		reason: String,
	},
	RateLimited {
		profile: AcpProfileKey,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		retry_after: Option<DateTime<Utc>>,
		reason: String,
	},
	UnknownDisconnect {
		profile: AcpProfileKey,
		exchange_id: Uuid,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		session_id: Option<String>,
		detail: String,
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
			| Self::UnknownDisconnect { profile, .. } => profile,
		}
	}
}

/// External Agent failure kinds governed by unified Operation replayability (ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReplayableFailureKind {
	UnknownDisconnect,
	SignInRequired,
	AllowanceExhausted,
	RateLimited,
}

impl ReplayableFailureKind {
	/// Maps a signal into its replayability failure kind when applicable.
	pub const fn from_signal(signal: &ExternalAgentSignal) -> Option<Self> {
		match signal {
			ExternalAgentSignal::UnknownDisconnect { .. } => Some(Self::UnknownDisconnect),
			ExternalAgentSignal::SignInRequired { .. } => Some(Self::SignInRequired),
			ExternalAgentSignal::AllowanceExhausted { .. } => Some(Self::AllowanceExhausted),
			ExternalAgentSignal::RateLimited { .. } => Some(Self::RateLimited),
			ExternalAgentSignal::ApiKeyRequired { .. }
			| ExternalAgentSignal::ApiKeyRejected { .. } => None,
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

/// Physical facts and structural guarantees fed into replayability classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReplayEvaluationInput {
	pub failure: ReplayableFailureKind,
	/// Physical Runner fact: `false` only when the prompt was proven never queued.
	pub prompt_queued: bool,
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

/// Classify whether an interrupted External Agent Operation may auto-retry.
///
/// `input.history_complete` is intentionally never consulted as proof of safety:
/// ADR 0187 treats `recover_history` as inspection evidence, never proof of zero
/// external side effects.
pub fn evaluate_replayability(input: ReplayEvaluationInput) -> OperationReplayability {
	if !input.prompt_queued {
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
	Released { credential_generation: u64 },
	Declined { reason: String },
	Expired { reason: String },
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
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
			("requester", "alice"),
			("tenant-a", "requester"),
			("external_agent", "alice"),
			("tenant-a", "external_agent"),
		] {
			assert!(
				AcpProfileKey::new(tenant, subject, Harness::Codex).is_err(),
				"expected rejection for ({tenant:?}, {subject:?})"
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
				},
			),
			(
				"api_key_required",
				ExternalAgentSignal::ApiKeyRequired {
					profile: profile.clone(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					reason: "missing key".into(),
				},
			),
			(
				"api_key_rejected",
				ExternalAgentSignal::ApiKeyRejected {
					profile: profile.clone(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					owner_scope: SecretOwnerScope::Personal,
					reason: "401 unauthorized".into(),
				},
			),
			(
				"allowance_exhausted",
				ExternalAgentSignal::AllowanceExhausted {
					profile: profile.clone(),
					resets_at: Some(now),
					reason: "quota exhausted".into(),
				},
			),
			(
				"rate_limited",
				ExternalAgentSignal::RateLimited {
					profile: profile.clone(),
					retry_after: Some(now),
					reason: "429".into(),
				},
			),
			(
				"unknown_disconnect",
				ExternalAgentSignal::UnknownDisconnect {
					profile: profile.clone(),
					exchange_id,
					session_id: Some("sess-1".into()),
					detail: "eof".into(),
				},
			),
		];
		for (expected_kind, signal) in signals {
			assert_eq!(signal.profile(), &profile);
			let json = serde_json::to_value(&signal).unwrap();
			assert_eq!(json["kind"], expected_kind);
			let decoded: ExternalAgentSignal = serde_json::from_value(json).unwrap();
			assert_eq!(decoded, signal);
		}
	}

	#[rstest]
	#[case(ReplayableFailureKind::UnknownDisconnect)]
	#[case(ReplayableFailureKind::SignInRequired)]
	#[case(ReplayableFailureKind::AllowanceExhausted)]
	#[case(ReplayableFailureKind::RateLimited)]
	fn replayability_never_treats_complete_history_as_proof_of_no_side_effects(
		#[case] failure: ReplayableFailureKind,
	) {
		assert_eq!(
			evaluate_replayability(ReplayEvaluationInput {
				failure,
				prompt_queued: true,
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
		assert_eq!(
			evaluate_replayability(ReplayEvaluationInput {
				failure,
				prompt_queued: false,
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
				prompt_queued: true,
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
				prompt_queued: true,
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
