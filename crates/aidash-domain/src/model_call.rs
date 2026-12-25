//! Ownership and prompt-free evidence for model requests outside Run steps.
use crate::provider::{ModelRequest, usage::ReportedUsage};
use crate::registry::EntityRef;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ModelCallPurpose")]
pub enum Purpose {
	CompactionSummary,
	GoalJudge,
	ReopenJudge,
	MemoryRole,
	WorkbenchTest,
	McpSampling,
	ScriptTool,
}

impl Purpose {
	pub const ALL: [Self; 5] = [
		Self::CompactionSummary,
		Self::MemoryRole,
		Self::WorkbenchTest,
		Self::McpSampling,
		Self::ScriptTool,
	];

	pub const fn as_str(self) -> &'static str {
		match self {
			Self::GoalJudge => "goal_judge",
			Self::ReopenJudge => "reopen_judge",
			Self::CompactionSummary => "compaction_summary",
			Self::MemoryRole => "memory_role",
			Self::WorkbenchTest => "workbench_test",
			Self::McpSampling => "mcp_sampling",
			Self::ScriptTool => "script_tool",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "ModelCallOwner")]
pub enum Owner {
	Stint {
		/// The Stint that first dispatched the logical Model Call.
		stint_id: Uuid,
		run_id: Uuid,
	},
	Node {
		tenant: String,
		node: String,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ModelCallOutcome")]
pub enum Outcome {
	Accepted,
	Failed,
	Refused,
}

impl Outcome {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Accepted => "accepted",
			Self::Failed => "failed",
			Self::Refused => "refused",
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelCall {
	pub id: Uuid,
	pub purpose: Purpose,
	pub owner: Owner,
	pub model: EntityRef,
	/// Digest of the first request for this logical call, retained across retries.
	pub request_digest: String,
	pub outcome: Option<Outcome>,
	pub usage: Option<ReportedUsage>,
	pub started_at: DateTime<Utc>,
	pub ended_at: Option<DateTime<Utc>>,
}

/// Evidence ready to attach to an attempt, before any provider I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatch {
	pub purpose: Purpose,
	pub request_digest: String,
	pub retry_key: Option<String>,
}

impl Dispatch {
	pub fn new(purpose: Purpose, request: &ModelRequest) -> crate::Result<Self> {
		let mut writer = crate::digest::Sha256Writer::new();
		let mut obj = crate::digest::CanonicalObject::begin(&mut writer)?;
		obj.field_with("body", |w| {
			let has_handles = request
				.content_parts
				.iter()
				.any(|p| matches!(p, crate::provider::ContentPart::Handle(_)));
			if has_handles {
				// Avoid loading raw media bytes for auxiliary call digests:
				// stream the framed request body plus ordered handle digests.
				let mut inner = crate::digest::CanonicalObject::begin(w)?;
				inner.field_with("frame", |w| {
					let body = request.model_input_body()?;
					crate::digest::write_canonical_value(w, &body)
				})?;
				inner.field_with("media_digests", |w| {
					use std::io::Write as _;
					w.write_all(b"[")
						.map_err(|e| crate::Error::Invalid(e.to_string()))?;
					for (i, part) in request.content_parts.iter().enumerate() {
						if i > 0 {
							w.write_all(b",")
								.map_err(|e| crate::Error::Invalid(e.to_string()))?;
						}
						if let crate::provider::ContentPart::Handle(handle) = part {
							crate::digest::write_json_str(w, &handle.sha256)?;
						} else {
							w.write_all(b"null")
								.map_err(|e| crate::Error::Invalid(e.to_string()))?;
						}
					}
					w.write_all(b"]")
						.map_err(|e| crate::Error::Invalid(e.to_string()))
				})?;
				inner.finish()
			} else {
				let body = request.model_input_body()?;
				crate::digest::write_canonical_value(w, &body)
			}
		})?;
		obj.field_json("input_format", &request.input_format)?;
		obj.field_with("max_output_tokens", |w| {
			use std::io::Write as _;
			match request.max_output_tokens {
				Some(cap) => serde_json::to_writer(&mut *w, &cap)
					.map_err(|e| crate::Error::Invalid(e.to_string())),
				None => w
					.write_all(b"null")
					.map_err(|e| crate::Error::Invalid(e.to_string())),
			}
		})?;
		obj.finish()?;
		Ok(Self {
			purpose,
			request_digest: writer.finish_prefixed(),
			retry_key: None,
		})
	}

	/// Identify an individual journaled request across worker leases.
	pub fn with_retry_key(mut self, key: &str) -> Self {
		self.retry_key = Some(crate::digest::json_str_digest(key));
		self
	}
}

/// One awake stretch and its auxiliary requests in execution inspection.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Stint {
	pub id: Uuid,
	pub node: String,
	pub agent_id: String,
	pub agent_version: String,
	pub started_at: DateTime<Utc>,
	pub ended_at: Option<DateTime<Utc>>,
	pub end_reason: Option<String>,
	pub model_calls: Vec<ModelCall>,
}

/// Counts and reported consumption for one purpose outside a Run.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ModelCallUsageByPurpose")]
pub struct UsageByPurpose {
	pub purpose: Purpose,
	pub calls: i64,
	pub input_tokens: Option<i64>,
	pub output_tokens: Option<i64>,
	pub cost_nanocredits: Option<i64>,
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::provider::{ContentPart, ModelContext};
	use serde_json::json;

	#[test]
	fn a_call_has_one_owner_on_the_wire() {
		let id = Uuid::new_v4();
		let owner = Owner::Stint {
			stint_id: id,
			run_id: id,
		};
		let mut encoded = serde_json::to_value(&owner).unwrap();
		assert_eq!(
			serde_json::from_value::<Owner>(encoded.clone()).unwrap(),
			owner
		);
		encoded["tenant"] = json!("acme");
		encoded["node"] = json!("acme");
		assert!(serde_json::from_value::<Owner>(encoded).is_err());
	}

	#[test]
	fn digest_uses_canonical_native_input_and_changes_with_media() {
		let request = ModelRequest {
			instructions: "Summarize".into(),
			context: ModelContext::native_data(&serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap()),
			max_output_tokens: Some(8),
			..Default::default()
		};
		let dispatch = Dispatch::new(Purpose::CompactionSummary, &request).unwrap();
		assert_eq!(
			dispatch.request_digest,
			"sha256:409c7bd4875c317fd0beb26d1b91b9f439e165968c994c4f0c39c0e030353407"
		);
		let mut request = request;
		request.content_parts = vec![ContentPart::Text("attachment".into())];
		let digest = Dispatch::new(Purpose::CompactionSummary, &request).unwrap();
		assert_ne!(digest.request_digest, dispatch.request_digest);
	}

	#[test]
	fn script_tool_purpose_is_listed_and_serializes_as_snake_case() {
		assert_eq!(Purpose::ScriptTool.as_str(), "script_tool");
		assert_eq!(
			serde_json::to_value(Purpose::ScriptTool).unwrap(),
			json!("script_tool")
		);
		assert_eq!(
			serde_json::from_value::<Purpose>(json!("script_tool")).unwrap(),
			Purpose::ScriptTool
		);
		assert!(Purpose::ALL.contains(&Purpose::ScriptTool));
	}
}
