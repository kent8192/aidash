use super::*;
use crate::models::{Uploads, WorkspaceFiles};
use aidash_application::{
	ports::blob_store::{FencedBlobs, StorageGeneration},
	workspace_files::{Blob, FileVersion, NewUpload, Upload},
};
use aidash_domain::{capabilities::Digest, ids::FileId, workspace_files::WorkspaceFile};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Duration;
use http::{HeaderValue, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const MISMATCH: &str = "Upload SHA-256 mismatch";

fn blob(key: &str, size: i64, digest: &str) -> Result<Blob> {
	let invalid = || Error::Internal("Invalid Workspace blob locator".into());
	let (sha, generation) = key.split_once("/g").ok_or_else(invalid)?;
	if sha != digest {
		return Err(invalid());
	}
	Ok(Blob {
		digest: sha.parse().map_err(|_| invalid())?,
		generation: StorageGeneration::from_column(generation.parse().map_err(|_| invalid())?)?,
		size: size.try_into().map_err(|_| invalid())?,
	})
}

#[derive(Deserialize)]
struct Part {
	storage_key: String,
	size: i64,
	sha256: String,
}

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	meta: &mut Metadata,
) -> Result<()> {
	let ws = state.workspace.id.get();
	for row in Uploads::rows(tx, ws).await? {
		let completed = if let Some(time) = row.completed_at {
			let digest = row
				.sha256
				.as_deref()
				.ok_or_else(|| Error::Internal("Missing upload digest".into()))?;
			Some((blob(&row.storage_key, row.received_bytes, digest)?, time))
		} else {
			if let Some(expected) = row.sha256 {
				meta.expected_digests.insert(row.id, expected);
			}
			None
		};
		let parts: Vec<Part> = serde_json::from_value(row.parts)?;
		state.files.uploads.insert(
			row.id,
			Upload {
				id: row.id,
				workspace_id: row.workspace_id.into(),
				created_by: row.created_by.into(),
				file_name: row.file_name,
				media_type: row.media_type,
				total_bytes: row.total_bytes,
				received_bytes: row.received_bytes,
				parts: parts
					.iter()
					.map(|p| blob(&p.storage_key, p.size, &p.sha256))
					.collect::<Result<_>>()?,
				writer: row.writer.zip(row.writer_expires_at),
				expires_at: row.expires_at,
				completed,
				created_at: row.created_at,
				updated_at: row.updated_at,
			},
		);
	}
	for row in WorkspaceFiles::rows(tx, ws).await? {
		let file: WorkspaceFile = serde_json::from_value(json!(row))?;
		let blob = blob(&row.storage_key, row.size_bytes, &row.sha256)?;
		state
			.files
			.versions
			.insert((file.id, file.version), FileVersion { file, blob });
	}
	Ok(())
}

fn upload_row(upload: &Upload, meta: &Metadata) -> Uploads {
	let sha256 = upload
		.completed
		.as_ref()
		.map(|(blob, _)| blob.digest.to_string())
		.or_else(|| meta.expected_digests.get(&upload.id).cloned());
	Uploads {
		id: upload.id,
		workspace_id: upload.workspace_id.get(),
		created_by: upload.created_by.get(),
		file_name: upload.file_name.clone(),
		media_type: upload.media_type.clone(),
		total_bytes: upload.total_bytes,
		received_bytes: upload.received_bytes,
		storage_key: upload.storage_key(),
		sha256,
		parts: Value::Array(
			upload
				.parts
				.iter()
				.map(
					|p| json!({"storage_key":p.storage_key(),"sha256":p.digest.to_string(),"size":p.size}),
				)
				.collect(),
		),
		writer: upload.writer.map(|(key, _)| key),
		writer_expires_at: upload.writer.map(|(_, until)| until),
		expires_at: upload.expires_at,
		completed_at: upload.completed.as_ref().map(|(_, when)| *when),
		created_at: upload.created_at,
		updated_at: upload.updated_at,
	}
}

pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	meta: &Metadata,
) -> Result<()> {
	for (id, upload) in &state.files.uploads {
		let prior = before.files.uploads.get(id);
		// Only an append, writer release or collection can change an existing
		// upload. Skip rebuilding its entire part manifest on unrelated writes.
		if prior.is_some_and(|old| {
			old.updated_at == upload.updated_at
				&& old.writer == upload.writer
				&& old.expires_at == upload.expires_at
				&& old.received_bytes == upload.received_bytes
				&& old.parts == upload.parts
				&& old.completed == upload.completed
		}) {
			continue;
		}
		let row = upload_row(upload, meta);
		if let Some(expected) = meta.expected_digests.get(id)
			&& row.sha256.as_ref() != Some(expected)
		{
			return Err(Error::Unprocessable(MISMATCH.into()));
		}
		if prior.is_some() {
			row.put(tx).await?;
		} else {
			row.add(tx).await?;
		}
	}
	for (id, upload) in &before.files.uploads {
		if !state.files.uploads.contains_key(id) {
			upload_row(upload, meta).remove(tx).await?;
		}
	}
	for (key, version) in &state.files.versions {
		let prior = before.files.versions.get(key);
		if prior.is_some_and(|v| v.file == version.file && v.blob == version.blob) {
			continue;
		}
		let mut fields = json!(version.file);
		fields["storage_key"] = json!(version.blob.storage_key());
		let row: WorkspaceFiles = serde_json::from_value(fields)?;
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
	upload_id: Uuid,
	path: String,
	expected_version: Option<i32>,
}

pub(super) fn show(state: &WorkspaceState, path: &[&str]) -> Result<Value> {
	let ["files"] = path else {
		return Err(Error::NotFound("Workspace file endpoint".into()));
	};
	let mut latest = BTreeMap::new();
	// Ordered by file id and increasing version.
	for version in state
		.files
		.versions
		.values()
		.filter(|v| v.file.deleted_at.is_none())
	{
		latest.insert(&version.file.path, &version.file);
	}
	Ok(json!(latest.values().collect::<Vec<_>>()))
}

pub(super) fn handle(
	state: &mut WorkspaceState,
	actor: &Actor,
	path: &[&str],
	req: &Request,
	now: Time,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("POST", ["files"]) => {
			let publish: Publish = serde_json::from_value(req.json()?)?;
			let file = state
				.publish_file(
					person(actor)?,
					publish.upload_id,
					&publish.path,
					publish.expected_version,
					now,
				)
				.map_err(reference)?;
			state.workspace_event(
				"file.published",
				aidash_domain::duties::EventInput {
					external_event_key: format!("file:{}:{}", file.id, file.version),
					payload: json!(file),
				},
				Some(file.id.to_string()),
				now,
			)?;
			Ok(json!(file))
		}
		("DELETE", ["files", id]) => {
			state.delete_file(person(actor)?, id.parse()?, now)?;
			Ok(Value::Null)
		}
		_ => Err(Error::NotFound("Workspace file endpoint".into())),
	}
}

/// The bytes of one version, as they were published. They are for saving: whatever type the file
/// claims, a browser must not run it with the rights of this origin.
pub(super) async fn download(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	id: FileId,
	version: i32,
) -> Result<Reply> {
	let find = move |state: &WorkspaceState, _| {
		let found = state.file_version(person, id, version)?;
		Ok((found.file.content.media_type.clone(), found.blob.clone()))
	};
	let (media_type, blob) = store.read_workspace(outside, ws, find).await?;
	let mut bytes = Vec::new();
	let length = store
		.blobs
		.read_generation(outside, ws, blob.digest, blob.generation, None, &mut bytes)
		.await?
		.ok_or_else(|| Error::NotFound("File content".into()))?;
	if length != blob.size || Digest::from_bytes(Sha256::digest(&bytes).into()) != blob.digest {
		return Err(Error::Conflict(
			"File content does not match its published version".into(),
		));
	}
	// The right to it may have ended during the read, or the file may be gone.
	store.read_workspace(outside, ws, find).await?;
	let mut reply = Reply::empty(StatusCode::OK);
	reply.body = bytes.into();
	let octets = HeaderValue::from_static("application/octet-stream");
	for (name, value) in [
		(
			"content-type",
			HeaderValue::from_str(&media_type).unwrap_or(octets),
		),
		(
			"content-disposition",
			HeaderValue::from_static("attachment"),
		),
		(
			"x-content-type-options",
			HeaderValue::from_static("nosniff"),
		),
		(
			"cache-control",
			HeaderValue::from_static("private, no-store"),
		),
	] {
		reply.headers.insert(name, value);
	}
	Ok(reply)
}

const TUS_VERSION: &str = "1.0.0";
const MAX_PART: usize = 16 * 1024 * 1024;

pub(super) fn failure(error: Error) -> Reply {
	let response = error.http_response();
	let mut headers = response.headers;
	headers.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
	Reply {
		status: response.status,
		headers,
		body: response.body,
	}
}

fn reply(status: StatusCode) -> Reply {
	let mut r = Reply::empty(status);
	r.headers
		.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
	r
}

fn progress(status: StatusCode, offset: i64, expires_at: Option<Time>) -> Reply {
	let mut r = reply(status);
	r.headers.insert("upload-offset", offset.into());
	if let Some(expires) = expires_at {
		let date = expires.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
		r.headers
			.insert("upload-expires", date.parse().expect("HTTP date"));
	}
	r
}

fn number(req: &Request, key: &str) -> Result<i64> {
	req.header(key)
		.and_then(|s| s.parse::<i64>().ok())
		.filter(|n| *n >= 0)
		.ok_or_else(|| Error::Invalid(format!("Expected a nonnegative {key}")))
}

