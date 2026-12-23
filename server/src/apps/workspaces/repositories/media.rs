//! Native attachment reads retain position/id order and the original transaction.
use crate::{Result as NativeResult, apps::identity::services::access::Access, store::Store};
use aidash_application::{
	Result,
	ports::execution::media::{AuthorizedMediaScope, MediaAttachments},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use uuid::Uuid;

/// The first 12 bytes of a legacy DB-inline attachment, enough for the magic
/// header check; the full bytes are spooled and verified before egress
/// (ADR 0246). Built with Reinhardt Query, without raw SQL.
fn inline_header() -> reinhardt::query::SimpleExpr {
	use reinhardt::query::IntoIden as _;
	reinhardt::query::SimpleExpr::FunctionCall(
		"substr".into_iden(),
		vec![
			Expr::col(Alias::new("content")).into(),
			Expr::value(1i32).into(),
			Expr::value(12i32).into(),
		],
	)
}

pub(crate) mod handle_opener;
pub(crate) mod stored;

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
	/// Set when a batch needs a WAV that is not made yet. Its transaction ends,
	/// the WAV is made with none open, and the batch is loaded again.
	pub(crate) render: &'a mut Option<stored::Render>,
}
#[async_trait]
impl MediaAttachments for ScopedMedia<'_> {
	async fn attachment_metas(
		&mut self,
		thread: Uuid,
		message: Uuid,
	) -> Result<Option<Vec<aidash_application::ports::execution::media::MediaAttachmentMeta>>> {
		let result: NativeResult<
			Vec<aidash_application::ports::execution::media::MediaAttachmentMeta>,
		> = async {
			let mut select = Query::select();
			select
				.columns(
					[
						"id",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"object_id",
						"message_id",
					]
					.map(Alias::new),
				)
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)));
			let pending = self.pending.as_ref().filter(|(id, _, _)| *id == message);
			if let Some((_, ids, principal)) = pending {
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
			let mut rows: Vec<(
				Uuid,
				String,
				String,
				String,
				i64,
				Option<Uuid>,
				Option<Uuid>,
			)> = crate::database::native::query_as(&select.to_string(PostgresQueryBuilder))
				.columns(&[
					"id",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"object_id",
					"message_id",
				])
				.fetch_all(&mut **self.access.tx)
				.await?;
			if let Some((_, ids, _)) = pending {
				if rows.iter().any(|row| row.6.is_some_and(|id| id != message)) {
					return Err(crate::Error::Conflict(
						"attachment is already linked to another message".into(),
					));
				}
				if rows.len() != ids.len() {
					return Err(crate::Error::NotFound("attachment unavailable".into()));
				}
				rows.sort_by_key(|row| {
					ids.iter().position(|id| *id == row.0).unwrap_or(usize::MAX)
				});
			}
			let immutable_verified = stored::reads_verified(self.store).await?;
			let mut out = Vec::with_capacity(rows.len());
			for (id, filename, media_type, sha256, size_bytes, object_id, _msg_id) in rows {
				let (header, source) = if object_id.is_some() {
					let selection = aidash_domain::media::ModelMedia::ThreadAttachment(
						aidash_domain::media::ThreadAttachmentSelection {
							attachment_id: id,
							message_id: message,
							expected_digest: sha256.clone(),
							wav: false,
						},
					);
					(
						None,
						aidash_domain::media::MediaSource::BlobStore {
							selection,
							immutable_verified,
						},
					)
				} else {
					// Legacy DB-inline attachment: read only the 12-byte magic header for
					// metadata validation; full bytes are spooled & verified pre-egress (ADR 0246).
					let inline: Option<Vec<u8>> = crate::database::native::query_scalar(
						&Query::select()
							.expr(inline_header())
							.from(Alias::new("channel_attachments"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
							.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **self.access.tx)
					.await?;
					let Some(head) = inline else {
						return Err(crate::Error::NotFound("attachment unavailable".into()));
					};
					(
						Some(head),
						aidash_domain::media::MediaSource::LegacyInlineAttachment {
							attachment_id: id,
							message_id: message,
						},
					)
				};
				out.push(
					aidash_application::ports::execution::media::MediaAttachmentMeta {
						id,
						filename,
						media_type,
						sha256,
						size_bytes,
						header,
						source,
					},
				);
			}
			Ok(out)
		}
		.await;
		result.map(Some).map_err(Into::into)
	}
	async fn wav_rendition_handle(
		&mut self,
		thread: Uuid,
		meta: &aidash_application::ports::execution::media::MediaAttachmentMeta,
		message_id: Uuid,
	) -> Result<Option<aidash_domain::media::MediaHandle>> {
		let result: NativeResult<aidash_domain::media::MediaHandle> = async {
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
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(meta.id)))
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
			if row.sha256 != meta.sha256 || row.size_bytes != meta.size_bytes {
				return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			let selection = aidash_domain::media::ThreadAttachmentSelection {
				attachment_id: meta.id,
				message_id,
				expected_digest: meta.sha256.clone(),
				wav: true,
			};
			if let (Some(_id), Some(digest), Some(size)) =
				(row.wav_object_id, row.wav_sha256, row.wav_size_bytes)
			{
				let size_u64 = u64::try_from(size)
					.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				return Ok(aidash_domain::media::MediaHandle {
					media_type: "audio/wav".into(),
					size_bytes: size_u64,
					sha256: digest,
					source: aidash_domain::media::MediaSource::TranscodedAudio {
						selection,
						source_media_type: meta.media_type.clone(),
					},
					rendition: aidash_domain::media::MediaRendition::Wav,
					anchor: None,
				});
			}
			// The bytes of a stored attachment are read once this transaction has
			// ended; those kept in the row are at hand only here.
			let inline = match &meta.source {
				aidash_domain::media::MediaSource::BlobStore { .. } => None,
				_ => {
					let content: Option<Vec<u8>> = crate::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("content"))
							.from(Alias::new("channel_attachments"))
							.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(meta.id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **self.access.tx)
					.await?;
					Some(
						content.ok_or_else(|| {
							crate::Error::NotFound("attachment unavailable".into())
						})?,
					)
				}
			};
			*self.render = Some(stored::Render {
				thread,
				attachment: meta.id,
				media_type: meta.media_type.clone(),
				sha256: meta.sha256.clone(),
				size_bytes: meta.size_bytes,
				inline,
			});
			Err(crate::Error::NotFound("WAV rendition unavailable".into()))
		}
		.await;
		result.map(Some).map_err(Into::into)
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
			| crate::Error::Forbidden
			| crate::Error::ForbiddenBecause(_)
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
	pub(crate) access: Arc<RwLock<crate::apps::identity::services::execution::AuthoritySlot>>,
	/// The same lease, which places the Task Pod with its transaction released.
	authority: crate::apps::identity::services::execution::WorkerAuthority,
	lease: Option<OwnedRwLockWriteGuard<crate::apps::identity::services::execution::AuthoritySlot>>,
	home: Option<crate::federation::Home>,
}
impl<'a> SelectedMedia<'a> {
	pub(crate) fn new(
		store: &'a Store,
		run: &'a Run,
		authority: crate::apps::identity::services::execution::WorkerAuthority,
		home: Option<crate::federation::Home>,
	) -> Self {
		Self {
			store,
			run,
			access: authority.lease(),
			authority,
			lease: None,
			home,
		}
	}

