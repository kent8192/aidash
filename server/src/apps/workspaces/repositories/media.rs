//! Native attachment reads retain position/id order and the original transaction.
use crate::{Result as NativeResult, apps::identity::services::access::Access, store::Store};
use aidash_application::{
	Result,
	ports::execution::media::{AuthorizedMediaScope, MediaAttachment, MediaAttachments},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use uuid::Uuid;

struct Attachment {
	id: Uuid,
	filename: String,
	media_type: String,
	sha256: String,
	size_bytes: i64,
	content: Option<Vec<u8>>,
	object_id: Option<Uuid>,
	message_id: Option<Uuid>,
}
crate::native_record!(Attachment {
	id,
	filename,
	media_type,
	sha256,
	size_bytes,
	content,
	object_id,
	message_id
});
struct Rendition {
	sha256: String,
	size_bytes: i64,
	wav_object_id: Option<Uuid>,
	wav_sha256: Option<String>,
	wav_size_bytes: Option<i64>,
}
crate::native_record!(Rendition {
	sha256,
	size_bytes,
	wav_object_id,
	wav_sha256,
	wav_size_bytes
});
pub(crate) struct ScopedMedia<'a> {
	pub(crate) access: &'a mut Access,
	pub(crate) store: &'a Store,
	pub(crate) pending: Option<(Uuid, Vec<Uuid>, String)>,
}
#[async_trait]
impl MediaAttachments for ScopedMedia<'_> {
	async fn attachments(&mut self, thread: Uuid, message: Uuid) -> Result<Vec<MediaAttachment>> {
		let result: NativeResult<Vec<MediaAttachment>> = async {
			let mut select = Query::select();
			select
				.columns(
					[
						"id",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"content",
						"object_id",
						"message_id",
					]
					.map(Alias::new),
				)
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)));
			let pending = self.pending.as_ref().filter(|(id, _, _)| *id == message);
			if let Some((_, ids, principal)) = pending {
				// No count cap (#1168 decision 12): only empty or repeated ids are invalid.
				if ids.is_empty()
					|| ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
				{
					return Err(crate::Error::Invalid("invalid attachment ids".into()));
				}
				select
					.and_where(
						Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)),
					)
					.and_where(
						Expr::col(Alias::new("uploaded_by")).eq(Expr::value(principal.clone())),
					);
			} else {
				select
					.and_where(Expr::col(Alias::new("message_id")).eq(Expr::value(message)))
					.order_by(Alias::new("position"), Order::Asc)
					.order_by(Alias::new("id"), Order::Asc);
			}
			let query = select.to_string(PostgresQueryBuilder);
			let mut rows: Vec<Attachment> = crate::database::native::query_as(&query)
				.columns(&[
					"id",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"content",
					"object_id",
					"message_id",
				])
				.fetch_all(&mut **self.access.tx)
				.await?;
			if let Some((_, ids, _)) = pending {
				if rows
					.iter()
					.any(|row| row.message_id.is_some_and(|id| id != message))
				{
					return Err(crate::Error::Conflict(
						"attachment is already linked to another message".into(),
					));
				}
				if rows.len() != ids.len() {
					return Err(crate::Error::NotFound("attachment unavailable".into()));
				}
				rows.sort_by_key(|row| {
					ids.iter()
						.position(|id| *id == row.id)
						.unwrap_or(usize::MAX)
				});
			}
			let mut attachments = Vec::with_capacity(rows.len());
			for row in rows {
				let content = if let Some(id) = row.object_id {
					read_attachment_object(self.store, self.access, id, &row.sha256, row.size_bytes)
						.await?
				} else {
					row.content
						.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?
				};
				attachments.push(MediaAttachment {
					id: row.id,
					filename: row.filename,
					media_type: row.media_type,
					sha256: row.sha256,
					size_bytes: row.size_bytes,
					content,
				});
			}
			Ok(attachments)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn wav_rendition(
		&mut self,
		thread: Uuid,
		attachment: &MediaAttachment,
	) -> Result<Vec<u8>> {
		let result: NativeResult<Vec<u8>> = async {
			let query = Query::select()
				.columns(
					[
						"sha256",
						"size_bytes",
						"wav_object_id",
						"wav_sha256",
						"wav_size_bytes",
					]
					.map(Alias::new),
				)
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(attachment.id)))
				.to_string(PostgresQueryBuilder);
			let row: Option<Rendition> = crate::database::native::query_as(&query)
				.columns(&[
					"sha256",
					"size_bytes",
					"wav_object_id",
					"wav_sha256",
					"wav_size_bytes",
				])
				.fetch_optional(&mut **self.access.tx)
				.await?;
			let row = row.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?;
			if row.sha256 != attachment.sha256 || row.size_bytes != attachment.size_bytes {
				return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			if let (Some(id), Some(digest), Some(size)) =
				(row.wav_object_id, row.wav_sha256, row.wav_size_bytes)
			{
				return read_attachment_object(self.store, self.access, id, &digest, size).await;
			}
			// Decode before taking the attachment row lock. Concurrent requests can
			// render independently; only the winner stores an object.
			let bytes = crate::apps::workspaces::services::attachments::render_wav(
				&attachment.media_type,
				&attachment.content,
			)
			.await?;
			// Commit each cache write independently, so later decodes never retain
			// an earlier attachment's row lock. The outer Access keeps its policy and
			// credential locks meanwhile, so inherit them instead of queuing a second
			// shared lock behind a waiting policy update or revocation.
			let mut cache_access = Access::under_lease(self.access).await?;
			let cached: NativeResult<Vec<u8>> = async {
				let locked = Query::select()
					.columns(
						[
							"sha256",
							"size_bytes",
							"wav_object_id",
							"wav_sha256",
							"wav_size_bytes",
						]
						.map(Alias::new),
					)
					.from(Alias::new("channel_attachments"))
					.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(attachment.id)))
					.lock(LockType::Update)
					.to_string(PostgresQueryBuilder);
				let row: Option<Rendition> = crate::database::native::query_as(&locked)
					.columns(&[
						"sha256",
						"size_bytes",
						"wav_object_id",
						"wav_sha256",
						"wav_size_bytes",
					])
					.fetch_optional(&mut **cache_access.tx)
					.await?;
				let row =
					row.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?;
				if row.sha256 != attachment.sha256 || row.size_bytes != attachment.size_bytes {
					return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				if let (Some(id), Some(digest), Some(size)) =
					(row.wav_object_id, row.wav_sha256, row.wav_size_bytes)
				{
					return read_attachment_object(
						self.store,
						&mut cache_access,
						id,
						&digest,
						size,
					)
					.await;
				}
				let (id, digest) = self
					.store
					.capabilities
					.put(&mut cache_access, None, "thread_attachment_wav", &bytes)
					.await?;
				let size = i64::try_from(bytes.len())
					.map_err(|_| crate::Error::Invalid("MEDIA_TOO_LARGE".into()))?;
				let update = Query::update()
					.table(Alias::new("channel_attachments"))
					.value(Alias::new("wav_object_id"), id)
					.value(Alias::new("wav_sha256"), digest)
					.value(Alias::new("wav_size_bytes"), size)
					.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(attachment.id)))
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&update)
					.execute(&mut **cache_access.tx)
					.await?;
				Ok(bytes)
			}
			.await;
			cache_access.finish(cached).await
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl AuthorizedMediaScope for ScopedMedia<'_> {
	async fn authorize_message(&mut self, thread: Uuid, message: Uuid) -> Result<()> {
		self.access
			.thread_record(thread, "message", message)
			.await
			.map(|_| ())
			.map_err(Into::into)
	}
}

