//! Script tool requests and receipts (#1657, ADR 0249). An example test runs in
//! an isolated Pod without a network ([`ScriptTest`], [`TEST_PATH`]). A call runs
//! in the Run's own Task Pod ([`ScriptRun`], [`RUN_PATH`]).
//!
//! Both routes take the same body again for the same `operation_id`: the first
//! request starts the script, and a repeat answers with its current
//! [`ScriptReceipt`]. The Runner answers within [`ANSWER_SECONDS`] whether or not
//! the script has ended, and refuses an `operation_id` seen with another body.
use crate::EgressCredential;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use uuid::Uuid;

/// Isolated, network-disabled example tests.
pub const TEST_PATH: &str = "/v2/script-tests";
/// Script tool commands in a Task Pod, sent as `/v3/tasks/{task}/scripts/run`.
pub const RUN_PATH: &str = "/v2/scripts/run";
/// Ends a script and confirms that no process of it is left.
pub const STOP_PATH: &str = "/v2/scripts/stop";
/// The longest the Runner holds one request before it answers `running`.
pub const ANSWER_SECONDS: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptTestProfile {
	ScriptExample,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptRunProfile {
	ScriptTool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptRunLanguage {
	Python,
	Shell,
	#[serde(rename = "typescript")]
	TypeScript,
}

/// One verified dependency file. The Runner checks `digest` again before it
/// extracts the file into the script's `deps_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptArtifact {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	pub filename: String,
	pub size: u64,
	/// Lowercase hexadecimal SHA-256 of the decoded bytes.
	pub digest: String,
	/// Standard base64.
	pub data: String,
}

/// What is executed. The Runner extracts `artifacts` and passes the directory to
/// `runner/script_exec.py` as `deps_dir`; the other names are that script's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptProgram {
	pub language: ScriptRunLanguage,
	pub source: String,
	/// The version's Declared Effects. Empty means a pure script: no network.
	pub effects: Vec<String>,
	pub bundled_app: bool,
	/// The image the version names. Absent means the Runner's default image.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image: Option<String>,
	pub artifacts: Vec<ScriptArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptTest {
	pub profile: ScriptTestProfile,
	pub operation_id: Uuid,
	pub usage_tenant: String,
	pub program: ScriptProgram,
	pub input: Value,
	/// Answers of mocked model calls, by model reference, used in order.
	pub mock_models: BTreeMap<String, Vec<Value>>,
	pub seconds: NonZeroU32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptRun {
	pub profile: ScriptRunProfile,
	/// The invocation's ID, so a repeated request never starts a second script.
	pub operation_id: Uuid,
	pub scratch_space_id: Uuid,
	pub run_id: Uuid,
	pub node: String,
	pub program: ScriptProgram,
	pub input: Value,
	/// The command's own credential. The Runner gives it to this script's
	/// processes only and never journals or logs it. It is not part of the body
	/// comparison for a repeated `operation_id`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proxy_credential: Option<EgressCredential>,
	/// The script sees empty folders of its own instead of the files that the
	/// Scratch Space shares with other Tasks, because it may hold data that
	/// their readers may not see.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub private_files: bool,
	pub seconds: NonZeroU32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptStop {
	pub operation_id: Uuid,
	pub scratch_space_id: Uuid,
	pub run_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptStatus {
	Running,
	Completed,
	Failed,
	TimedOut,
	Cancelled,
}

/// Keeps a `null` answer apart from a missing one.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
	Value::deserialize(deserializer).map(Some)
}

/// What the Runner observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptReceipt {
	pub operation_id: Uuid,
	pub status: ScriptStatus,
	/// The script exited with 0 and printed one JSON value.
	pub ok: bool,
	/// That value, present only when `ok`. JSON `null` is a value of its own.
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub output: Option<Value>,
	/// Why the script failed, present only when it ended and is not `ok`.
	#[serde(default)]
	pub error: Option<String>,
	/// The digest of the image the script ran in, as the container runtime
	/// reports it (`sha256:<64 hex>`). Required once the script has ended.
	#[serde(default)]
	pub image_digest: Option<String>,
	/// No process of this script is left.
	pub termination_confirmed: bool,
}

impl ScriptReceipt {
	/// Whether this answers `operation` and says one consistent thing.
	pub fn check(&self, operation: Uuid) -> Result<(), &'static str> {
		if self.operation_id != operation {
			return Err("the receipt names another operation");
		}
		if self.status == ScriptStatus::Running {
			return if self.ok || self.output.is_some() {
				Err("a running script has no result")
			} else {
				Ok(())
			};
		}
		if !self.termination_confirmed {
			return Err("the script's end is not confirmed");
		}
		if !self.image_digest.as_deref().is_some_and(is_image_digest) {
			return Err("the receipt names no image digest");
		}
		if self.ok != (self.status == ScriptStatus::Completed)
			|| self.ok != self.output.is_some()
			|| self.ok == self.error.is_some()
		{
			return Err("the receipt's result contradicts its status");
		}
		Ok(())
	}
}

/// Whether `value` is `sha256:` and 64 lowercase hexadecimal digits.
pub fn is_image_digest(value: &str) -> bool {
	value.strip_prefix("sha256:").is_some_and(|hex| {
		hex.len() == 64
			&& hex
				.bytes()
				.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{from_value, json, to_value};

	fn receipt() -> ScriptReceipt {
		ScriptReceipt {
			operation_id: Uuid::nil(),
			status: ScriptStatus::Completed,
			ok: true,
			output: Some(json!({"total": 1})),
			error: None,
			image_digest: Some(format!("sha256:{}", "a".repeat(64))),
			termination_confirmed: true,
		}
	}

	#[test]
	fn a_receipt_is_accepted_only_when_it_is_whole() {
		assert!(receipt().check(Uuid::nil()).is_ok());
		assert!(receipt().check(Uuid::max()).is_err());
		for broken in [
			ScriptReceipt {
				image_digest: None,
				..receipt()
			},
			ScriptReceipt {
				image_digest: Some("pending".into()),
				..receipt()
			},
			ScriptReceipt {
				termination_confirmed: false,
				..receipt()
			},
			ScriptReceipt {
				output: None,
				..receipt()
			},
			ScriptReceipt {
				status: ScriptStatus::Failed,
				..receipt()
			},
			ScriptReceipt {
				status: ScriptStatus::Running,
				..receipt()
			},
		] {
			assert!(broken.check(Uuid::nil()).is_err(), "{broken:?}");
		}
	}

	#[test]
	fn a_null_answer_is_not_a_missing_one() {
		let null = ScriptReceipt {
			output: Some(Value::Null),
			..receipt()
		};
		let value = to_value(&null).unwrap();
		assert_eq!(from_value::<ScriptReceipt>(value.clone()).unwrap(), null);
		let mut missing = value;
		missing.as_object_mut().unwrap().remove("output");
		let missing: ScriptReceipt = from_value(missing).unwrap();
		assert!(missing.check(Uuid::nil()).is_err());
	}

	#[test]
	fn a_run_request_keeps_its_names_and_hides_its_credential() {
		let body = json!({
			"profile": "script_tool", "operation_id": Uuid::nil(), "scratch_space_id": Uuid::nil(),
			"run_id": Uuid::nil(), "node": "calm-river-abcd1234",
			"program": {"language": "typescript", "source": "x", "effects": ["records:read"],
				"bundled_app": false, "artifacts": []},
			"input": {}, "proxy_credential": "secret", "seconds": 600,
		});
		let run: ScriptRun = from_value(body.clone()).unwrap();
		assert!(!format!("{run:?}").contains("secret"));
		assert_eq!(to_value(run).unwrap(), body);
		let mut other = body;
		other["declared_effects"] = json!([]);
		assert!(from_value::<ScriptRun>(other).is_err());
	}
}