fn metadata(req: &Request) -> Result<BTreeMap<&str, String>> {
	let mut fields = BTreeMap::new();
	let invalid = || Error::Invalid("Invalid Upload-Metadata".into());
	if let Some(header) = req.header("upload-metadata") {
		for entry in header.split(',') {
			let entry = entry.trim();
			let (key, encoded) = entry.split_once(' ').unwrap_or((entry, ""));
			if key.is_empty() || key.chars().any(char::is_whitespace) {
				return Err(invalid());
			}
			let raw = STANDARD.decode(encoded).map_err(|_| invalid())?;
			let value = String::from_utf8(raw).map_err(|_| invalid())?;
			if fields.insert(key, value).is_some() {
				return Err(invalid());
			}
		}
	}
	Ok(fields)
}

async fn create(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	req: &Request,
) -> Result<Reply> {
	let length = number(req, "upload-length")?;
	let fields = metadata(req)?;
	let digest = fields
		.get("sha256")
		.map(|s| s.parse::<Digest>())
		.transpose()
		.map_err(|e| Error::Invalid(e.into()))?;
	let file_name = fields
		.get("filename")
		.cloned()
		.unwrap_or_else(|| "upload".into());
	let media_type = fields
		.get("filetype")
		.filter(|s| !s.is_empty())
		.cloned()
		.unwrap_or_else(|| "application/octet-stream".into());
	let (id, expires) = store
		.workspace_tx(outside, ws, async |tx| {
			let now = crate::lock_workspace(tx, ws).await?;
			let (mut state, _) = Box::pin(crate::store::load(tx, ws)).await?;
			let mut meta = Metadata::default();
			let id = state.create_upload(
				person,
				NewUpload {
					file_name,
					media_type,
					total_bytes: length,
					expires_at: now + Duration::hours(24),
				},
				now,
			)?;
			if let Some(digest) = digest {
				meta.expected_digests.insert(id, digest.to_string());
			}
			upload_row(&state.files.uploads[&id], &meta).add(tx).await?;
			Ok((id, state.files.uploads[&id].expires_at))
		})
		.await?;
	if length == 0 {
		append(store, outside, ws, person, id, 0, bytes::Bytes::new()).await?;
	}
	let mut r = progress(StatusCode::CREATED, 0, (length > 0).then_some(expires));
	r.headers.insert(
		"location",
		format!("/api/workspaces/{ws}/uploads/{id}")
			.parse()
			.expect("UUID path"),
	);
	Ok(r)
}

async fn append(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	id: Uuid,
	offset: i64,
	body: bytes::Bytes,
) -> Result<Reply> {
	let reserved = store
		.transact(outside, ws, |state, now| {
			let row = state.upload_status(person, id)?;
			if row.writer.is_some_and(|(_, until)| until > now) {
				return Err(aidash_application::Error::Conflict("UPLOAD_BUSY".into()));
			}
			if row.received_bytes != offset {
				return Err(aidash_application::Error::Conflict(
					"UPLOAD_OFFSET_MISMATCH".into(),
				));
			}
			if row.completed.is_some() && body.is_empty() {
				return Ok(None);
			}
			if row.expires_at <= now {
				return Err(aidash_application::Error::NotFound("Expired upload".into()));
			}
			if body.len() as i64 > row.total_bytes - offset
				|| (body.is_empty() && row.total_bytes != offset)
			{
				return Err(aidash_application::Error::Invalid(
					"Invalid upload part size".into(),
				));
			}
			let patch = state.begin_patch(person, id, offset, Duration::minutes(15), now)?;
			Ok(Some((patch, state.files.uploads[&id].writer)))
		})
		.await?;
	let Some((patch, writer)) = reserved else {
		return Ok(progress(StatusCode::NO_CONTENT, offset, None));
	};
	let stored = match patch
		.store(
			outside,
			store.blobs.clone(),
			Box::pin(std::io::Cursor::new(body)),
		)
		.await
	{
		Ok(stored) => stored,
		Err(error) => {
			release(store, outside, ws, id, writer, false).await?;
			return Err(error.into());
		}
	};
	let result = store
		.transact(outside, ws, |state, now| {
			let offset = state.finish_patch(&stored, now)?;
			let row = state.files.uploads.get_mut(&id).expect("appended");
			let expires = row.completed.is_none().then(|| {
				row.expires_at = now + Duration::hours(24);
				row.expires_at
			});
			// An upload alone does not wake a Worker. Retire intermediate
			// generations here, keeping the assembled content and upload id.
			Ok((offset, expires, state.reap_uploads(now)))
		})
		.await;
	if result.is_err() {
		// Delete staged generations only after a fresh transaction confirms
		// this writer still owns the uncommitted offset (including a bad hash).
		let mismatched = matches!(
			&result,
			Err(aidash_application::Error::Unprocessable(message)) if message == MISMATCH
		);
		if release(store, outside, ws, id, writer, mismatched).await? {
			stored.discard(outside, store.blobs.as_ref()).await?;
		}
	}
	let (offset, expires, unused) = result?;
	collect(store, outside, ws, unused).await;
	Ok(progress(StatusCode::NO_CONTENT, offset, expires))
}

