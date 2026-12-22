//! Boundary-typed Runner wire observations and capability negotiation (ADR 0236, ADR 0252).

use aidash_domain::external_agent::{
	AcpProfileKey, AcpProfileMode, CLAUDE_API_KEY_SECRET, ExternalAgentSignal,
	OperationReplayability, ReplayEvaluationInput, ReplayableFailureKind, SecretOwnerScope,
	evaluate_replayability,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use uuid::Uuid;

/// Structured failure code reported by the Runner/ACP wire layer.
///
/// Unknown adapter reason tokens are preserved verbatim without flattening or
/// substring guessing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AdapterFailureCode {
	AuthenticationRequired,
	AllowanceExhausted,
	RateLimited,
	ApiKeyRequired,
	ApiKeyRejected,
	Disconnected,
	CancelledBeforePrompt,
	Unknown(String),
}

impl AdapterFailureCode {
	/// Parse a wire reason token losslessly.
	pub fn from_wire(code: &str) -> Self {
		match code {
			"authentication_required" => Self::AuthenticationRequired,
			"allowance_exhausted" => Self::AllowanceExhausted,
			"rate_limited" => Self::RateLimited,
			"api_key_required" => Self::ApiKeyRequired,
			"api_key_rejected" => Self::ApiKeyRejected,
			"disconnected" => Self::Disconnected,
			"cancelled_before_prompt" => Self::CancelledBeforePrompt,
			other => Self::Unknown(other.to_owned()),
		}
	}

	/// Canonical wire string representation.
	pub fn as_str(&self) -> &str {
		match self {
			Self::AuthenticationRequired => "authentication_required",
			Self::AllowanceExhausted => "allowance_exhausted",
			Self::RateLimited => "rate_limited",
			Self::ApiKeyRequired => "api_key_required",
			Self::ApiKeyRejected => "api_key_rejected",
			Self::Disconnected => "disconnected",
			Self::CancelledBeforePrompt => "cancelled_before_prompt",
			Self::Unknown(other) => other.as_str(),
		}
	}
}

impl Serialize for AdapterFailureCode {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.serialize_str(self.as_str())
	}
}

impl<'de> Deserialize<'de> for AdapterFailureCode {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		let raw = String::deserialize(deserializer)?;
		Ok(Self::from_wire(&raw))
	}
}

fn default_profile_modes() -> Vec<AcpProfileMode> {
	vec![AcpProfileMode::MasterSerialized]
}

fn default_snapshot_strategy() -> String {
	"serialized".into()
}

/// Capabilities advertised by `GET /v3/external-agent-jobs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerCapabilities {
	#[serde(default = "default_profile_modes")]
	pub profile_modes: Vec<AcpProfileMode>,
	#[serde(default = "default_snapshot_strategy")]
	pub snapshot_strategy: String,
	#[serde(default)]
	pub structured_failures: bool,
	#[serde(default)]
	pub credential_generation: bool,
	#[serde(default)]
	pub gateway_ephemeral_profile: bool,
}

impl Default for RunnerCapabilities {
	fn default() -> Self {
		Self {
			profile_modes: default_profile_modes(),
			snapshot_strategy: default_snapshot_strategy(),
			structured_failures: false,
			credential_generation: false,
			gateway_ephemeral_profile: false,
		}
	}
}

impl RunnerCapabilities {
	/// Parse capabilities from a Runner health payload, defaulting to legacy
	/// serialized mode when absent or malformed.
	pub fn from_health(health: &Value) -> Self {
		Self::from_value(&health["capabilities"]).unwrap_or_default()
	}

	/// Parse capabilities only when explicitly advertised as an object.
	pub fn from_value(value: &Value) -> Option<Self> {
		if !value.is_object() {
			return None;
		}
		serde_json::from_value(value.clone()).ok()
	}

	/// Whether this Runner supports `EphemeralSnapshot` for the given job class.
	pub fn supports_ephemeral_snapshot(&self, gateway: bool) -> bool {
		if gateway && self.gateway_ephemeral_profile {
			return true;
		}
		self.profile_modes
			.contains(&AcpProfileMode::EphemeralSnapshot)
	}

	/// Select the `profile_mode` to send for a job operation.
	pub fn preferred_profile_mode(&self, operation: &str, gateway: bool) -> AcpProfileMode {
		if operation != "authenticate" && self.supports_ephemeral_snapshot(gateway) {
			AcpProfileMode::EphemeralSnapshot
		} else {
			AcpProfileMode::MasterSerialized
		}
	}
}

