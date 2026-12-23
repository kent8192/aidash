//! Reference upload and extraction state remain independent of native rows and the parser.
use crate::capabilities::{operations::MountedFile, records::Record};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
	pub idempotency_key: Uuid,
	pub name: String,
	pub media_type: String,
	pub size: u64,
	pub digest: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
	pub reference_id: Uuid,
	pub revision: i64,
	pub state: String,
	pub name: String,
	pub media_type: String,
	pub size: u64,
	pub digest: String,
	pub uploaded_bytes: u64,
	pub original: Option<MountedFile>,
	pub extraction: Option<MountedFile>,
	pub extraction_state: Option<String>,
	/// Why the extraction waits or failed, such as which Runner volume is full.
	#[serde(default)]
	pub extraction_reason: Option<String>,
	/// Which of the [`EXTRACTION_ATTEMPTS`] this is, once the Runner lost one.
	#[serde(default)]
	pub extraction_attempt: Option<u32>,
	/// Pages of a PDF, counted from 1, whose text an Agent cannot read.
	pub pages_without_text: Vec<u32>,
	/// Pages, counted from 1, that took longer than their time to extract and
	/// were skipped; their slot in the extracted text says so (#1168 decision 6).
	#[serde(default)]
	pub skipped_pages: Vec<u32>,
	pub page_count: Option<u32>,
}
/// Make a finished upload (ADR 0168) a Reference file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FromUpload {
	pub upload_id: Uuid,
	/// Where this document sits in a Reference set, such as `backend/api.md`.
	/// Defaults to the uploaded file name.
	pub path: Option<String>,
}
/// The Reference file a finished upload became.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Added {
	pub reference: Reference,
	/// An existing Reference with the same content was returned.
	pub reused: bool,
	/// The entry to paste into a `reference_attachments` Source.
	pub attachment: crate::capabilities::ReferenceAttachment,
}
/// How a committed original becomes readable, decided by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readability {
	/// Agents read the original itself, with no Pod and no second copy.
	Text,
	/// Only the sandboxed parser may open it.
	Parser,
	Unsupported,
}
/// An Excel file is a ZIP archive. Plain text may well begin with "PK".
const ZIP_MAGIC: &[u8] = b"PK\x03\x04";
pub fn readability(bytes: &[u8]) -> Readability {
	if bytes.starts_with(b"%PDF-") || bytes.starts_with(ZIP_MAGIC) {
		Readability::Parser
	} else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
		Readability::Text
	} else {
		Readability::Unsupported
	}
}
/// Decides [`Readability`] from an original read in parts, so a large file is
/// never held whole (#1168). The first part decides a parser file by its magic
/// bytes; text must be UTF-8 without NUL across every part.
#[derive(Debug, Default)]
pub struct ReadabilityCheck {
	started: bool,
	decided: Option<Readability>,
	/// The bytes of a UTF-8 character a part boundary cut.
	tail: Vec<u8>,
}
impl ReadabilityCheck {
	/// Feed the next part; `Some` once the answer no longer depends on the rest.
	pub fn feed(&mut self, part: &[u8]) -> Option<Readability> {
		if self.decided.is_some() {
			return self.decided;
		}
		if !self.started {
			self.started = true;
			if part.starts_with(b"%PDF-") || part.starts_with(ZIP_MAGIC) {
				self.decided = Some(Readability::Parser);
				return self.decided;
			}
		}
		if part.contains(&0) {
			self.decided = Some(Readability::Unsupported);
			return self.decided;
		}
		let mut bytes = std::mem::take(&mut self.tail);
		bytes.extend_from_slice(part);
		match std::str::from_utf8(&bytes) {
			Ok(_) => {}
			Err(error) if error.error_len().is_none() => {
				self.tail = bytes[error.valid_up_to()..].to_vec();
			}
			Err(_) => self.decided = Some(Readability::Unsupported),
		}
		self.decided
	}
	/// The answer once every part was fed.
	pub fn finish(self) -> Readability {
		self.decided.unwrap_or(if self.tail.is_empty() {
			Readability::Text
		} else {
			Readability::Unsupported
		})
	}
}
/// The type recorded for a file that arrived without a declared one.
pub fn sniffed_media_type(bytes: &[u8]) -> &'static str {
	if bytes.starts_with(b"%PDF-") {
		"application/pdf"
	} else if bytes.starts_with(ZIP_MAGIC) {
		"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
	} else {
		"text/plain"
	}
}
/// The text of one Reference file an Agent can read: its extraction, or the
/// original when the original is itself the text.
pub fn text_bytes(data: &Value) -> u64 {
	let size = |file: &Value| file["size"].as_u64().unwrap_or(0);
	if data["plain_text"] == true {
		size(&data["original"])
	} else {
		size(&data["extraction"])
	}
}
/// The types a Reference original is recorded with.
pub fn is_reference_media_type(media_type: &str) -> bool {
	matches!(
		media_type,
		"application/pdf"
			| "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
			| "text/plain"
	)
}
/// A Reference file has no size cap: the Tenant's storage bounds it (#1168
/// decision 5). The name, digest and type must still be ones a Source can bind.
pub fn validate_upload(input: &Upload) -> Result<()> {
	if input.size == 0
		|| input.name.is_empty()
		|| input.name.len() > 255
		|| input.name.chars().any(char::is_control)
		|| input.name.contains(['/', '\\'])
		|| matches!(input.name.as_str(), "." | "..")
		|| input.digest.len() != 64
		|| !input
			.digest
			.bytes()
			.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
		|| !is_reference_media_type(&input.media_type)
	{
		return Err(Error::Invalid("INVALID_REFERENCE_UPLOAD".into()));
	}
	Ok(())
}
pub fn view(record: &Record) -> serde_json::Result<Reference> {
	let input: Upload = serde_json::from_value(record.data["input"].clone())?;
	Ok(Reference {
		reference_id: record.id,
		revision: record.revision,
		state: record.state.clone(),
		name: input.name,
		media_type: input.media_type,
		size: input.size,
		digest: input.digest,
		uploaded_bytes: record.data["uploaded_bytes"].as_u64().unwrap_or(0),
		original: serde_json::from_value(record.data["original"].clone())?,
		extraction: serde_json::from_value(record.data["extraction"].clone())?,
		extraction_state: record.data["extraction_state"].as_str().map(str::to_owned),
		extraction_reason: record.data["extraction_reason"].as_str().map(str::to_owned),
		extraction_attempt: (record.state == "extracting")
			.then(|| record.data["extraction_losses"].as_u64())
			.flatten()
			.map(|losses| losses as u32 + 1),
		pages_without_text: serde_json::from_value(record.data["pages_without_text"].clone())
			.unwrap_or_default(),
		skipped_pages: serde_json::from_value(record.data["skipped_pages"].clone())
			.unwrap_or_default(),
		page_count: record.data["page_count"].as_u64().map(|pages| pages as u32),
	})
}
pub fn finish_extraction(record: &mut Record, state: &str, digest: &str) {
	record.state = "ready".into();
	record.expires_at = None;
	record.data["extraction_state"] = json!(state);
	record.data["receipt_pending"] = json!(true);
	record.data["runner_digest"] = json!(digest);
}
/// How often an extraction is sent when the Runner keeps losing it (#2197).
pub const EXTRACTION_ATTEMPTS: u64 = 3;

