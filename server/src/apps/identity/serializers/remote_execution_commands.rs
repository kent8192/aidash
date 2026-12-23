use serde::Deserialize;
// Serializable remote execution commands contracts.

#[derive(Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
	#[serde(default)]
	pub(crate) causing_event: Option<i64>,
	#[serde(default)]
	pub(crate) dedup_key: Option<String>,
	#[serde(default)]
	pub(crate) trace_id: Option<Uuid>,
	pub(crate) grant_id: Uuid,
	pub(crate) admission_id: Uuid,
	pub(crate) operation: String,
	pub(crate) data: Value,
}

#[derive(Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttachmentInput {
	pub(crate) grant_id: Uuid,
	pub(crate) admission_id: Uuid,
	pub(crate) attachment_id: Uuid,
	/// Where the requested part starts. An attachment of any size transfers
	/// in parts (#1168 decision 13).
	#[serde(default)]
	pub(crate) offset: u64,
}

/// One part of an attachment, and what the whole is.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct AttachmentResponse {
	pub(crate) filename: String,
	pub(crate) media_type: String,
	pub(crate) size_bytes: i64,
	pub(crate) message_id: Uuid,
	/// The SHA-256 of the whole attachment, which the caller checks after the
	/// last part.
	pub(crate) sha256: String,
	pub(crate) offset: u64,
	pub(crate) content_base64: String,
	/// Where the next part starts; absent after the last part.
	pub(crate) next_offset: Option<u64>,
}

/// Open a delivery from a Run executing for another Home (ADR 0139, decision 20). It names the
/// grant, the admission and the Run's call key, and what is sent; where it lands is the Home's.
#[derive(Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryOpen {
	pub(crate) grant_id: Uuid,
	pub(crate) admission_id: Uuid,
	pub(crate) key: String,
	pub(crate) purpose: aidash_domain::federation::delivery::Purpose,
	pub(crate) files: Vec<aidash_domain::federation::delivery::File>,
}

/// One chunk of one file of an open delivery. Chunks are at most 4 MiB, a multiple of 4 MiB
/// apart, base64 encoded.
#[derive(Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryChunk {
	pub(crate) grant_id: Uuid,
	pub(crate) admission_id: Uuid,
	pub(crate) key: String,
	/// The `thread_message` tool the Run called.
	pub(crate) tool: String,
	pub(crate) file: usize,
	pub(crate) offset: u64,
	pub(crate) data: String,
}

use uuid::Uuid;

use serde_json::Value;
