//! What the file tools take. A file with an id is named by its scope and id, a file of the
//! Run's own Scratch Space by its path.
use super::{
	extraction::VisualOptions,
	operations::{FileScope, MountedFile},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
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
/// default is one byte per eight units of the registered window, between [`WINDOW_READ_FLOOR_BYTES`] and
/// [`WINDOW_READ_CAP_BYTES`]. Without a known window (a call outside a Run)
/// it is the floor.
pub fn window_read_bytes(context_window: Option<usize>) -> usize {
	context_window
		.map(|window| window / WINDOW_READ_SHARE)
		.unwrap_or(WINDOW_READ_FLOOR_BYTES)
		.clamp(WINDOW_READ_FLOOR_BYTES, WINDOW_READ_CAP_BYTES)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
	Literal,
	Regex,
	/// Match the paths instead of the text. An empty query lists every file.
	Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Representation {
	Text,
	Metadata,
	ModelInput,
	/// A document page, slide or worksheet location read on the Runner.
	PageImage,
}

/// A `file_read` of a file that has an id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRead {
	pub scope: FileScope,
	pub file_id: Uuid,
	/// The newest version when none is named. A Reference Document has only the pinned one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<i32>,
	pub representation: Representation,
	pub offset: Option<usize>,
	pub max_bytes: Option<usize>,
	pub expected_digest: Option<String>,
	/// The page a `page_image` read draws, counted from 1.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub page: Option<u32>,
	/// Select an Excel sheet and optionally a cell range, or explicitly include a hidden slide.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub visual: Option<VisualOptions>,
}

/// A `file_search` of the files of one scope.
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

/// Where the next page of a search starts. It holds for the same query over the same file
/// versions only, so a file that changed in between is searched again from the start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
	/// [`searched`] over the files of the first page.
	pub files: String,
	pub query: String,
	pub file: usize,
	pub line: usize,
}

/// The identity of the file versions a search covers, in the order it reads them.
pub fn searched(files: &[MountedFile]) -> String {
	let versions: Vec<_> = files
		.iter()
		.map(|file| json!([file.scope, file.file_id, file.version, file.digest]))
		.collect();
	crate::registry::rules::digest(&json!(versions))
}

/// Copy a file version into the Run's Scratch Space, where commands can read it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileImport {
	pub idempotency_key: Uuid,
	pub scope: FileScope,
	pub file_id: Uuid,
	/// The newest version when none is named.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<i32>,
	/// Where in the Scratch Space the copy goes. Its own path when none is named.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
}

/// The Run's own Scratch Space, as a `file_search` scope (#745).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScratchScope {
	Scratch,
}

/// A `file_read` of a path in the Run's Scratch Space (#745). Paths are relative to its root.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScratchRead {
	pub path: String,
	pub representation: Option<Representation>,
	pub expected_digest: Option<String>,
	pub offset: Option<u64>,
	pub max_bytes: Option<usize>,
	/// Accepted so a `page_image` read of a Scratch Space path is refused by name rather than as an
	/// unknown field.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub page: Option<u32>,
}

/// A `file_search` of the Run's Scratch Space (#745). `path` narrows it to a directory or file and
/// `glob` to matching paths.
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
}

#[cfg(test)]
mod tests;
