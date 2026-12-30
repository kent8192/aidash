//! Learning from finished Tasks (ADR 0285).
//!
//! A Dreaming Run starts once a Task has ended and writes notes in the same Workspace. It takes the
//! Task as it is: no function here can change one, so late or missing learning never reopens it.
use super::{LiveSources, Note, NoteContent, NoteRefusal, NoteWriter};
use crate::Result;
use crate::budgets::{Budgets, Purpose};
use crate::ids::NoteId;
use crate::task::{Actor, RunAuthority, RunKind, Task, TaskRun};
use crate::workspace::Workspace;
use chrono::{DateTime, Utc};

/// What to do about learning from one Task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Learning {
	/// Start a Dreaming Run. Its model calls draw on the Workspace's and the Tenant's Budget.
	Start,
	/// Look again later.
	Defer(Deferral),
	/// The Workspace does not learn, or the Task still runs.
	No,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deferral {
	/// Beside what is kept for Goal judges, this month's Budget has no room for the estimate.
	Budget,
	/// No internal Model of the Tenant can be reached from this Workspace. Nobody else's is used
	/// instead.
	Model,
}

/// Whether to learn from `task` now. `model_is_available` speaks of the Connections that the
/// Workspace may use.
pub fn after_task(
	workspace: &Workspace,
	task: &Task,
	model_is_available: bool,
	budgets: &Budgets,
	estimate_nanocredits: i64,
) -> Learning {
	if !workspace.dreaming_enabled || task.workspace_id != workspace.id || task.status.is_open() {
		Learning::No
	} else if !model_is_available {
		Learning::Defer(Deferral::Model)
	} else if budgets
		.admit(Purpose::Dreaming, estimate_nanocredits)
		.is_err()
	{
		Learning::Defer(Deferral::Budget)
	} else {
		Learning::Start
	}
}

/// The revision of a note that a Dreaming Run read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadNote {
	pub id: NoteId,
	pub revision: i64,
}

/// One text in place of several related notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Combination {
	/// The notes it was made from. The first is kept, the others go.
	pub read: Vec<ReadNote>,
	pub content: NoteContent,
}

/// Apply a combination to `notes`, the rows it read in the same order: all of it or nothing.
///
/// A note that a person changed or deleted since keeps what the person did. Notes combine only if
/// they come from the same version of one shared item: anything else can be withdrawn apart. A note
/// that a person wrote on their own is theirs to change.
pub fn combine(
	workspace: &Workspace,
	(run, authority): (&TaskRun, &RunAuthority),
	notes: &mut [Note],
	combination: Combination,
	live: &LiveSources,
	now: DateTime<Utc>,
) -> Result<()> {
	Actor::Run(run, authority).within(workspace.id, now)?;
	if run.role_kind != RunKind::Dreaming {
		return Err(NoteRefusal::NotAWriter.into());
	}
	if !workspace.dreaming_enabled {
		return Err(NoteRefusal::DreamingOff.into());
	}
	let Combination { read, content } = combination;
	content.validate()?;
	let source = notes.first().and_then(|note| note.source);
	if notes.len() < 2 || notes.len() != read.len() || source.is_none() {
		return Err(NoteRefusal::SourcesDiffer.into());
	}
	live.require(source.as_ref())?;
	for (note, read) in notes.iter().zip(&read) {
		if note.workspace_id != workspace.id || note.id != read.id || note.source != source {
			return Err(NoteRefusal::SourcesDiffer.into());
		}
		note.require_current(read.revision)?;
	}
	if let Some((kept, absorbed)) = notes.split_first_mut() {
		kept.content = content;
		kept.write(NoteWriter::Dreaming, now);
		for note in absorbed {
			note.remove(NoteWriter::Dreaming, now);
		}
	}
	Ok(())
}
