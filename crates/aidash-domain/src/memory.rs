//! What a Workspace remembers (ADR 0285).
//!
//! Each Workspace has one Memory. A note in it is a suggestion, whoever wrote it and whatever it
//! says about itself: nothing here ranks one note above another, marks one as true or shows one to
//! an Agent that did not look it up. A note made from a shared item keeps the item's identity and
//! version, and nothing else about where it came from, so that it goes when the item goes.
use crate::ids::{NoteId, TaskId, WorkspaceId};
use crate::task::{Actor, RunKind};
use crate::text::{refusals, text_enum};
use crate::workspace::{Access, Workspace};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub mod dreaming;
pub mod extraction;
pub mod lookup;
pub mod recovery;

pub const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_TAGS: usize = 20;
const MAX_TAG_CHARS: usize = 50;

text_enum! {
	/// The shared items a note can come from.
	pub enum SourceKind {
		Task => "task",
		Message => "message",
		Artifact => "artifact",
		WorkspaceFile => "workspace_file",
	}

	/// Who wrote the current revision. A person sees it in the editor; a lookup leaves it out,
	/// because it gives the note no more weight.
	pub enum NoteWriter {
		Person => "person",
		Agent => "agent",
		Dreaming => "dreaming",
	}
}

refusals! {
	/// Why Memory did not take a change.
	pub enum NoteRefusal {
		Moved { current: i64 } => (
			"note_changed", FailsAgain,
			"The note has changed since. Its current revision is {current}."
		),
		Deleted => ("note_deleted", FailsAgain, "The note was deleted."),
		SourceWithdrawn => (
			"note_source_withdrawn", FailsAgain,
			"The item this comes from was deleted or withdrawn."
		),
		/// They can be withdrawn apart, so one entry could not go with both.
		SourcesDiffer => (
			"note_sources_differ", FailsAgain,
			"Only notes from the same version of the same item can be combined."
		),
		DreamingOff => (
			"dreaming_off", FailsAgain,
			"This Workspace does not learn from finished Tasks."
		),
		NotAWriter => ("note_not_writable", FailsAgain, "This Run cannot write this note."),
	}
}

/// One version of one shared item.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SourceItem {
	pub kind: SourceKind,
	pub id: Uuid,
	/// 1 for an item that has no versions.
	pub version: i32,
}

impl SourceItem {
	pub const fn of_task(task: TaskId) -> Self {
		Self {
			kind: SourceKind::Task,
			id: task.get(),
			version: 1,
		}
	}
}

/// The source items that are still there, read in the same transaction as the notes. An item it
/// does not name counts as withdrawn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSources(BTreeSet<SourceItem>, BTreeSet<NoteId>);

impl FromIterator<SourceItem> for LiveSources {
	fn from_iter<T: IntoIterator<Item = SourceItem>>(items: T) -> Self {
		Self(items.into_iter().collect(), BTreeSet::new())
	}
}

impl LiveSources {
	pub fn withhold(&mut self, id: NoteId) {
		self.1.insert(id);
	}
	fn has(&self, source: Option<&SourceItem>) -> bool {
		source.is_none_or(|item| self.0.contains(item))
	}

	fn require(&self, source: Option<&SourceItem>) -> std::result::Result<(), NoteRefusal> {
		if self.has(source) {
			Ok(())
		} else {
			Err(NoteRefusal::SourceWithdrawn)
		}
	}
}

/// What a note says: the same for one a person writes, one an Agent saves and one that was learned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteContent {
	pub title: String,
	pub body: String,
	#[serde(default)]
	pub tags: BTreeSet<String>,
}

