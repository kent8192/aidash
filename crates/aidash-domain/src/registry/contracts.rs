//! Serializable publication and Workspace reference documents.
use super::{EntityRef, Entry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Package {
	pub entity: Entry,
	pub author: String,
	pub permissions: Vec<String>,
	#[serde(default)]
	pub dependencies: Vec<EntityRef>,
	/// The Workspace Secrets the package's tool names, which whoever installs it
	/// fills from their own Workspace (ADR 0051). Empty for most packages.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub secrets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReferenceDocument {
	pub name: String,
	pub media_type: String,
	/// Text extracted locally for text-based documents; images keep no extracted text.
	#[serde(default)]
	pub text: String,
	/// Original image bytes, base64-encoded for the Workspace registration API.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub data_base64: Option<String>,
	/// Immutable metadata used to verify an image without reading its bytes.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub image_digest: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub image_size: Option<usize>,
	/// Pages of the original, when it has pages, as its extractor counted them.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pages: Option<u32>,
	/// The original's PDF bookmarks (its outline), in document order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub bookmarks: Vec<Bookmark>,
	/// Bytes of the extracted text, which is stored apart from this record
	/// so a request that sends only the table of contents never loads it (#624).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub text_size: Option<u64>,
	/// Digest of the stored extracted text.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub text_digest: Option<String>,
	/// A finished upload (tus 1.0, ADR 0168) holding this document's original.
	/// The server extracts it on the Runner and fills in the text, pages and
	/// bookmarks, so nothing is extracted in the browser (#1168 decision 16).
	/// The stored record keeps [`Self::original`] instead.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub upload_id: Option<uuid::Uuid>,
	/// The stored original, by content, which page images are drawn from
	/// (#1168 decision 8). Only the server sets it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub original: Option<DocumentOriginal>,
	/// Pages, counted from 1, whose text the extractor found none of, such as
	/// scanned pages. An Agent reads them as page images.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pages_without_text: Vec<u32>,
	/// Pages, counted from 1, that took longer than their time to extract and
	/// were skipped (#1168 decision 6).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub skipped_pages: Vec<u32>,
	/// Why the bookmarks were left out, when the outline passed its bound.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bookmarks_omitted: Option<String>,
}

/// A Reference Document's original in its Workspace's store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentOriginal {
	/// Lowercase hexadecimal SHA-256 of the bytes.
	pub digest: String,
	pub size: u64,
}

/// One entry of a PDF outline. `level` 0 is a top-level entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bookmark {
	pub title: String,
	/// One-based page the entry points at.
	pub page: u32,
	#[serde(default)]
	pub level: u32,
}
