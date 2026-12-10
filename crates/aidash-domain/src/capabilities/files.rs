//! File selections, cursors and envelopes contain no filesystem or HTTP implementation.
use super::operations::FileScope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// The least one `file_read` call or one search page returns, whatever the
/// window: the 16 KiB a call returned before #1168, so a small window still
/// reads a useful page.
pub const WINDOW_READ_FLOOR_BYTES: usize = 16 << 10;
/// The most one `file_read` call or one search page returns. One result is
/// held whole in server memory and in one journal record, so it is bounded
/// like one API request body (`BODY_LIMIT`, 1 MiB).
pub const WINDOW_READ_CAP_BYTES: usize = 1 << 20;
/// The share of the model's window one call may take: one call returns one
/// model message, and an eighth leaves room for the instructions, the history
/// and the reply (#1168 decision 9).
pub const WINDOW_READ_SHARE: usize = 8;

/// The most bytes one `file_read` call or one search page returns, and its
/// default: the model's window / 8 in tokens, converted to bytes with the
/// harness's own estimator, between [`WINDOW_READ_FLOOR_BYTES`] and
/// [`WINDOW_READ_CAP_BYTES`]. Without a known window (a call outside a Run)
/// it is the floor.
pub fn window_read_bytes(context_window: Option<usize>) -> usize {
	context_window
		.map(|tokens| crate::context::bytes_within_tokens(tokens / WINDOW_READ_SHARE))
		.unwrap_or(WINDOW_READ_FLOOR_BYTES)
		.clamp(WINDOW_READ_FLOOR_BYTES, WINDOW_READ_CAP_BYTES)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
	Literal,
	Regex,
	Path,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSearch {
	pub query: String,
	pub mode: SearchMode,
	pub scope: FileScope,
	pub path: Option<String>,
	pub cursor: Option<String>,
	pub limit: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Representation {
	Text,
	Metadata,
	ModelInput,
	/// A document page, slide or worksheet location read on the Runner.
	PageImage,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRead {
	/// Select an Excel sheet and optionally a cell range, or explicitly include a hidden slide.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub visual: Option<crate::capabilities::extraction::VisualOptions>,

	pub file_id: Uuid,
	pub representation: Representation,
	pub offset: Option<usize>,
	pub max_bytes: Option<usize>,
	pub expected_digest: Option<String>,
	/// The page a `page_image` read draws, counted from 1.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub page: Option<u32>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
	pub area: uuid::Uuid,
	pub generation: i64,
	pub revision: i64,
	pub query: String,
	pub file: usize,
	pub line: usize,
}
#[derive(Debug)]
pub struct Envelope {
	pub operation_id: String,
	pub status: String,
	pub policy_revision: i64,
	pub area_id: Uuid,
	pub generation: i64,
	pub revision: i64,
	pub result: Value,
}
/// The Scratch Space, as a `file_search` scope (#745).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScratchScope {
	Scratch,
}
/// A `file_read` of a path in the Run's Scratch Space (#745). Paths are relative
/// to the Scratch Space root.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchRead {
	pub path: String,
	pub representation: Option<Representation>,
	pub expected_digest: Option<String>,
	pub offset: Option<u64>,
	pub max_bytes: Option<usize>,
	/// Accepted so a `page_image` read of a Scratch Space path is refused by
	/// name rather than as an unknown field.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub page: Option<u32>,
	/// Read another Task's Task Layer: its Card number or Task id (#1384).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task: Option<String>,
}
/// A `file_search` of the Run's Scratch Space (#745). `path` narrows it to a
/// directory or file and `glob` to matching paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchSearch {
	pub query: String,
	pub mode: SearchMode,
	pub scope: ScratchScope,
	pub path: Option<String>,
	pub glob: Option<String>,
	/// The `next_cursor` of the previous page of the same search.
	#[serde(default)]
	pub cursor: Option<String>,
	pub limit: Option<usize>,
	/// Search another Task's Task Layer: its Card number or Task id (#1384).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task: Option<String>,
}
/// Register Scratch Space files in the Working Area (#745). Each of `paths` is
/// a file or a directory; `include` beats `exclude`, which beats the rules of
/// `ignore_files`. With `sync`, registered files under `paths` that the
/// selection no longer holds are removed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchSave {
	pub idempotency_key: Uuid,
	pub paths: Vec<String>,
	#[serde(default = "default_ignore_files")]
	pub ignore_files: Vec<String>,
	#[serde(default)]
	pub exclude: Vec<String>,
	#[serde(default)]
	pub include: Vec<String>,
	#[serde(default)]
	pub sync: bool,
	pub expected_revision: Option<i64>,
}
/// File selection shared by Scratch exports and Drive publication.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileSelector {
	pub paths: Vec<String>,
	#[serde(default = "default_ignore_files")]
	pub ignore_files: Vec<String>,
	#[serde(default)]
	pub exclude: Vec<String>,
	#[serde(default)]
	pub include: Vec<String>,
	#[serde(default)]
	pub sync: bool,
}
pub fn default_ignore_files() -> Vec<String> {
	vec![".gitignore".into()]
}
/// Remove registered files, or every file under a directory, from the Working Area.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingRemove {
	pub idempotency_key: Uuid,
	pub paths: Vec<String>,
	pub expected_revision: Option<i64>,
}
/// Copy registered Working Area files into the Scratch Space at the same
/// paths, or under `destination` (#745).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingCopy {
	pub idempotency_key: Uuid,
	pub paths: Vec<String>,
	pub destination: Option<String>,
}
#[cfg(test)]
mod tests;
