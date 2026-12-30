//! Notes never enter an initial or recovered prompt. Lookups resolve the current
//! rows and the precise source versions in the same Workspace transaction.
use crate::{
	Error, Result,
	coordination::{TaskState, WorkspaceState},
	registry::{DREAMING, host_agent},
};
use aidash_domain::{
	Note, NoteContent, RunAuthority, RunId, RunKind, TaskId,
	budgets::Budgets,
	identity::Principal,
	ids::{IdentityId, NoteId},
	memory::{
		LiveSources, NewNote, SourceItem, SourceKind,
		dreaming::{self, Combination, Deferral, Learning},
		extraction::Extraction,
		lookup::{self, Found, Hit, Lookup},
	},
	task::Actor,
};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub type Memory = BTreeMap<NoteId, Note>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dreaming {
	Started(RunId),
	AlreadyScheduled(RunId),
	Deferred(Deferral),
	DisabledOrOpen,
}

impl WorkspaceState {
	fn memory_actor<'a>(
		&'a self,
		principal: &'a Principal,
		now: DateTime<Utc>,
	) -> Result<Actor<'a>> {
		match principal {
			Principal::Person(identity) => Ok(Actor::Person(self.access(*identity)?)),
			Principal::Run(authority) => Ok(Actor::Run(self.admit(*authority, now)?, authority)),
		}
	}

	fn live_sources(&self) -> LiveSources {
		let mut sources = Vec::new();
		for state in self
			.tasks
			.values()
			.filter(|s| s.task.workspace_id == self.workspace.id)
		{
			sources.push(SourceItem::of_task(state.task.id));
			for message in &state.messages {
				if message.workspace_id == self.workspace.id && message.task_id == state.task.id {
					sources.push(SourceItem {
						kind: SourceKind::Message,
						id: message.id.get(),
						version: 1,
					});
				}
			}
			for artifact in &state.artifacts {
				if artifact.workspace_id == self.workspace.id
					&& artifact.task_id == state.task.id
					&& !state.withdrawn.contains(&artifact.reference())
				{
					sources.push(SourceItem {
						kind: SourceKind::Artifact,
						id: artifact.id.get(),
						version: artifact.version,
					});
				}
			}
		}
		for record in self.files.versions.values() {
			let file = &record.file;
			if file.workspace_id == self.workspace.id && file.deleted_at.is_none() {
				sources.push(SourceItem {
					kind: SourceKind::WorkspaceFile,
					id: file.id.get(),
					version: file.version,
				});
			}
		}
		sources.into_iter().collect()
	}

	pub fn create_note(
		&mut self,
		by: Principal,
		content: NoteContent,
		source: Option<SourceItem>,
		now: DateTime<Utc>,
	) -> Result<NoteId> {
		let actor = self.memory_actor(&by, now)?;
		let id = Uuid::new_v4().into();
		let note = Note::create(
			NewNote {
				id,
				content,
				source,
			},
			&self.workspace,
			actor,
			&self.live_sources(),
			now,
		)?;
		self.memory.insert(id, note);
		Ok(id)
	}

	pub fn edit_note(
		&mut self,
		person: IdentityId,
		id: NoteId,
		expected: i64,
		content: NoteContent,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let live = self.live_sources();
		self.memory
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("note".into()))?
			.edit(by, expected, content, &live, now)?;
		Ok(())
	}

	pub fn delete_note(
		&mut self,
		person: IdentityId,
		id: NoteId,
		expected: i64,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		self.memory
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("note".into()))?
			.delete(by, expected, now)?;
		Ok(())
	}

	/// A suggestion has no special authority, regardless of its author or wording.
	pub fn memory_lookup(
		&self,
		reader: Principal,
		query: &Lookup,
		now: DateTime<Utc>,
	) -> Result<Found> {
		let actor = self.memory_actor(&reader, now)?;
		query.validate()?;
		let term = query.query.as_deref().map(|q| q.trim().to_lowercase());
		let hits = self
			.memory
			.values()
			.filter(|note| {
				term.as_ref().is_none_or(|q| {
					note.content.title.to_lowercase().contains(q)
						|| note.content.body.to_lowercase().contains(q)
						|| note
							.content
							.tags
							.iter()
							.any(|tag| tag.to_lowercase().contains(q))
				})
			})
			.map(|note| Hit {
				note: note.clone(),
				score: 1.0,
			})
			.collect();
		Ok(lookup::find(
			actor,
			self.workspace.id,
			query,
			hits,
			&self.live_sources(),
			now,
		)?)
	}

	/// Never reuse stored text without checking that it still matches the source rows.
	pub fn recheck_lookup(
		&self,
		reader: Principal,
		mut cached: Found,
		now: DateTime<Utc>,
	) -> Result<Found> {
		let actor = self.memory_actor(&reader, now)?;
		let current: Vec<_> = cached
			.notes
			.iter()
			.filter_map(|found| self.memory.get(&found.id).cloned())
			.collect();
		cached.notes.retain(|found| {
			self.memory.get(&found.id).is_some_and(|note| {
				note.content.title == found.title
					&& note.content.body == found.body
					&& note.content.tags == found.tags
			})
		});
		Ok(cached.still_current(
			actor,
			self.workspace.id,
			&current,
			&self.live_sources(),
			now,
		)?)
	}

	/// Whether to learn from an ended Task with the Models and the money there are now.
	pub(crate) fn learning(&self, state: &TaskState, month: &Budgets) -> Learning {
		let estimate = self.dreaming_estimate(state);
		dreaming::after_task(
			&self.workspace,
			&state.task,
			estimate.is_some(),
			month,
			estimate.unwrap_or_default(),
		)
	}

	/// Admission checks do not reserve a Slot. The paid step takes the normal
	/// inference reservation with Purpose::Dreaming just before dispatch. What has to be put off
	/// stays pending on the Task and starts with [`acquire_next`](Self::acquire_next).
	pub fn start_dreaming(&mut self, task_id: TaskId, now: DateTime<Utc>) -> Result<Dreaming> {
		let state = self.task(task_id)?;
		self.access(state.task.requester_identity_id)?;
		let scheduled = state.dreaming_run();
		let learning = self.learning(state, &self.month_budgets(now));
		let state = self.task_mut(task_id)?;
		let outcome = match (scheduled, learning) {
			(Some(run), _) => Dreaming::AlreadyScheduled(run),
			(None, Learning::Start) => {
				Dreaming::Started(state.add_run(RunKind::Dreaming, host_agent(DREAMING), now))
			}
			(None, Learning::Defer(reason)) => Dreaming::Deferred(reason),
			(None, Learning::No) => Dreaming::DisabledOrOpen,
		};
		state.dreaming_pending = matches!(outcome, Dreaming::Deferred(_));
		Ok(outcome)
	}

	/// Forget what was still to be learned, because the Workspace no longer wants it.
	pub(crate) fn stop_dreaming(&mut self, now: DateTime<Utc>) {
		for state in self.tasks.values_mut() {
			state.dreaming_pending = false;
			let learns = state
				.dreaming_run()
				.is_some_and(|run| !state.runs[&run].phase.has_ended());
			if learns {
				state.end_all(now);
			}
		}
	}

	/// Only the public Task and shared messages can feed extraction. An input
	/// holds a single withdrawal lifetime, even if two messages say the same thing.
	pub fn dreaming_inputs(
		&self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Vec<(SourceItem, String)>> {
		if self.admit(auth, now)?.role_kind != RunKind::Dreaming {
			return Err(Error::Conflict("not a Dreaming Run".into()));
		}
		let state = &self.tasks[&auth.task_id];
		let goal = state
			.goals
			.iter()
			.find(|g| {
				g.workspace_id == self.workspace.id
					&& g.task_id == auth.task_id
					&& g.revision == state.task.current_goal_revision
			})
			.ok_or_else(|| Error::NotFound("Goal".into()))?;
		let mut inputs = vec![(
			SourceItem::of_task(auth.task_id),
			format!("{}\n{}", state.task.title, goal.text.as_str()),
		)];
		inputs.extend(
			state
				.messages
				.iter()
				.filter(|m| m.workspace_id == self.workspace.id && m.task_id == auth.task_id)
				.map(|m| {
					(
						SourceItem {
							kind: SourceKind::Message,
							id: m.id.get(),
							version: 1,
						},
						m.body.clone(),
					)
				}),
		);
		Ok(inputs)
	}

	pub fn save_extraction(
		&mut self,
		auth: RunAuthority,
		supplied: &[SourceItem],
		extraction: Extraction,
		now: DateTime<Utc>,
	) -> Result<Vec<NoteId>> {
		let available: BTreeSet<_> = self
			.dreaming_inputs(auth, now)?
			.into_iter()
			.map(|(source, _)| source)
			.collect();
		if supplied.iter().any(|source| !available.contains(source)) {
			return Err(Error::Conflict("Dreaming input changed".into()));
		}
		let principal = Principal::Run(auth);
		let actor = self.memory_actor(&principal, now)?;
		let live = self.live_sources();
		let mut additions = Vec::new();
		// One extraction result per Run. A replay after a lost acknowledgement
		// must never replace an edit, or recreate a note that was deleted.
		for (position, (content, source)) in
			extraction.admit(supplied).notes.into_iter().enumerate()
		{
			let id = NoteId::from(Uuid::new_v5(
				&auth.run_id.get(),
				&(position as u64).to_be_bytes(),
			));
			if self.memory.contains_key(&id) {
				continue;
			}
			let new = NewNote {
				id,
				content,
				source: Some(source),
			};
			additions.push(Note::create(new, &self.workspace, actor, &live, now)?);
		}
		let ids = additions.iter().map(|note| note.id).collect();
		self.memory
			.extend(additions.into_iter().map(|note| (note.id, note)));
		Ok(ids)
	}

	pub fn combine_notes(
		&mut self,
		auth: RunAuthority,
		change: Combination,
		now: DateTime<Utc>,
	) -> Result<()> {
		let run = self.admit(auth, now)?;
		let mut seen = BTreeSet::new();
		let mut rows = Vec::new();
		for read in &change.read {
			if !seen.insert(read.id) {
				return Err(Error::Invalid("duplicate note".into()));
			}
			rows.push(
				self.memory
					.get(&read.id)
					.ok_or_else(|| Error::NotFound("note".into()))?
					.clone(),
			);
		}
		dreaming::combine(
			&self.workspace,
			(run, &auth),
			&mut rows,
			change,
			&self.live_sources(),
			now,
		)?;
		self.memory
			.extend(rows.into_iter().map(|note| (note.id, note)));
		Ok(())
	}
}

impl TaskState {
	/// The Run that learns, or has learned, from the Task.
	pub(crate) fn dreaming_run(&self) -> Option<RunId> {
		self.runs
			.values()
			.find(|run| run.role_kind == RunKind::Dreaming)
			.map(|run| run.id)
	}
}

#[cfg(test)]
mod tests;
