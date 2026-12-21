//! Reference Documents from finished uploads (#1168 decisions 7, 16, 17).
//!
//! A person sends each original through tus (ADR 0168). Registration only
//! looks the upload up and records where the original is stored; the
//! extraction worker below then extracts it on the Runner, as Reference files
//! and Drive indexing are, so a book never holds the registration request
//! open and nothing is extracted in the browser. Runs of the Agent version
//! start once every document is extracted.
//!
//! No database transaction is open while an original is read or extracted:
//! each upload is looked up in a short transaction of its own, the worker
//! holds its claim by a lease it renews, and a result is stored in a short
//! transaction that still finds the claim.
use crate::{
	Error, Result,
	apps::{
		execution::capabilities::services::extraction,
		registry::models::extraction_records::{self, Claimed},
		uploads::service as uploads,
	},
	authorization::{access::Access, identity::SubjectIdentity},
	store::Store,
};
use aidash_application::{
	capabilities::{extraction::OriginalSource, multipart::PATCH_BYTES},
	tenancy::TenancyScope,
};
use aidash_domain::{
	capabilities::references::lifecycle::{Readability, readability},
	registry::{
		Bookmark, DocumentOriginal, ReferenceDocument,
		knowledge::extraction::{Attempt, ExtractionDetails, Settlement, settle},
	},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use uuid::Uuid;

/// The key of the claim a Reference Document records on the upload it takes.
const CLAIM: &str = "reference_document";

/// The most text one Reference Document keeps. Its text is stored whole in one
/// row of `agent_knowledge_texts` and held whole in API memory while it is
/// stored. PostgreSQL allocates at most 1 GiB at once (`MaxAllocSize`), for
/// the bound parameter, the stored value and each copy made while it is read
/// back, so a value near 1 GiB fails in the database however much memory the
/// API has. A quarter of it keeps every copy clear of that (ADR 0146: a fixed
/// resource, not a setting). A longer text belongs in a Reference file or a
/// Drive file, which keep their text as an object read in parts.
const TEXT_BYTES: u64 = 256 * 1024 * 1024;

/// The largest image a Reference Document keeps. An image is decoded and
/// stored whole, in API memory and in one row of `agent_knowledge_images`.
/// Like a Thread Attachment image decoded for its dimensions (ADR 0168), one
/// larger than one upload part ([`PATCH_BYTES`], whose basis is API memory,
/// #1117) is not read whole in the API.
const IMAGE_BYTES: u64 = PATCH_BYTES as u64;

use aidash_domain::capabilities::extraction::{DOCX, PDF, PPTX, XLSX, visual_document};
const TEXT: &str = "text/plain";

/// How long a worker's claim on an extraction lasts without renewal. It is
/// renewed while the Runner works, so it bounds only how soon a crashed
/// worker's extraction is taken up again.
const LEASE_SECONDS: i64 = 600;
/// How often a held claim is renewed: well inside its lease.
const RENEW: Duration = Duration::from_secs(120);

const MAINTENANCE: TenancyScope = TenancyScope::Deployment(
	aidash_application::tenancy::DeploymentScopeReason::CapabilityMaintenance,
);

/// The uploads a set of documents came from, by document index.
#[derive(Debug, Default)]
pub(crate) struct Uploads(Vec<(usize, Uuid, DocumentOriginal)>);

impl Uploads {
	/// Where each uploaded original is stored, by document index.
	pub(crate) fn originals(&self) -> impl Iterator<Item = (usize, DocumentOriginal)> + '_ {
		self.0
			.iter()
			.map(|(index, _, original)| (*index, original.clone()))
	}

	/// Take every upload in the registration's change transaction: its bytes
	/// become a `reference_document` object, which the document's extraction
	/// row names. Returns those objects by document index. An upload another
	/// registration already took for the same original gets an object of its
	/// own for the same bytes.
	pub(crate) async fn take(
		&self,
		store: &Store,
		access: &mut Access,
	) -> Result<BTreeMap<usize, Uuid>> {
		let mut objects = BTreeMap::new();
		for (index, upload, original) in &self.0 {
			let file = uploads::uploaded(store, access, *upload).await?;
			let object = match &file.claim {
				Some(claim) if claimed(claim).as_ref() == Some(original) => {
					let tenant = access.identity.tenant.clone();
					store
						.capabilities
						.adopt_blob(
							access.tx.as_mut(),
							&tenant,
							"reference_document",
							&original.digest,
							original.size,
						)
						.await?
				}
				Some(_) => return Err(Error::Conflict("UPLOAD_CLAIMED".into())),
				None => {
					uploads::adopt(
						store,
						access,
						*upload,
						"reference_document",
						&json!({ CLAIM: original }),
					)
					.await?
					.0
				}
			};
			objects.insert(*index, object);
		}
		Ok(objects)
	}
}

