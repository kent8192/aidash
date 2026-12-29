//! Validation, extraction and content identity of Workspace reference files.
use super::ReferenceDocument;
use crate::{Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Identify image-bearing private documents before a copy or transfer.
pub fn contains_images(documents: &Value) -> bool {
	documents.as_array().is_some_and(|documents| {
		documents.iter().any(|document| {
			document
				.get("data_base64")
				.is_some_and(|value| !value.is_null())
				|| document["media_type"]
					.as_str()
					.is_some_and(|media_type| media_type.starts_with("image/"))
		})
	})
}

/// Validated bytes remain ephemeral until the owning Workspace row is written.
pub struct ValidatedImage {
	pub document_index: usize,
	pub media_type: String,
	pub bytes: Vec<u8>,
}

/// Validate the entire reference set before storing any file.
///
/// The set has no count, text or image byte cap (#1168): a large set is sent
/// as a table of contents (`delivery`), and the Workspace's storage bounds what
/// it holds.
pub fn validated_images(documents: &[ReferenceDocument]) -> Result<Vec<ValidatedImage>> {
	if documents.is_empty() {
		return Err(Error::Invalid("invalid reference document count".into()));
	}
	let mut images = Vec::new();
	for (document_index, document) in documents.iter().enumerate() {
		if document.image_digest.is_some() || document.image_size.is_some() {
			return Err(Error::Invalid(
				"reference image metadata is read-only".into(),
			));
		}
		if document.text_digest.is_some() || document.text_size.is_some() {
			return Err(Error::Invalid(
				"reference text metadata is read-only".into(),
			));
		}
		if document.name.contains('\0') {
			return Err(Error::Invalid("reference document names and text must not contain NUL characters; decode text as UTF-8 before upload".into()));
		}
		if document.name.trim().is_empty() || document.name.len() > 255 {
			return Err(Error::Invalid("invalid reference document name".into()));
		}
		if let Some(bytes) = image_bytes(document)? {
			images.push(ValidatedImage {
				document_index,
				media_type: document.media_type.clone(),
				bytes,
			});
		} else if awaits_extraction(document) {
			validate_pending(document)?;
		} else {
			validate_text(document)?;
		}
	}
	Ok(images)
}

/// Whether a document was sent as an upload whose text the server extracts
/// after registration (#1168 decision 16). Only the server records an
/// original, so a submitted document never qualifies.
pub fn awaits_extraction(document: &ReferenceDocument) -> bool {
	document.original.is_some()
		&& document.data_base64.is_none()
		&& document.image_digest.is_none()
		&& !document.media_type.starts_with("image/")
}

/// A document waiting for its extraction carries no text yet, only a type the
/// extractor reads.
fn validate_pending(document: &ReferenceDocument) -> Result<()> {
	if !document.text.is_empty()
		|| document.pages.is_some()
		|| !document.bookmarks.is_empty()
		|| document.media_type != "text/plain"
			&& !crate::capabilities::extraction::visual_document(&document.media_type)
	{
		return Err(Error::Invalid(
			"an uploaded reference document must be PDF, DOCX, PPTX, XLSX or UTF-8 text".into(),
		));
	}
	Ok(())
}

/// A document that becomes extracted after registration, by its index in the
/// set, with the state its extraction starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewExtraction {
	pub document_index: usize,
	pub original: super::DocumentOriginal,
	pub media_type: String,
	pub state: extraction::ExtractionState,
}

/// The documents of a set whose originals the server keeps: an uploaded text
/// document starts `extracting`, an uploaded image is `ready` at once. Every
/// kept original has one, so reclaiming the object waits for its last row.
pub fn new_extractions(documents: &[ReferenceDocument]) -> Vec<NewExtraction> {
	documents
		.iter()
		.enumerate()
		.filter_map(|(document_index, document)| {
			let original = document.original.clone()?;
			Some(NewExtraction {
				document_index,
				original,
				media_type: document.media_type.clone(),
				state: if awaits_extraction(document) {
					extraction::ExtractionState::Extracting
				} else {
					extraction::ExtractionState::Ready
				},
			})
		})
		.collect()
}

/// Separate image bytes and extracted text from the source document identity
/// and run context. The stored record keeps each text's size and digest; the
/// text itself is stored apart (`stored_texts`), so a request that sends only
/// the table of contents never reads it (#624).
pub fn canonical_documents(
	documents: &[ReferenceDocument],
) -> Result<(Vec<ReferenceDocument>, Value)> {
	let images = validated_images(documents)?;
	let mut canonical = documents.to_vec();
	for document in canonical
		.iter_mut()
		.filter(|document| document.data_base64.is_none() && !awaits_extraction(document))
	{
		let text = std::mem::take(&mut document.text);
		document.text_size = Some(text.len() as u64);
		document.text_digest = Some(content_digest_bytes(text.as_bytes()));
	}
	let mut stored = Vec::with_capacity(images.len());
	for image in images {
		let document = &mut canonical[image.document_index];
		let bytes = document
			.data_base64
			.take()
			.expect("validated image has bytes");
		document.image_size = Some(image.bytes.len());
		document.image_digest = Some(content_digest_bytes(&image.bytes));
		stored.push(
			serde_json::json!({"document_index": image.document_index, "media_type": image.media_type, "size": image.bytes.len(), "sha256": document.image_digest, "data_base64": bytes}),
		);
	}
	Ok((canonical, Value::Array(stored)))
}

