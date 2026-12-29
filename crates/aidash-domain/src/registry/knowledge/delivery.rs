//! What a request carries of an Agent version's Reference Documents (#624).
//!
//! A small set is sent whole. A large one is sent as a table of contents, one
//! line per document, and the Agent opens a document with `file_read` or
//! `file_search` in scope `reference_documents`. Both thresholds come from the
//! Stable Prefix quota, which depends only on the Run's model limits, so the
//! choice never changes between the steps of a Run and full loading never
//! reaches the Stable Prefix's halving (#1172).
use crate::{Result, registry::ReferenceDocument};
use serde_json::{Value, json};
use uuid::Uuid;

/// The most bytes a set may have to be sent whole. Above it, each
/// step would spend that much on material most steps do not need (#624).
pub const FULL_LOAD_BYTES: usize = 4_000;

/// Namespace of Reference Document file ids. A file id names one document of
/// one immutable Source version, so it is the same in every Run.
const FILE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x6a1f_3c2e_8d4b_4f7a_9e21_0624_1168_d0c5);

/// The instruction a table of contents carries.
pub const CONTENTS_INSTRUCTION: &str = "These Reference Documents are too large to send with every request, so this is their table of contents: one line per document with its file_id, name, pages, bytes and top-level PDF bookmarks. Read a document with file_read {\"scope\":\"reference_documents\",\"file_id\":\"<file_id>\",\"representation\":\"text\"} and continue from next_offset. Search them with file_search {\"scope\":\"reference_documents\",\"mode\":\"literal\",\"query\":\"<text>\"}.";

/// How to list what a cut table of contents leaves out.
pub const LIST_INSTRUCTION: &str = "file_search {\"scope\":\"reference_documents\",\"mode\":\"path\",\"query\":\"\"} lists every document with its file_id.";

/// One Reference Document of a private Source, as a Run sees it.
#[derive(Debug, Clone)]
pub struct Listed {
	pub source_id: String,
	pub source_version: String,
	pub index: usize,
	pub document: ReferenceDocument,
	/// The extraction of a document sent as an upload (#1168), applied with
	/// [`Listed::with_extraction`]; none for a document sent with its text.
	pub extraction: Option<super::extraction::DocumentExtraction>,
}

impl Listed {
	/// Every document of a Source version, in its stored order.
	pub fn all(
		source_id: &str,
		source_version: &str,
		documents: Vec<ReferenceDocument>,
	) -> Vec<Self> {
		documents
			.into_iter()
			.enumerate()
			.map(|(index, document)| Self {
				source_id: source_id.into(),
				source_version: source_version.into(),
				index,
				document,
				extraction: None,
			})
			.collect()
	}

	/// Apply what the document's extraction found. The pinned record is not
	/// changed; this copy carries the pages, bookmarks and stored text size a
	/// request shows.
	pub fn with_extraction(&mut self, extraction: super::extraction::DocumentExtraction) {
		let details = &extraction.details;
		self.document.pages = details.pages;
		self.document.pages_without_text = details.pages_without_text.clone();
		self.document.skipped_pages = details.skipped_pages.clone();
		self.document.bookmarks = details.bookmarks.clone();
		self.document.bookmarks_omitted = details.bookmarks_omitted.clone();
		self.document.text_size = extraction.text_size;
		self.document.text_digest = extraction.text_digest.clone();
		self.extraction = Some(extraction);
	}

	/// Whether the document can be read: sent with its text, or extracted.
	pub fn readable(&self) -> bool {
		self.extraction
			.as_ref()
			.is_none_or(|extraction| extraction.state == super::extraction::ExtractionState::Ready)
	}

	/// The id `file_read` and `file_search` use for this document.
	pub fn file_id(&self) -> Uuid {
		file_id(&self.source_id, &self.source_version, self.index)
	}

	pub fn is_image(&self) -> bool {
		self.document.data_base64.is_some()
			|| self.document.image_digest.is_some()
			|| self.document.media_type.starts_with("image/")
	}

	/// Bytes of the extracted text, whether or not it is loaded.
	pub fn text_bytes(&self) -> u64 {
		self.document
			.text_size
			.unwrap_or(self.document.text.len() as u64)
	}

	/// Whether the record carries its text, either inline or loaded from storage.
	pub fn text_loaded(&self) -> bool {
		self.is_image() || self.document.text.len() as u64 == self.text_bytes()
	}

	/// Measured bytes of the extracted text.
	pub fn extracted_bytes(&self) -> usize {
		if self.is_image() {
			0
		} else {
			usize::try_from(self.text_bytes()).unwrap_or(usize::MAX)
		}
	}
}

pub fn file_id(source_id: &str, source_version: &str, index: usize) -> Uuid {
	Uuid::new_v5(
		&FILE_ID_NAMESPACE,
		format!("{source_id}\0{source_version}\0{index}").as_bytes(),
	)
}

