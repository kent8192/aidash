//! Media bytes the blob store holds, read with no transaction open (ADR 0234).
//! A batch is resolved under an authority from rows alone; what it still needs
//! of the bytes is read here, and the batch is then resolved again.
use crate::{
	Error, Result,
	apps::{
		execution::repositories::{
			capability_objects::{NewObject, SealedObject},
			stored_files::StoredBlob,
		},
		workspaces::models::ChannelAttachment,
	},
	authorization::access::Access,
	store::Store,
};
use aidash_application::{OutsideTx, ports::execution::HumanMediaBatch};
use aidash_domain::{
	media::{MediaHandle, MediaSource, ModelMedia},
	provider::{ContentPart, MEDIA_HEADER_BYTES, validate_media_header},
};
use reinhardt::{
	db::orm::{FieldAssignment, Model as _},
	query::{Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _},
};
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

/// How often stored bytes may be missing before their row counts as broken.
/// The first time, the row may have been deleted since the batch was resolved.
const MISSING_ROUNDS: usize = 3;
/// Bytes one read of a source recording asks the store for.
const SOURCE_PART_BYTES: u64 = 4 * 1024 * 1024;

/// Whether the store proves the bytes it returns, so that they may leave the
/// Node without a second check (ADR 0246).
pub(super) async fn reads_verified(store: &Store) -> aidash_application::Result<bool> {
	Ok(store
		.capabilities
		.blob_store()
		.await?
		.guarantees_immutable_read_integrity())
}

/// The stored media of one batch whose first bytes match their media type.
#[derive(Default)]
pub(crate) struct CheckedMedia {
	checked: HashSet<(String, String)>,
	missing: usize,
	/// Digests of Thread Attachments whose bytes are gone, when the batch can
	/// go on without them.
	lost: Option<HashSet<String>>,
}

impl CheckedMedia {
	/// For media a Run selected: a Thread Attachment whose bytes are gone is
	/// reported to the model as unavailable, and the other media are sent.
	pub(crate) fn selected() -> Self {
		Self {
			lost: Some(HashSet::new()),
			..Self::default()
		}
	}

	pub(crate) fn lost(&self) -> HashSet<String> {
		self.lost.clone().unwrap_or_default()
	}

	/// The stored originals among `parts` that are not checked yet. A WAV this
	/// Node rendered needs no check: its source had one.
	pub(crate) fn unchecked(&self, parts: &[ContentPart]) -> Vec<MediaHandle> {
		self.unchecked_among(parts, &[])
	}

	/// The same for the media of Run messages, with those the model is not
	/// shown.
	pub(crate) fn unchecked_batch(&self, batch: &HumanMediaBatch) -> Vec<MediaHandle> {
		self.unchecked_among(&batch.parts, &batch.withheld)
	}

	fn unchecked_among(&self, parts: &[ContentPart], withheld: &[MediaHandle]) -> Vec<MediaHandle> {
		parts
			.iter()
			.filter_map(|part| match part {
				ContentPart::Handle(handle) => Some(handle.as_ref()),
				_ => None,
			})
			.chain(withheld)
			.filter(|handle| matches!(handle.source, MediaSource::BlobStore { .. }))
			.filter(|handle| {
				!self
					.checked
					.contains(&(handle.sha256.clone(), handle.media_type.clone()))
			})
			.cloned()
			.collect()
	}

	/// Check the first bytes of `handles`. An object whose bytes are gone stays
	/// unchecked: resolving the batch again tells whether its row is gone too.
	pub(crate) async fn check(
		&mut self,
		store: &Store,
		outside: &mut OutsideTx,
		tenant: &str,
		handles: Vec<MediaHandle>,
	) -> Result<()> {
		let mut missing = Vec::new();
		for handle in handles {
			let end = handle.size_bytes.min(MEDIA_HEADER_BYTES as u64);
			let head = StoredBlob::new(tenant, &handle.sha256, handle.size_bytes)
				.read(store, outside, 0..end)
				.await?;
			let Some(head) = head else {
				missing.push(handle);
				continue;
			};
			validate_media_header(&handle.media_type, &head)?;
			self.checked.insert((handle.sha256, handle.media_type));
		}
		self.count_missing(missing)
	}

	fn count_missing(&mut self, missing: Vec<MediaHandle>) -> Result<()> {
		if missing.is_empty() {
			return Ok(());
		}
		self.missing += 1;
		if self.missing < MISSING_ROUNDS {
			return Ok(());
		}
		for handle in missing {
			match (&mut self.lost, &handle.source) {
				(
					Some(lost),
					MediaSource::BlobStore {
						selection: ModelMedia::ThreadAttachment(_),
						..
					},
				) => {
					lost.insert(handle.sha256);
				}
				_ => return Err(Error::NotFound("media object unavailable".into())),
			}
		}
		Ok(())
	}
}

/// A WAV rendition that must be made before its attachment can be sent.
pub(crate) struct Render {
	pub(super) thread: Uuid,
	pub(super) attachment: Uuid,
	pub(super) media_type: String,
	pub(super) sha256: String,
	pub(super) size_bytes: i64,
	/// The recording itself when the attachment's row holds it.
	pub(super) inline: Option<Vec<u8>>,
}

/// A rendition whose bytes are stored but which no attachment names yet.
pub(crate) struct Rendered {
	thread: Uuid,
	attachment: Uuid,
	sha256: String,
	size_bytes: i64,
	object: SealedObject,
	wav_size: i64,
}