/// The original a Reference Document's claim names.
fn claimed(claim: &Value) -> Option<DocumentOriginal> {
	serde_json::from_value(claim.get(CLAIM)?.clone()).ok()
}

/// Look up every document sent as an upload. An image is read now, as the
/// image path keeps its bytes; any other document records its type and waits
/// for the extraction worker. Documents sent with their text are left as they
/// are.
pub(crate) async fn resolve(
	store: &Store,
	identity: &SubjectIdentity,
	documents: &mut [ReferenceDocument],
) -> Result<Uploads> {
	let mut taken = Uploads::default();
	for (index, document) in documents.iter_mut().enumerate() {
		let Some(upload) = document.upload_id.take() else {
			continue;
		};
		if document.original.is_some()
			|| !document.text.is_empty()
			|| document.data_base64.is_some()
			|| document.pages.is_some()
			|| !document.bookmarks.is_empty()
		{
			return Err(Error::Invalid(
				"a Reference Document sent as an upload carries only its name and upload_id".into(),
			));
		}
		let mut access = Access::begin(store, identity).await?;
		let found = uploads::uploaded(store, &mut access, upload).await;
		let file = access.finish(found).await?;
		let original = match &file.claim {
			None => DocumentOriginal {
				digest: file.digest.clone(),
				size: file.size,
			},
			// A replay of a registration that took this upload reads the
			// original it kept.
			Some(claim) => {
				claimed(claim).ok_or_else(|| Error::Conflict("UPLOAD_CLAIMED".into()))?
			}
		};
		let mut source =
			extraction::BlobSource::new(store, &identity.tenant, &original.digest, original.size)
				.await?;
		let head = source.read_part(0).await?;
		if let Some(media_type) = aidash_domain::provider::detect_image(&head) {
			// Refused before any more of it is read.
			if original.size > IMAGE_BYTES {
				return Err(image_too_large(document));
			}
			// An image is kept whole, as the image path stores it; the
			// provider's own limits apply when the set is validated.
			let bytes = read_all(&mut source, head, original.size).await?;
			document.media_type = media_type.to_owned();
			document.data_base64 = Some(STANDARD.encode(bytes));
		} else {
			document.media_type = if head.starts_with(b"%PDF-") {
				PDF
			} else if head.starts_with(b"PK\x03\x04") {
				match document
					.name
					.rsplit_once('.')
					.map(|(_, ext)| ext.to_ascii_lowercase())
					.as_deref()
				{
					Some("docx") => DOCX,
					Some("pptx") => PPTX,
					_ => XLSX,
				}
			} else {
				TEXT
			}
			.to_owned();
		}
		taken.0.push((index, upload, original));
	}
	Ok(taken)
}

