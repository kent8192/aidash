//! Tus upload metadata and immutable Workspace input versions. Reserve an
//! offset under the upload lock, release it for blob I/O, then compare the
//! writer, offset, expiry and membership in a fresh transaction.
use crate::{
	Error, OutsideTx, Result,
	coordination::WorkspaceState,
	ports::blob_store::{
		BlobReader, BlobStore, FencedBlobs, PutResult, StagedBlob, StorageGeneration,
	},
	task_group::spawn_isolated_root,
};
use aidash_domain::{
	WorkspaceId,
	capabilities::Digest,
	ids::{FileId, IdentityId},
	workspace_files::{FileContent, WorkspaceFile},
};
use chrono::{DateTime, Duration, Utc};
use std::{collections::BTreeMap, sync::Arc};
use tokio::io::{AsyncReadExt, duplex};
use uuid::Uuid;

#[derive(Clone, Default)]
pub struct Files {
	pub uploads: BTreeMap<Uuid, Upload>,
	pub versions: BTreeMap<(FileId, i32), FileVersion>,
}

#[derive(Clone, Debug)]
pub struct FileVersion {
	pub file: WorkspaceFile,
	pub blob: Blob,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
	pub digest: Digest,
	pub generation: StorageGeneration,
	pub size: u64,
}

impl Blob {
	pub fn storage_key(&self) -> String {
		format!("{}/{}", self.digest, self.generation)
	}

	async fn publish(
		store: &dyn BlobStore,
		outside: &mut OutsideTx,
		staged: StagedBlob,
	) -> Result<Self> {
		let value = (Uuid::new_v4().as_u128() >> 65) as i64;
		let generation = StorageGeneration::new(value.max(2)).expect("positive generation");
		let blob = Self {
			digest: staged.digest(),
			size: staged.size(),
			generation,
		};
		if store.publish_staged(outside, staged, generation).await? == PutResult::AlreadyPresent {
			// A later refusal may delete only a generation owned by this writer.
			return Err(Error::Conflict("upload generation already exists".into()));
		}
		Ok(blob)
	}
}