impl NoteContent {
	pub fn validate(&self) -> Result<()> {
		let is_line = |text: &str, max: usize| {
			!text.trim().is_empty()
				&& text.chars().count() <= max
				&& !text.chars().any(char::is_control)
		};
		let is_valid = is_line(&self.title, MAX_TITLE_CHARS)
			&& !self.body.trim().is_empty()
			&& self.body.len() <= MAX_BODY_BYTES
			&& !self.body.contains('\0')
			&& self.tags.len() <= MAX_TAGS
			&& self.tags.iter().all(|tag| is_line(tag, MAX_TAG_CHARS));
		if is_valid {
			Ok(())
		} else {
			Err(Error::Invalid(
				"a note has a title of 1 to 200 characters, a body of 1 to 16384 bytes and at \
				 most 20 tags of 1 to 50 characters"
					.into(),
			))
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Note {
	pub id: NoteId,
	pub workspace_id: WorkspaceId,
	#[serde(flatten)]
	pub content: NoteContent,
	pub revision: i64,
	pub deleted_at: Option<DateTime<Utc>>,
	/// `None` for a note that a person wrote on their own.
	pub source: Option<SourceItem>,
	pub updated_by_kind: NoteWriter,
	pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewNote {
	pub id: NoteId,
	pub content: NoteContent,
	/// The shared item it retells, if a person names one. What a Run writes always comes from
	/// one: its Task, unless it names something narrower.
	pub source: Option<SourceItem>,
}

impl Note {
	pub fn create(
		new: NewNote,
		workspace: &Workspace,
		by: Actor<'_>,
		live: &LiveSources,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.within(workspace.id, now)?;
		new.content.validate()?;
		let (writer, source) = match by {
			Actor::Person(_) => (NoteWriter::Person, new.source),
			Actor::Run(run, _) => {
				let writer = match run.role_kind {
					RunKind::Participant => NoteWriter::Agent,
					RunKind::Dreaming if workspace.dreaming_enabled => NoteWriter::Dreaming,
					RunKind::Dreaming => return Err(NoteRefusal::DreamingOff.into()),
					RunKind::GoalJudge => return Err(NoteRefusal::NotAWriter.into()),
				};
				let source = new.source.unwrap_or(SourceItem::of_task(run.task_id));
				(writer, Some(source))
			}
		};
		live.require(source.as_ref())?;
		Ok(Self {
			id: new.id,
			workspace_id: workspace.id,
			content: new.content,
			revision: 1,
			deleted_at: None,
			source,
			updated_by_kind: writer,
			updated_at: now,
		})
	}

	/// A person corrects it. `expected` is the revision they had in front of them. The link to the
	/// source stays, so a corrected note still goes with its item.
	pub fn edit(
		&mut self,
		by: Access,
		expected: i64,
		content: NoteContent,
		live: &LiveSources,
		now: DateTime<Utc>,
	) -> Result<()> {
		by.within(self.workspace_id)?;
		self.require_current(expected)?;
		live.require(self.source.as_ref())?;
		content.validate()?;
		self.content = content;
		self.write(NoteWriter::Person, now);
		Ok(())
	}

	/// A person deletes it. Nothing brings it back: its identity stays taken.
	pub fn delete(&mut self, by: Access, expected: i64, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		self.require_current(expected)?;
		self.remove(NoteWriter::Person, now);
		Ok(())
	}

	/// Whether anyone may still read it. Checked against the rows as they are now: an index that
	/// has not caught up cannot show what is gone.
	pub fn is_readable(&self, live: &LiveSources) -> bool {
		!live.1.contains(&self.id) && self.deleted_at.is_none() && live.has(self.source.as_ref())
	}

	/// A write needs the newest revision, and a deleted note takes none.
	fn require_current(&self, expected: i64) -> std::result::Result<(), NoteRefusal> {
		if self.deleted_at.is_some() {
			Err(NoteRefusal::Deleted)
		} else if self.revision != expected {
			Err(NoteRefusal::Moved {
				current: self.revision,
			})
		} else {
			Ok(())
		}
	}

	fn write(&mut self, writer: NoteWriter, now: DateTime<Utc>) {
		self.revision += 1;
		self.updated_by_kind = writer;
		self.updated_at = now;
	}

	fn remove(&mut self, writer: NoteWriter, now: DateTime<Utc>) {
		self.deleted_at = Some(now);
		self.content.title.clear();
		self.content.body.clear();
		self.content.tags.clear();
		self.write(writer, now);
	}
}

#[cfg(test)]
mod tests;
