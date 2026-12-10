//! Private reference text invariants and immutable content identity.
use super::ReferenceDocument;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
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

/// Validated bytes remain ephemeral until the owning private row is written.
pub struct ValidatedImage {
	pub document_index: usize,
	pub media_type: String,
	pub bytes: Vec<u8>,
}

/// Validate the entire reference set before the first embedding request.
///
/// The set has no count, text or image byte cap (#1168): a large set is sent
/// as a table of contents (`delivery`), and the Tenant's storage bounds what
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
		document.text_digest = Some(crate::semantic::indexing::content_digest_bytes(
			text.as_bytes(),
		));
	}
	let mut stored = Vec::with_capacity(images.len());
	for image in images {
		let document = &mut canonical[image.document_index];
		let bytes = document
			.data_base64
			.take()
			.expect("validated image has bytes");
		document.image_size = Some(image.bytes.len());
		document.image_digest = Some(crate::semantic::indexing::content_digest_bytes(
			&image.bytes,
		));
		stored.push(
			serde_json::json!({"document_index": image.document_index, "media_type": image.media_type, "size": image.bytes.len(), "sha256": crate::semantic::indexing::content_digest_bytes(&image.bytes), "data_base64": bytes}),
		);
	}
	Ok((canonical, Value::Array(stored)))
}