#[derive(Clone, Debug)]
pub struct Upload {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub created_by: IdentityId,
	pub file_name: String,
	pub media_type: String,
	pub total_bytes: i64,
	pub received_bytes: i64,
	pub parts: Vec<Blob>,
	pub writer: Option<(Uuid, DateTime<Utc>)>,
	pub expires_at: DateTime<Utc>,
	pub completed: Option<(Blob, DateTime<Utc>)>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Upload {
	/// Logical key for uploads.storage_key. An open upload reads from its
	/// ordered parts until publication replaces the key with the assembled blob.
	pub fn storage_key(&self) -> String {
		self.completed.as_ref().map_or_else(
			|| format!("uploads/{}", self.id),
			|(blob, _)| blob.storage_key(),
		)
	}

	/// Whether [`reap_uploads`](WorkspaceState::reap_uploads) has something to drop here: the
	/// pieces of a completed upload, or all of an abandoned one. No writer outlives the expiry.
	pub(crate) fn cleanup_due(&self, now: DateTime<Utc>) -> bool {
		if self.completed.is_some() {
			!self.parts.is_empty()
		} else {
			self.expires_at <= now
		}
	}
}

pub struct NewUpload {
	pub file_name: String,
	pub media_type: String,
	pub total_bytes: i64,
	pub expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct Patch {
	workspace: WorkspaceId,
	person: IdentityId,
	upload: Uuid,
	writer: Uuid,
	offset: i64,
	total: i64,
	parts: Vec<Blob>,
}

#[derive(Debug)]
pub struct StoredPatch {
	patch: Patch,
	part: Blob,
	assembled: Option<Blob>,
}

impl Patch {
	/// Outside both short transactions. A successor uses distinct object
	/// generations even if the same bytes are sent again.
	pub async fn store(
		self,
		outside: &mut OutsideTx,
		store: Arc<dyn BlobStore>,
		bytes: BlobReader,
	) -> Result<StoredPatch> {
		let remaining = (self.total - self.offset) as u64;
		let staged = store
			.stage_stream(outside, self.workspace, Box::pin(bytes.take(remaining + 1)))
			.await?;
		if staged.workspace_id() != self.workspace
			|| staged.size() > remaining
			|| staged.size() == 0 && remaining > 0
		{
			store.abort_staged(outside, staged).await?;
			return Err(Error::Invalid("wrong upload length or scope".into()));
		}
		let part = Blob::publish(store.as_ref(), outside, staged).await?;
		let assembled = if part.size != remaining {
			None
		} else if self.parts.is_empty() {
			Some(part.clone())
		} else {
			let mut parts = self.parts.clone();
			parts.push(part.clone());
			match assemble(
				outside,
				store.clone(),
				self.workspace,
				parts,
				self.total as u64,
			)
			.await
			{
				Ok(blob) => Some(blob),
				Err(error) => {
					store
						.delete_generation(outside, self.workspace, part.digest, part.generation)
						.await?;
					return Err(error);
				}
			}
		};
		Ok(StoredPatch {
			patch: self,
			part,
			assembled,
		})
	}
}

/// Assemble in order with bounded buffering. The child owns its own loan
/// while the caller writes the whole stream into a new staged object.
async fn assemble(
	outside: &mut OutsideTx,
	store: Arc<dyn BlobStore>,
	workspace: WorkspaceId,
	parts: Vec<Blob>,
	size: u64,
) -> Result<Blob> {
	let (mut writer, reader) = duplex(64 * 1024);
	let source = store.clone();
	let copy = spawn_isolated_root(outside, move |child| {
		Box::pin(async move {
			for part in parts {
				if !source
					.verify_generation(child, workspace, part.digest, part.generation, part.size)
					.await? || source
					.read_generation(
						child,
						workspace,
						part.digest,
						part.generation,
						None,
						&mut writer,
					)
					.await? != Some(part.size)
				{
					return Err(Error::Conflict("upload part lost or changed".into()));
				}
			}
			Ok(())
		})
	});
	let staged = store
		.stage_stream(outside, workspace, Box::pin(reader))
		.await?;
	let result = copy
		.try_join()
		.await
		.map_err(|e| Error::Conflict(e.to_string()))
		.and_then(|done| done.value);
	if result.is_err() || staged.workspace_id() != workspace || staged.size() != size {
		store.abort_staged(outside, staged).await?;
		result?;
		return Err(Error::Conflict(
			"upload assembly length or scope changed".into(),
		));
	}
	Blob::publish(store.as_ref(), outside, staged).await
}

impl StoredPatch {
	/// Only after a definite refusal, never after an ambiguous commit.
	pub async fn discard(self, outside: &mut OutsideTx, store: &dyn BlobStore) -> Result<()> {
		if let Some(blob) = self.assembled
			&& blob != self.part
		{
			store
				.delete_generation(outside, self.patch.workspace, blob.digest, blob.generation)
				.await?;
		}
		store
			.delete_generation(
				outside,
				self.patch.workspace,
				self.part.digest,
				self.part.generation,
			)
			.await
	}
}

impl WorkspaceState {
	pub fn create_upload(
		&mut self,
		person: IdentityId,
		request: NewUpload,
		now: DateTime<Utc>,
	) -> Result<Uuid> {
		self.access(person)?;
		if request.file_name.trim().is_empty()
			|| request.file_name.chars().any(char::is_control)
			|| !request.media_type.contains('/')
			|| request.media_type.chars().any(char::is_control)
			|| request.total_bytes < 0
			|| request.expires_at <= now
		{
			return Err(Error::Invalid("invalid upload metadata".into()));
		}
		let id = Uuid::new_v4();
		self.files.uploads.insert(
			id,
			Upload {
				id,
				workspace_id: self.workspace.id,
				created_by: person,
				file_name: request.file_name,
				media_type: request.media_type,
				total_bytes: request.total_bytes,
				received_bytes: 0,
				parts: Vec::new(),
				writer: None,
				expires_at: request.expires_at,
				completed: None,
				created_at: now,
				updated_at: now,
			},
		);
		Ok(id)
	}

	pub fn upload_status(&self, person: IdentityId, id: Uuid) -> Result<&Upload> {
		self.access(person)?;
		self.files
			.uploads
			.get(&id)
			.filter(|u| u.workspace_id == self.workspace.id && u.created_by == person)
			.ok_or_else(|| Error::NotFound("upload".into()))
	}