/// The rest of an original after `head`, read in parts. A text or image is
/// stored whole, so it is held whole here once; the caller bounds its size
/// first.
async fn read_all(
	source: &mut extraction::BlobSource,
	head: Vec<u8>,
	size: u64,
) -> Result<Vec<u8>> {
	let mut bytes = head;
	while (bytes.len() as u64) < size {
		let part = source.read_part(bytes.len() as u64).await?;
		if part.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		bytes.extend_from_slice(&part);
	}
	Ok(bytes)
}

fn image_too_large(document: &ReferenceDocument) -> Error {
	Error::Invalid(format!(
		"REFERENCE_DOCUMENT_TOO_LARGE: {}: an image is decoded and stored whole, so one past {IMAGE_BYTES} bytes (one upload part, which API memory bounds) is not kept as a Reference Document; add it as a Reference file or a Drive file instead",
		document.name
	))
}

/// Why a text past [`TEXT_BYTES`] is not kept.
fn text_too_large() -> Attempt {
	Attempt::Unreadable(format!(
		"REFERENCE_DOCUMENT_TOO_LARGE: its text passes the {TEXT_BYTES} bytes one Reference Document keeps in one database field; add it as a Reference file or a Drive file instead"
	))
}

/// Extract one claimed original. Only what the document itself causes makes
/// it unreadable; anything else leaves it to be tried again.
pub async fn extract(store: &Store, claimed: &Claimed) -> Attempt {
	let source = extraction::BlobSource::new(
		store,
		&claimed.tenant,
		&claimed.original.digest,
		claimed.original.size,
	)
	.await;
	let mut source = match source {
		Ok(source) => source,
		Err(error) => return unavailable(&error),
	};
	if visual_document(&claimed.media_type) {
		let result = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				extraction::extract_text(store, outside, &claimed.tenant, &mut source, TEXT_BYTES)
					.await
			}),
		)
		.await;
		return match result {
			Ok((extracted, text)) => attempt(extracted, text.bytes),
			Err(Error::Conflict(code)) if code == "EXTRACTION_FAILED" => {
				Attempt::Unreadable("extraction_failed".into())
			}
			Err(Error::Invalid(code)) if code == "TEXT_TOO_LARGE" => text_too_large(),
			Err(Error::NotFound(_)) => Attempt::Unreadable("the original is unavailable".into()),
			Err(error) => unavailable(&error),
		};
	}
	if claimed.original.size > TEXT_BYTES {
		return text_too_large();
	}
	let head = match source.read_part(0).await {
		Ok(head) => head,
		Err(error) => return unavailable(&Error::from(error)),
	};
	match read_all(&mut source, head, claimed.original.size).await {
		Ok(bytes) if readability(&bytes) == Readability::Text => Attempt::Extracted {
			text: String::from_utf8(bytes).unwrap_or_default(),
			details: ExtractionDetails::default(),
		},
		Ok(_) => Attempt::Unreadable("not UTF-8 text".into()),
		Err(error) => unavailable(&error),
	}
}

/// Why an extraction waits, as a fixed code a person and the model may see;
/// the error itself goes to the server log only.
fn unavailable(error: &Error) -> Attempt {
	tracing::warn!(%error, "Reference Document extraction waits");
	let text = error.to_string();
	let code = if text.contains("runner_disk_full") || text.contains("disk full") {
		"runner_disk_full"
	} else if text.contains("CAPABILITIES_DISABLED") {
		"capabilities_disabled"
	} else if text.contains("STORAGE_QUOTA") || text.contains("object_storage_full") {
		"storage_full"
	} else {
		"runner_unavailable"
	};
	Attempt::Unavailable(code.into())
}