/// Physical execution facts extracted from a Runner observation / `Reply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireObservation {
	pub prompt_queued: bool,
	pub failure_code: Option<AdapterFailureCode>,
	pub resets_at: Option<DateTime<Utc>>,
	pub retry_after: Option<DateTime<Utc>>,
	pub credential_generation: Option<u64>,
	pub exchange_id: Uuid,
	pub session_id: Option<String>,
	pub detail: String,
	pub effective_profile_mode: Option<AcpProfileMode>,
}

impl WireObservation {
	/// Convert a relative `retry_after_secs` wire hint into an absolute UTC timestamp.
	pub fn retry_after_from_secs(now: DateTime<Utc>, secs: u64) -> Option<DateTime<Utc>> {
		let secs = i64::try_from(secs).ok()?;
		let delta = TimeDelta::try_seconds(secs)?;
		now.checked_add_signed(delta)
	}
}

/// Outcome of mapping a [`WireObservation`] into Domain signals and replayability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalTranslation {
	None,
	StaleCredentialGeneration {
		profile: AcpProfileKey,
		observed_generation: u64,
		current_generation: u64,
	},
	CancelledBeforePrompt,
	Classified {
		signal: ExternalAgentSignal,
		replayability: Option<OperationReplayability>,
	},
	Unclassified {
		code: String,
		prompt_queued: bool,
		detail: String,
	},
}

fn replayability_for(
	failure: ReplayableFailureKind,
	prompt_queued: bool,
) -> OperationReplayability {
	evaluate_replayability(ReplayEvaluationInput {
		failure,
		prompt_queued,
		idempotency_guaranteed: false,
		side_effects_structurally_impossible: false,
		// History completeness is never treated as proof of zero side effects (ADR 0187).
		history_complete: false,
	})
}

