use super::{
	MAX_UPLOAD_BYTES, paginate_items, parse_offset, resolve_arg_workspace, slice_bytes_response,
};
use crate::{Store, identity::mcp_token::AuthenticatedMcpClient, mcp::auth::ToolError};
use aidash_application::{
	OutsideTx,
	ports::{WorkspaceRepository, blob_store::FencedBlobs},
	workspace_files::NewUpload,
};
use aidash_domain::{WorkspaceId, capabilities::Digest, ids::FileId};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Duration;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFilesArgs {
	workspace_id: Option<WorkspaceId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_workspace_files(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListFilesArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let files = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let mut latest = BTreeMap::new();
			for version in state
				.files
				.versions
				.values()
				.filter(|v| v.file.deleted_at.is_none())
			{
				latest.insert(version.file.path.clone(), json!(version.file));
			}
			Ok(latest.into_values().collect::<Vec<_>>())
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	paginate_items("files", files, input.cursor.as_deref(), input.limit, extra)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFileArgs {
	workspace_id: Option<WorkspaceId>,
	file_id: FileId,
	version: Option<i32>,
	offset: Option<usize>,
	cursor: Option<String>,
	max_bytes: Option<usize>,
}

async fn reverify_file_access(
	store: &Store,
	outside: &mut OutsideTx,
	ws_id: WorkspaceId,
	person: aidash_domain::ids::IdentityId,
	file_id: FileId,
	version: i32,
) -> Result<(), ToolError> {
	store
		.read_workspace(outside, ws_id, move |state, _| {
			state.access(person)?;
			state.file_version(person, file_id, version)?;
			Ok(())
		})
		.await?;
	Ok(())
}

pub async fn read_workspace_file(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ReadFileArgs = serde_json::from_value(args)?;
	let offset = parse_offset(input.offset, input.cursor.as_deref())?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let file_id = input.file_id;
	let requested_version = input.version;

	let find = move |state: &aidash_application::coordination::WorkspaceState, _| {
		state.access(person)?;
		let version = match requested_version {
			Some(v) => v,
			None => {
				state
					.files
					.versions
					.range((file_id, 1)..=(file_id, i32::MAX))
					.next_back()
					.ok_or_else(|| aidash_application::Error::NotFound("Workspace file".into()))?
					.1
					.file
					.version
			}
		};
		let found = state.file_version(person, file_id, version)?;
		Ok((found.file.clone(), found.blob.clone()))
	};
	let (file, blob) = store.read_workspace(outside, ws.workspace.id, find).await?;
	let mut bytes = Vec::new();
	let length = store
		.blobs
		.read_generation(
			outside,
			ws.workspace.id,
			blob.digest,
			blob.generation,
			None,
			&mut bytes,
		)
		.await?
		.ok_or_else(|| ToolError::new("not_found", "File content not found."))?;
	if length != blob.size || Digest::from_bytes(Sha256::digest(&bytes).into()) != blob.digest {
		return Err(ToolError::new(
			"conflict",
			"File content does not match its published version.",
		));
	}
	reverify_file_access(
		store,
		outside,
		ws.workspace.id,
		person,
		file.id,
		file.version,
	)
	.await?;

	let mut meta = serde_json::Map::new();
	meta.insert("workspace_id".into(), json!(ws.workspace.id));
	meta.insert("file_id".into(), json!(file.id));
	meta.insert("version".into(), json!(file.version));
	meta.insert("path".into(), json!(file.path));
	meta.insert("media_type".into(), json!(file.content.media_type));
	meta.insert("sha256".into(), json!(file.content.sha256));
	slice_bytes_response(&bytes, offset, input.max_bytes, meta)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadFileArgs {
	workspace_id: Option<WorkspaceId>,
	path: String,
	content: String,
	#[serde(default)]
	encoding: Option<String>,
	#[serde(default)]
	media_type: Option<String>,
	expected_version: Option<i32>,
}

pub async fn upload_workspace_file(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: UploadFileArgs = serde_json::from_value(args)?;
	let raw_bytes = match input.encoding.as_deref().unwrap_or("utf-8") {
		"utf-8" | "utf8" | "text" => input.content.into_bytes(),
		"base64" => STANDARD
			.decode(input.content.as_bytes())
			.map_err(|_| ToolError::new("invalid_input", "Invalid base64 content."))?,
		other => {
			return Err(ToolError::new(
				"invalid_input",
				format!("Unsupported encoding {other:?}; expected utf-8 or base64."),
			));
		}
	};
	if raw_bytes.len() > MAX_UPLOAD_BYTES {
		return Err(ToolError::new(
			"upload_too_large",
			format!(
				"Upload size {} bytes exceeds the {} byte (256 KiB) MCP upload limit.",
				raw_bytes.len(),
				MAX_UPLOAD_BYTES
			),
		));
	}
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let file_name = input
		.path
		.rsplit('/')
		.next()
		.filter(|s| !s.is_empty())
		.unwrap_or("upload")
		.to_owned();
	let media_type = input
		.media_type
		.filter(|s| !s.trim().is_empty())
		.unwrap_or_else(|| {
			if input.encoding.as_deref() == Some("base64") {
				"application/octet-stream".into()
			} else {
				"text/plain; charset=utf-8".into()
			}
		});
	let total_bytes = raw_bytes.len() as i64;
	let path = input.path;
	let expected_version = input.expected_version;

	let (upload_id, patch, writer) = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let id = state.create_upload(
				person,
				NewUpload {
					file_name,
					media_type,
					total_bytes,
					expires_at: now + Duration::hours(24),
				},
				now,
			)?;
			let patch = state.begin_patch(person, id, 0, Duration::minutes(15), now)?;
			Ok((id, patch, state.files.uploads[&id].writer))
		})
		.await?;

	let stored = match patch
		.store(
			outside,
			store.blobs.clone(),
			Box::pin(std::io::Cursor::new(raw_bytes)),
		)
		.await
	{
		Ok(stored) => stored,
		Err(err) => {
			let _ = release_failed_upload(store, outside, ws.workspace.id, upload_id, writer).await;
			return Err(err.into());
		}
	};

	let published = store
		.transact(outside, ws.workspace.id, |state, now| {
			state.finish_patch(&stored, now)?;
			let file = state.publish_file(person, upload_id, &path, expected_version, now)?;
			state.workspace_event(
				"file.published",
				aidash_domain::duties::EventInput {
					external_event_key: format!("file:{}:{}", file.id, file.version),
					payload: json!(file),
				},
				Some(file.id.to_string()),
				now,
			)?;
			let unused = state.reap_uploads(now);
			Ok((file, unused))
		})
		.await;

	let (file, unused) = match published {
		Ok(res) => res,
		Err(err) => {
			if let Ok(true) =
				release_failed_upload(store, outside, ws.workspace.id, upload_id, writer).await
			{
				let _ = stored.discard(outside, store.blobs.as_ref()).await;
			}
			return Err(err.into());
		}
	};
	for blob in unused {
		let _ = store
			.blobs
			.delete_generation(outside, ws.workspace.id, blob.digest, blob.generation)
			.await;
	}
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"file": file,
	}))
}

async fn release_failed_upload(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	id: uuid::Uuid,
	writer: Option<(uuid::Uuid, chrono::DateTime<chrono::Utc>)>,
) -> crate::Result<bool> {
	let (owned, unused) = store
		.transact(outside, ws, move |state, now| {
			if let Some(upload) = state.files.uploads.get_mut(&id)
				&& upload.writer == writer
				&& writer.is_some()
			{
				upload.writer = None;
				upload.expires_at = now;
				Ok((true, state.reap_uploads(now)))
			} else {
				Ok((false, Vec::new()))
			}
		})
		.await?;
	for blob in unused {
		let _ = store
			.blobs
			.delete_generation(outside, ws, blob.digest, blob.generation)
			.await;
	}
	Ok(owned)
}
