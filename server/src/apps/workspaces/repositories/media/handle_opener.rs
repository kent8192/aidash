//! Reopenable `MediaOpener` backed by `BlobStore`, DB, Execution Pod, and the
//! disk-backed worker spool (`AIDASH_WORKER_SPOOL_DIR`, ADR 0246).
//!
//! Enforces H6 per storage source:
//! - Direct 1-pass streaming is allowed ONLY when
//!   `MediaSource::BlobStore { immutable_verified: true, .. }` AND exact size
//!   and Tenant scope match on open.
//! - Mutable sources (Scratch Space), backends lacking read-time integrity
//!   guarantees (`LocalBlobStore`, default `ObjectBlobStore`), legacy DB-inline
//!   Thread Attachments, transcoded audio renditions, and remote attachments
//!   MUST copy to the disk-backed worker spool and verify exact byte length and
//!   SHA-256 BEFORE returning (zero bytes sent externally on corruption).
//! - Execution authority is rechecked on initial send, 401 refresh retry,
//!   history replay, and worker restart.
use crate::{
	Error, Result,
	apps::execution::repositories::{operations::pods, stored_files::StoredBlob},
	database::native,
	store::Store,
};
use aidash_application::{
	ports::{
		blob_store::BlobReader,
		capabilities::{execution_pod::ManifestFile, pod_operations::PodContext},
		execution::media::{MediaOpener, OpenedMedia, RemoteAttachmentChanged},
	},
	tenancy::TenancyScope,
	worker_budget::{SpoolFile, SpoolReservation},
};
use aidash_domain::{
	Run,
	media::{MediaHandle, MediaSource, ModelMedia},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

pub(crate) struct StoreMediaOpener {
	pub(crate) store: Store,
	pub(crate) run: Run,
	pub(crate) tenant: String,
	pub(crate) home: Option<crate::federation::Home>,
}

impl StoreMediaOpener {
	fn tenancy(&self) -> Result<TenancyScope> {
		TenancyScope::tenant(&self.tenant).map_err(Into::into)
	}

	async fn verify_run_active(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		let mut tx = self
			.store
			.pool
			.begin_with(outside, &self.tenancy()?)
			.await?;
		let active: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(self.run.id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(self.tenant.clone())))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if active.is_none() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		tx.commit().await?;
		Ok(())
	}

	async fn open_access(
		&self,
		opening: &native::Opening,
	) -> Result<crate::apps::identity::services::access::Access> {
		let mut tx = self.store.pool.open(opening, &self.tenancy()?).await?;
		let subject: Option<String> = native::query_scalar(
			&Query::select()
				.column(Alias::new("root_subject"))
				.from(Alias::new("authorization_execution"))
				.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(self.run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		tx.commit().await?;
		let subject = subject.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		crate::apps::identity::services::access::Access::open_subject(
			opening,
			&self.store,
			&self.tenant,
			&subject,
			false,
		)
		.await
	}

	async fn spool_scratch_and_verify(
		&self,
		handle: &MediaHandle,
		scratch_path: &str,
		reservation: Option<&mut SpoolReservation>,
	) -> Result<OpenedMedia> {
		let (store, run, tenant) = (self.store.clone(), self.run.clone(), self.tenant.clone());
		let path = scratch_path.to_owned();
		// The provider call that sends `handle` holds this task's capability.
		let (pod, file) = on_own_root(move |outside| {
			Box::pin(async move {
				let pod = pod_context(outside, &store, &run, &tenant).await?;
				let file = aidash_application::capabilities::pod::files::snapshot_file(
					outside, &pod, &path,
				)
				.await?;
				Ok((pod, file))
			})
		})
		.await?;
		if file.size != handle.size_bytes || file.sha256 != handle.sha256 {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let spool_file = self
			.spool_file(handle, "scratch_verify", reservation)
			.await?;
		on_own_root(move |outside| {
			Box::pin(async move { copy_scratch(outside, &pod, &file, spool_file).await })
		})
		.await
	}

	/// A spool file for `handle`: from the request's reservation when it has
	/// one (#1957 H8), otherwise reserved on its own. Never blocks holding a DB
	/// connection or authority lock.
	async fn spool_file(
		&self,
		handle: &MediaHandle,
		purpose: &'static str,
		reservation: Option<&mut SpoolReservation>,
	) -> Result<SpoolFile> {
		let file = match reservation {
			Some(reservation) => reservation.file(handle.size_bytes, purpose),
			None => {
				self.store
					.step_admission
					.spool()
					.create(&self.tenant, handle.size_bytes, purpose)
					.await
			}
		};
		file.map_err(|refusal| aidash_application::Error::from(refusal).into())
	}

	async fn spool_remote(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
		reservation: Option<&mut SpoolReservation>,
	) -> Result<Option<OpenedMedia>> {
		let MediaSource::RemoteAttachment { selection } = &handle.source else {
			unreachable!()
		};
		let home = self
			.home
			.as_ref()
			.ok_or_else(|| Error::Internal("remote attachment requires a Run Home".into()))?;
		if selection.expected_digest != handle.sha256 {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let mut spool = self
			.spool_file(handle, "remote_attachment_verify", reservation)
			.await?;
		let mut writer = tokio::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(spool.path())
			.await
			.map_err(|e| spool.map_io_error(e))?;
		if home
			.write_thread_attachment(
				outside,
				selection.attachment_id,
				selection.message_id,
				&selection.expected_digest,
				Some((&handle.media_type, handle.size_bytes)),
				&mut writer,
			)
			.await?
			.is_none()
		{
			return Ok(None);
		}
		writer.flush().await.map_err(|e| spool.map_io_error(e))?;
		drop(writer);
		spool.set_written_bytes(handle.size_bytes);
		let file = tokio::fs::File::open(spool.path())
			.await
			.map_err(|e| spool.map_io_error(e))?;
		Ok(Some(OpenedMedia {
			reader: Box::pin(file),
			size_bytes: handle.size_bytes,
			sha256: handle.sha256.clone(),
			_guard: Some(Box::new(spool)),
		}))
	}
	async fn spool_and_verify(
		&self,
		handle: &MediaHandle,
		mut reader: BlobReader,
		purpose: &'static str,
		reservation: Option<&mut SpoolReservation>,
	) -> Result<OpenedMedia> {
		let mut spool_file = self.spool_file(handle, purpose, reservation).await?;
		let mut writer = tokio::io::BufWriter::with_capacity(
			64 * 1024,
			tokio::fs::OpenOptions::new()
				.write(true)
				.create_new(true)
				.open(spool_file.path())
				.await
				.map_err(|e| spool_file.map_io_error(e))?,
		);
		let mut hasher = Sha256::new();
		let mut count = 0u64;
		let mut buf = vec![0u8; 64 * 1024];
		loop {
			let n = reader.read(&mut buf).await.map_err(|e| {
				Error::Unavailable(format!(
					"failed reading media for pre-egress verification: {e}"
				))
			})?;
			if n == 0 {
				break;
			}
			count = count
				.checked_add(n as u64)
				.filter(|&total| total <= handle.size_bytes)
				.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into()))?;
			hasher.update(&buf[..n]);
			writer
				.write_all(&buf[..n])
				.await
				.map_err(|e| spool_file.map_io_error(e))?;
		}
		let actual_sha = format!("{:x}", hasher.finalize());
		if count != handle.size_bytes || actual_sha != handle.sha256 {
			// Dropping `spool_file` immediately unlinks the temp file and releases quota.
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		writer
			.flush()
			.await
			.map_err(|e| spool_file.map_io_error(e))?;
		drop(writer);
		spool_file.set_written_bytes(count);
		let verified_file = tokio::fs::File::open(spool_file.path())
			.await
			.map_err(|e| spool_file.map_io_error(e))?;
		Ok(OpenedMedia {
			reader: Box::pin(verified_file),
			size_bytes: count,
			sha256: actual_sha,
			_guard: Some(Box::new(spool_file)),
		})
	}

	/// Stream the stored object `handle` names. The provider call that sends it
	/// holds this task's capability, so the object is opened on a child task.
	async fn stored_reader(
		&self,
		handle: &MediaHandle,
		missing: &'static str,
	) -> Result<BlobReader> {
		let store = self.store.clone();
		let blob = StoredBlob::new(&self.tenant, &handle.sha256, handle.size_bytes);
		on_own_root(move |outside| {
			Box::pin(async move { Ok(blob.reader(&store, outside, None).await?) })
		})
		.await?
		.ok_or_else(|| Error::NotFound(missing.into()))
	}

	async fn open_raw_reader(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
	) -> Result<BlobReader> {
		match &handle.source {
			MediaSource::BlobStore { selection, .. } => {
				let digest = match selection {
					ModelMedia::PageImage(page) => page.page_image.as_str(),
					ModelMedia::File(file) => file.expected_digest.as_str(),
					ModelMedia::DriveFile(drive) => drive.expected_digest.as_str(),
					ModelMedia::ThreadAttachment(_) | ModelMedia::ScratchImage(_) => {
						handle.sha256.as_str()
					}
				};
				if digest != handle.sha256 {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				self.stored_reader(handle, "media object unavailable").await
			}
			MediaSource::LegacyInlineAttachment {
				attachment_id,
				message_id,
			} => {
				let mut tx = self
					.store
					.pool
					.begin_with(outside, &self.tenancy()?)
					.await?;
				let row: Option<(String, i64, Option<Vec<u8>>)> = native::query_as(
					&Query::select()
						.columns(["sha256", "size_bytes", "content"].map(Alias::new))
						.from(Alias::new("channel_attachments"))
						.and_where(
							Expr::col(Alias::new("thread_id")).eq(Expr::value(self.run.thread_id)),
						)
						.and_where(Expr::col(Alias::new("message_id")).eq(Expr::value(*message_id)))
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(*attachment_id)))
						.to_string(PostgresQueryBuilder),
				)
				.columns(&["sha256", "size_bytes", "content"])
				.fetch_optional(&mut **tx)
				.await?;
				tx.commit().await?;
				let Some((sha, size, Some(bytes))) = row else {
					return Err(Error::NotFound("attachment unavailable".into()));
				};
				if sha != handle.sha256 || u64::try_from(size).ok() != Some(handle.size_bytes) {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				Ok(Box::pin(std::io::Cursor::new(bytes)))
			}
			MediaSource::TranscodedAudio { .. } => {
				self.stored_reader(handle, "transcoded audio unavailable")
					.await
			}
			MediaSource::ScratchSpace { .. } => {
				unreachable!("ScratchSpace streams directly to spool via spool_scratch_and_verify")
			}
			MediaSource::RemoteAttachment { .. } => {
				unreachable!("remote attachments stream directly into the reserved spool")
			}
		}
	}
}

/// Run `work` on a child task that has its own capability.
async fn on_own_root<T: Send + 'static>(
	work: impl for<'a> FnOnce(
		&'a mut aidash_application::OutsideTx,
	) -> futures_util::future::BoxFuture<'a, Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	crate::database::provider_io::try_isolated_root(work)
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
}

/// The Pod of the Run's Scratch Space, placed with no transaction open if it
/// has none (ADR 0255 §4).
async fn pod_context(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: &Run,
	tenant: &str,
) -> Result<PodContext> {
	let scope = TenancyScope::tenant(tenant)?;
	let subject = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let subject: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("root_subject"))
					.from(Alias::new("authorization_execution"))
					.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			Ok(subject)
		})
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let mut rounds = pods::Rounds::default();
	loop {
		let attempt = crate::apps::identity::services::access::Access::scoped_subject(
			outside,
			store,
			tenant,
			&subject,
			false,
			async |access| {
				pods::tool_context(store, access, &run.metadata(), rounds.placed())
					.await
					.map_err(Error::from)
			},
		)
		.await;
		if let std::ops::ControlFlow::Break(pod) = rounds.settle(outside, store, attempt).await {
			return pod?.ok_or_else(|| Error::NotFound("Execution Pod".into()));
		}
	}
}