pub(crate) async fn read_attachment_object(
	store: &Store,
	access: &mut Access,
	id: Uuid,
	digest: &str,
	size: i64,
) -> NativeResult<Vec<u8>> {
	let size =
		u64::try_from(size).map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let entry = crate::apps::execution::capabilities::contracts::FileEntry {
		file_id: id,
		path: String::new(),
		digest: digest.to_owned(),
		size,
		media_type: String::new(),
		scope: crate::apps::execution::capabilities::contracts::FileScope::Working,
		provenance: serde_json::Value::Null,
	};
	match store.capabilities.read(access, &entry).await {
		Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
			Err(crate::Error::NotFound("attachment unavailable".into()))
		}
		result => result,
	}
}

/// One range of an attachment's bytes, so a large attachment is sent in parts
/// without holding it whole (#1168 decision 13). The caller checks the whole
/// attachment's digest once every part has arrived.
pub(crate) async fn attachment_range(
	store: &Store,
	access: &mut Access,
	attachment: &aidash_domain::threads::channels::AttachmentState,
	range: std::ops::Range<u64>,
) -> NativeResult<Vec<u8>> {
	use tokio::io::AsyncReadExt as _;
	let size = u64::try_from(attachment.size_bytes)
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	if range.start > range.end || range.end > size {
		return Err(crate::Error::Invalid("INVALID_READ_RANGE".into()));
	}
	let Some(id) = attachment.object_id else {
		// A legacy attachment keeps its bytes in its row.
		let content = attachment
			.content
			.as_deref()
			.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?;
		return content
			.get(range.start as usize..range.end as usize)
			.map(<[u8]>::to_vec)
			.ok_or_else(|| crate::Error::Conflict("OBJECT_INTEGRITY".into()));
	};
	if range.is_empty() {
		return Ok(Vec::new());
	}
	let entry = crate::apps::execution::capabilities::contracts::FileEntry {
		file_id: id,
		path: String::new(),
		digest: attachment.sha256.clone(),
		size,
		media_type: String::new(),
		scope: crate::apps::execution::capabilities::contracts::FileScope::Working,
		provenance: serde_json::Value::Null,
	};
	store.capabilities.validate_object(access, &entry).await?;
	let digest = attachment
		.sha256
		.parse()
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let length = range.end - range.start;
	let reader = store
		.capabilities
		.blob_store()
		.await?
		.get(&access.identity.tenant, digest, Some(range))
		.await?
		.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?;
	let mut bytes = Vec::new();
	reader.take(length + 1).read_to_end(&mut bytes).await?;
	if bytes.len() as u64 != length {
		return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(bytes)
}

fn attachment_unavailable(error: &crate::Error) -> bool {
	matches!(
		error,
		crate::Error::NotFound(_)
			| crate::Error::Forbidden(_)
			| crate::Error::Unauthorized
			| crate::Error::AuthorityRefused(_)
	)
}

/// Validate untrusted remote bytes before forwarding or decoding them.
fn remote_media_bytes(media_type: &str, bytes: Vec<u8>) -> Option<Vec<u8>> {
	match aidash_domain::provider::ContentPart::from_media(media_type, bytes) {
		Ok(
			aidash_domain::provider::ContentPart::Image { bytes, .. }
			| aidash_domain::provider::ContentPart::Audio { bytes, .. },
		) => Some(bytes),
		_ => None,
	}
}

use crate::apps::execution::capabilities::contracts::FileEntry;
use aidash_domain::{Run, media::SelectedFile};
use std::sync::Arc;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};

