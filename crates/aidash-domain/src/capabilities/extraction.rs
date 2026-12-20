//! Document extraction and page images run on the Runner (#1168 decisions 6–8).
//!
//! The sandboxed scripts write their result to a file under `/work` and print a
//! small summary. The server reads the summary from the operation's standard
//! output, then fetches the file in parts, so neither side holds a whole book's
//! text. Reference files, Drive indexing and Reference Documents share this.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// The file `extract.py` writes its text to; pages are separated by `\f`.
pub const EXTRACTION_OUTPUT: &str = "extracted.txt";
/// The file `extract.py` writes a PDF's top-level bookmarks to.
pub const OUTLINE_OUTPUT: &str = "outline.json";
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
/// (`DOCUMENT_START_SECONDS` in runner/control.py) and bounds sandbox start-up
/// separately, so the operation's time follows its pages only.
pub const DOCUMENT_START_SECONDS: u64 = 120;
/// Time kept back from the operation's time for the extractor to write its
/// summary after its own budget ends, so pages it had no time for are named
/// as skipped rather than lost with the operation.
pub const BUDGET_MARGIN_SECONDS: u64 = 30;
/// The bytes the Runner returns per output read.
pub const OUTPUT_PART_BYTES: u64 = 4 << 20;

/// What one extraction found, as `extract.py` prints it.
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

/// How much work a document is, as `extract.py --count` prints it: its pages,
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

/// The extraction states a Reference file can settle in.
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

/// The command that counts a document's pages, slides or sheets, and its time.
pub fn count_command() -> (String, u64) {
	(
		"python -I /opt/aidash/extract.py --count".to_owned(),
		document_seconds(0),
	)
}

/// The command and the operation time for extracting `units` pages, slides or
/// sheets. The extractor stops `BUDGET_MARGIN_SECONDS` before the operation's
/// time and names any pages it had no time for.
pub fn extraction_command(units: u64) -> (String, u64) {
	let seconds = document_seconds(units);
	let budget = seconds.saturating_sub(BUDGET_MARGIN_SECONDS).max(1);
	(
		format!("python -I /opt/aidash/extract.py {budget}"),
		seconds,
	)
}

/// The command that draws `page`, counted from 1.
pub fn render_command(target: &PageTarget) -> String {
	use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
	let command = format!("/opt/aidash/aidash-sandbox-tools render {}", target.page);
	if target.visual == VisualOptions::default() && !target.text_only {
		return command;
	}
	let options = json!({"visual": target.visual, "text_only": target.text_only});
	let encoded = URL_SAFE_NO_PAD.encode(options.to_string().as_bytes());
	format!("{command} {encoded}")
}

/// The Runner/1 request of a one-file shell operation that writes `output`.
pub struct OperationRequest<'a> {
	pub operation: Uuid,
	pub area: Uuid,
	pub digest: &'a str,
	pub code: &'a str,
	pub seconds: u64,
	pub file: Uuid,
	pub size: u64,
	pub file_digest: &'a str,
	pub outputs: &'a [&'a str],
	/// The pages, slides or sheets the operation's time was computed from.
	pub work_units: u64,
	/// Remove the operation's record from the Runner once its result was collected.
	pub release_on_ack: bool,
}

impl OperationRequest<'_> {
	pub fn body(&self) -> Value {
		let mut body = json!({"operation_id":self.operation,"area_id":self.area,"epoch":1,"digest":self.digest,
			"kind":"shell","code":self.code,"seconds":self.seconds,"outputs":self.outputs,
			"work_units":self.work_units,
			"files":[{"file_id":self.file,"path":"original","scope":"references","size":self.size,"digest":self.file_digest}]});
		if self.release_on_ack {
			body["release_on_ack"] = json!(true);
		}
		body
	}
}

/// The summary a terminal operation printed, if it printed one whole.
pub fn summary<T: serde::de::DeserializeOwned>(observed: &Value) -> Option<T> {
	use base64::Engine as _;
	if observed["truncated"] == true {
		return None;
	}
	let bytes = base64::engine::general_purpose::STANDARD
		.decode(observed["stdout"].as_str()?)
		.ok()?;
	serde_json::from_slice(&bytes).ok()
}

/// The declared output `name` of a terminal operation, if it wrote one.
pub fn output_file(observed: &Value, name: &str) -> Option<OutputFile> {
	observed["files"]
		.as_array()?
		.iter()
		.filter_map(|file| serde_json::from_value::<OutputFile>(file.clone()).ok())
		.find(|file| file.path == name)
}

#[cfg(test)]
mod tests;