/// What a finished Runner extraction means for a Reference Document. A PDF
/// without a text layer is kept: its pages are read as images.
fn attempt(
	extracted: aidash_application::capabilities::extraction::Extracted,
	text: Vec<u8>,
) -> Attempt {
	let summary = extracted.summary;
	if !matches!(summary.state.as_str(), "ready" | "non_extractable") {
		return Attempt::Unreadable(summary.state);
	}
	if text.len() as u64 > TEXT_BYTES {
		return text_too_large();
	}
	let text = if extracted.text {
		match String::from_utf8(text) {
			Ok(text) => text,
			Err(_) => return Attempt::Unreadable("text is not UTF-8".into()),
		}
	} else {
		String::new()
	};
	let bookmarks = extracted
		.bookmarks
		.into_iter()
		.filter_map(|bookmark| {
			let page = bookmark.page.filter(|page| {
				*page >= 1 && summary.page_count.is_none_or(|pages| *page <= pages)
			})?;
			Some(Bookmark {
				title: bookmark.title.replace('\0', ""),
				page,
				level: 0,
			})
		})
		.collect();
	Attempt::Extracted {
		text,
		details: ExtractionDetails {
			pages: summary.page_count,
			pages_without_text: summary.pages_without_text,
			skipped_pages: summary.skipped_pages,
			bookmarks,
			bookmarks_omitted: extracted.bookmarks_omitted,
		},
	}
}

/// Claim one waiting extraction, run it holding the claim, and store what it
/// settled to. `false` when nothing waits.
pub async fn work_once(
	store: &Store,
	extract: impl AsyncFnOnce(&Claimed) -> Attempt,
) -> Result<bool> {
	let lease = chrono::Duration::seconds(LEASE_SECONDS);
	let Some(mut claimed) = store
		.pool
		.atomic(&MAINTENANCE, async |tx| {
			extraction_records::claim(tx, lease).await
		})
		.await?
	else {
		return Ok(false);
	};
	let held = claimed.clone();
	let running = extract(&held);
	tokio::pin!(running);
	let mut renew = tokio::time::interval(RENEW);
	renew.tick().await;
	let attempt = loop {
		tokio::select! {
			attempt = &mut running => break attempt,
			_ = renew.tick() => {
				let renewed = store
					.pool
					.atomic(&MAINTENANCE, async |tx| extraction_records::renew(tx, &mut claimed, lease).await)
					.await?;
				if !renewed {
					// Another worker took it over; its result counts.
					return Ok(true);
				}
			}
		}
	};
	let tenant = TenancyScope::tenant(&claimed.tenant)?;
	let settled = settle(attempt);
	let stored = store
		.pool
		.atomic(&tenant, async |tx| match settled {
			Settlement::Ready { text, details } => {
				extraction_records::ready(tx, &claimed, text, &details).await
			}
			Settlement::Failed(reason) => {
				extraction_records::unfinished(tx, &claimed, &reason, false).await
			}
			Settlement::Retry(reason) => {
				extraction_records::unfinished(tx, &claimed, &reason, true).await
			}
		})
		.await;
	if let Err(error) = stored {
		// What was extracted could not be stored. Left as it is, the claim
		// would lapse and the extraction start again at once, without end;
		// counted as a wait, it is tried again after the next backoff.
		tracing::warn!(%error, "a Reference Document extraction could not be stored");
		store
			.pool
			.atomic(&tenant, async |tx| {
				extraction_records::unfinished(tx, &claimed, "storage_unavailable", true).await
			})
			.await?;
	}
	Ok(true)
}

/// The extraction worker: it shares the capability worker's lifetime and
/// resumes from the stored rows after a restart.
pub(crate) async fn run(
	store: Store,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	while !*stopping.borrow() {
		loop {
			match work_once(&store, async |claimed| extract(&store, claimed).await).await {
				Ok(true) if !*stopping.borrow() => continue,
				Ok(_) => break,
				Err(error) => {
					tracing::warn!(%error, "Reference Document extraction will retry");
					break;
				}
			}
		}
		tokio::select! {
			_ = stopping.changed() => {},
			_ = tokio::time::sleep(Duration::from_secs(2)) => {},
		}
	}
	Ok(())
}

#[cfg(test)]
#[path = "reference_documents/tests.rs"]
mod tests;
