//! Run attachments are read under the existing caller-owned transaction.
use crate::Result;
use aidash_domain::media::MediaHandle;
use async_trait::async_trait;
use uuid::Uuid;

/// Lightweight metadata for a Thread Attachment without loading its bytes.
#[derive(Clone)]
pub struct MediaAttachmentMeta {
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub sha256: String,
	pub size_bytes: i64,
	/// The first bytes, when they are at hand. Those of a stored object are not:
	/// the owner of the batch reads them with no transaction open (ADR 0234).
	pub header: Option<Vec<u8>>,
	pub source: aidash_domain::media::MediaSource,
}

#[derive(Clone)]
pub struct MediaAttachment {
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub sha256: String,
	pub size_bytes: i64,
	pub content: Vec<u8>,
}

/// Outcome of resolving a single `ModelMedia` selection to a [`MediaHandle`].
pub enum HandleResolution {
	Handle(String, Box<MediaHandle>),
	Unavailable,
	Unsupported,
}

impl HandleResolution {
	/// A resolved handle with its Run Message label.
	pub fn handle(label: String, handle: MediaHandle) -> Self {
		Self::Handle(label, Box::new(handle))
	}
}

/// Opened verified media stream held alive for the duration of HTTP upload.
pub struct OpenedMedia {
	pub reader: crate::ports::blob_store::BlobReader,
	pub size_bytes: u64,
	pub sha256: String,
	/// Keeps any disk-backed spool file alive and its capacity reserved until dropped.
	pub _guard: Option<Box<dyn Send + Sync>>,
}

/// The direct Home stopped serving a selected attachment while preparing
/// a request. No request bytes have left the worker. Resolve the selections
/// again so the model can be told which attachment is unavailable.
#[derive(Debug, thiserror::Error)]
#[error("remote Thread Attachment became unavailable before dispatch")]
pub struct RemoteAttachmentChanged;

/// Reopens [`MediaHandle`]s at HTTP dispatch and on retry after rechecking authority (ADR 0246).
#[async_trait]
pub trait MediaOpener: Send + Sync {
	/// Recheck current execution authority for `handle` on initial send, 401 retry,
	/// history replay, and worker restart.
	async fn recheck_authority(
		&self,
		outside: &mut crate::OutsideTx,
		handle: &MediaHandle,
	) -> Result<()>;

	/// Open a stream for `handle`. When `handle.requires_pre_egress_spool()` is true,
	/// implementations MUST copy to the disk-backed worker spool and verify exact
	/// byte length and SHA-256 BEFORE returning (zero bytes sent upstream on corruption).
	async fn open(
		&self,
		outside: &mut crate::OutsideTx,
		handle: &MediaHandle,
	) -> Result<OpenedMedia>;

	/// Open every handle of one request before any byte is sent. An
	/// implementation that spools reserves the request's whole spool need at
	/// once before opening any file (#1957 H8), so a request never waits for
	/// spool while holding part of it.
	async fn open_batch(
		&self,
		outside: &mut crate::OutsideTx,
		handles: &[&MediaHandle],
	) -> Result<Vec<OpenedMedia>> {
		let mut opened = Vec::with_capacity(handles.len());
		for handle in handles {
			opened.push(self.open(outside, handle).await?);
		}
		Ok(opened)
	}
}

/// An adapter gives its attachments as handles, through
/// [`Self::attachment_metas`], or as bytes, through [`Self::attachments`].
#[async_trait]
pub trait MediaAttachments: Send {
	async fn attachments(&mut self, _thread: Uuid, _message: Uuid) -> Result<Vec<MediaAttachment>> {
		Err(crate::Error::NotFound(
			"attachment bytes unavailable".into(),
		))
	}
	/// Return lightweight metadata + 12-byte magic header without loading full bytes.
	/// Returns `Ok(None)` when the adapter does not provide handle-mode reads.
	async fn attachment_metas(
		&mut self,
		_thread: Uuid,
		_message: Uuid,
	) -> Result<Option<Vec<MediaAttachmentMeta>>> {
		Ok(None)
	}
	/// Return a cached or newly generated immutable WAV representation.
	async fn wav_rendition(
		&mut self,
		_thread: Uuid,
		_attachment: &MediaAttachment,
	) -> Result<Vec<u8>> {
		Err(crate::Error::NotFound(
			"attachment bytes unavailable".into(),
		))
	}
	/// Return a [`MediaHandle`] for a cached or disk-spooled WAV rendition.
	async fn wav_rendition_handle(
		&mut self,
		_thread: Uuid,
		_meta: &MediaAttachmentMeta,
		_message_id: Uuid,
	) -> Result<Option<MediaHandle>> {
		Ok(None)
	}
}
#[async_trait]
pub trait AuthorizedMediaScope: MediaAttachments {
	async fn authorize_message(&mut self, thread: Uuid, message: Uuid) -> Result<()>;
}

/// The native adapter retains authority and the selected Reference snapshot through all reads.
#[async_trait]
pub trait SelectedMediaScope: Send {
	async fn current_files(
		&mut self,
		outside: &mut crate::OutsideTx,
	) -> Result<Vec<aidash_domain::media::SelectedFile>>;
	/// Resolve a single selection to a lightweight [`MediaHandle`] by validating
	/// authority, metadata, and the first 12 header bytes only (ADR 0246).
	async fn resolve_handle(
		&mut self,
		_outside: &mut crate::OutsideTx,
		_selection: &aidash_domain::media::ModelMedia,
		_files: &[aidash_domain::media::SelectedFile],
	) -> Result<HandleResolution> {
		Ok(HandleResolution::Unsupported)
	}
	/// Return the verified digest and bytes of a single complete snapshot.
	async fn scratch_snapshot(
		&mut self,
		_outside: &mut crate::OutsideTx,
		_path: &str,
		_max_bytes: u64,
	) -> Result<(String, Vec<u8>)> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// A selected Drive image and its path. The image is encoded as it is
	/// read, so the request holds one copy of it (#1168, ADR 0146).
	async fn drive_file(
		&mut self,
		_selection: &aidash_domain::media::DriveFileSelection,
	) -> Result<(String, aidash_domain::provider::ContentPart)> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Whether this Run may see a page drawn from the original `digest` of a
	/// Reference Document of `source`: only Runs of that Agent version read its
	/// Reference Documents, and the original must be one of them.
	async fn reference_document_readable(
		&mut self,
		_outside: &mut crate::OutsideTx,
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
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// A selected file's bytes, for an adapter that resolves it to no handle.
	async fn read(&mut self, _file: Uuid) -> Result<Vec<u8>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Resolve a Thread Attachment under current message authority, or None if deleted.
	async fn thread_attachment(
		&mut self,
		outside: &mut crate::OutsideTx,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>>;
}
