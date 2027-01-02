//! Workspace Memory tools: list, search, get, create, update, delete.

use super::{paginate_items, resolve_arg_workspace};
use crate::{Store, identity::mcp_token::AuthenticatedMcpClient, mcp::auth::ToolError};
use aidash_application::{OutsideTx, ports::WorkspaceRepository};
use aidash_domain::{
	Note, NoteContent, WorkspaceId,
	identity::Principal,
	ids::NoteId,
	memory::lookup::{Lookup, MAX_HITS},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn note_json(note: &Note) -> Value {
	json!({
		"id": note.id,
		"workspace_id": note.workspace_id,
		"revision": note.revision,
		"title": note.content.title,
		"body": note.content.body,
		"tags": note.content.tags,
		"updated_at": note.updated_at,
	})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_memory_notes(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let notes = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let live = state.live_sources();
			let mut list: Vec<_> = state
				.memory
				.values()
				.filter(|note| note.workspace_id == state.workspace.id && note.is_readable(&live))
				.collect();
			list.sort_by_key(|note| (std::cmp::Reverse(note.updated_at), note.id));
			Ok(list.into_iter().map(note_json).collect::<Vec<_>>())
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	paginate_items("notes", notes, input.cursor.as_deref(), input.limit, extra)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	query: Option<String>,
	#[serde(default)]
	tags: BTreeSet<String>,
	limit: Option<usize>,
}

pub async fn search_memory(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: SearchMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let lookup = Lookup {
		query: input.query.filter(|q| !q.trim().is_empty()),
		id: None,
		tags: input.tags,
		limit: input.limit.map(|n| n.clamp(1, MAX_HITS)),
	};
	let found = store
		.read_workspace(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			state.memory_lookup(Principal::Person(person), &lookup, now)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"notes": found.notes,
		"has_more": found.has_more,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	note_id: NoteId,
}

pub async fn get_memory_note(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let note_id = input.note_id;
	let note = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let live = state.live_sources();
			let found = state
				.memory
				.get(&note_id)
				.filter(|n| n.workspace_id == state.workspace.id && n.is_readable(&live))
				.ok_or_else(|| aidash_application::Error::NotFound("Memory note".into()))?;
			Ok(note_json(found))
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"note": note,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	title: String,
	body: String,
	#[serde(default)]
	tags: BTreeSet<String>,
}

pub async fn create_memory_note(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: CreateMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let content = NoteContent {
		title: input.title,
		body: input.body,
		tags: input.tags,
	};
	let note = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let id = state.create_note(Principal::Person(person), content, None, now)?;
			Ok(note_json(&state.memory[&id]))
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"note": note,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	note_id: NoteId,
	expected_revision: i64,
	title: Option<String>,
	body: Option<String>,
	tags: Option<BTreeSet<String>>,
}

pub async fn update_memory_note(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: UpdateMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let note_id = input.note_id;
	let expected = input.expected_revision;
	let title = input.title;
	let body = input.body;
	let tags = input.tags;
	let note = store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			let live = state.live_sources();
			let current = state
				.memory
				.get(&note_id)
				.filter(|n| n.workspace_id == state.workspace.id && n.is_readable(&live))
				.ok_or_else(|| aidash_application::Error::NotFound("Memory note".into()))?
				.content
				.clone();
			let content = NoteContent {
				title: title.unwrap_or(current.title),
				body: body.unwrap_or(current.body),
				tags: tags.unwrap_or(current.tags),
			};
			state.edit_note(person, note_id, expected, content, now)?;
			Ok(note_json(&state.memory[&note_id]))
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"note": note,
	}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteMemoryArgs {
	workspace_id: Option<WorkspaceId>,
	note_id: NoteId,
	expected_revision: i64,
}

pub async fn delete_memory_note(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: DeleteMemoryArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let note_id = input.note_id;
	let expected = input.expected_revision;
	store
		.transact(outside, ws.workspace.id, move |state, now| {
			state.access(person)?;
			state.delete_note(person, note_id, expected, now)
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"note_id": note_id,
		"deleted": true,
	}))
}