	async fn slot(
		&mut self,
	) -> Result<&mut crate::apps::identity::services::execution::AuthoritySlot> {
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		self.lease
			.as_deref_mut()
			.ok_or(aidash_application::Error::Forbidden)
	}

	/// The Task Pod, placed under this lease if it has none.
	async fn scratch_pod(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<aidash_application::ports::capabilities::pod_operations::PodContext> {
		let (authority, store, run) = (self.authority.clone(), self.store, self.run);
		authority
			.task_pod(outside, store, self.slot().await?, run)
			.await?
			.ok_or_else(|| aidash_application::Error::NotFound("Execution Pod".into()))
	}

	/// The size of a page image this Run drew.
	async fn page_image_size(access: &mut Access, digest: &str) -> Result<u64> {
		let size: Option<i64> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("size"))
				.from(Alias::new("core_blobs"))
				.and_where(
					Expr::col(Alias::new("tenant")).eq(Expr::value(access.identity.tenant.clone())),
				)
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest.to_owned())))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		size.ok_or_else(|| {
			aidash_application::Error::NotFound(
				"page image unavailable; draw the page again".into(),
			)
		})
		.and_then(|size| {
			u64::try_from(size)
				.map_err(|_| aidash_application::Error::Conflict("OBJECT_INTEGRITY".into()))
		})
	}

	/// Read the Scratch Space with the Run's lease released, as a Pod file
	/// call reads it (ADR 0255 §4).
	async fn read_scratch<T>(
		&mut self,
		pod: &aidash_application::ports::capabilities::pod_operations::PodContext,
		read: impl std::future::Future<Output = Result<T>>,
	) -> Result<T> {
		let (authority, store, run) = (self.authority.clone(), self.store, self.run);
		let slot = self.slot().await?;
		let (found, _visibility) = authority
			.without_pod_file_authority(
				slot,
				store,
				run,
				|| crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
				read,
			)
			.await?;
		// The refreshed lease does not say whether the Run's starter may still
		// use the Scratch Space, nor whether it was wiped meanwhile.
		crate::apps::execution::repositories::operations::pods::recheck_attachment_space(
			store,
			slot.active_mut()?,
			&run.metadata(),
			pod,
		)
		.await?;
		Ok(found)
	}
}
#[async_trait]
impl aidash_application::ports::execution::media::SelectedMediaScope for SelectedMedia<'_> {
	async fn resolve_handle(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		selection: &aidash_domain::media::ModelMedia,
		files: &[SelectedFile],
	) -> Result<aidash_application::ports::execution::media::HandleResolution> {
		use aidash_application::ports::execution::media::HandleResolution;
		use aidash_domain::media::{MediaHandle, MediaRendition, MediaSource, ModelMedia};
		match selection {
			ModelMedia::File(file_sel) => {
				let file = files
					.iter()
					.find(|f| f.file_id == file_sel.file_id)
					.ok_or_else(|| {
						aidash_application::Error::NotFound("file unavailable".into())
					})?;
				if file.digest != file_sel.expected_digest {
					return Err(aidash_application::Error::Conflict("FILE_CHANGED".into()));
				}
				let immutable_verified = stored::reads_verified(self.store).await?;
				Ok(HandleResolution::handle(
					format!("Selected file: {}", file.path),
					MediaHandle {
						media_type: file.media_type.clone(),
						size_bytes: file.size,
						sha256: file.digest.clone(),
						source: MediaSource::BlobStore {
							selection: selection.clone(),
							immutable_verified,
						},
						rendition: MediaRendition::Original,
						anchor: None,
					},
				))
			}
			ModelMedia::PageImage(page_sel) => {
				if !self.run.is_local(self.store.deployment.as_str()) {
					return Err(aidash_application::Error::Forbidden);
				}
				use aidash_domain::media::PageImageOrigin;
				let readable = match &page_sel.origin {
					PageImageOrigin::ReferenceDocument { source, .. } => {
						self.reference_document_readable(source, &page_sel.source_digest)
							.await?
					}
					PageImageOrigin::Drive { .. } | PageImageOrigin::ThreadAttachment { .. } => {
						true
					}
					PageImageOrigin::Reference { path } => files
						.iter()
						.any(|file| file.path == *path && file.digest == page_sel.source_digest),
				};
				if !readable {
					return Err(aidash_application::Error::NotFound(
						"file unavailable".into(),
					));
				}
				if self.lease.is_none() {
					self.lease = Some(self.access.clone().write_owned().await);
				}
				let access = self
					.lease
					.as_mut()
					.ok_or(aidash_application::Error::Forbidden)?
					.active_mut()?;
				if let PageImageOrigin::ThreadAttachment { attachment, .. } = &page_sel.origin {
					if !self
						.run
						.context
						.binding_snapshot
						.as_deref()
						.is_some_and(|snap| snap.supports_thread_attachment_selection())
					{
						return Err(aidash_application::Error::Forbidden);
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
						|| record["sha256"] != page_sel.source_digest
						|| attachment.expected_digest != page_sel.source_digest
					{
						return Err(aidash_application::Error::Forbidden);
					}
				}
				if let PageImageOrigin::Drive {
					entry_id: entry, ..
				} = page_sel.origin
					&& !crate::apps::drives::repository::source_visible(access, entry).await?
				{
					return Err(aidash_application::Error::Forbidden);
				}
				let size = Self::page_image_size(access, &page_sel.page_image).await?;
				let immutable_verified = stored::reads_verified(self.store).await?;
				let media_type = aidash_domain::capabilities::extraction::PAGE_IMAGE_MEDIA_TYPE;
				let path = page_sel.origin.source_ref();
				let label = match page_sel.visual.as_ref() {
					Some(visual) if let Some(sheet) = &visual.sheet => match &visual.cell_range {
						Some(cells) => format!("{path}, {sheet}!{cells}"),
						None => format!("Printed page {} of {path}, sheet {sheet}", page_sel.page),
					},
					_ => format!(
						"Page {} of {path} (drawn at {} dpi)",
						page_sel.page,
						aidash_domain::capabilities::extraction::PAGE_IMAGE_DPI
					),
				};
				Ok(HandleResolution::handle(
					label,
					MediaHandle {
						media_type: media_type.to_owned(),
						size_bytes: size,
						sha256: page_sel.page_image.clone(),
						source: MediaSource::BlobStore {
							selection: selection.clone(),
							immutable_verified,
						},
						rendition: MediaRendition::Original,
						anchor: None,
					},
				))
			}
			ModelMedia::DriveFile(drive_sel) => {
				if !self.run.is_local(self.store.deployment.as_str()) {
					return Err(aidash_application::Error::Forbidden);
				}
				if self.lease.is_none() {
					self.lease = Some(self.access.clone().write_owned().await);
				}
				let access = self
					.lease
					.as_mut()
					.ok_or(aidash_application::Error::Forbidden)?
					.active_mut()?;
				if !crate::apps::drives::repository::source_visible(access, drive_sel.drive_entry)
					.await?
				{
					return Err(aidash_application::Error::Forbidden);
				}
				let file =
					crate::apps::drives::tools::model_file_metadata(access, drive_sel).await?;
				let size_u64 = u64::try_from(file.size)
					.map_err(|_| aidash_application::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				let immutable_verified = stored::reads_verified(self.store).await?;
				Ok(HandleResolution::handle(
					format!("Selected Drive file: {}", file.path),
					MediaHandle {
						media_type: file.media_type,
						size_bytes: size_u64,
						sha256: file.digest,
						source: MediaSource::BlobStore {
							selection: selection.clone(),
							immutable_verified,
						},
						rendition: MediaRendition::Original,
						anchor: None,
					},
				))
			}
			ModelMedia::ScratchImage(scratch_sel) => {
				let pod = self.scratch_pod(outside).await?;
				// Inspect only metadata + first 12 bytes during selection; full
				// bytes spool & verify SHA-256 before egress (ADR 0246).
				let (file, head) = self
					.read_scratch(
						&pod,
						aidash_application::capabilities::pod::files::read_header(
							outside,
							&pod,
							&scratch_sel.scratch_path,
							aidash_domain::provider::MEDIA_HEADER_BYTES as u32,
						),
					)
					.await?;
				if file.sha256 != scratch_sel.expected_digest {
					return Err(aidash_application::Error::Conflict("FILE_CHANGED".into()));
				}
				let media_type = aidash_domain::provider::detect_image(&head).ok_or_else(|| {
					aidash_application::Error::Invalid(
						"Scratch Space file must be a supported image".into(),
					)
				})?;
				Ok(HandleResolution::handle(
					format!("Selected Scratch Space image: {}", scratch_sel.scratch_path),
					MediaHandle {
						media_type: media_type.to_owned(),
						size_bytes: file.size,
						sha256: file.sha256,
						source: MediaSource::ScratchSpace {
							scratch_path: scratch_sel.scratch_path.clone(),
						},
						rendition: MediaRendition::Original,
						anchor: None,
					},
				))
			}
			ModelMedia::ThreadAttachment(att_sel) => {
				if let Some(home) = &self.home {
					let metadata = match home
						.read_record("attachment", &att_sel.attachment_id.to_string())
						.await
					{
						Ok(record) => record,
						Err(error) if attachment_unavailable(&error) => {
							return Ok(HandleResolution::Unavailable);
						}
						Err(error) => return Err(error.into()),
					};
					if metadata["message_id"] != serde_json::json!(att_sel.message_id) {
						return Ok(HandleResolution::Unavailable);
					}
					if metadata["sha256"] != att_sel.expected_digest {
						return Err(aidash_application::Error::Conflict(
							"OBJECT_INTEGRITY".into(),
						));
					}
					let filename = metadata["attachment"]["filename"]
						.as_str()
						.unwrap_or("attachment")
						.to_owned();
					let media_type = metadata["attachment"]["media_type"]
						.as_str()
						.ok_or(aidash_application::Error::Forbidden)?;
					let size = metadata["attachment"]["size_bytes"]
						.as_u64()
						.ok_or_else(|| {
							aidash_application::Error::Conflict("OBJECT_INTEGRITY".into())
						})?;
					let model = crate::apps::execution::repositories::tools::run_model(self.run)?;
					let fallback = aidash_application::execution::media::thread_attachment_wav(
						&model, media_type,
					)?;
					if att_sel.wav || fallback {
						return Ok(HandleResolution::Unsupported);
					}
					return Ok(HandleResolution::handle(
						format!("Selected Thread Attachment: {filename}"),
						MediaHandle {
							media_type: media_type.to_owned(),
							size_bytes: size,
							sha256: att_sel.expected_digest.clone(),
							source: MediaSource::RemoteAttachment {
								selection: att_sel.clone(),
							},
							rendition: MediaRendition::Original,
							anchor: None,
						},
					));
				}
				if self.lease.is_none() {
					self.lease = Some(self.access.clone().write_owned().await);
				}
				let access = self
					.lease
					.as_mut()
					.ok_or(aidash_application::Error::Forbidden)?
					.active_mut()?;
				let thread = self.run.thread_id;
				let row: Option<(Uuid, String, String, String, i64, Option<Uuid>)> =
					crate::database::native::query_as(
						&Query::select()
							.columns(
								[
									"id",
									"filename",
									"media_type",
									"sha256",
									"size_bytes",
									"object_id",
								]
								.map(Alias::new),
							)
							.from(Alias::new("channel_attachments"))
							.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
							.and_where(
								Expr::col(Alias::new("message_id"))
									.eq(Expr::value(att_sel.message_id)),
							)
							.and_where(
								Expr::col(Alias::new("id")).eq(Expr::value(att_sel.attachment_id)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.columns(&[
						"id",
						"filename",
						"media_type",
						"sha256",
						"size_bytes",
						"object_id",
					])
					.fetch_optional(&mut **access.tx)
					.await?;
				let Some((id, filename, media_type, sha256, size_bytes, object_id)) = row else {
					return Ok(HandleResolution::Unavailable);
				};
				let authorized: NativeResult<()> = async {
					let resource = access.thread(thread).await?;
					access.require(&resource, "thread.read").await?;
					access
						.thread_record(thread, "message", att_sel.message_id)
						.await?;
					Ok(())
				}
				.await;
				if let Err(error) = authorized {
					return if attachment_unavailable(&error) {
						Ok(HandleResolution::Unavailable)
					} else {
						Err(error.into())
					};
				}
				if sha256 != att_sel.expected_digest {
					return Err(aidash_application::Error::Conflict(
						"OBJECT_INTEGRITY".into(),
					));
				}
				let size_u64 = u64::try_from(size_bytes)
					.map_err(|_| aidash_application::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				let (header, source) = if object_id.is_some() {
					(
						None,
						MediaSource::BlobStore {
							selection: selection.clone(),
							immutable_verified: stored::reads_verified(self.store).await?,
						},
					)
				} else {
					let inline: Option<Vec<u8>> = crate::database::native::query_scalar(
						&Query::select()
							.expr(inline_header())
							.from(Alias::new("channel_attachments"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
							.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **access.tx)
					.await?;
					let Some(head) = inline else {
						return Ok(HandleResolution::Unavailable);
					};
					(
						Some(head),
						MediaSource::LegacyInlineAttachment {
							attachment_id: id,
							message_id: att_sel.message_id,
						},
					)
				};
				if let Some(header) = &header {
					aidash_domain::provider::validate_media_header(&media_type, header)?;
				}
				if att_sel.wav {
					let meta = aidash_application::ports::execution::media::MediaAttachmentMeta {
						id,
						filename: filename.clone(),
						media_type: media_type.clone(),
						sha256: sha256.clone(),
						size_bytes,
						header,
						source,
					};
					let (authority, store, run) = (self.authority.clone(), self.store, self.run);
					loop {
						let slot = self.slot().await?;
						let mut render = None;
						let handle = ScopedMedia {
							access: slot.active_mut()?,
							store,
							pending: None,
							render: &mut render,
						}
						.wav_rendition_handle(thread, &meta, att_sel.message_id)
						.await;
						if let Some(render) = render {
							authority
								.render_media(outside, slot, store, run, render)
								.await?;
							continue;
						}
						let handle = handle?.ok_or_else(|| {
							aidash_application::Error::NotFound("WAV rendition unavailable".into())
						})?;
						return Ok(HandleResolution::handle(
							format!("Selected Thread Attachment: {filename}"),
							handle,
						));
					}
				}
				Ok(HandleResolution::handle(
					format!("Selected Thread Attachment: {filename}"),
					MediaHandle {
						media_type,
						size_bytes: size_u64,
						sha256,
						source,
						rendition: MediaRendition::Original,
						anchor: None,
					},
				))
			}
		}
	}
	async fn current_files(&mut self) -> Result<Vec<SelectedFile>> {
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Forbidden)?
			.active_mut()?;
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
		Ok(selected)
	}
	async fn scratch_snapshot(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		max_bytes: u64,
	) -> Result<(String, Vec<u8>)> {
		let pod = self.scratch_pod(outside).await?;
		self.read_scratch(
			&pod,
			aidash_application::capabilities::pod::files::read_snapshot(
				outside, &pod, path, max_bytes,
			),
		)
		.await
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
			.ok_or(aidash_application::Error::Forbidden)?
			.active_mut()?;
		crate::apps::execution::repositories::files::reference_documents::holds_original(
			access, snapshot, digest,
		)
		.await
		.map_err(Into::into)
	}
	async fn thread_attachment(
		&mut self,
		selection: &aidash_domain::media::ThreadAttachmentSelection,
	) -> Result<Option<(String, String, Vec<u8>)>> {
		// Everything this Node stores resolves to a handle.
		let home = self
			.home
			.as_ref()
			.ok_or(aidash_application::Error::Forbidden)?;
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
		let media_type = metadata["attachment"]["media_type"]
			.as_str()
			.ok_or(aidash_application::Error::Forbidden)?;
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
					crate::Error::Invalid(reason) => aidash_application::Error::Invalid(format!(
						"this model cannot read {media_type} through any current route: {reason}"
					)),
					other => other.into(),
				})?;
			return Ok(Some((filename, "audio/wav".into(), wav)));
		}
		Ok(Some((filename, media_type, bytes)))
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
		assert!(attachment_unavailable(&crate::Error::Forbidden));
		assert!(attachment_unavailable(&crate::Error::NotFound(
			"missing".into()
		)));
		assert!(!attachment_unavailable(&crate::Error::Conflict(
			"OBJECT_INTEGRITY".into()
		)));
	}
}
