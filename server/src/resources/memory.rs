use super::*;
use crate::models::MemoryNotes;
use aidash_domain::{
	Note, NoteContent,
	memory::{SourceItem, SourceKind, lookup::Lookup},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	meta: &mut Metadata,
) -> Result<()> {
	for row in MemoryNotes::rows(tx, state.workspace.id.get()).await? {
		let id = row.id.into();
		meta.note_created.insert(id, row.created_at);
		let source = match (
			row.source_item_kind,
			row.source_item_id,
			row.source_item_version,
		) {
			(None, None, None) => None,
			(Some(kind), Some(id), Some(version)) => Some(SourceItem {
				kind: kind.parse()?,
				id,
				version,
			}),
			_ => return Err(Error::Internal("Incomplete Memory source".into())),
		};
		state.memory.insert(
			id,
			Note {
				id,
				workspace_id: row.workspace_id.into(),
				content: NoteContent {
					title: if row.deleted_at.is_some() {
						String::new()
					} else {
						row.title
					},
					body: row.body,
					tags: row.tags.into_iter().collect(),
				},
				revision: row.revision,
				deleted_at: row.deleted_at,
				source,
				updated_by_kind: row.updated_by_kind.parse()?,
				updated_at: row.updated_at,
			},
		);
	}
	Ok(())
}

pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	meta: &Metadata,
) -> Result<()> {
	for (id, note) in &state.memory {
		let prior = before.memory.get(id);
		if prior == Some(note) {
			continue;
		}
		let row = MemoryNotes {
			id: id.get(),
			workspace_id: note.workspace_id.get(),
			// Domain deletion erases all wording. The database requires a non-empty title.
			title: if note.deleted_at.is_some() {
				"[deleted]".into()
			} else {
				note.content.title.clone()
			},
			body: note.content.body.clone(),
			tags: note.content.tags.iter().cloned().collect(),
			revision: note.revision,
			deleted_at: note.deleted_at,
			source_item_kind: note.source.map(|s| s.kind.to_string()),
			source_item_id: note.source.map(|s| s.id),
			source_item_version: note.source.map(|s| s.version),
			updated_by_kind: note.updated_by_kind.to_string(),
			created_at: meta
				.note_created
				.get(id)
				.copied()
				.unwrap_or(note.updated_at),
			updated_at: note.updated_at,
		};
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
struct New {
	title: String,
	body: String,
	#[serde(default)]
	tags: std::collections::BTreeSet<String>,
	source: Option<SourceItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
	expected_revision: i64,
	title: Option<String>,
	body: Option<String>,
	tags: Option<std::collections::BTreeSet<String>>,
}

/// The editor lists every live note, independent of a model lookup's size limit.
fn visible(state: &WorkspaceState, note: &Note) -> bool {
	let ws = state.workspace.id;
	if note.deleted_at.is_some() || note.workspace_id != ws {
		return false;
	}
	let Some(source) = note.source else {
		return true;
	};
	match source.kind {
		SourceKind::WorkspaceFile => state
			.files
			.versions
			.get(&(source.id.into(), source.version))
			.is_some_and(|v| v.file.workspace_id == ws && v.file.deleted_at.is_none()),
		SourceKind::Task => source.version == 1 && state.task(source.id.into()).is_ok(),
		SourceKind::Message => {
			source.version == 1
				&& state.tasks.values().any(|s| {
					s.task.workspace_id == ws
						&& s.messages.iter().any(|m| {
							m.workspace_id == ws
								&& m.task_id == s.task.id
								&& m.id.get() == source.id
						})
				})
		}
		SourceKind::Artifact => state.tasks.values().any(|s| {
			s.task.workspace_id == ws
				&& s.artifacts.iter().any(|a| {
					a.workspace_id == ws
						&& a.task_id == s.task.id
						&& a.id.get() == source.id
						&& a.version == source.version
						&& !s.withdrawn.contains(&a.reference())
				})
		}),
	}
}

pub(super) fn show(
	state: &WorkspaceState,
	actor: &Actor,
	by: Principal,
	path: &[&str],
	req: &Request,
	now: Time,
) -> Result<Value> {
	match path {
		["memory", "search"] => {
			let lookup = Lookup {
				query: req.query.get("q").filter(|s| !s.is_empty()).cloned(),
				..Default::default()
			};
			Ok(json!(state.memory_lookup(by, &lookup, now)?))
		}
		["memory", "notes"] => {
			person(actor)?;
			let mut notes: Vec<_> = state
				.memory
				.values()
				.filter(|note| visible(state, note))
				.collect();
			notes.sort_by_key(|note| (std::cmp::Reverse(note.updated_at), note.id));
			Ok(json!(notes))
		}
		_ => Err(Error::NotFound("Memory endpoint".into())),
	}
}

pub(super) fn handle(
	state: &mut WorkspaceState,
	actor: &Actor,
	by: Principal,
	path: &[&str],
	req: &Request,
	now: Time,
) -> Result<Value> {
	match (req.method.as_str(), path) {
		("POST", ["memory", "search"]) => {
			let mut body = req.json()?;
			if let Some(fields) = body.as_object_mut()
				&& let Some(q) = fields.remove("q")
				&& fields.insert("query".into(), q).is_some()
			{
				return Err(Error::Invalid("Supply q or query once".into()));
			}
			let lookup: Lookup = serde_json::from_value(body)?;
			Ok(json!(state.memory_lookup(by, &lookup, now)?))
		}
		("POST", ["memory", "notes"]) => {
			let new: New = serde_json::from_value(req.json()?)?;
			let id = state.create_note(
				by,
				NoteContent {
					title: new.title,
					body: new.body,
					tags: new.tags,
				},
				new.source,
				now,
			)?;
			Ok(json!(state.memory[&id]))
		}
		("PATCH", ["memory", "notes", id]) => {
			let person = person(actor)?;
			let id: NoteId = id.parse()?;
			let edit: Edit = serde_json::from_value(req.json()?)?;
			let current = &state
				.memory
				.get(&id)
				.filter(|n| visible(state, n))
				.ok_or_else(|| Error::NotFound("note".into()))?
				.content;
			let content = NoteContent {
				title: edit.title.unwrap_or_else(|| current.title.clone()),
				body: edit.body.unwrap_or_else(|| current.body.clone()),
				tags: edit.tags.unwrap_or_else(|| current.tags.clone()),
			};
			state.edit_note(person, id, edit.expected_revision, content, now)?;
			Ok(json!(state.memory[&id]))
		}
		("DELETE", ["memory", "notes", id]) => {
			let person = person(actor)?;
			let id: NoteId = id.parse()?;
			let revision = state
				.memory
				.get(&id)
				.filter(|n| visible(state, n))
				.ok_or_else(|| Error::NotFound("note".into()))?
				.revision;
			let expected = req
				.json()?
				.get("expected_revision")
				.map(|v| serde_json::from_value(v.clone()))
				.transpose()?
				.unwrap_or(revision);
			state.delete_note(person, id, expected, now)?;
			Ok(Value::Null)
		}
		_ => Err(Error::NotFound("Memory endpoint".into())),
	}
}
