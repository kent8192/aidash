//! Document extraction and page images run on the Runner (#1168 decisions 6–8).
//!
//! The sandboxed scripts write their result to a file and print a small summary. The server
//! reads the summary from the operation's standard output, then fetches the file in parts, so
//! neither side holds a whole book's text. Everything that reads an uploaded document shares
//! this: Reference Documents, Workspace files and Artifacts.
use serde::{Deserialize, Serialize};

mod readability;
pub use readability::{Readability, ReadabilityCheck, readability, sniffed_media_type};

/// The file `aidash-sandbox-tools render` draws a page image into.
pub const PAGE_IMAGE_OUTPUT: &str = "page.png";

pub const PDF: &str = "application/pdf";
pub const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
pub const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
pub const PPTX: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";

pub fn visual_document(media_type: &str) -> bool {
	matches!(media_type, PDF | XLSX | DOCX | PPTX)
}

/// The media type of a page image.
pub const PAGE_IMAGE_MEDIA_TYPE: &str = "image/png";
/// The resolution a page image is drawn at (#1168 decision 8).
pub const PAGE_IMAGE_DPI: u32 = 150;
/// One page, slide or sheet may take this long to extract or draw (#1168
/// decision 6). It protects the operation from one pathological page.
pub const PAGE_SECONDS: u64 = 30;
/// Added to a document operation's time for opening the document and reading
/// its outline once the sandbox runs. The Runner allows the same value
/// and bounds sandbox start-up separately, so only page processing counts.
pub const DOCUMENT_START_SECONDS: u64 = 120;
/// Time kept back from the operation's time for the extractor to write its
/// summary after its own budget ends, so pages it had no time for are named
/// as skipped rather than lost with the operation.
pub const BUDGET_MARGIN_SECONDS: u64 = 30;
/// The bytes the Runner returns per output read.
pub const OUTPUT_PART_BYTES: u64 = 4 << 20;

/// What one extraction found, as the parser prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
	pub state: String,
	/// The output file, when the extraction wrote text.
	#[serde(default)]
	pub output: Option<String>,
	#[serde(default)]
	pub bytes: u64,
	#[serde(default)]
	pub page_count: Option<u32>,
	/// Pages, counted from 1, whose text an Agent cannot read.
	#[serde(default)]
	pub pages_without_text: Vec<u32>,
	/// The file holding the top-level bookmarks, when the PDF has any.
	#[serde(default)]
	pub outline: Option<String>,
	/// Pages, counted from 1, that took longer than their time and were skipped.
	#[serde(default)]
	pub skipped_pages: Vec<u32>,
}

/// One top-level PDF bookmark: its title and the page it opens, counted from 1.
/// A Reference Document's table of contents lists them (#1168 decision 15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
	pub title: String,
	pub page: Option<u32>,
}

/// How much work a document is, as the parser's count prints it: its pages,
/// slides or sheets. A document it cannot open settles with `state` instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountSummary {
	pub state: String,
	#[serde(default)]
	pub units: Option<u64>,
}

/// Optional worksheet coordinates or a deliberate request for a hidden slide.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct VisualOptions {
	/// List visible worksheet names without selecting a page.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub list_sheets: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sheet: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cell_range: Option<String>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub include_hidden: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageTarget {
	pub page: u32,
	pub visual: VisualOptions,
	pub text_only: bool,
}

impl PageTarget {
	pub fn new(page: Option<u32>, visual: VisualOptions, text_only: bool) -> crate::Result<Self> {
		if visual.list_sheets
			&& (page.is_some()
				|| visual.sheet.is_some()
				|| visual.cell_range.is_some()
				|| visual.include_hidden)
		{
			return Err(crate::Error::Invalid(
				"List worksheets without a page, sheet name or cell range".into(),
			));
		}
		if visual
			.sheet
			.as_ref()
			.is_some_and(|sheet| sheet.is_empty() || sheet.len() > 255)
			|| visual
				.cell_range
				.as_ref()
				.is_some_and(|range| range.is_empty() || range.len() > 23)
		{
			return Err(crate::Error::Invalid(
				"Invalid worksheet name or cell range".into(),
			));
		}
		let text_only = text_only || visual.list_sheets;
		if visual.cell_range.is_some() && (visual.sheet.is_none() || page.is_some()) {
			return Err(crate::Error::Invalid(
				"A cell range requires a sheet name and replaces the page number".into(),
			));
		}
		let page = page
			.or_else(|| (visual.list_sheets || visual.cell_range.is_some()).then_some(1))
			.filter(|p| *p > 0)
			.ok_or_else(|| {
				crate::Error::Invalid(
					"PAGE_REQUIRED: give a page counted from 1 or a worksheet cell range".into(),
				)
			})?;
		Ok(Self {
			page,
			visual,
			text_only,
		})
	}
}

/// What one page render found, as `aidash-sandbox-tools render` prints it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderSummary {
	#[serde(default)]
	pub sheets: Vec<String>,
	#[serde(default)]
	pub text: Option<String>,
	#[serde(default)]
	pub truncated: bool,
	pub state: String,
	#[serde(default)]
	pub output: Option<String>,
	#[serde(default)]
	pub bytes: u64,
	#[serde(default)]
	pub page_count: Option<u32>,
}

/// A page image a `file_read` drew and stored by its digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedPage {
	/// SHA-256 of the PNG.
	pub digest: String,
	pub size: u64,
	pub page_count: Option<u32>,
}

pub enum PageView {
	Sheets(Vec<String>),
	Image(RenderedPage),
	Text {
		content: String,
		truncated: bool,
		page_count: Option<u32>,
	},
}

/// One file a terminal Runner operation offers for fetching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFile {
	pub path: String,
	pub size: u64,
	pub object_id: String,
	pub digest: String,
}

/// The states an extraction can settle in.
pub fn state_supported(state: &str) -> bool {
	matches!(
		state,
		"ready"
			| "non_extractable"
			| "unsupported"
			| "malformed"
			| "encrypted"
			| "expanded_size_limit"
	)
}

/// The time a document operation over `units` pages, slides or sheets gets:
/// `PAGE_SECONDS` each plus the start allowance, so a 630-page book needs no
/// operator action (#1168 decision 6).
pub fn document_seconds(units: u64) -> u64 {
	DOCUMENT_START_SECONDS.saturating_add(units.saturating_mul(PAGE_SECONDS))
}

#[cfg(test)]
mod tests;
