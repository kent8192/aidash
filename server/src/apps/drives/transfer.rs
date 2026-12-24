//! Drive file transfer: direct uploads arrive through the shared resumable
//! upload endpoint (tus 1.0, ADR 0168) and are published here; downloads read
//! the stored bytes in ranges.
use super::repository::{self as db, Drive, Grant, Provenance, Publication};
use crate::{
	Error, Result, apps::execution::repositories::stored_files::StoredBlob,
	authorization::access::Access, store::Store,
};
use aidash_application::{drive::Change, ports::blob_store::BlobReader};
use aidash_domain::drive::{self, BaseVersion, PublishBase};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Publish a finished upload as a Drive file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DriveUploadSpec")]
pub struct UploadSpec {
	/// The upload's id, the last segment of its `Location`.
	pub upload_id: Uuid,
	pub path: String,
	pub base_version: BaseVersion,
	pub index: bool,
}

/// Publishes the upload's bytes at `spec.path` without copying them: the Drive
/// entry names the verified blob. Publishing the same upload again answers
/// with its original publication after checking the same input and current grant.
pub(super) async fn publish(
	access: &mut Access,
	drive: &Drive,
	grant: &Grant,
	mut spec: UploadSpec,
) -> Result<Publication> {
	spec.path = drive::path(&spec.path)?.to_owned();
	if !grant.authority().writes(&spec.path) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::DriveAccessDenied,
		));
	}
	let file = crate::apps::uploads::service::uploaded(access, spec.upload_id).await?;
	let path = spec.path;
	let claim = json!({
		"drive_id": drive.id, "path": path, "base_version": spec.base_version, "index": spec.index
	});
	if let Some(previous) = file.claim {
		let unconfirmed = || Error::Conflict("DRIVE_PUBLICATION_UNCONFIRMED".into());
		if previous != claim {
			// Older claims did not bind the base or indexing choice. Do not
			// infer either from a later manifest, or trust a partial match.
			if previous == json!({"drive_id": drive.id, "path": path}) {
				return Err(unconfirmed());
			}
			return Err(Error::Conflict("UPLOAD_CLAIMED".into()));
		}
		return db::publication_receipt(access.tx.as_mut(), drive, &grant.tenant, spec.upload_id)
			.await?
			.ok_or_else(unconfirmed);
	}
	let base = PublishBase::Paths(BTreeMap::from([(path.clone(), spec.base_version)]));
	let provenance = Provenance {
		author: &grant.person,
		requester: &grant.person,
		task_id: None,
		run_id: None,
		operation_id: Some(spec.upload_id),
		sources: None,
	};
	let media_type = if file.media_type == "application/octet-stream" {
		mime_guess::from_path(&path)
			.first_or_octet_stream()
			.to_string()
	} else {
		file.media_type
	};
	let changes = vec![Change::Put {
		path,
		digest: file.digest,
		size: i64::try_from(file.size).map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?,
		media_type,
		index: spec.index,
	}];
	let result = db::publish(
		access.tx.native_mut(),
		drive,
		grant,
		&base,
		changes,
		provenance,
	)
	.await?;
	if let Publication::Published { .. } = &result {
		crate::apps::uploads::service::claim(access, spec.upload_id, &claim).await?;
	}
	Ok(result)
}

/// Stream a file whose read the caller authorized in a transaction that has
/// ended.
pub(crate) async fn open(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	entry: &db::Entry,
	range: Option<std::ops::Range<u64>>,
) -> Result<BlobReader> {
	let size =
		u64::try_from(entry.file.size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
	StoredBlob::new(tenant, &entry.file.digest, size)
		.reader(store, outside, range)
		.await?
		.ok_or_else(|| Error::NotFound("Drive file bytes not found".into()))
}

/// An HTTP single range, normalized to the BlobStore's exclusive end.
pub(crate) fn byte_range(value: &str, size: u64) -> Option<std::ops::Range<u64>> {
	let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
	if start.is_empty() {
		let suffix = end.parse::<u64>().ok()?;
		return (size > 0 && suffix > 0).then(|| size.saturating_sub(suffix)..size);
	}
	let start = start.parse::<u64>().ok()?;
	let end = if end.is_empty() {
		size
	} else {
		end.parse::<u64>().ok()?.saturating_add(1).min(size)
	};
	(start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
	use super::byte_range;

	#[test]
	fn resumable_downloads_use_http_inclusive_end_and_clip_to_file_size() {
		assert_eq!(byte_range("bytes=8-9", 12), Some(8..10));
		assert_eq!(byte_range("bytes=10-99", 12), Some(10..12));
		assert_eq!(byte_range("bytes=8-", 12), Some(8..12));
		assert_eq!(byte_range("bytes=-4", 12), Some(8..12));
		assert_eq!(byte_range("bytes=12-", 12), None);
		assert_eq!(byte_range("bytes=8-7", 12), None);
	}
}