/// Map a Runner wire observation into a closed [`ExternalAgentSignal`] paired
/// with unified Operation replayability.
///
/// Stale-generation `AuthenticationRequired` failures are fenced instead of
/// reopening sign-in. Unknown adapter reasons and `ApiKeyRejected` failures
/// lacking a known `SecretOwnerScope` are returned as `Unclassified` without
/// guessing.
pub fn to_external_agent_signal(
	observation: &WireObservation,
	profile: AcpProfileKey,
	current_credential_generation: u64,
	secret_scope: Option<SecretOwnerScope>,
) -> SignalTranslation {
	let Some(code) = &observation.failure_code else {
		return SignalTranslation::None;
	};
	match code {
		AdapterFailureCode::AuthenticationRequired => {
			if let Some(observed_generation) = observation.credential_generation
				&& observed_generation < current_credential_generation
			{
				return SignalTranslation::StaleCredentialGeneration {
					profile,
					observed_generation,
					current_generation: current_credential_generation,
				};
			}
			let credential_generation = observation
				.credential_generation
				.unwrap_or(current_credential_generation);
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::SignInRequired {
					profile,
					credential_generation,
				},
				replayability: Some(replayability_for(
					ReplayableFailureKind::SignInRequired,
					observation.prompt_queued,
				)),
			}
		}
		AdapterFailureCode::ApiKeyRequired => SignalTranslation::Classified {
			signal: ExternalAgentSignal::ApiKeyRequired {
				profile,
				secret_name: CLAUDE_API_KEY_SECRET.into(),
				reason: observation.detail.clone(),
			},
			replayability: None,
		},
		AdapterFailureCode::ApiKeyRejected => match secret_scope {
			Some(owner_scope) => SignalTranslation::Classified {
				signal: ExternalAgentSignal::ApiKeyRejected {
					profile,
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					owner_scope,
					reason: observation.detail.clone(),
				},
				replayability: None,
			},
			None => SignalTranslation::Unclassified {
				code: code.as_str().to_owned(),
				prompt_queued: observation.prompt_queued,
				detail: observation.detail.clone(),
			},
		},
		AdapterFailureCode::AllowanceExhausted => SignalTranslation::Classified {
			signal: ExternalAgentSignal::AllowanceExhausted {
				profile,
				resets_at: observation.resets_at,
				reason: observation.detail.clone(),
			},
			replayability: Some(replayability_for(
				ReplayableFailureKind::AllowanceExhausted,
				observation.prompt_queued,
			)),
		},
		AdapterFailureCode::RateLimited => SignalTranslation::Classified {
			signal: ExternalAgentSignal::RateLimited {
				profile,
				retry_after: observation.retry_after,
				reason: observation.detail.clone(),
			},
			replayability: Some(replayability_for(
				ReplayableFailureKind::RateLimited,
				observation.prompt_queued,
			)),
		},
		AdapterFailureCode::Disconnected => SignalTranslation::Classified {
			signal: ExternalAgentSignal::UnknownDisconnect {
				profile,
				exchange_id: observation.exchange_id,
				session_id: observation.session_id.clone(),
				detail: observation.detail.clone(),
			},
			replayability: Some(replayability_for(
				ReplayableFailureKind::UnknownDisconnect,
				observation.prompt_queued,
			)),
		},
		AdapterFailureCode::CancelledBeforePrompt => SignalTranslation::CancelledBeforePrompt,
		AdapterFailureCode::Unknown(other) => SignalTranslation::Unclassified {
			code: other.clone(),
			prompt_queued: observation.prompt_queued,
			detail: observation.detail.clone(),
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::external_agent::{Harness, RECONCILIATION_CHOICES, SafeRetryReason};
	use serde_json::json;

	fn profile() -> AcpProfileKey {
		AcpProfileKey::new("acme-1", "alice", Harness::ClaudeCode).unwrap()
	}

	fn base_observation(failure_code: Option<AdapterFailureCode>) -> WireObservation {
		WireObservation {
			prompt_queued: false,
			failure_code,
			resets_at: None,
			retry_after: None,
			credential_generation: Some(2),
			exchange_id: Uuid::from_u128(7),
			session_id: Some("sess-1".into()),
			detail: "detail".into(),
			effective_profile_mode: Some(AcpProfileMode::EphemeralSnapshot),
		}
	}

	#[test]
	fn adapter_failure_code_preserves_known_and_unknown_tokens_losslessly() {
		for wire in [
			"authentication_required",
			"allowance_exhausted",
			"rate_limited",
			"api_key_required",
			"api_key_rejected",
			"disconnected",
			"cancelled_before_prompt",
			"vendor_maintenance",
		] {
			let parsed: AdapterFailureCode = serde_json::from_value(json!(wire)).unwrap();
			assert_eq!(parsed.as_str(), wire);
			assert_eq!(serde_json::to_value(&parsed).unwrap(), json!(wire));
		}
		assert_eq!(
			AdapterFailureCode::from_wire("vendor_maintenance"),
			AdapterFailureCode::Unknown("vendor_maintenance".into())
		);
	}

	#[test]
	fn stale_credential_generation_fences_authentication_required() {
		let obs = WireObservation {
			credential_generation: Some(1),
			..base_observation(Some(AdapterFailureCode::AuthenticationRequired))
		};
		assert_eq!(
			to_external_agent_signal(&obs, profile(), 2, None),
			SignalTranslation::StaleCredentialGeneration {
				profile: profile(),
				observed_generation: 1,
				current_generation: 2,
			}
		);

		let current = base_observation(Some(AdapterFailureCode::AuthenticationRequired));
		assert_eq!(
			to_external_agent_signal(&current, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::SignInRequired {
					profile: profile(),
					credential_generation: 2,
				},
				replayability: Some(OperationReplayability::SafeToAutoRetry {
					reason: SafeRetryReason::PrePromptFailure,
				}),
			}
		);
	}

	#[test]
	fn maps_all_structured_failures_and_pairs_replayability() {
		let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
		let retry_at = WireObservation::retry_after_from_secs(now, 30).unwrap();
		assert_eq!(retry_at.timestamp(), 1_800_000_030);
		assert!(WireObservation::retry_after_from_secs(now, u64::MAX).is_none());

		let rate = WireObservation {
			prompt_queued: true,
			retry_after: Some(retry_at),
			..base_observation(Some(AdapterFailureCode::RateLimited))
		};
		assert_eq!(
			to_external_agent_signal(&rate, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::RateLimited {
					profile: profile(),
					retry_after: Some(retry_at),
					reason: "detail".into(),
				},
				replayability: Some(OperationReplayability::RequiresHumanReconciliation {
					failure: ReplayableFailureKind::RateLimited,
					choices: RECONCILIATION_CHOICES,
				}),
			}
		);

		let allowance = WireObservation {
			resets_at: Some(now),
			..base_observation(Some(AdapterFailureCode::AllowanceExhausted))
		};
		assert_eq!(
			to_external_agent_signal(&allowance, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::AllowanceExhausted {
					profile: profile(),
					resets_at: Some(now),
					reason: "detail".into(),
				},
				replayability: Some(OperationReplayability::SafeToAutoRetry {
					reason: SafeRetryReason::PrePromptFailure,
				}),
			}
		);

		let disconnected = WireObservation {
			prompt_queued: true,
			..base_observation(Some(AdapterFailureCode::Disconnected))
		};
		assert_eq!(
			to_external_agent_signal(&disconnected, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::UnknownDisconnect {
					profile: profile(),
					exchange_id: Uuid::from_u128(7),
					session_id: Some("sess-1".into()),
					detail: "detail".into(),
				},
				replayability: Some(OperationReplayability::RequiresHumanReconciliation {
					failure: ReplayableFailureKind::UnknownDisconnect,
					choices: RECONCILIATION_CHOICES,
				}),
			}
		);

		let api_req = base_observation(Some(AdapterFailureCode::ApiKeyRequired));
		assert_eq!(
			to_external_agent_signal(&api_req, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::ApiKeyRequired {
					profile: profile(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					reason: "detail".into(),
				},
				replayability: None,
			}
		);

		let api_rej = base_observation(Some(AdapterFailureCode::ApiKeyRejected));
		assert_eq!(
			to_external_agent_signal(&api_rej, profile(), 2, Some(SecretOwnerScope::Personal)),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::ApiKeyRejected {
					profile: profile(),
					secret_name: CLAUDE_API_KEY_SECRET.into(),
					owner_scope: SecretOwnerScope::Personal,
					reason: "detail".into(),
				},
				replayability: None,
			}
		);
		assert_eq!(
			to_external_agent_signal(&api_rej, profile(), 2, None),
			SignalTranslation::Unclassified {
				code: "api_key_rejected".into(),
				prompt_queued: false,
				detail: "detail".into(),
			}
		);

		let cancelled = base_observation(Some(AdapterFailureCode::CancelledBeforePrompt));
		assert_eq!(
			to_external_agent_signal(&cancelled, profile(), 2, None),
			SignalTranslation::CancelledBeforePrompt
		);

		let unknown = base_observation(Some(AdapterFailureCode::Unknown("vendor_quirk".into())));
		assert_eq!(
			to_external_agent_signal(&unknown, profile(), 2, None),
			SignalTranslation::Unclassified {
				code: "vendor_quirk".into(),
				prompt_queued: false,
				detail: "detail".into(),
			}
		);

		assert_eq!(
			to_external_agent_signal(&base_observation(None), profile(), 2, None),
			SignalTranslation::None
		);
	}

	#[test]
	fn runner_capabilities_default_to_legacy_serialized_and_negotiate_ephemeral() {
		let legacy =
			RunnerCapabilities::from_health(&json!({"protocol": "aidash-external-agent-jobs/1"}));
		assert_eq!(legacy, RunnerCapabilities::default());
		assert!(!legacy.supports_ephemeral_snapshot(false));
		assert!(!legacy.supports_ephemeral_snapshot(true));
		assert_eq!(RunnerCapabilities::from_value(&Value::Null), None);

		let gateway_only = RunnerCapabilities::from_health(&json!({
			"capabilities": {
				"profile_modes": ["master_serialized"],
				"snapshot_strategy": "serialized",
				"structured_failures": true,
				"credential_generation": true,
				"gateway_ephemeral_profile": true,
			}
		}));
		assert_eq!(
			gateway_only.preferred_profile_mode("prompt", true),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			gateway_only.preferred_profile_mode("prompt", false),
			AcpProfileMode::MasterSerialized
		);
		assert_eq!(
			gateway_only.preferred_profile_mode("authenticate", true),
			AcpProfileMode::MasterSerialized
		);

		let full = RunnerCapabilities::from_health(&json!({
			"capabilities": {
				"profile_modes": ["ephemeral_snapshot", "master_serialized"],
				"snapshot_strategy": "csi_clone",
				"structured_failures": true,
				"credential_generation": true,
				"gateway_ephemeral_profile": true,
			}
		}));
		assert_eq!(
			full.preferred_profile_mode("prompt", false),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			full.preferred_profile_mode("recover_history", false),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			full.preferred_profile_mode("authenticate", false),
			AcpProfileMode::MasterSerialized
		);
	}
}
