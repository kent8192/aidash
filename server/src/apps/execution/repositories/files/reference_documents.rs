//! An Agent version's Reference Documents as files its own Runs read in scope
//! `reference_documents` (#624). The documents come from the Run's admitted
//! Binding snapshot, so a Run of another Agent version never sees them.
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::{
	capabilities::operations::{FileScope, MountedFile},
	registry::{
		Entry, ReferenceDocument,
		bindings::{
			BindingSnapshot,
			sources::{NativeSource, validate_definition},
		},
		knowledge::{self, delivery::Listed},
	},
};
use serde_json::json;

/// Media type of a Reference Document's extracted text.
const TEXT_MEDIA_TYPE: &str = "text/plain; charset=utf-8";

/// The stored records of one private Source, checked against the digest its
/// definition pins.
async fn stored(access: &mut Access, source: &Entry) -> Result<Vec<ReferenceDocument>> {
	let Some(descriptor) = validate_definition(source)? else {
		return Ok(Vec::new());
	};
	let NativeSource::PrivateReferences { digest } = descriptor.source else {
		return Ok(Vec::new());
	};
	let documents =
		crate::apps::registry::models::transaction_records::documents(&mut **access.tx, source)
			.await?
			.ok_or_else(|| {
				Error::NotFound("private documents are unavailable on this node".into())
			})?;
	if knowledge::digest(&documents) != digest {
		return Err(Error::Conflict("private document digest mismatch".into()));
	}
	Ok(serde_json::from_value(documents)?)
}

/// The documents of one private Source as a Run sees them: each uploaded one
/// with what its extraction found (#1168).
async fn listed(access: &mut Access, source: &Entry) -> Result<Vec<Listed>> {
	let mut items = Listed::all(&source.id, &source.version, stored(access, source).await?);
	for (index, extraction) in
		crate::apps::registry::models::extraction_records::read_in(&mut **access.tx, source).await?
	{
		if let Some(item) = items.get_mut(index) {
			item.with_extraction(extraction);
		}
	}
	Ok(items)
}

fn mounted(item: &Listed) -> MountedFile {
	let document = &item.document;
	MountedFile {
		file_id: item.file_id(),
		path: document.name.clone(),
		digest: document.text_digest.clone().unwrap_or_else(|| {
			aidash_domain::semantic::indexing::content_digest_bytes(document.text.as_bytes())
		}),
		size: item.text_bytes(),
		media_type: TEXT_MEDIA_TYPE.into(),
		scope: FileScope::ReferenceDocuments,
		provenance: json!({
			"kind": "reference_document",
			"source": {"id": item.source_id, "version": item.source_version},
			"index": item.index,
			"name": document.name,
			"media_type": document.media_type,
			"pages": document.pages,
			"original": document.original,
		}),
	}
}

/// Every text Reference Document of the snapshot's private Sources, OnDemand
/// ones included.
pub(crate) async fn files(
	access: &mut Access,
	snapshot: &BindingSnapshot,
) -> Result<Vec<MountedFile>> {
	let mut files = Vec::new();
	for source in aidash_application::registry::personal::readable_sources(&snapshot.bindings)? {
		// A document whose extraction failed has no text to read.
		files.extend(
			listed(access, &source)
				.await?
				.iter()
				.filter(|item| !item.is_image() && item.readable())
				.map(mounted),
		);
	}
	Ok(files)
}

/// The document a file of [`files`] names, found again in the snapshot.
async fn document(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	file: &MountedFile,
) -> Result<(Entry, Listed)> {
	let unavailable = || Error::NotFound("file unavailable".into());
	let id = file.provenance["source"]["id"]
		.as_str()
		.ok_or_else(unavailable)?;
	let version = file.provenance["source"]["version"]
		.as_str()
		.ok_or_else(unavailable)?;
	let index = file.provenance["index"]
		.as_u64()
		.and_then(|index| usize::try_from(index).ok())
		.ok_or_else(unavailable)?;
	let source = aidash_application::registry::personal::readable_sources(&snapshot.bindings)?
		.into_iter()
		.find(|source| source.id == id && source.version == version)
		.ok_or_else(unavailable)?;
	let item = listed(access, &source)
		.await?
		.into_iter()
		.nth(index)
		.filter(|item| !item.is_image() && item.readable() && item.file_id() == file.file_id)
		.ok_or_else(unavailable)?;
	if mounted(&item).digest != file.digest {
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	Ok((source, item))
}

/// Up to `limit` bytes of a document's text from `offset`. A stored text is
/// read in that range only.
pub(crate) async fn range(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	file: &MountedFile,
	offset: u64,
	limit: u64,
) -> Result<Vec<u8>> {
	let (source, item) = document(access, snapshot, file).await?;
	if offset > item.text_bytes() {
		return Err(Error::Invalid("INVALID_READ_RANGE".into()));
	}
	if item.document.text_digest.is_none() {
		let bytes = item.document.text.as_bytes();
		let start =
			usize::try_from(offset).map_err(|_| Error::Invalid("INVALID_READ_RANGE".into()))?;
		let end = bytes
			.len()
			.min(start.saturating_add(usize::try_from(limit).unwrap_or(usize::MAX)));
		return Ok(bytes[start..end].to_vec());
	}
	let bytes = crate::apps::registry::models::transaction_records::text_range(
		&mut **access.tx,
		&source,
		item.index,
		offset,
		limit,
	)
	.await?
	.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
	let expected = item.text_bytes().saturating_sub(offset).min(limit);
	if bytes.len() as u64 != expected {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(bytes)
}

/// The stored original of a document of [`files`], which its page images are
/// drawn from (#1168 decision 8). A document registered with inline text has
/// none.
pub(crate) async fn original(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	file: &MountedFile,
) -> Result<aidash_domain::registry::DocumentOriginal> {
	let (_, item) = document(access, snapshot, file).await?;
	item.document.original.ok_or_else(|| {
		Error::Invalid(
			"PAGE_IMAGE_UNSUPPORTED: this Reference Document has no uploaded original".into(),
		)
	})
}

/// Whether one of the snapshot's Reference Documents has this original, so a
/// page drawn from it belongs to the Run's own Agent version (#1168 decision 15).
pub(crate) async fn holds_original(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	digest: &str,
) -> Result<bool> {
	for source in aidash_application::registry::personal::readable_sources(&snapshot.bindings)? {
		if stored(access, &source).await?.iter().any(|document| {
			document
				.original
				.as_ref()
				.is_some_and(|original| original.digest == digest)
		}) {
			return Ok(true);
		}
	}
	Ok(false)
}

/// A document's whole text, for a search that reads every line of it.
pub(crate) async fn text(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	file: &MountedFile,
) -> Result<Vec<u8>> {
	let size = file.size;
	let bytes = range(access, snapshot, file, 0, size).await?;
	if aidash_domain::semantic::indexing::content_digest_bytes(&bytes) != file.digest {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(bytes)
}