fn content_digest_bytes(bytes: &[u8]) -> String {
	format!("{:x}", Sha256::digest(bytes))
}

/// Validate the original bytes without putting them in context.
pub fn image_bytes(document: &ReferenceDocument) -> Result<Option<Vec<u8>>> {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let Some(encoded) = &document.data_base64 else {
		return Ok(None);
	};
	if !document.text.is_empty() {
		return Err(Error::Invalid(
			"a reference image carries no extracted text".into(),
		));
	}
	let bytes = STANDARD
		.decode(encoded)
		.map_err(|_| Error::Invalid("invalid reference image encoding".into()))?;
	crate::provider::validate_image(&document.media_type, &bytes)?;
	Ok(Some(bytes))
}

/// An image contributes only its name until the Agent opens the file.
/// A document loaded in
/// full carries its name, media type and text; stored-text bookkeeping stays
/// out of the request.
pub fn visible_documents(documents: &[ReferenceDocument]) -> Result<Value> {
	let mut visible = Vec::with_capacity(documents.len());
	for document in documents {
		if document.data_base64.is_some() || document.media_type.starts_with("image/") {
			visible.push(serde_json::json!({"name":document.name}));
		} else {
			let mut shown = document.clone();
			shown.text_size = None;
			shown.text_digest = None;
			// Where the original is stored is the server's bookkeeping, not
			// material for the model.
			shown.original = None;
			shown.upload_id = None;
			visible.push(serde_json::to_value(shown)?);
		}
	}
	Ok(Value::Array(visible))
}

/// Validate documents a person or package submits. The server resolves an
/// upload before this, and only it records where an original is stored, so a
/// submitted document carries neither.
pub fn validate(documents: &[ReferenceDocument]) -> Result<()> {
	validate_with_originals(documents, &[])
}

/// [`validate`] for a set where the server resolved the uploads at `uploaded`
/// and recorded their originals; no other document may name one.
pub fn validate_with_originals(documents: &[ReferenceDocument], uploaded: &[usize]) -> Result<()> {
	for (index, document) in documents.iter().enumerate() {
		let server_set = uploaded.contains(&index);
		if document.upload_id.is_some() || document.original.is_some() != server_set {
			return Err(Error::Invalid(
				"reference document uploads and originals are read-only".into(),
			));
		}
	}
	validated_images(documents).map(|_| ())
}

/// A text document has no size cap. A PDF may carry no text at all, such as
/// a scan without a text layer: its pages are read as images (#1168).
fn validate_text(d: &ReferenceDocument) -> Result<()> {
	if d.data_base64.is_some() {
		return Err(Error::Invalid("unexpected image in text validation".into()));
	}
	if d.name.contains('\0') || d.text.contains('\0') {
		return Err(Error::Invalid("reference document names and text must not contain NUL characters; decode text as UTF-8 before upload".into()));
	}
	let visual = d.media_type == "application/pdf"
		|| (d.original.is_some()
			&& crate::capabilities::extraction::visual_document(&d.media_type));
	if d.name.trim().is_empty()
		|| d.name.len() > 255
		|| (!visual && d.text.trim().is_empty())
		|| d.media_type != "text/plain"
			&& !crate::capabilities::extraction::visual_document(&d.media_type)
	{
		return Err(Error::Invalid(
			"invalid or empty reference document: use PDF, DOCX, PPTX, XLSX or UTF-8 text".into(),
		));
	}
	if d.bookmarks.iter().any(|bookmark| {
		bookmark.page == 0
			|| d.pages.is_some_and(|pages| bookmark.page > pages)
			|| bookmark.title.contains('\0')
	}) {
		return Err(Error::Invalid(
			"reference document bookmarks must point at one of its pages".into(),
		));
	}
	Ok(())
}

/// Extracted text kept apart from its document record, keyed by the
/// document's index in the set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredText {
	pub document_index: usize,
	pub size: u64,
	pub sha256: String,
	pub text: String,
}

/// The extracted texts of a validated set, for storage beside its canonical
/// records. Images carry no text and have no entry.
pub fn stored_texts(documents: &[ReferenceDocument]) -> Vec<StoredText> {
	documents
		.iter()
		.enumerate()
		.filter(|(_, document)| document.data_base64.is_none() && !awaits_extraction(document))
		.map(|(document_index, document)| StoredText {
			document_index,
			size: document.text.len() as u64,
			sha256: content_digest_bytes(document.text.as_bytes()),
			text: document.text.clone(),
		})
		.collect()
}

pub fn digest(value: &Value) -> String {
	format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}
pub mod delivery;
pub mod extraction;
#[cfg(test)]
mod tests;