pub(crate) struct SelectedMedia<'a> {
	pub(crate) store: &'a Store,
	pub(crate) run: &'a Run,
	pub(crate) access: Arc<RwLock<Access>>,
	lease: Option<OwnedRwLockWriteGuard<Access>>,
	files: Vec<FileEntry>,
	home: Option<crate::federation::Home>,
}
impl<'a> SelectedMedia<'a> {
	pub(crate) fn new(
		store: &'a Store,
		run: &'a Run,
		access: Arc<RwLock<Access>>,
		home: Option<crate::federation::Home>,
	) -> Self {
		Self {
			store,
			run,
			access,
			lease: None,
			files: vec![],
			home,
		}
	}
}
#[async_trait]
impl aidash_application::ports::execution::media::SelectedMediaScope for SelectedMedia<'_> {
	async fn drive_file(
		&mut self,
		selection: &aidash_domain::media::DriveFileSelection,
	) -> Result<(String, aidash_domain::provider::ContentPart)> {
		if !self.run.is_local(self.store.deployment.as_str()) {
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		crate::apps::drives::tools::model_file(self.store, access, selection)
			.await
			.map_err(Into::into)
	}
	async fn current_files(&mut self) -> Result<Vec<SelectedFile>> {
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		use aidash_application::{
			capabilities::files, ports::capabilities::files::FileScopePort as _,
		};
		let mut scope = crate::bootstrap::file_scope(Some(self.store), access, Some(self.run));
		let config = files::settings(&mut scope, &self.run.metadata()).await?;
		let files: Vec<FileEntry> = scope
			.bound_references(&config)
			.await?
			.into_iter()
			.map(Into::into)
			.collect();
		let selected = files
			.iter()
			.map(|file| SelectedFile {
				file_id: file.file_id,
				path: file.path.clone(),
				digest: file.digest.clone(),
				size: file.size,
				media_type: file.media_type.clone(),
			})
			.collect();
		self.files = files;
		Ok(selected)
	}
	async fn scratch_snapshot(&mut self, path: &str, max_bytes: u64) -> Result<(String, Vec<u8>)> {
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let pod = crate::apps::execution::repositories::operations::pods::tool_context(
			self.store,
			access,
			&self.run.metadata(),
		)
		.await?
		.ok_or_else(|| aidash_application::Error::NotFound("Execution Pod".into()))?;
		aidash_application::capabilities::pod::files::read_snapshot(&pod, path, max_bytes).await
	}
	async fn reference_document_readable(
		&mut self,
		source: &aidash_domain::media::ReferenceDocumentSource,
		digest: &str,
	) -> Result<bool> {
		// Reference Documents are read only in Runs of their Agent version,
		// and the page must come from one of that version's originals.
		let run = self.run.metadata();
		if run.agent_id != source.agent_id || run.agent_version != source.agent_version {
			return Ok(false);
		}
		let Some(snapshot) = self.run.context.binding_snapshot.as_deref() else {
			return Ok(false);
		};
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		crate::apps::execution::repositories::files::reference_documents::holds_original(
			access, snapshot, digest,
		)
		.await
		.map_err(Into::into)
	}
	async fn page_image(
		&mut self,
		selection: &aidash_domain::media::PageImageSelection,
	) -> Result<Vec<u8>> {
		// This Run drew the page under its own file authority; the image is
		// kept by digest in its Tenant's store (#1168 decision 8).
		if !self.run.is_local(self.store.deployment.as_str()) {
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		if let Some(attachment) = &selection.thread_attachment {
			if !self
				.run
				.context
				.binding_snapshot
				.as_deref()
				.is_some_and(|snap| snap.supports_thread_attachment_selection())
			{
				return Err(aidash_application::Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
			let record = access
				.tool_thread_record(
					self.run.thread_id,
					self.run.thread_id,
					"attachment",
					attachment.attachment_id,
				)
				.await?;
			if record["message_id"] != serde_json::json!(attachment.message_id)
				|| record["sha256"] != selection.source_digest
				|| attachment.expected_digest != selection.source_digest
			{
				return Err(aidash_application::Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				));
			}
		}
		// A Drive page is shown only while its source stays visible to the Run.
		if let Some(entry) = selection.drive_entry
			&& !crate::apps::drives::repository::source_visible(access, entry).await?
		{
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		let tenant = access.identity.tenant.clone();
		crate::apps::execution::capabilities::services::extraction::page_image(
			self.store,
			&tenant,
			&selection.page_image,
		)
		.await
		.map_err(Into::into)
	}
	async fn read(&mut self, file: Uuid) -> Result<Vec<u8>> {
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let file = self
			.files
			.iter()
			.find(|entry| entry.file_id == file)
			.ok_or_else(|| crate::Error::NotFound("file unavailable".into()))?;
		self.store
			.capabilities
			.read(access, file)
			.await
			.map_err(Into::into)
	}
	async fn thread_attachment(
		&mut self,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>> {
		if let Some(home) = &self.home {
			let metadata = match home
				.read_record("attachment", &selection.attachment_id.to_string())
				.await
			{
				Ok(record) => record,
				Err(error) if attachment_unavailable(&error) => return Ok(None),
				Err(error) => return Err(error.into()),
			};
			if metadata["message_id"] != serde_json::json!(selection.message_id) {
				return Ok(None);
			}
			if metadata["sha256"] != selection.expected_digest {
				return Err(aidash_application::Error::Conflict(
					"OBJECT_INTEGRITY".into(),
				));
			}
			let media_type = metadata["attachment"]["media_type"].as_str().ok_or(
				aidash_application::Error::Forbidden(
					aidash_domain::settlement::ForbiddenReason::Unspecified,
				),
			)?;
			let model = crate::apps::execution::repositories::tools::run_model(self.run)?;
			let fallback =
				aidash_application::execution::media::thread_attachment_wav(&model, media_type)?;
			let convert = selection.wav || fallback;
			if convert && model.require_media_types(["audio/wav"]).is_err() {
				return Err(aidash_application::Error::Invalid(format!(
					"this model cannot read {media_type} through any current route"
				)));
			}
			let Some((filename, media_type, bytes)) = home
				.thread_attachment(
					selection.attachment_id,
					selection.message_id,
					&selection.expected_digest,
				)
				.await?
			else {
				return Ok(None);
			};
			if metadata["attachment"]["media_type"] != media_type {
				return Err(aidash_application::Error::Conflict(
					"OBJECT_INTEGRITY".into(),
				));
			}
			let Some(bytes) = remote_media_bytes(&media_type, bytes) else {
				tracing::warn!(attachment_id = %selection.attachment_id, %media_type, "remote thread attachment has an invalid media signature");
				return Ok(None);
			};
			if convert {
				let wav = crate::collaboration::attachments::render_wav(&media_type, &bytes)
					.await
					.map_err(|error| match error {
						crate::Error::Invalid(reason) => {
							aidash_application::Error::Invalid(format!(
								"this model cannot read {media_type} through any current route: {reason}"
							))
						}
						other => other.into(),
					})?;
				return Ok(Some((filename, "audio/wav".into(), wav)));
			}
			return Ok(Some((filename, media_type, bytes)));
		}
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			))?;
		let thread = self.run.thread_id;
		let query = Query::select()
			.columns(
				[
					"id",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"content",
					"object_id",
					"message_id",
				]
				.map(Alias::new),
			)
			.from(Alias::new("channel_attachments"))
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(Alias::new("message_id")).eq(Expr::value(selection.message_id)))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(selection.attachment_id)))
			.to_string(PostgresQueryBuilder);
		let row: Option<Attachment> = crate::database::native::query_as(&query)
			.columns(&[
				"id",
				"filename",
				"media_type",
				"sha256",
				"size_bytes",
				"content",
				"object_id",
				"message_id",
			])
			.fetch_optional(&mut **access.tx)
			.await?;
		let Some(row) = row else {
			return Ok(None);
		};
		let authorized: NativeResult<()> = async {
			let resource = access.thread(thread).await?;
			access.require(&resource, "thread.read").await?;
			access
				.thread_record(thread, "message", selection.message_id)
				.await?;
			Ok(())
		}
		.await;
		if let Err(error) = authorized {
			return if attachment_unavailable(&error) {
				Ok(None)
			} else {
				Err(error.into())
			};
		}
		let content = if let Some(id) = row.object_id {
			match read_attachment_object(self.store, access, id, &row.sha256, row.size_bytes).await
			{
				Ok(content) => content,
				Err(error) if attachment_unavailable(&error) => return Ok(None),
				Err(error) => return Err(error.into()),
			}
		} else {
			let Some(content) = row.content else {
				return Ok(None);
			};
			content
		};
		let row = MediaAttachment {
			id: row.id,
			filename: row.filename,
			media_type: row.media_type,
			sha256: row.sha256,
			size_bytes: row.size_bytes,
			content,
		};
		let mut scope = ScopedMedia {
			access,
			store: self.store,
			pending: None,
		};
		if row.sha256 != selection.expected_digest
			|| i64::try_from(row.content.len()).ok() != Some(row.size_bytes)
			|| crate::apps::execution::repositories::capability_objects::digest(&row.content)
				!= row.sha256
		{
			return Err(aidash_application::Error::Conflict(
				"OBJECT_INTEGRITY".into(),
			));
		}
		if selection.wav {
			let bytes = match scope.wav_rendition(thread, &row).await {
				Ok(bytes) => bytes,
				Err(
					aidash_application::Error::NotFound(_)
					| aidash_application::Error::Forbidden(_)
					| aidash_application::Error::Unauthorized
					| aidash_application::Error::AuthorityRefused(_),
				) => return Ok(None),
				Err(aidash_application::Error::Invalid(reason)) => {
					return Err(aidash_application::Error::Invalid(format!(
						"this model cannot read {} through any current route: {reason}",
						row.media_type
					)));
				}
				Err(error) => return Err(error),
			};
			Ok(Some((row.filename, "audio/wav".into(), bytes)))
		} else {
			Ok(Some((row.filename, row.media_type, row.content)))
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn remote_media_rejects_mismatched_signatures() {
		let png = b"\x89PNG\r\n\x1a\nfixture".to_vec();
		assert_eq!(remote_media_bytes("image/png", png.clone()), Some(png));
		assert_eq!(remote_media_bytes("image/png", b"GIF89a".to_vec()), None);
		assert_eq!(remote_media_bytes("audio/wav", b"not wav".to_vec()), None);
	}

	#[test]
	fn missing_or_revoked_attachment_is_unavailable_but_corruption_is_an_error() {
		assert!(attachment_unavailable(&crate::Error::Unauthorized));
		assert!(attachment_unavailable(&crate::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified
		)));
		assert!(attachment_unavailable(&crate::Error::NotFound(
			"missing".into()
		)));
		assert!(!attachment_unavailable(&crate::Error::Conflict(
			"OBJECT_INTEGRITY".into()
		)));
	}
}