/// The two budgets, in bytes, derived from the Stable Prefix quota
/// (`context::stable_snapshot_quota`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
	/// A set is sent whole only while its total stays below this.
	pub full_below: usize,
	/// A table of contents stops before it passes this.
	pub contents: usize,
}

impl Budget {
	pub fn from_stable_quota(stable_quota: usize) -> Self {
		Self {
			full_below: FULL_LOAD_BYTES.min(stable_quota / 4),
			contents: stable_quota / 4,
		}
	}
}

/// Whether the set may be sent whole, judged from its records alone, so a
/// caller reads stored texts only when they could be sent. The final choice
/// is [`render`]'s, which measures the texts themselves.
pub fn may_load_full(listed: &[Listed], budget: &Budget) -> bool {
	let mut empty = Vec::with_capacity(listed.len());
	let mut text = 0_usize;
	for item in listed {
		let mut document = item.document.clone();
		document.text.clear();
		empty.push(document);
		text = text.saturating_add(item.extracted_bytes());
	}
	let Ok(shape) = super::visible_documents(&empty) else {
		return false;
	};
	shape.to_string().len().saturating_add(text) < budget.full_below
}

/// The `reference_documents` value of a request: the documents themselves,
/// exactly as before #624, while their total is below `budget.full_below`;
/// otherwise a table of contents. Documents whose stored text is not loaded
/// are never sent whole.
pub fn render(listed: &[Listed], budget: &Budget) -> Result<Value> {
	if listed.iter().all(Listed::text_loaded) {
		let documents = listed
			.iter()
			.map(|item| item.document.clone())
			.collect::<Vec<_>>();
		let mut full = super::visible_documents(&documents)?;
		// A document that failed to extract says so instead of looking empty.
		for (item, shown) in listed.iter().zip(full.as_array_mut().into_iter().flatten()) {
			if let Some(extraction) = item.extraction.as_ref().filter(|_| !item.readable()) {
				shown["extraction"] =
					json!({"state": extraction.state, "reason": extraction.reason});
			}
		}
		if full.to_string().len() < budget.full_below {
			return Ok(full);
		}
	}
	Ok(contents(listed, budget.contents))
}

/// One line of a table of contents.
pub fn line(item: &Listed) -> String {
	let name = item.document.name.replace(['\n', '\r'], " ");
	if item.is_image() {
		return format!("{name} | image");
	}
	let mut line = format!("{} | {name}", item.file_id());
	if let Some(extraction) = item.extraction.as_ref().filter(|_| !item.readable()) {
		line.push_str(&format!(" | {}", extraction.state.as_str()));
		if let Some(reason) = &extraction.reason {
			line.push_str(&format!(": {}", reason.replace(['\n', '\r'], " ")));
		}
		return line;
	}
	if let Some(pages) = item.document.pages {
		line.push_str(&format!(" | {pages} pages"));
	}
	if !item.document.skipped_pages.is_empty() {
		let skipped = item
			.document
			.skipped_pages
			.iter()
			.map(u32::to_string)
			.collect::<Vec<_>>();
		line.push_str(&format!(" | skipped pages: {}", skipped.join(", ")));
	}
	line.push_str(&format!(" | {} bytes", item.extracted_bytes()));
	let top = item
		.document
		.bookmarks
		.iter()
		.filter(|bookmark| bookmark.level == 0)
		.map(|bookmark| {
			format!(
				"{} (p. {})",
				bookmark.title.replace(['\n', '\r'], " "),
				bookmark.page
			)
		})
		.collect::<Vec<_>>();
	if !top.is_empty() {
		line.push_str(" | bookmarks: ");
		line.push_str(&top.join("; "));
	}
	line
}

/// A table of contents that stays within `budget` bytes. When it
/// cannot list every document it says how many it leaves out and how to list
/// them; the header is kept even if it alone passes the budget.
pub fn contents(listed: &[Listed], budget: usize) -> Value {
	let lines = listed.iter().map(line).collect::<Vec<_>>();
	let value = |shown: &[String]| {
		let mut value = json!({
			"instruction": CONTENTS_INSTRUCTION,
			"documents": listed.len(),
			"table_of_contents": shown,
		});
		let omitted = listed.len() - shown.len();
		if omitted > 0 {
			value["omitted"] = json!(omitted);
			value["list_omitted"] = json!(format!(
				"{omitted} more documents are not listed here. {LIST_INSTRUCTION}"
			));
		}
		value
	};
	let complete = value(&lines);
	if complete.to_string().len() <= budget {
		return complete;
	}
	let mut shown = 0;
	while shown < lines.len() && value(&lines[..=shown]).to_string().len() <= budget {
		shown += 1;
	}
	value(&lines[..shown])
}

#[cfg(test)]
mod tests;
