//! Run attachments are read under the existing caller-owned transaction.
use crate::Result;
use async_trait::async_trait;
use uuid::Uuid;
#[derive(Clone)]
pub struct MediaAttachment {
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub sha256: String,
	pub size_bytes: i64,
	pub content: Vec<u8>,
}
#[async_trait]
pub trait MediaAttachments: Send {
	async fn attachments(&mut self, thread: Uuid, message: Uuid) -> Result<Vec<MediaAttachment>>;
	/// Return a cached or newly generated immutable WAV representation.
	async fn wav_rendition(
		&mut self,
		thread: Uuid,
		attachment: &MediaAttachment,
	) -> Result<Vec<u8>>;
}
#[async_trait]
pub trait AuthorizedMediaScope: MediaAttachments {
	async fn authorize_message(&mut self, thread: Uuid, message: Uuid) -> Result<()>;
}

/// The native adapter retains authority and the selected Reference snapshot through all reads.
#[async_trait]
pub trait SelectedMediaScope: Send {
	async fn current_files(&mut self) -> Result<Vec<aidash_domain::media::SelectedFile>>;
	/// Return the verified digest and bytes of a single complete snapshot.
	async fn scratch_snapshot(
		&mut self,
		_path: &str,
		_max_bytes: u64,
	) -> Result<(String, Vec<u8>)> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	/// A selected Drive image and its path. The image is encoded as it is
	/// read, so the request holds one copy of it (#1168, ADR 0146).
	async fn drive_file(
		&mut self,
		_selection: &aidash_domain::media::DriveFileSelection,
	) -> Result<(String, aidash_domain::provider::ContentPart)> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	/// Whether this Run may see a page drawn from the original `digest` of a
	/// Reference Document of `source`: only Runs of that Agent version read its
	/// Reference Documents, and the original must be one of them.
	async fn reference_document_readable(
		&mut self,
		_source: &aidash_domain::media::ReferenceDocumentSource,
		_digest: &str,
	) -> Result<bool> {
		Ok(false)
	}
	/// The PNG of a page a `file_read` drew (#1168 decision 8), by its digest.
	async fn page_image(
		&mut self,
		_selection: &aidash_domain::media::PageImageSelection,
	) -> Result<Vec<u8>> {
		Err(crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	async fn read(&mut self, file: Uuid) -> Result<Vec<u8>>;
	/// Resolve a Thread Attachment under current message authority, or None if deleted.
	async fn thread_attachment(
		&mut self,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>>;
}