impl Render {
	/// Spool the recording, transcode it to a second spool file and stage that:
	/// neither is ever held whole in memory (ADR 0246).
	pub(crate) async fn run(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		tenant: &str,
	) -> Result<Rendered> {
		let size = u64::try_from(self.size_bytes)
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let spool = store.step_admission.spool();
		let source = spool
			.try_create(tenant, size, "audio_transcode_input")
			.map_err(aidash_application::Error::from)?;
		self.copy_source(store, outside, tenant, size, &source)
			.await?;
		let (wav, rendered) = crate::apps::workspaces::services::attachments::render_wav_to_spool(
			spool,
			tenant,
			&self.media_type,
			source,
		)
		.await?;
		let file = tokio::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(wav.path())
			.await
			.map_err(|error| wav.map_io_error(error))?;
		// Hand the existing WAV spool reservation straight to `seal_from_spool`
		// so we neither take a second `WorkerSpool` reservation nor copy bytes.
		let spool =
			crate::apps::execution::repositories::capability_objects::transfer::UploadSpool::from_existing(
				wav,
				file,
				rendered.size_bytes,
			);
		let object = store
			.capabilities
			.seal_from_spool(
				outside,
				&store.pool,
				tenant,
				NewObject {
					area: None,
					kind: "thread_attachment_wav",
					size: rendered.size_bytes,
					grandfather_existing: false,
				},
				spool,
				&rendered.sha256,
			)
			.await?;
		Ok(Rendered {
			thread: self.thread,
			attachment: self.attachment,
			sha256: self.sha256,
			size_bytes: self.size_bytes,
			object,
			wav_size: i64::try_from(rendered.size_bytes)
				.map_err(|_| Error::Invalid("MEDIA_TOO_LARGE".into()))?,
		})
	}

	async fn copy_source(
		&self,
		store: &Store,
		outside: &mut OutsideTx,
		tenant: &str,
		size: u64,
		target: &aidash_application::worker_budget::SpoolFile,
	) -> Result<()> {
		let mut file = tokio::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(target.path())
			.await
			.map_err(|error| target.map_io_error(error))?;
		let mut stored = StoredBlob::new(tenant, &self.sha256, size);
		let mut hasher = Sha256::new();
		let mut offset = 0_u64;
		loop {
			let part = match &self.inline {
				Some(content) => std::borrow::Cow::Borrowed(content.as_slice()),
				None => stored
					.read_from(store, outside, offset, SOURCE_PART_BYTES)
					.await?
					.ok_or_else(|| Error::NotFound("attachment unavailable".into()))?
					.into(),
			};
			if offset == 0 {
				let head = &part[..part.len().min(MEDIA_HEADER_BYTES)];
				validate_media_header(&self.media_type, head)?;
			}
			hasher.update(&part);
			file.write_all(&part)
				.await
				.map_err(|error| target.map_io_error(error))?;
			offset += part.len() as u64;
			if self.inline.is_some() || part.is_empty() || offset >= size {
				break;
			}
		}
		if offset != size || format!("{:x}", hasher.finalize()) != self.sha256 {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		file.flush()
			.await
			.map_err(|error| target.map_io_error(error))
			.map_err(Into::into)
	}
}

impl Rendered {
	/// Name the rendition in its attachment's row, unless another writer did so
	/// first: then this one's object is dropped.
	pub(crate) async fn publish(self, access: &mut Access) -> Result<()> {
		use crate::database::lock_order;
		let resource = lock_order::LockResource::ChannelAttachments;
		let keys = vec![lock_order::LockKey::Uuid(self.attachment)];
		let behavior = lock_order::late(&mut access.tx, resource, &keys);
		const COLUMNS: [&str; 3] = ["sha256", "size_bytes", "wav_object_id"];
		let row: Option<(String, i64, Option<Uuid>)> = lock_order::queries::query_optional_columns(
			&mut **access.tx,
			resource,
			keys,
			lock_order::LockMode::Update,
			behavior,
			// orm-query-exception: locks the row.
			Query::select()
				.columns(COLUMNS.map(Alias::new))
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(self.thread)))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(self.attachment)))
				.to_owned(),
			&COLUMNS,
		)
		.await?;
		let (sha256, size_bytes, published) =
			row.ok_or_else(|| Error::NotFound("attachment unavailable".into()))?;
		if sha256 != self.sha256 || size_bytes != self.size_bytes {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		if published.is_some() {
			return Ok(());
		}
		let (id, digest) = self.object.publish(access).await?;
		let fields: [FieldAssignment; 3] = [
			(ChannelAttachment::field_wav_object_id(), Some(id)).into(),
			(ChannelAttachment::field_wav_sha256(), Some(digest)).into(),
			(
				ChannelAttachment::field_wav_size_bytes(),
				Some(self.wav_size),
			)
				.into(),
		];
		let update = ChannelAttachment::objects()
			.filter(ChannelAttachment::field_thread_id().eq(self.thread))
			.filter(ChannelAttachment::field_id().eq(self.attachment))
			.update_fields_query(fields)?;
		access
			.tx
			.execute_generated(update.build(PostgresQueryBuilder), None)
			.await?;
		Ok(())
	}
}

#[cfg(test)]
mod tests;
