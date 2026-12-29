//! Projection Versions: the immutable rule that renders a Run's Context
//! Projection into model request bytes (ADR 0015).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod native;
pub mod rollout;
pub mod tool_results;

#[derive(
	Debug,
	Clone,
	Copy,
	Default,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(rename_all = "snake_case")]
/// The rendering used for Run steps and recorded on Usage Records.
pub enum ProjectionVersion {
	/// Version 3: model-native assistant and tool messages, with Model Turns
	/// recorded in the Context Journal (#178).
	#[default]
	Native,
	/// Native revision 4 is assigned at Run admission. Agent definitions
	/// continue to select the Native family with the same "native" spelling.
	NativeV4,
	/// ADR 0203. Rollout choices are recorded with the Run at admission.
	NativeV5,
}

impl ProjectionVersion {
	/// The version number recorded on Usage Records (ADR 0015 numbering).
	pub fn number(self) -> u8 {
		match self {
			Self::Native => 3,
			Self::NativeV4 => 4,
			Self::NativeV5 => 5,
		}
	}

	pub fn is_original_native(&self) -> bool {
		*self == Self::Native
	}
}

impl std::fmt::Display for ProjectionVersion {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Native => "native",
			Self::NativeV4 => "native_v4",
			Self::NativeV5 => "native_v5",
		})
	}
}

/// Agent definitions select a family. Admission alone selects its revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionFamily {
	Native,
}

impl ProjectionFamily {
	/// What a definition that names no Projection family means.
	pub const fn from_omitted() -> Self {
		Self::Native
	}
	pub const fn latest() -> Self {
		Self::Native
	}
}

/// A definition can still carry a retired pin in its immutable JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProjectionPin {
	Active(ProjectionFamily),
	Retired(RetiredProjection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetiredProjection {
	Legacy,
	Ordered,
}

impl std::fmt::Display for RetiredProjection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Legacy => "legacy",
			Self::Ordered => "ordered",
		})
	}
}

/// What an Agent definition says about prompt caching. Omitted means enabled:
/// the Run follows its effective model (ADR 0115). There is no `Default`, so an
/// omission is always read through
/// [`crate::model::ModelConfig::resolve_prompt_cache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptCache {
	/// Aidash places no cache breakpoints. The Workspace Cache Salt, the
	/// Sticky-routing id and the provider's own automatic caching stay.
	Off,
	/// Reads the same as omitting the field. Only stored definitions carry it;
	/// new registrations are refused.
	Explicit,
}

/// Explicit prompt-cache TTL preference on an Agent definition (ADR 0267).
/// Omitted means `auto`, which selects `1h` for Run roles with cross-Run
/// waits on routes that support it, and `5m` elsewhere.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum PromptCacheTtl {
	#[default]
	#[serde(rename = "auto")]
	Auto,
	#[serde(rename = "5m")]
	FiveMinutes,
	#[serde(rename = "1h")]
	OneHour,
}

/// The Cache Scope of one request: the Workspace whose keyed salt starts
/// `system`, and the Cache Salt Key version that derives it. The salt itself
/// is computed only by the transport adapter and never enters the request
/// metadata, compaction state or diagnostics (ADR 0016).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheScope {
	pub workspace_id: crate::ids::WorkspaceId,
	pub key_version: u32,
}

/// Starts every sticky-routing id, followed by 32 lowercase hex digits (ADR 0115).
pub const SESSION_ID_PREFIX: &str = "aidash-session-";

/// Upper bound, in estimate units, for the salt line the adapter prepends:
/// `aidash-cache-scope:v{u32}:{32 hex}\n` with JSON escaping (67 bytes at most).
pub const CACHE_SALT_LINE_RESERVE: usize = 80;

/// The first line of `system` for a salted request. `digest_hex` is the
/// truncated HMAC computed by the adapter.
pub fn cache_salt_line(key_version: u32, digest_hex: &str) -> String {
	format!("aidash-cache-scope:v{key_version}:{digest_hex}\n")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn salt_line_fits_its_estimate_reserve() {
		let line = cache_salt_line(u32::MAX, &"f".repeat(32));
		let encoded = serde_json::to_string(&line).unwrap();
		assert!(
			encoded.len() <= CACHE_SALT_LINE_RESERVE,
			"{}",
			encoded.len()
		);
	}

	#[test]
	fn versions_use_stable_names() {
		assert_eq!(
			serde_json::to_string(&ProjectionVersion::Native).unwrap(),
			"\"native\""
		);
		assert!(serde_json::from_str::<ProjectionVersion>("2").is_err());
		assert_eq!(
			serde_json::from_str::<ProjectionPin>(r#""native""#).unwrap(),
			ProjectionPin::Active(ProjectionFamily::Native)
		);
		assert!(serde_json::from_str::<ProjectionPin>(r#""native_v4""#).is_err());
	}
}
