//! A record outside the database of what each note had become, so that restoring an older copy of
//! the database cannot bring back what was edited away, deleted or withdrawn.
use super::{Note, SourceItem};
use crate::ids::{NoteId, WorkspaceId};
use crate::registry::digest;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// How far one note had come. It holds no text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fence {
	pub workspace_id: WorkspaceId,
	pub revision: i64,
	pub deleted: bool,
	pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
	pub format: u32,
	/// The Deployment whose database it guards.
	pub home: String,
	/// Which life of that database.
	pub epoch: Uuid,
	/// Set while a restored database is compared with it.
	pub restoring: bool,
	pub notes: BTreeMap<NoteId, Fence>,
	/// Shared items that were deleted or withdrawn. None of them becomes available again.
	pub withdrawn: BTreeSet<SourceItem>,
}

fn digest_of(note: &Note) -> Result<String> {
	Ok(digest(&serde_json::to_value((
		note.workspace_id,
		note.revision,
		note.deleted_at.is_some(),
		note.source,
		&note.content,
	))?))
}

impl Ledger {
	pub fn new(home: String) -> Self {
		Self {
			format: 1,
			home,
			epoch: Uuid::new_v4(),
			restoring: false,
			notes: BTreeMap::new(),
			withdrawn: BTreeSet::new(),
		}
	}

	pub fn validate(&self, home: &str) -> Result<()> {
		let is_valid = self.format == 1
			&& self.home == home
			&& !self.epoch.is_nil()
			&& self
				.notes
				.values()
				.all(|fence| fence.revision >= 1 && !fence.digest.is_empty());
		if is_valid {
			Ok(())
		} else {
			Err(Error::Invalid(
				"invalid external memory recovery ledger".into(),
			))
		}
	}

	/// Record a note before the database write. If that write fails, a later restore may hold the
	/// note back; a copy can never lower what is recorded here.
	pub fn observe(&mut self, note: &Note) -> Result<()> {
		if note.revision < 1 {
			return Err(Error::Invalid("a note's revision starts at 1".into()));
		}
		let fence = Fence {
			workspace_id: note.workspace_id,
			revision: note.revision,
			deleted: note.deleted_at.is_some(),
			digest: digest_of(note)?,
		};
		if let Some(previous) = self.notes.get(&note.id)
			&& (previous.workspace_id != fence.workspace_id
				|| previous.revision > fence.revision
				|| (previous.deleted && !fence.deleted)
				|| (previous.revision == fence.revision && previous.digest != fence.digest))
		{
			return Err(Error::Conflict(
				"the external record holds a newer revision or a deletion of this note".into(),
			));
		}
		self.notes.insert(note.id, fence);
		Ok(())
	}

	pub fn withdraw(&mut self, source: SourceItem) {
		self.withdrawn.insert(source);
	}

	/// Whether a restored note may be read. One this record does not know may not: a copy of the
	/// database does not vouch for itself.
	pub fn current(&self, note: &Note) -> Result<bool> {
		let is_withdrawn = note
			.source
			.is_some_and(|source| self.withdrawn.contains(&source));
		Ok(note.deleted_at.is_none() && !is_withdrawn && self.matches(note)?)
	}

	/// Whether a restored row is the newest one, a deleted one included.
	pub fn matches(&self, note: &Note) -> Result<bool> {
		let digest = digest_of(note)?;
		Ok(self.notes.get(&note.id).is_some_and(|fence| {
			fence.workspace_id == note.workspace_id
				&& fence.revision == note.revision
				&& fence.deleted == note.deleted_at.is_some()
				&& fence.digest == digest
		}))
	}
}