/// Copy a Scratch Space file into `spool_file`, refusing bytes that differ
/// from what the manifest listed.
async fn copy_scratch(
	outside: &mut aidash_application::OutsideTx,
	pod: &PodContext,
	file: &ManifestFile,
	mut spool_file: SpoolFile,
) -> Result<OpenedMedia> {
	let mut writer = tokio::io::BufWriter::with_capacity(
		64 * 1024,
		tokio::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(spool_file.path())
			.await
			.map_err(|e| spool_file.map_io_error(e))?,
	);
	let mut hasher = Sha256::new();
	let mut offset = 0u64;
	while offset < file.size {
		let block =
			aidash_application::capabilities::pod::files::read_part(outside, pod, file, offset)
				.await?;
		offset = offset
			.checked_add(block.len() as u64)
			.filter(|&total| total <= file.size)
			.ok_or_else(|| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		hasher.update(&block);
		writer
			.write_all(&block)
			.await
			.map_err(|e| spool_file.map_io_error(e))?;
	}
	let actual_sha = format!("{:x}", hasher.finalize());
	if offset != file.size || actual_sha != file.sha256 {
		// Dropping `spool_file` immediately unlinks the temp file and releases quota.
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	writer
		.flush()
		.await
		.map_err(|e| spool_file.map_io_error(e))?;
	drop(writer);
	spool_file.set_written_bytes(offset);
	let verified_file = tokio::fs::File::open(spool_file.path())
		.await
		.map_err(|e| spool_file.map_io_error(e))?;
	Ok(OpenedMedia {
		reader: Box::pin(verified_file),
		size_bytes: offset,
		sha256: actual_sha,
		_guard: Some(Box::new(spool_file)),
	})
}

#[async_trait]
impl MediaOpener for StoreMediaOpener {
	async fn recheck_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
	) -> aidash_application::Result<()> {
		self.verify_run_active(outside).await?;
		match &handle.source {
			MediaSource::BlobStore { selection, .. } => match selection {
				ModelMedia::PageImage(page) => {
					if !self.run.is_local(self.store.deployment.as_str()) {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::LocalRunOnly,
						));
					}
					let mut access =
						crate::database::native::Open::with(outside, async |opening| {
							self.open_access(&opening).await
						})
						.await?;
					let out: Result<()> = async {
						use aidash_domain::media::PageImageOrigin;
						match &page.origin {
							PageImageOrigin::ReferenceDocument { source, .. } => {
								let run = self.run.metadata();
								if run.agent_id != source.agent_id
									|| run.agent_version != source.agent_version
								{
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::WrongScope,
									));
								}
								let Some(snapshot) = self.run.context.binding_snapshot.as_deref()
								else {
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::NotGranted,
									));
								};
								if !crate::apps::execution::repositories::files::reference_documents::holds_original(
									&mut access,
									snapshot,
									&page.source_digest,
								)
								.await?
								{
									return Err(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted));
								}
							}
							PageImageOrigin::ThreadAttachment { attachment, .. } => {
								if !self
									.run
									.context
									.binding_snapshot
									.as_deref()
									.is_some_and(|snap| snap.supports_thread_attachment_selection())
								{
									return Err(Error::ForbiddenBecause(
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
									|| record["sha256"] != page.source_digest
									|| attachment.expected_digest != page.source_digest
								{
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::NotVisible,
									));
								}
							}
							PageImageOrigin::Drive {
								entry_id: entry, ..
							} => {
								if !crate::apps::drives::repository::source_visible(
									&mut access,
									*entry,
								)
								.await?
								{
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::NotVisible,
									));
								}
							}
							PageImageOrigin::Reference { path } => {
								use aidash_application::{
									capabilities::files,
									ports::capabilities::files::FileScopePort as _,
								};
								let mut scope = crate::bootstrap::file_scope(
									Some(&self.store),
									&mut access,
									Some(&self.run),
								);
								let config =
									files::settings(&mut scope, &self.run.metadata()).await?;
								let readable =
									scope.bound_references(&config).await?.into_iter().any(
										|file| {
											file.path == *path && file.digest == page.source_digest
										},
									);
								if !readable {
									return Err(Error::ForbiddenBecause(
										aidash_domain::ForbiddenReason::NotVisible,
									));
								}
							}
						}
						Ok(())
					}
					.await;
					access.finish(out).await?;
				}
				ModelMedia::DriveFile(drive) => {
					if !self.run.is_local(self.store.deployment.as_str()) {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::LocalRunOnly,
						));
					}
					let mut access =
						crate::database::native::Open::with(outside, async |opening| {
							self.open_access(&opening).await
						})
						.await?;
					let out: Result<()> = async {
						if !crate::apps::drives::repository::source_visible(
							&mut access,
							drive.drive_entry,
						)
						.await?
						{
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						let digest: Option<String> = native::query_scalar(
							&Query::select()
								.column(Alias::new("digest"))
								.from(Alias::new("drive_entries"))
								.and_where(
									Expr::col(Alias::new("id")).eq(Expr::value(drive.drive_entry)),
								)
								.and_where(
									Expr::col(Alias::new("tenant"))
										.eq(Expr::value(self.tenant.clone())),
								)
								.to_string(PostgresQueryBuilder),
						)
						.scalar_optional(&mut **access.tx)
						.await?;
						if digest.as_deref() != Some(drive.expected_digest.as_str()) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						Ok(())
					}
					.await;
					access.finish(out).await?;
				}
				ModelMedia::File(file) => {
					let mut tx = self
						.store
						.pool
						.begin_with(outside, &self.tenancy()?)
						.await?;
					let row: Option<(String, i64)> = native::query_as(
						&Query::select()
							.columns(["digest", "size"].map(Alias::new))
							.from(Alias::new("core_objects"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(file.file_id)))
							.and_where(
								Expr::col(Alias::new("tenant"))
									.eq(Expr::value(self.tenant.clone())),
							)
							.to_string(PostgresQueryBuilder),
					)
					.columns(&["digest", "size"])
					.fetch_optional(&mut **tx)
					.await?;
					tx.commit().await?;
					if row != Some((handle.sha256.clone(), handle.size_bytes as i64)) {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
				}
				ModelMedia::ThreadAttachment(att) => {
					let mut access =
						crate::database::native::Open::with(outside, async |opening| {
							self.open_access(&opening).await
						})
						.await?;
					let out: Result<()> = async {
						let resource = access.thread(self.run.thread_id).await?;
						access.require(&resource, "thread.read").await?;
						access
							.thread_record(self.run.thread_id, "message", att.message_id)
							.await?;
						let sha: Option<String> = native::query_scalar(
							&Query::select()
								.column(Alias::new("sha256"))
								.from(Alias::new("channel_attachments"))
								.and_where(
									Expr::col(Alias::new("thread_id"))
										.eq(Expr::value(self.run.thread_id)),
								)
								.and_where(
									Expr::col(Alias::new("message_id"))
										.eq(Expr::value(att.message_id)),
								)
								.and_where(
									Expr::col(Alias::new("id")).eq(Expr::value(att.attachment_id)),
								)
								.to_string(PostgresQueryBuilder),
						)
						.scalar_optional(&mut **access.tx)
						.await?;
						if sha.as_deref() != Some(att.expected_digest.as_str()) {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						}
						Ok(())
					}
					.await;
					access.finish(out).await?;
				}
				ModelMedia::ScratchImage(_) => {
					if !self.run.is_local(self.store.deployment.as_str()) {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::LocalRunOnly,
						));
					}
				}
			},
			MediaSource::LegacyInlineAttachment {
				attachment_id,
				message_id,
			} => {
				let mut access = crate::database::native::Open::with(outside, async |opening| {
					self.open_access(&opening).await
				})
				.await?;
				let out: Result<()> = async {
					let resource = access.thread(self.run.thread_id).await?;
					access.require(&resource, "thread.read").await?;
					access
						.thread_record(self.run.thread_id, "message", *message_id)
						.await?;
					let sha: Option<String> = native::query_scalar(
						&Query::select()
							.column(Alias::new("sha256"))
							.from(Alias::new("channel_attachments"))
							.and_where(
								Expr::col(Alias::new("thread_id"))
									.eq(Expr::value(self.run.thread_id)),
							)
							.and_where(
								Expr::col(Alias::new("message_id")).eq(Expr::value(*message_id)),
							)
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(*attachment_id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **access.tx)
					.await?;
					if sha.as_deref() != Some(handle.sha256.as_str()) {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					Ok(())
				}
				.await;
				access.finish(out).await?;
			}
			MediaSource::TranscodedAudio { selection, .. }
			| MediaSource::RemoteAttachment { selection } => {
				if let Some(home) = self.home.clone() {
					let attachment = selection.attachment_id.to_string();
					let metadata = match on_own_root(move |outside| {
						Box::pin(async move {
							home.read_record(outside, "attachment", &attachment).await
						})
					})
					.await
					{
						Ok(metadata) => metadata,
						Err(error)
							if matches!(&handle.source, MediaSource::RemoteAttachment { .. })
								&& super::attachment_unavailable(&error) =>
						{
							return Err(aidash_application::Error::Port(Box::new(
								RemoteAttachmentChanged,
							)));
						}
						Err(error) => return Err(error.into()),
					};
					if metadata["message_id"] != serde_json::json!(selection.message_id) {
						return Err(aidash_application::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					if metadata["sha256"] != selection.expected_digest {
						return Err(aidash_application::Error::Conflict(
							"OBJECT_INTEGRITY".into(),
						));
					}
					return Ok(());
				}
				let mut access = crate::database::native::Open::with(outside, async |opening| {
					self.open_access(&opening).await
				})
				.await?;
				let out: Result<()> = async {
					let resource = access.thread(self.run.thread_id).await?;
					access.require(&resource, "thread.read").await?;
					access
						.thread_record(self.run.thread_id, "message", selection.message_id)
						.await?;
					let sha: Option<String> = native::query_scalar(
						&Query::select()
							.column(Alias::new("sha256"))
							.from(Alias::new("channel_attachments"))
							.and_where(
								Expr::col(Alias::new("thread_id"))
									.eq(Expr::value(self.run.thread_id)),
							)
							.and_where(
								Expr::col(Alias::new("message_id"))
									.eq(Expr::value(selection.message_id)),
							)
							.and_where(
								Expr::col(Alias::new("id"))
									.eq(Expr::value(selection.attachment_id)),
							)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **access.tx)
					.await?;
					if sha.as_deref() != Some(selection.expected_digest.as_str()) {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
					Ok(())
				}
				.await;
				access.finish(out).await?;
			}
			MediaSource::ScratchSpace { .. } => {
				if !self.run.is_local(self.store.deployment.as_str()) {
					return Err(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					));
				}
			}
		}
		Ok(())
	}

	async fn open(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
	) -> aidash_application::Result<OpenedMedia> {
		self.open_with(outside, handle, None).await
	}

	async fn open_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handles: &[&MediaHandle],
	) -> aidash_application::Result<Vec<OpenedMedia>> {
		let total = handles
			.iter()
			.filter(|handle| handle.requires_pre_egress_spool())
			.try_fold(0u64, |total, handle| total.checked_add(handle.size_bytes))
			.ok_or_else(|| {
				aidash_application::Error::Invalid("request media size overflows u64".into())
			})?;
		// Reserve the request's whole spool need before opening any file.
		let mut reservation = if total > 0 {
			Some(
				self.store
					.step_admission
					.spool()
					.reserve(&self.tenant, total, "request_media")
					.await?,
			)
		} else {
			None
		};
		let mut opened = Vec::with_capacity(handles.len());
		for handle in handles {
			opened.push(
				self.open_with(outside, handle, reservation.as_mut())
					.await?,
			);
		}
		Ok(opened)
	}
}

