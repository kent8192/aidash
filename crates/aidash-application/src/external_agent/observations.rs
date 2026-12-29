//! Boundary-typed Runner wire observations and capability negotiation (ADR 0236, ADR 0252).

use aidash_domain::external_agent::{
	AcpProfileKey, AcpProfileMode, CLAUDE_API_KEY_SECRET, DispatchProof, ExternalAgentSignal,
	OperationReplayability, SecretOwnerScope,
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
	"external_storage".into()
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
	#[serde(default)]
	pub direct_control: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub snapshot_harnesses: Vec<String>,
}

impl Default for RunnerCapabilities {
	fn default() -> Self {
		Self {
			profile_modes: default_profile_modes(),
			snapshot_strategy: "serialized".into(),
			structured_failures: false,
			credential_generation: false,
			gateway_ephemeral_profile: false,
			direct_control: false,
			snapshot_harnesses: Vec::new(),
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

	/// Select the `profile_mode` to send for an ACP job request.
	///
	/// Under ADR 0279, ACP sessions live in external `BlobStore` archives
	/// separate from `/profile`, so when `direct_control` is active (or
	/// `snapshot_strategy == "external_storage"`), follow-up prompt turns can
	/// also run in `EphemeralSnapshot` mode. Legacy Runners keep follow-up
	/// turns serialized on the master profile.
	pub fn preferred_profile_mode(&self, request: &Value, gateway: bool) -> AcpProfileMode {
		let is_prompt = request["operation"] == "prompt";
		let external_sessions = self.direct_control || self.snapshot_strategy == "external_storage";
		let eligible = is_prompt && (request["session"].is_null() || external_sessions);
		if eligible && self.supports_ephemeral_snapshot(gateway) {
			AcpProfileMode::EphemeralSnapshot
		} else {
			AcpProfileMode::MasterSerialized
		}
	}

	/// Resolve the harness-specific effective `profile_mode` matching the
	/// Runner's `Settings::effective_mode` so direct-control checkout leases
	/// and `/profile` write-back match the mode the Runner actually executes.
	pub fn effective_profile_mode(
		&self,
		request: &Value,
		gateway: bool,
		harness: &str,
	) -> AcpProfileMode {
		if request["operation"] == "authenticate" {
			return AcpProfileMode::MasterSerialized;
		}
		if gateway {
			return AcpProfileMode::EphemeralSnapshot;
		}
		if self.snapshot_strategy == "serialized" {
			return AcpProfileMode::MasterSerialized;
		}
		if self.preferred_profile_mode(request, false) == AcpProfileMode::EphemeralSnapshot
			&& self.snapshot_harnesses.iter().any(|h| h == harness)
		{
			return AcpProfileMode::EphemeralSnapshot;
		}
		AcpProfileMode::MasterSerialized
	}
}

/// Physical execution facts extracted from a Runner observation / `Reply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireObservation {
	pub dispatch: DispatchProof,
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

/// Outcome of mapping a [`WireObservation`] into Domain signals.
///
/// Every failure states whether the prompt may have left the host: a signal
/// carries its own proof, and the other variants name it here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalTranslation {
	None,
	/// The profile signed in again after this turn started, so no new sign-in
	/// is needed. The turn may run again only when `replayability` is safe.
	StaleCredentialGeneration {
		signal: ExternalAgentSignal,
		current_generation: u64,
		replayability: OperationReplayability,
	},
	/// Cancelled, and proven never to have reached the adapter.
	CancelledBeforePrompt,
	Classified {
		signal: ExternalAgentSignal,
	},
	Unclassified {
		code: String,
		dispatch: DispatchProof,
		detail: String,
	},
}

/// Map a Runner wire observation into a closed [`ExternalAgentSignal`].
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
	let dispatch = observation.dispatch;
	let reason = observation.detail.clone();
	let unclassified = || SignalTranslation::Unclassified {
		code: code.as_str().to_owned(),
		dispatch,
		detail: observation.detail.clone(),
	};
	let signal = match code {
		AdapterFailureCode::AuthenticationRequired => {
			let credential_generation = observation
				.credential_generation
				.unwrap_or(current_credential_generation);
			let signal = ExternalAgentSignal::SignInRequired {
				profile,
				credential_generation,
				dispatch,
			};
			if credential_generation < current_credential_generation {
				return SignalTranslation::StaleCredentialGeneration {
					replayability: signal.replayability(),
					signal,
					current_generation: current_credential_generation,
				};
			}
			signal
		}
		AdapterFailureCode::ApiKeyRequired => ExternalAgentSignal::ApiKeyRequired {
			profile,
			secret_name: CLAUDE_API_KEY_SECRET.into(),
			reason,
			dispatch,
		},
		AdapterFailureCode::ApiKeyRejected => match secret_scope {
			Some(owner_scope) => ExternalAgentSignal::ApiKeyRejected {
				profile,
				secret_name: CLAUDE_API_KEY_SECRET.into(),
				owner_scope,
				reason,
				dispatch,
			},
			None => return unclassified(),
		},
		AdapterFailureCode::AllowanceExhausted => ExternalAgentSignal::AllowanceExhausted {
			profile,
			resets_at: observation.resets_at,
			reason,
			dispatch,
		},
		AdapterFailureCode::RateLimited => ExternalAgentSignal::RateLimited {
			profile,
			retry_after: observation.retry_after,
			reason,
			dispatch,
		},
		AdapterFailureCode::Disconnected => ExternalAgentSignal::UnknownDisconnect {
			profile,
			exchange_id: observation.exchange_id,
			session_id: observation.session_id.clone(),
			detail: reason,
			dispatch,
		},
		AdapterFailureCode::CancelledBeforePrompt if dispatch == DispatchProof::ProvenUnqueued => {
			return SignalTranslation::CancelledBeforePrompt;
		}
		AdapterFailureCode::CancelledBeforePrompt | AdapterFailureCode::Unknown(_) => {
			return unclassified();
		}
	};
	SignalTranslation::Classified { signal }
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::external_agent::{Harness, ProfileHoldKind, SignalRecovery};
	use serde_json::json;