	pub fn begin_patch(
		&mut self,
		person: IdentityId,
		id: Uuid,
		offset: i64,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<Patch> {
		let current = self.upload_status(person, id)?;
		if current.received_bytes != offset
			|| current.completed.is_some()
			|| current.expires_at <= now
			|| current.writer.is_some_and(|(_, until)| until > now)
			|| lease <= Duration::zero()
		{
			return Err(Error::Conflict(
				"upload is closed, busy or at another offset".into(),
			));
		}
		let expires = now
			.checked_add_signed(lease)
			.ok_or_else(|| Error::Invalid("upload lease too long".into()))?;
		let writer = Uuid::new_v4();
		let patch = Patch {
			workspace: self.workspace.id,
			person,
			upload: id,
			writer,
			offset,
			total: current.total_bytes,
			parts: current.parts.clone(),
		};
		let row = self.files.uploads.get_mut(&id).expect("just read");
		row.writer = Some((writer, expires.min(row.expires_at)));
		row.updated_at = now;
		Ok(patch)
	}

	/// Returns the new Upload-Offset. Subsequent appends cannot replace it.
	pub fn finish_patch(&mut self, stored: &StoredPatch, now: DateTime<Utc>) -> Result<i64> {
		let patch = &stored.patch;
		let current = self.upload_status(patch.person, patch.upload)?;
		if self.workspace.id != patch.workspace
			|| current.expires_at <= now
			|| current.completed.is_some()
			|| current.received_bytes != patch.offset
			|| current.total_bytes != patch.total
			|| current.parts != patch.parts
			|| current
				.writer
				.is_none_or(|(id, until)| id != patch.writer || until <= now)
		{
			return Err(Error::Conflict("stale upload writer".into()));
		}
		let row = self
			.files
			.uploads
			.get_mut(&patch.upload)
			.expect("just read");
		row.writer = None;
		row.parts.push(stored.part.clone());
		row.received_bytes += stored.part.size as i64;
		row.completed = stored.assembled.clone().map(|blob| (blob, now));
		row.updated_at = now;
		Ok(row.received_bytes)
	}

	/// Drop abandoned uploads and the intermediate pieces of completed uploads.
	/// Reclaim these generations only after the metadata transaction commits.
	pub fn reap_uploads(&mut self, now: DateTime<Utc>) -> Vec<Blob> {
		let mut unused = Vec::new();
		self.files.uploads.retain(|_, row| {
			if row.workspace_id != self.workspace.id || !row.cleanup_due(now) {
				return true;
			}
			if let Some((assembled, _)) = &row.completed {
				unused.extend(row.parts.drain(..).filter(|part| part != assembled));
				return true;
			}
			unused.append(&mut row.parts);
			false
		});
		unused
	}

	pub fn publish_file(
		&mut self,
		person: IdentityId,
		upload: Uuid,
		path: &str,
		expected_version: Option<i32>,
		now: DateTime<Utc>,
	) -> Result<WorkspaceFile> {
		let by = self.access(person)?;
		let row = self.upload_status(person, upload)?;
		let (blob, _) = row
			.completed
			.as_ref()
			.ok_or_else(|| Error::Conflict("upload incomplete".into()))?;
		let content = FileContent {
			sha256: blob.digest.to_string(),
			size_bytes: row.total_bytes,
			media_type: row.media_type.clone(),
		};
		let latest = self
			.files
			.versions
			.values()
			.map(|v| &v.file)
			.filter(|file| {
				file.path == path
					&& file.deleted_at.is_none()
					&& file.workspace_id == self.workspace.id
			})
			.max_by_key(|file| file.version);
		let file = match (latest, expected_version) {
			(Some(current), Some(expected)) => current.replace(expected, content, by, now)?,
			(None, None) => WorkspaceFile::upload(
				Uuid::new_v4().into(),
				self.workspace.id,
				path,
				content,
				by,
				now,
			)?,
			_ => return Err(Error::Conflict("file was created or deleted".into())),
		};
		let version = FileVersion {
			file: file.clone(),
			blob: blob.clone(),
		};
		self.files.versions.insert((file.id, file.version), version);
		Ok(file)
	}

	pub fn file_version(
		&self,
		person: IdentityId,
		id: FileId,
		version: i32,
	) -> Result<&FileVersion> {
		self.access(person)?;
		self.visible_file(id, version)
	}

	pub fn run_file_version(
		&self,
		auth: aidash_domain::RunAuthority,
		id: FileId,
		version: i32,
		now: DateTime<Utc>,
	) -> Result<&FileVersion> {
		self.admit(auth, now)?;
		self.visible_file(id, version)
	}

	fn visible_file(&self, id: FileId, version: i32) -> Result<&FileVersion> {
		self.files
			.versions
			.get(&(id, version))
			.filter(|v| v.file.workspace_id == self.workspace.id && v.file.deleted_at.is_none())
			.ok_or_else(|| Error::NotFound("file".into()))
	}

	pub fn delete_file(
		&mut self,
		person: IdentityId,
		id: FileId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		self.file_version(person, id, 1)?;
		for row in self.files.versions.values_mut().filter(|v| v.file.id == id) {
			row.file.delete(by, now)?;
		}
		for state in self.tasks.values_mut() {
			state
				.activity_contents
				.retain(|content| content.file_id != Some(id));
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