impl StoreMediaOpener {
	async fn open_with(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
		reservation: Option<&mut SpoolReservation>,
	) -> aidash_application::Result<OpenedMedia> {
		handle.validate_metadata()?;
		if let MediaSource::ScratchSpace { scratch_path } = &handle.source {
			return self
				.spool_scratch_and_verify(handle, scratch_path, reservation)
				.await
				.map_err(Into::into);
		}
		if matches!(&handle.source, MediaSource::RemoteAttachment { .. }) {
			return self
				.spool_remote(outside, handle, reservation)
				.await?
				.ok_or_else(|| aidash_application::Error::Port(Box::new(RemoteAttachmentChanged)));
		}
		let reader = self.open_raw_reader(outside, handle).await?;
		if handle.requires_pre_egress_spool() {
			let purpose = match &handle.source {
				MediaSource::ScratchSpace { .. } => unreachable!(),
				MediaSource::LegacyInlineAttachment { .. } => "inline_attachment_verify",
				MediaSource::TranscodedAudio { .. } => "transcoded_audio_verify",
				MediaSource::RemoteAttachment { .. } => "remote_attachment_verify",
				MediaSource::BlobStore { .. } => "blob_verify",
			};
			self.spool_and_verify(handle, reader, purpose, reservation)
				.await
				.map_err(Into::into)
		} else {
			// Direct 1-pass streaming permitted only for immutable verified BlobStore.
			Ok(OpenedMedia {
				reader,
				size_bytes: handle.size_bytes,
				sha256: handle.sha256.clone(),
				_guard: None,
			})
		}
	}
}