	fn profile() -> AcpProfileKey {
		AcpProfileKey::new("acme-1", "alice", Harness::ClaudeCode).unwrap()
	}

	fn base_observation(failure_code: Option<AdapterFailureCode>) -> WireObservation {
		WireObservation {
			dispatch: DispatchProof::ProvenUnqueued,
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
		for (dispatch, safe) in [
			(DispatchProof::ProvenUnqueued, true),
			(DispatchProof::Queued, false),
			(DispatchProof::Unknown, false),
		] {
			let obs = WireObservation {
				dispatch,
				..obs.clone()
			};
			let SignalTranslation::StaleCredentialGeneration {
				signal,
				current_generation: 2,
				replayability,
			} = to_external_agent_signal(&obs, profile(), 2, None)
			else {
				panic!("an older generation must be fenced");
			};
			assert_eq!(replayability.is_safe(), safe, "{dispatch:?}");
			assert_eq!(signal.dispatch(), dispatch);
		}

		let current = base_observation(Some(AdapterFailureCode::AuthenticationRequired));
		assert_eq!(
			to_external_agent_signal(&current, profile(), 2, None),
			SignalTranslation::Classified {
				signal: ExternalAgentSignal::SignInRequired {
					profile: profile(),
					credential_generation: 2,
					dispatch: DispatchProof::ProvenUnqueued,
				},
			}
		);
	}

	#[test]
	fn every_structured_failure_keeps_its_dispatch_proof() {
		let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
		let retry_at = WireObservation::retry_after_from_secs(now, 30).unwrap();
		assert_eq!(retry_at.timestamp(), 1_800_000_030);
		assert!(WireObservation::retry_after_from_secs(now, u64::MAX).is_none());

		for dispatch in [
			DispatchProof::ProvenUnqueued,
			DispatchProof::Queued,
			DispatchProof::Unknown,
		] {
			for (code, signal, unsent) in [
				(
					AdapterFailureCode::AuthenticationRequired,
					ExternalAgentSignal::SignInRequired {
						profile: profile(),
						credential_generation: 2,
						dispatch,
					},
					SignalRecovery::Hold(ProfileHoldKind::SignIn),
				),
				(
					AdapterFailureCode::ApiKeyRequired,
					ExternalAgentSignal::ApiKeyRequired {
						profile: profile(),
						secret_name: CLAUDE_API_KEY_SECRET.into(),
						reason: "detail".into(),
						dispatch,
					},
					SignalRecovery::Hold(ProfileHoldKind::ApiKey),
				),
				(
					AdapterFailureCode::ApiKeyRejected,
					ExternalAgentSignal::ApiKeyRejected {
						profile: profile(),
						secret_name: CLAUDE_API_KEY_SECRET.into(),
						owner_scope: SecretOwnerScope::Personal,
						reason: "detail".into(),
						dispatch,
					},
					SignalRecovery::Fail,
				),
				(
					AdapterFailureCode::AllowanceExhausted,
					ExternalAgentSignal::AllowanceExhausted {
						profile: profile(),
						resets_at: Some(now),
						reason: "detail".into(),
						dispatch,
					},
					SignalRecovery::Hold(ProfileHoldKind::AllowanceOutage),
				),
				(
					AdapterFailureCode::RateLimited,
					ExternalAgentSignal::RateLimited {
						profile: profile(),
						retry_after: Some(retry_at),
						reason: "detail".into(),
						dispatch,
					},
					SignalRecovery::Retry,
				),
				(
					AdapterFailureCode::Disconnected,
					ExternalAgentSignal::UnknownDisconnect {
						profile: profile(),
						exchange_id: Uuid::from_u128(7),
						session_id: Some("sess-1".into()),
						detail: "detail".into(),
						dispatch,
					},
					SignalRecovery::Retry,
				),
			] {
				let observation = WireObservation {
					dispatch,
					resets_at: Some(now),
					retry_after: Some(retry_at),
					..base_observation(Some(code))
				};
				let expected = if dispatch == DispatchProof::ProvenUnqueued {
					unsent
				} else {
					SignalRecovery::Reconcile
				};
				assert_eq!(signal.recovery(), expected);
				assert_eq!(
					to_external_agent_signal(
						&observation,
						profile(),
						2,
						Some(SecretOwnerScope::Personal)
					),
					SignalTranslation::Classified { signal }
				);
			}
		}
	}

	#[test]
	fn failures_without_a_signal_still_name_their_dispatch_proof() {
		let cancelled = base_observation(Some(AdapterFailureCode::CancelledBeforePrompt));
		assert_eq!(
			to_external_agent_signal(&cancelled, profile(), 2, None),
			SignalTranslation::CancelledBeforePrompt
		);
		for dispatch in [DispatchProof::Queued, DispatchProof::Unknown] {
			for code in [
				"cancelled_before_prompt",
				"api_key_rejected",
				"vendor_quirk",
			] {
				let observation = WireObservation {
					dispatch,
					..base_observation(Some(AdapterFailureCode::from_wire(code)))
				};
				assert_eq!(
					to_external_agent_signal(&observation, profile(), 2, None),
					SignalTranslation::Unclassified {
						code: code.into(),
						dispatch,
						detail: "detail".into(),
					}
				);
			}
		}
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
			gateway_only.preferred_profile_mode(&json!({"operation": "prompt"}), true),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			gateway_only.preferred_profile_mode(&json!({"operation": "prompt"}), false),
			AcpProfileMode::MasterSerialized
		);
		assert_eq!(
			gateway_only.preferred_profile_mode(&json!({"operation": "authenticate"}), true),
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
			full.preferred_profile_mode(&json!({"operation": "prompt", "session": null}), false),
			AcpProfileMode::EphemeralSnapshot
		);
		// These need the master profile even when the Runner offers snapshots.
		for request in [
			json!({"operation": "prompt", "session": "s-1"}),
			json!({"operation": "recover_history", "session": "s-1"}),
			json!({"operation": "authenticate"}),
		] {
			for gateway in [false, true] {
				assert_eq!(
					full.preferred_profile_mode(&request, gateway),
					AcpProfileMode::MasterSerialized,
					"{request}"
				);
			}
		}

		// Under ADR 0279, direct control + external_storage separates /session
		// from /profile in BlobStore, so follow-up prompt turns also run in
		// EphemeralSnapshot mode for gateway and verified snapshot harnesses.
		let external = RunnerCapabilities::from_health(&json!({
			"capabilities": {
				"profile_modes": ["ephemeral_snapshot", "master_serialized"],
				"snapshot_strategy": "external_storage",
				"structured_failures": true,
				"credential_generation": true,
				"gateway_ephemeral_profile": true,
				"direct_control": true,
			}
		}));
		assert_eq!(
			external
				.preferred_profile_mode(&json!({"operation": "prompt", "session": "s-1"}), false),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			external
				.preferred_profile_mode(&json!({"operation": "prompt", "session": "s-1"}), true),
			AcpProfileMode::EphemeralSnapshot
		);
		assert_eq!(
			external.preferred_profile_mode(&json!({"operation": "authenticate"}), false),
			AcpProfileMode::MasterSerialized
		);
	}
}
