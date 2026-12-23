//! Native attachment reads retain position/id order and the original transaction.
use crate::{Result as NativeResult, apps::identity::services::access::Access, store::Store};
use aidash_application::{
	Result,
	ports::execution::media::{AuthorizedMediaScope, MediaAttachment, MediaAttachments},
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

/// Read at most the first `MEDIA_HEADER_BYTES` (12 bytes) from a `BlobStore`
/// object for magic-header signature validation without loading the whole file (ADR 0246).
async fn read_blob_header(
	store: &Store,
	tenant: &str,
	digest: &str,
	size: u64,
) -> NativeResult<(Vec<u8>, bool)> {
	use tokio::io::AsyncReadExt as _;
	let blobs = store.capabilities.blob_store().await?;
	let immutable_verified = blobs.guarantees_immutable_read_integrity();
	let parsed = digest
		.parse()
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	let want = size.min(aidash_domain::provider::MEDIA_HEADER_BYTES as u64);
	if want == 0 {
		if !blobs.exists(tenant, parsed).await? {
			return Err(crate::Error::NotFound("media object unavailable".into()));
		}
		return Ok((Vec::new(), immutable_verified));
	}
	let reader = blobs
		.get(tenant, parsed, Some(0..want))
		.await?
		.ok_or_else(|| crate::Error::NotFound("media object unavailable".into()))?;
	let mut head = Vec::with_capacity(want as usize);
	reader.take(want).read_to_end(&mut head).await?;
	if head.len() as u64 != want {
		return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok((head, immutable_verified))
}

async fn read_page_image_header(
	store: &Store,
	tenant: &str,
	digest: &str,
) -> NativeResult<(u64, Vec<u8>, bool)> {
	use tokio::io::AsyncReadExt as _;
	let blobs = store.capabilities.blob_store().await?;
	let immutable_verified = blobs.guarantees_immutable_read_integrity();
	let parsed = digest
		.parse()
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	// Read size from `core_blobs` when tracked, otherwise stream-count via head/open.
	let size: Option<i64> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("size"))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.to_owned())))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest.to_owned())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(
		store
			.pool
			.in_scope(&aidash_application::tenancy::TenancyScope::tenant(tenant)?),
	)
	.await?;
	if let Some(size) = size {
		let size =
			u64::try_from(size).map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let (head, immutable) = read_blob_header(store, tenant, digest, size).await?;
		return Ok((size, head, immutable));
	}
	// Fallback when page image isn't listed in core_blobs: read first 12 bytes
	// while counting exact byte length via streaming discard (zero full Vec<u8> retained).
	let mut reader = blobs.get(tenant, parsed, None).await?.ok_or_else(|| {
		crate::Error::NotFound("page image unavailable; draw the page again".into())
	})?;
	let mut head = Vec::with_capacity(aidash_domain::provider::MEDIA_HEADER_BYTES);
	let mut total = 0u64;
	let mut buf = vec![0u8; 64 * 1024];
	loop {
		let n = reader.read(&mut buf).await?;
		if n == 0 {
			break;
		}
		if head.len() < aidash_domain::provider::MEDIA_HEADER_BYTES {
			let take = (aidash_domain::provider::MEDIA_HEADER_BYTES - head.len()).min(n);
			head.extend_from_slice(&buf[..take]);
		}
		total = total
			.checked_add(n as u64)
			.ok_or_else(|| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	}
	Ok((total, head, immutable_verified))
}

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
			let tenant = self.access.identity.tenant.clone();
			let mut out = Vec::with_capacity(rows.len());
			for (id, filename, media_type, sha256, size_bytes, object_id, _msg_id) in rows {
				let size_u64 = u64::try_from(size_bytes)
					.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				let (header, source) = if object_id.is_some() {
					let (head, immutable_verified) =
						read_blob_header(self.store, &tenant, &sha256, size_u64).await?;
					let selection = aidash_domain::media::ModelMedia::ThreadAttachment(
						aidash_domain::media::ThreadAttachmentSelection {
							attachment_id: id,
							message_id: message,
							expected_digest: sha256.clone(),
							wav: false,
						},
					);
					(
						head,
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
						head,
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
		use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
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
			// Spool source audio to disk-backed worker spool, transcode straight to
			// a second disk-backed WAV spool file, then stream into BlobStore in
			// 64 KiB chunks (zero full PCM WAV in worker RAM, ADR 0246).
			let tenant = self.access.identity.tenant.clone();
			let spool = self.store.step_admission.spool();
			let source_size = u64::try_from(meta.size_bytes)
				.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
			// Non-blocking reservation: never block waiting on spool capacity
			// while holding `self.access.tx` (ADR 0246).
			let source_spool = spool
				.try_create(&tenant, source_size, "audio_transcode_input")
				.map_err(aidash_application::Error::from)?;
			{
				let blobs = self.store.capabilities.blob_store().await?;
				let mut src_reader: aidash_application::ports::blob_store::BlobReader =
					match &meta.source {
						aidash_domain::media::MediaSource::BlobStore { .. } => {
							let parsed = meta
								.sha256
								.parse()
								.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
							blobs.get(&tenant, parsed, None).await?.ok_or_else(|| {
								crate::Error::NotFound("attachment unavailable".into())
							})?
						}
						_ => {
							let content: Option<Vec<u8>> = crate::database::native::query_scalar(
								&Query::select()
									.column(Alias::new("content"))
									.from(Alias::new("channel_attachments"))
									.and_where(
										Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)),
									)
									.and_where(Expr::col(Alias::new("id")).eq(Expr::value(meta.id)))
									.to_string(PostgresQueryBuilder),
							)
							.scalar_optional(&mut **self.access.tx)
							.await?;
							let bytes = content.ok_or_else(|| {
								crate::Error::NotFound("attachment unavailable".into())
							})?;
							Box::pin(std::io::Cursor::new(bytes))
						}
					};
				let mut dst = tokio::io::BufWriter::with_capacity(
					64 * 1024,
					tokio::fs::OpenOptions::new()
						.write(true)
						.create_new(true)
						.open(source_spool.path())
						.await
						.map_err(|e| source_spool.map_io_error(e))?,
				);
				let mut buf = vec![0u8; 64 * 1024];
				let mut copied = 0u64;
				let mut hasher = sha2::Sha256::new();
				use sha2::Digest as _;
				loop {
					let n = src_reader.read(&mut buf).await?;
					if n == 0 {
						break;
					}
					copied = copied
						.checked_add(n as u64)
						.filter(|&c| c <= source_size)
						.ok_or_else(|| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
					hasher.update(&buf[..n]);
					dst.write_all(&buf[..n])
						.await
						.map_err(|e| source_spool.map_io_error(e))?;
				}
				if copied != source_size || format!("{:x}", hasher.finalize()) != meta.sha256 {
					return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				dst.flush()
					.await
					.map_err(|e| source_spool.map_io_error(e))?;
			}
			let (wav_spool, rendered) =
				crate::apps::workspaces::services::attachments::render_wav_to_spool(
					spool,
					&tenant,
					&meta.media_type,
					source_spool,
				)
				.await?;
			let mut cache_access = Access::under_lease(self.access).await?;
			let cached: NativeResult<aidash_domain::media::MediaHandle> = async {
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
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(meta.id)))
					.to_owned();
				let resource = crate::database::lock_order::LockResource::ChannelAttachments;
				let keys = vec![crate::database::lock_order::LockKey::Uuid(meta.id)];
				let behavior =
					crate::database::lock_order::late(&mut cache_access.tx, resource, &keys);
				let row: Option<Rendition> =
					crate::database::lock_order::queries::query_optional_columns(
						&mut **cache_access.tx,
						resource,
						keys,
						crate::database::lock_order::LockMode::Update,
						behavior,
						locked,
						&[
							"sha256",
							"size_bytes",
							"wav_object_id",
							"wav_sha256",
							"wav_size_bytes",
						],
					)
					.await?;
				let row =
					row.ok_or_else(|| crate::Error::NotFound("attachment unavailable".into()))?;
				if row.sha256 != meta.sha256 || row.size_bytes != meta.size_bytes {
					return Err(crate::Error::Conflict("OBJECT_INTEGRITY".into()));
				}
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
							selection: selection.clone(),
							source_media_type: meta.media_type.clone(),
						},
						rendition: aidash_domain::media::MediaRendition::Wav,
						anchor: None,
					});
				}
				let mut object = self
					.store
					.capabilities
					.begin_object(
						&mut cache_access,
						None,
						"thread_attachment_wav",
						rendered.size_bytes,
					)
					.await?;
				let mut file = tokio::fs::File::open(wav_spool.path())
					.await
					.map_err(|e| wav_spool.map_io_error(e))?;
				let mut buf = vec![0u8; 64 * 1024];
				loop {
					let n = file.read(&mut buf).await?;
					if n == 0 {
						break;
					}
					object.write_block(&buf[..n]).await?;
				}
				let (id, digest) = object
					.finish(&mut cache_access, Some(&rendered.sha256))
					.await?;
				let size_i64 = i64::try_from(rendered.size_bytes)
					.map_err(|_| crate::Error::Invalid("MEDIA_TOO_LARGE".into()))?;
				let update = Query::update()
					.table(Alias::new("channel_attachments"))
					.value(Alias::new("wav_object_id"), id)
					.value(Alias::new("wav_sha256"), digest.clone())
					.value(Alias::new("wav_size_bytes"), size_i64)
					.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(thread)))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(meta.id)))
					.to_string(PostgresQueryBuilder);
				crate::database::native::query(&update)
					.execute(&mut **cache_access.tx)
					.await?;
				Ok(aidash_domain::media::MediaHandle {
					media_type: "audio/wav".into(),
					size_bytes: rendered.size_bytes,
					sha256: digest,
					source: aidash_domain::media::MediaSource::TranscodedAudio {
						selection,
						source_media_type: meta.media_type.clone(),
					},
					rendition: aidash_domain::media::MediaRendition::Wav,
					anchor: None,
				})
			}
			.await;
			drop(wav_spool);
			cache_access.finish(cached).await
		}
		.await;
		result.map(Some).map_err(Into::into)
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
					.to_owned();
				let row: Option<Rendition> =
					crate::database::lock_order::queries::query_optional_columns(
						&mut **cache_access.tx,
						crate::database::lock_order::LockResource::ChannelAttachments,
						vec![crate::database::lock_order::LockKey::Uuid(attachment.id)],
						crate::database::lock_order::LockMode::Update,
						None,
						locked,
						&[
							"sha256",
							"size_bytes",
							"wav_object_id",
							"wav_sha256",
							"wav_size_bytes",
						],
					)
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
	files: Vec<FileEntry>,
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
			files: vec![],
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
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))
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
				if self.lease.is_none() {
					self.lease = Some(self.access.clone().write_owned().await);
				}
				let access = self
					.lease
					.as_mut()
					.ok_or(aidash_application::Error::Internal(
						"the media authority lease was not held".into(),
					))?
					.active_mut()?;
				let tenant = access.identity.tenant.clone();
				let (head, immutable_verified) =
					read_blob_header(self.store, &tenant, &file.digest, file.size).await?;
				aidash_domain::provider::validate_media_header(&file.media_type, &head)?;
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
					return Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					));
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
					.ok_or(aidash_application::Error::Internal(
						"the media authority lease was not held".into(),
					))?
					.active_mut()?;
				if let PageImageOrigin::ThreadAttachment { attachment, .. } = &page_sel.origin {
					if !self
						.run
						.context
						.binding_snapshot
						.as_deref()
						.is_some_and(|snap| snap.supports_thread_attachment_selection())
					{
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotGranted,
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
						|| record["sha256"] != page_sel.source_digest
						|| attachment.expected_digest != page_sel.source_digest
					{
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
				}
				if let PageImageOrigin::Drive {
					entry_id: entry, ..
				} = page_sel.origin
					&& !crate::apps::drives::repository::source_visible(access, entry).await?
				{
					return Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				let tenant = access.identity.tenant.clone();
				let (size, head, immutable_verified) =
					read_page_image_header(self.store, &tenant, &page_sel.page_image).await?;
				let media_type = aidash_domain::capabilities::extraction::PAGE_IMAGE_MEDIA_TYPE;
				aidash_domain::provider::validate_media_header(media_type, &head)?;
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
					return Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					));
				}
				if self.lease.is_none() {
					self.lease = Some(self.access.clone().write_owned().await);
				}
				let access = self
					.lease
					.as_mut()
					.ok_or(aidash_application::Error::Internal(
						"the media authority lease was not held".into(),
					))?
					.active_mut()?;
				if !crate::apps::drives::repository::source_visible(access, drive_sel.drive_entry)
					.await?
				{
					return Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				let tenant = access.identity.tenant.clone();
				let file =
					crate::apps::drives::tools::model_file_metadata(access, drive_sel).await?;
				let size_u64 = u64::try_from(file.size)
					.map_err(|_| aidash_application::Error::Conflict("OBJECT_INTEGRITY".into()))?;
				let (head, immutable_verified) =
					read_blob_header(self.store, &tenant, &file.digest, size_u64).await?;
				aidash_domain::provider::validate_media_header(&file.media_type, &head)?;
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
					let media_type = metadata["attachment"]["media_type"].as_str().ok_or(
						aidash_application::Error::Internal(
							"the stored attachment has no media type".into(),
						),
					)?;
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
					.ok_or(aidash_application::Error::Internal(
						"the media authority lease was not held".into(),
					))?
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
				let tenant = access.identity.tenant.clone();
				let (header, source) = if object_id.is_some() {
					let (head, immutable_verified) =
						match read_blob_header(self.store, &tenant, &sha256, size_u64).await {
							Ok(value) => value,
							Err(error) if attachment_unavailable(&error) => {
								return Ok(HandleResolution::Unavailable);
							}
							Err(error) => return Err(error.into()),
						};
					(
						head,
						MediaSource::BlobStore {
							selection: selection.clone(),
							immutable_verified,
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
						head,
						MediaSource::LegacyInlineAttachment {
							attachment_id: id,
							message_id: att_sel.message_id,
						},
					)
				};
				aidash_domain::provider::validate_media_header(&media_type, &header)?;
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
					let mut scope = ScopedMedia {
						access,
						store: self.store,
						pending: None,
					};
					use aidash_application::ports::execution::media::MediaAttachments as _;
					let handle = scope
						.wav_rendition_handle(thread, &meta, att_sel.message_id)
						.await?
						.ok_or_else(|| {
							aidash_application::Error::NotFound("WAV rendition unavailable".into())
						})?;
					return Ok(HandleResolution::handle(
						format!("Selected Thread Attachment: {filename}"),
						handle,
					));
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
	async fn drive_file(
		&mut self,
		selection: &aidash_domain::media::DriveFileSelection,
	) -> Result<(String, aidash_domain::provider::ContentPart)> {
		if !self.run.is_local(self.store.deployment.as_str()) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
			.active_mut()?;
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
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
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
		self.files = files;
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
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
			.active_mut()?;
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
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		if self.lease.is_none() {
			self.lease = Some(self.access.clone().write_owned().await);
		}
		let access = self
			.lease
			.as_mut()
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
			.active_mut()?;
		if let aidash_domain::media::PageImageOrigin::ThreadAttachment { attachment, .. } =
			&selection.origin
		{
			if !self
				.run
				.context
				.binding_snapshot
				.as_deref()
				.is_some_and(|snap| snap.supports_thread_attachment_selection())
			{
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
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
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
		}
		// A Drive page is shown only while its source stays visible to the Run.
		if let aidash_domain::media::PageImageOrigin::Drive {
			entry_id: entry, ..
		} = selection.origin
			&& !crate::apps::drives::repository::source_visible(access, entry).await?
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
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
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
			.active_mut()?;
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
				aidash_application::Error::Internal(
					"the stored attachment has no media type".into(),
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
			.ok_or(aidash_application::Error::Internal(
				"the media authority lease was not held".into(),
			))?
			.active_mut()?;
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
					| aidash_application::Error::Forbidden
					| aidash_application::Error::ForbiddenBecause(_)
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
		assert!(attachment_unavailable(&crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible
		)));
		assert!(attachment_unavailable(&crate::Error::NotFound(
			"missing".into()
		)));
		assert!(!attachment_unavailable(&crate::Error::Conflict(
			"OBJECT_INTEGRITY".into()
		)));
	}
}
