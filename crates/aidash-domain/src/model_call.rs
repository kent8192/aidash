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
	Dreaming,
	PluginTest,
	McpSampling,
	ScriptTool,
}

impl Purpose {
	pub const ALL: [Self; 6] = [
		Self::GoalJudge,
		Self::CompactionSummary,
		Self::Dreaming,
		Self::PluginTest,
		Self::McpSampling,
		Self::ScriptTool,
	];

	pub const fn as_str(self) -> &'static str {
		match self {
			Self::GoalJudge => "goal_judge",

			Self::CompactionSummary => "compaction_summary",
			Self::Dreaming => "dreaming",
			Self::PluginTest => "plugin_test",
			Self::McpSampling => "mcp_sampling",
			Self::ScriptTool => "script_tool",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "ModelCallOwner")]
pub enum Owner {
	Run {
		workspace_id: crate::WorkspaceId,
		run_id: crate::RunId,
	},
	Workspace {
		workspace_id: crate::WorkspaceId,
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
		let owner = Owner::Run {
			workspace_id: id.into(),
			run_id: id.into(),
		};
		let mut encoded = serde_json::to_value(&owner).unwrap();
		assert_eq!(
			serde_json::from_value::<Owner>(encoded.clone()).unwrap(),
			owner
		);
		encoded["kind"] = json!("workspace");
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

	#[test]
	fn every_purpose_and_outcome_has_its_wire_name() {
		for purpose in Purpose::ALL {
			assert_eq!(
				serde_json::to_value(purpose).unwrap(),
				json!(purpose.as_str())
			);
		}
		for outcome in [Outcome::Accepted, Outcome::Failed, Outcome::Refused] {
			assert_eq!(
				serde_json::to_value(outcome).unwrap(),
				json!(outcome.as_str())
			);
		}
	}

	#[test]
	fn stored_media_is_identified_by_its_hash_and_place_without_reading_it() {
		let handle = |digit: &str| {
			ContentPart::Handle(Box::new(crate::media::MediaHandle {
				media_type: "image/png".into(),
				size_bytes: 9,
				sha256: digit.repeat(64),
				source: crate::media::MediaSource::ScratchSpace {
					scratch_path: "/scratch/a.png".into(),
				},
				rendition: crate::media::MediaRendition::Original,
				anchor: None,
			}))
		};
		let digest = |parts: Vec<ContentPart>| {
			let request = ModelRequest {
				content_parts: parts,
				..Default::default()
			};
			Dispatch::new(Purpose::GoalJudge, &request)
				.unwrap()
				.request_digest
		};
		let text = || ContentPart::Text("caption".into());
		let first = digest(vec![handle("a"), text()]);
		assert_eq!(first, digest(vec![handle("a"), text()]));
		assert_ne!(first, digest(vec![handle("b"), text()]));
		assert_ne!(first, digest(vec![text(), handle("a")]));
	}

	#[test]
	fn a_retry_key_is_kept_only_as_its_digest() {
		let dispatch = Dispatch::new(Purpose::Dreaming, &ModelRequest::default()).unwrap();
		assert_eq!(dispatch.retry_key, None);
		let keyed = dispatch.clone().with_retry_key("run:7");
		assert_eq!(keyed.request_digest, dispatch.request_digest);
		assert_eq!(
			keyed.retry_key,
			Some(crate::registry::rules::digest(&json!("run:7")))
		);
	}
}