/// The Runner has no record of the extraction any more. An extraction only reads
/// its own copy of the original, so it is sent again under a new operation ID.
/// Without `admission` nothing can be sent, and past the last attempt the loss
/// is what the person sees; the document itself was never judged.
pub fn lose_extraction(record: &mut Record, admission: bool) {
	let losses = record.data["extraction_losses"].as_u64().unwrap_or(0) + 1;
	record.data["extraction_losses"] = json!(losses);
	record.data["extraction_reason"] = Value::Null;
	if !admission || losses >= EXTRACTION_ATTEMPTS {
		record.state = "failed".into();
		record.data["extraction_state"] = json!("runtime_lost");
		return;
	}
	record.data["operation_id"] = json!(Uuid::new_v4());
	record.data["instance"] = Value::Null;
	record.data["document_job"] = Value::Null;
	record.data["dispatch_pending"] = json!(false);
	record.data["extraction_sent"] = Value::Null;
	record.data["result_digest"] = Value::Null;
	record.data["extraction_state"] = json!("runtime_lost");
}
pub fn next_receipt_cursor(receipts: &[(Uuid, Value)]) -> Uuid {
	receipts.last().map_or_else(Uuid::nil, |(id, _)| *id)
}

/// Whether an extraction state is one a Reference file settles in.
pub fn extraction_state_supported(state: &str) -> bool {
	crate::capabilities::extraction::state_supported(state)
}
#[cfg(test)]
mod tests;
