//! Bytes of a posted attachment. A transaction decides who may read them; they
//! are read after it has ended (ADR 0234).
use crate::{Error, Result, apps::execution::repositories::stored_files::StoredBlob, store::Store};
use aidash_application::{
	OutsideTx,
	ports::{
		blob_store::BlobReader,
		semantic::{ImageBytes, PlannedImage},
	},
};
use aidash_domain::threads::channels::AttachmentState;
use sha2::{Digest as _, Sha256};
use std::ops::Range;
use uuid::Uuid;

/// One attachment whose read was authorized.
#[derive(Clone, Debug)]
pub(crate) struct AttachmentBytes {
	digest: String,
	size: u64,
	place: Place,
}

#[derive(Clone, Debug)]
enum Place {
	/// A legacy attachment keeps its bytes in its row.
	Row(Vec<u8>),
	Object(StoredBlob),
}

impl AttachmentBytes {
	pub(crate) fn of(tenant: &str, attachment: &AttachmentState) -> Result<Self> {
		Self::new(
			tenant,
			&attachment.sha256,
			attachment.size_bytes,
			attachment.object_id,
			attachment.content.as_ref(),
		)
	}

	fn new(
		tenant: &str,
		digest: &str,
		size: i64,
		object: Option<Uuid>,
		content: Option<&Vec<u8>>,
	) -> Result<Self> {
		let size = u64::try_from(size).map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		Ok(Self {
			digest: digest.to_owned(),
			size,
			place: match (object, content) {
				(Some(id), _) => Place::Object(StoredBlob::object(tenant, id, digest, size)),
				(None, Some(content)) => Place::Row(content.clone()),
				(None, None) => return Err(unavailable()),
			},
		})
	}

	pub(crate) fn digest(&self) -> &str {
		&self.digest
	}

	/// One part of the attachment, so a large one is sent without holding it
	/// whole (#1168 decision 13). The receiver checks the whole attachment's
	/// digest once every part has arrived.
	pub(crate) async fn range(
		&mut self,
		store: &Store,
		outside: &mut OutsideTx,
		range: Range<u64>,
	) -> Result<Vec<u8>> {
		if range.start > range.end || range.end > self.size {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		match &mut self.place {
			Place::Row(content) => content
				.get(range.start as usize..range.end as usize)
				.map(<[u8]>::to_vec)
				.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into())),
			Place::Object(blob) => blob
				.read(store, outside, range)
				.await?
				.ok_or_else(unavailable),
		}
	}

	/// The whole attachment, checked against its digest.
	pub(crate) async fn read(mut self, store: &Store, outside: &mut OutsideTx) -> Result<Vec<u8>> {
		let bytes = self.range(store, outside, 0..self.size).await?;
		if bytes.len() as u64 != self.size || format!("{:x}", Sha256::digest(&bytes)) != self.digest
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(bytes)
	}

	/// The attachment as a stream, which the receiver checks.
	pub(crate) async fn reader(self, store: &Store, outside: &mut OutsideTx) -> Result<BlobReader> {
		match self.place {
			Place::Row(content) => Ok(Box::pin(std::io::Cursor::new(content))),
			Place::Object(blob) => blob
				.reader(store, outside, None)
				.await?
				.ok_or_else(unavailable),
		}
	}
}

/// Read a posted image the semantic index or a query planned to use.
pub(crate) async fn read_image(
	store: &Store,
	outside: &mut OutsideTx,
	image: &PlannedImage,
) -> aidash_application::Result<Vec<u8>> {
	let (tenant, object, content) = match &image.bytes {
		ImageBytes::Row(content) => ("", None, Some(content)),
		ImageBytes::Object { tenant, id } => (tenant.as_str(), Some(*id), None),
	};
	AttachmentBytes::new(tenant, &image.sha256, image.size, object, content)?
		.read(store, outside)
		.await
		.map_err(Into::into)
}

fn unavailable() -> Error {
	Error::NotFound("attachment unavailable".into())
}
