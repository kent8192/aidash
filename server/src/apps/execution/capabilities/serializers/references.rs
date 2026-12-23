use serde::{Deserialize, Serialize};
// Serializable references contracts.
use crate::apps::execution::capabilities::services::core::contracts::*;

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
pub struct Reference {
	pub reference_id: Uuid,
	pub revision: i64,
	pub state: String,
	pub name: String,
	pub media_type: String,
	pub size: u64,
	pub digest: String,
	pub uploaded_bytes: u64,
	pub original: Option<FileEntry>,
	pub extraction: Option<FileEntry>,
	pub extraction_state: Option<String>,
	/// Why the extraction waits or failed, such as which Runner volume is full.
	#[serde(default)]
	pub extraction_reason: Option<String>,
	/// Which of three attempts this is, once the Runner lost an earlier one.
	#[serde(default)]
	pub extraction_attempt: Option<u32>,
	/// Pages of a PDF, counted from 1, whose text an Agent cannot read.
	pub pages_without_text: Vec<u32>,
	/// Pages, counted from 1, that took longer than 30 s to extract or that the
	/// Runner's operation time left no room for; their slots say so.
	#[serde(default)]
	pub skipped_pages: Vec<u32>,
	pub page_count: Option<u32>,
}

/// Make a finished upload (`POST /api/uploads`, tus 1.0) a Reference file.
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ReferenceFromUpload")]
pub struct FromUpload {
	/// The upload's id, the last segment of its `Location`.
	pub upload_id: Uuid,
	/// Where this document sits in a Reference set, such as `backend/api.md`.
	/// Defaults to the uploaded file name.
	pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "ReferenceAdded")]
pub struct Added {
	pub reference: Reference,
	/// An existing Reference with the same content was returned.
	pub reused: bool,
	/// The entry to paste into a `reference_attachments` Source.
	pub attachment: Attachment,
}

use uuid::Uuid;

pub use aidash_domain::capabilities::ReferenceAttachment as Attachment;