async fn release(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: Uuid,
	writer: Option<(Uuid, Time)>,
	expire: bool,
) -> Result<bool> {
	let (owned, unused) = store
		.transact(outside, ws, |state, now| {
			if let Some(upload) = state.files.uploads.get_mut(&id)
				&& upload.writer == writer
				&& writer.is_some()
			{
				upload.writer = None;
				if expire {
					upload.expires_at = now;
				}
				Ok((true, state.reap_uploads(now)))
			} else {
				Ok((false, Vec::new()))
			}
		})
		.await?;
	collect(store, outside, ws, unused).await;
	Ok(owned)
}

pub(super) async fn upload(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	if req.method == "OPTIONS" || req.header("tus-resumable") != Some(TUS_VERSION) {
		let mut r = reply(if req.method == "OPTIONS" {
			StatusCode::NO_CONTENT
		} else {
			StatusCode::PRECONDITION_FAILED
		});
		r.headers
			.insert("tus-version", HeaderValue::from_static(TUS_VERSION));
		r.headers.insert(
			"tus-extension",
			HeaderValue::from_static("creation,termination,expiration"),
		);
		return Ok(r);
	}
	match (req.method.as_str(), path) {
		("POST", ["uploads"]) => create(store, outside, person, ws, req).await,
		("HEAD", ["uploads", id]) => {
			let id = id
				.parse()
				.map_err(|_| Error::Invalid("Invalid upload id".into()))?;
			let (length, offset, expires) = store
				.read_workspace(outside, ws, |state, now| {
					let row = state.upload_status(person, id)?;
					if row.completed.is_none() && row.expires_at <= now {
						return Err(aidash_application::Error::NotFound("Expired upload".into()));
					}
					Ok((
						row.total_bytes,
						row.received_bytes,
						row.completed.is_none().then_some(row.expires_at),
					))
				})
				.await?;
			let mut r = progress(StatusCode::OK, offset, expires);
			r.headers.insert("upload-length", length.into());
			r.headers
				.insert("cache-control", HeaderValue::from_static("no-store"));
			Ok(r)
		}
		("PATCH", ["uploads", id]) => {
			if req.header("content-type") != Some("application/offset+octet-stream") {
				return Ok(reply(StatusCode::UNSUPPORTED_MEDIA_TYPE));
			}
			if req.body.len() > MAX_PART {
				return Ok(reply(StatusCode::PAYLOAD_TOO_LARGE));
			}
			let id = id
				.parse()
				.map_err(|_| Error::Invalid("Invalid upload id".into()))?;
			append(
				store,
				outside,
				ws,
				person,
				id,
				number(req, "upload-offset")?,
				req.body.clone(),
			)
			.await
		}
		("DELETE", ["uploads", id]) => {
			let id = id
				.parse()
				.map_err(|_| Error::Invalid("Invalid upload id".into()))?;
			let garbage = store
				.transact(outside, ws, |state, now| {
					let row = state.upload_status(person, id)?;
					// A completed generation can already back a file or an Artifact.
					if row.completed.is_some() || row.writer.is_some_and(|(_, until)| until > now) {
						return Err(aidash_application::Error::Conflict(
							"Cannot terminate a completed or busy upload".into(),
						));
					}
					Ok(state.files.uploads.remove(&id).expect("found").parts)
				})
				.await?;
			collect(store, outside, ws, garbage).await;
			Ok(reply(StatusCode::NO_CONTENT))
		}
		_ => Err(Error::NotFound("Upload endpoint".into())),
	}
}

pub(super) async fn reap(
	store: &Store,
	outside: &mut OutsideTx,
	workspace: WorkspaceId,
) -> aidash_application::Result<()> {
	let garbage = store
		.transact(outside, workspace, |state, now| Ok(state.reap_uploads(now)))
		.await?;
	collect(store, outside, workspace, garbage).await;
	Ok(())
}

async fn collect(
	store: &Store,
	outside: &mut OutsideTx,
	workspace: WorkspaceId,
	garbage: Vec<Blob>,
) {
	for blob in garbage {
		if let Err(error) = store
			.blobs
			.delete_generation(outside, workspace, blob.digest, blob.generation)
			.await
		{
			// Ownership already committed. A cleanup failure must never cause a
			// client to resend bytes at the old offset.
			tracing::warn!(%error, %workspace, "Could not delete a retired upload part");
		}
	}
}
