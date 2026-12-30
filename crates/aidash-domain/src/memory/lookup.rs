//! The one way a note reaches an Agent: it asks for it (ADR 0285).
//!
//! Nothing prepares notes, titles or a summary of them for a Run that starts or recovers. What a
//! lookup finds is data: it changes no Goal, grants no access and permits no action.
use super::{LiveSources, Note};
use crate::ids::{NoteId, WorkspaceId};
use crate::task::Actor;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_HITS: usize = 20;
/// The most text one lookup returns. A note of the largest size fits.
pub const MAX_RESULT_BYTES: usize = 20 * 1024;
const MAX_QUERY_CHARS: usize = 1000;

/// What to look for. Without a query, an id or a tag it lists the newest notes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Lookup {
	/// Words to look for, in any language.
	pub query: Option<String>,
	/// One note that an earlier lookup returned.
	pub id: Option<NoteId>,
	/// Only notes that carry all of these.
	pub tags: BTreeSet<String>,
	/// At most how many notes to return: 1 to 20.
	pub limit: Option<usize>,
}

impl Lookup {
	pub fn validate(&self) -> Result<()> {
		let is_valid = self.query.as_ref().is_none_or(|query| {
			!query.trim().is_empty() && query.chars().count() <= MAX_QUERY_CHARS
		}) && self
			.limit
			.is_none_or(|limit| (1..=MAX_HITS).contains(&limit));
		if is_valid {
			Ok(())
		} else {
			Err(Error::Invalid(
				"a memory lookup has a query of 1 to 1000 characters and a limit of 1 to 20".into(),
			))
		}
	}
}

/// A note the index points to, as its row is now.
#[derive(Debug, Clone)]
pub struct Hit {
	pub note: Note,
	/// How well it matches the query. Nothing else decides the order.
	pub score: f32,
}

/// A note as a reader gets it. It says neither who wrote it nor how sure anyone is of it, because
/// neither gives it more weight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FoundNote {
	pub id: NoteId,
	pub revision: i64,
	pub title: String,
	pub body: String,
	pub tags: BTreeSet<String>,
	pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Found {
	pub notes: Vec<FoundNote>,
	/// Whether more notes matched than are shown.
	pub has_more: bool,
}

/// Access is read again for each lookup, and a Run or a person of one Workspace never gets a row of
/// another.
fn require_access<'a>(
	reader: Actor<'_>,
	workspace: WorkspaceId,
	notes: impl IntoIterator<Item = &'a Note>,
	now: DateTime<Utc>,
) -> Result<()> {
	reader.within(workspace, now)?;
	if notes.into_iter().any(|note| note.workspace_id != workspace) {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(())
}

/// What `reader` gets of `hits` in `workspace`. Access, deletion and withdrawal are checked here on
/// every read, so a stale index entry shows nothing.
pub fn find(
	reader: Actor<'_>,
	workspace: WorkspaceId,
	lookup: &Lookup,
	mut hits: Vec<Hit>,
	live: &LiveSources,
	now: DateTime<Utc>,
) -> Result<Found> {
	lookup.validate()?;
	require_access(reader, workspace, hits.iter().map(|hit| &hit.note), now)?;
	hits.retain(|hit| {
		hit.note.is_readable(live)
			&& lookup.id.is_none_or(|id| hit.note.id == id)
			&& lookup.tags.is_subset(&hit.note.content.tags)
	});
	hits.sort_by(|a, b| {
		b.score
			.total_cmp(&a.score)
			.then(b.note.updated_at.cmp(&a.note.updated_at))
			.then(a.note.id.cmp(&b.note.id))
	});
	let limit = lookup.limit.unwrap_or(MAX_HITS);
	let mut found = Found::default();
	let mut left = MAX_RESULT_BYTES;
	for Hit { note, .. } in hits {
		let size = note.content.title.len() + note.content.body.len();
		if found.notes.len() == limit || size > left {
			found.has_more = true;
			break;
		}
		left -= size;
		found.notes.push(FoundNote {
			id: note.id,
			revision: note.revision,
			title: note.content.title,
			body: note.content.body,
			tags: note.content.tags,
			updated_at: note.updated_at,
		});
	}
	Ok(found)
}

impl Found {
	/// An earlier result, used again: by a cache, or by a Run that recovers its conversation.
	/// `current` holds the rows of its notes as they are now. What was edited, deleted or withdrawn
	/// since is left out.
	pub fn still_current(
		mut self,
		reader: Actor<'_>,
		workspace: WorkspaceId,
		current: &[Note],
		live: &LiveSources,
		now: DateTime<Utc>,
	) -> Result<Self> {
		require_access(reader, workspace, current, now)?;
		self.notes.retain(|found| {
			current.iter().any(|note| {
				note.id == found.id && note.revision == found.revision && note.is_readable(live)
			})
		});
		Ok(self)
	}
}