/// A bounded vector collection belonging to one immutable Agent version.
/// Source bytes stay in the private documents, never in these points.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageCollection {
	pub agent_id: String,
	pub agent_version: String,
	pub embedding: super::Entry,
	pub points: Vec<ImagePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagePoint {
	pub document_index: usize,
	pub name: String,
	pub media_type: String,
	pub size: usize,
	pub digest: String,
	pub vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageMatch {
	pub document_index: usize,
	pub name: String,
	pub media_type: String,
	pub size: usize,
	pub digest: String,
	pub score: f64,
}

/// Rank matches from all private sources in the same pinned vector space.
pub fn rank_matches(
	mut matches: Vec<(super::bindings::QualifiedRef, ImageMatch)>,
	limit: usize,
) -> Vec<(super::bindings::QualifiedRef, ImageMatch)> {
	matches.sort_by(|(source_a, a), (source_b, b)| {
		b.score
			.total_cmp(&a.score)
			.then_with(|| source_a.cmp(source_b))
			.then_with(|| a.document_index.cmp(&b.document_index))
	});
	matches.truncate(limit);
	matches
}

/// Fit a separate reference list into the budget left by Thread results.
pub fn fit_reference_matches(
	matches: Vec<Value>,
	thread_tokens: usize,
	max_tokens: usize,
) -> (Vec<Value>, bool) {
	let available = max_tokens.saturating_sub(thread_tokens);
	let mut accepted = Vec::new();
	let mut truncated = false;
	for item in matches {
		accepted.push(item);
		let envelope =
			serde_json::json!({"reference_matches": &accepted, "reference_truncated":false});
		if crate::context::estimated_tokens(&envelope.to_string()) > available {
			accepted.pop();
			truncated = true;
			break;
		}
	}
	(accepted, truncated)
}

fn magnitude(vector: &[f32], dimensions: usize) -> Result<f64> {
	if vector.len() != dimensions || vector.iter().any(|value| !value.is_finite()) {
		return Err(Error::Invalid("invalid reference embedding vector".into()));
	}
	let magnitude = vector
		.iter()
		.map(|value| f64::from(*value).powi(2))
		.sum::<f64>()
		.sqrt();
	if !magnitude.is_finite() || magnitude == 0.0 {
		return Err(Error::Invalid("invalid reference embedding vector".into()));
	}
	Ok(magnitude)
}

impl ImageCollection {
	pub fn new(
		agent_id: &str,
		agent_version: &str,
		embedding: super::Entry,
		documents: &[ReferenceDocument],
		vectors: Vec<Vec<f32>>,
	) -> Result<Self> {
		if agent_id.is_empty()
			|| agent_id.len() > 100
			|| semver::Version::parse(agent_version).is_err()
			|| embedding.kind != "embedding"
			|| documents.is_empty()
		{
			return Err(Error::Invalid("invalid reference image collection".into()));
		}
		let config: crate::semantic::EmbeddingConfig =
			serde_json::from_value(embedding.config.clone())?;
		config.validate_parameters()?;
		if !config
			.inputs
			.contains(&crate::semantic::EmbeddingInputKind::Image)
		{
			return Err(Error::Invalid(
				"reference embedding does not accept images".into(),
			));
		}
		let images = validated_images(documents)?;
		if images.is_empty() || vectors.len() != images.len() {
			return Err(Error::Invalid(
				"invalid reference image embedding count".into(),
			));
		}
		let mut points = Vec::with_capacity(images.len());
		for (image, vector) in images.into_iter().zip(vectors) {
			magnitude(&vector, config.dimensions)?;
			points.push(ImagePoint {
				document_index: image.document_index,
				name: documents[image.document_index].name.clone(),
				media_type: image.media_type,
				size: image.bytes.len(),
				digest: crate::semantic::indexing::content_digest_bytes(&image.bytes),
				vector,
			});
		}
		Ok(Self {
			agent_id: agent_id.into(),
			agent_version: agent_version.into(),
			embedding,
			points,
		})
	}

	pub fn search(
		&self,
		agent_id: &str,
		agent_version: &str,
		query: &[f32],
		limit: usize,
	) -> Result<Vec<ImageMatch>> {
		if self.agent_id != agent_id
			|| self.agent_version != agent_version
			|| limit == 0
			|| limit > 8
		{
			return Err(Error::Invalid(
				"invalid reference collection scope or limit".into(),
			));
		}
		let config: crate::semantic::EmbeddingConfig =
			serde_json::from_value(self.embedding.config.clone())?;
		let query_norm = magnitude(query, config.dimensions)?;
		let mut matches = Vec::with_capacity(self.points.len());
		for point in &self.points {
			let norm = magnitude(&point.vector, config.dimensions)?;
			let dot = query
				.iter()
				.zip(&point.vector)
				.map(|(a, b)| f64::from(*a) * f64::from(*b))
				.sum::<f64>();
			matches.push(ImageMatch {
				document_index: point.document_index,
				name: point.name.clone(),
				media_type: point.media_type.clone(),
				size: point.size,
				digest: point.digest.clone(),
				score: dot / (query_norm * norm),
			});
		}
		matches.sort_by(|a, b| {
			b.score
				.total_cmp(&a.score)
				.then_with(|| a.document_index.cmp(&b.document_index))
		});
		matches.truncate(limit);
		Ok(matches)
	}

	/// Recheck the immutable Agent scope, pinned definition and image metadata
	/// before any stored vector can become a disclosed reference match.
	pub fn verify(
		&self,
		agent_id: &str,
		agent_version: &str,
		embedding: &super::Entry,
		documents: &[ReferenceDocument],
	) -> Result<()> {
		let config: crate::semantic::EmbeddingConfig =
			serde_json::from_value(embedding.config.clone())?;
		config.validate_parameters()?;
		if embedding.kind != "embedding"
			|| !config
				.inputs
				.contains(&crate::semantic::EmbeddingInputKind::Image)
		{
			return Err(Error::Invalid(
				"reference embedding does not accept images".into(),
			));
		}
		let valid_points = self.points.iter().all(|point| {
			let Some(document) = documents.get(point.document_index) else {
				return false;
			};
			document.data_base64.is_none()
				&& document.media_type.starts_with("image/")
				&& document.name == point.name
				&& document.media_type == point.media_type
				&& document.image_size == Some(point.size)
				&& document.image_digest.as_deref() == Some(point.digest.as_str())
				&& magnitude(&point.vector, config.dimensions).is_ok()
		});
		let image_count = documents
			.iter()
			.filter(|d| d.image_digest.is_some())
			.count();
		if self.points.is_empty()
			|| self.agent_id != agent_id
			|| self.agent_version != agent_version
			|| serde_json::to_value(&self.embedding)? != serde_json::to_value(embedding)?
			|| self.points.len() != image_count
			|| !valid_points
			|| self
				.points
				.windows(2)
				.any(|points| points[0].document_index >= points[1].document_index)
		{
			return Err(Error::Invalid(
				"reference image collection changed; register a new agent version".into(),
			));
		}
		Ok(())
	}
}

/// Validate the original bytes without putting them in a vector or context.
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

/// Text remains available as before; an image contributes only its name
/// until the Agent explicitly opens a retrieved match. A document loaded in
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
			sha256: crate::semantic::indexing::content_digest_bytes(document.text.as_bytes()),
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
