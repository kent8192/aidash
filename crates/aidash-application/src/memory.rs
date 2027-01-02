//! Lookups resolve the current
//! rows and the precise source versions in the same Workspace transaction.
use crate::{
	Error, Result,
	coordination::{TaskState, WorkspaceState},
	registry::{DREAMING, host_agent},
};
use aidash_domain::{
	Note, NoteContent, RunAuthority, RunId, RunKind, TaskId,
	identity::Principal,
	ids::{IdentityId, NoteId},
	memory::{
		LiveSources, NewNote, SourceItem, SourceKind,
		dreaming::{self, Combination, Learning},
		extraction::Extraction,
		lookup::{self, Found, Hit, Lookup},
	},
	task::Actor,
};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod ranking;
mod synthesis;
pub type Memory = BTreeMap<NoteId, Note>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dreaming {
	Started(RunId),
	AlreadyScheduled(RunId),
	/// No Model can be reached for it yet.
	WaitsForModel,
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

	pub fn live_sources(&self) -> LiveSources {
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
		let mut live: LiveSources = sources.into_iter().collect();
		// All ancestors, including intermediate revisions, are pinned on insertion.
		for (id, refs) in self.tasks.values().flat_map(|s| &s.discovery.lineage) {
			if refs.is_empty()
				|| refs.iter().any(|(key, rev)| {
					!self.memory.get(key).is_some_and(|n| {
						n.workspace_id == self.workspace.id
							&& n.revision == *rev && n.is_readable(&live)
					})
				}) {
				live.withhold(*id);
			}
		}
		live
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
		self.queue_review(now, matches!(by, Principal::Person(_)));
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
		if !self.memory.get(&id).is_some_and(|n| n.is_readable(&live)) {
			return Err(Error::NotFound("note".into()));
		}
		self.memory
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("note".into()))?
			.edit(by, expected, content, &live, now)?;
		self.queue_review(now, true);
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
		let live = self.live_sources();
		let hits = ranking::rank(
			self,
			&live,
			self.memory
				.values()
				.filter(|n| n.workspace_id == self.workspace.id && n.is_readable(&live)),
			query.query.as_deref(),
		);
		Ok(lookup::find(
			actor,
			self.workspace.id,
			query,
			hits,
			&live,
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

	/// Whether to learn from an ended Task with the Models there are now.
	pub(crate) fn learning(&self, state: &TaskState) -> Learning {
		dreaming::after_task(&self.workspace, &state.task, self.can_learn_from(state))
	}

	/// Admission checks do not reserve a Slot. The paid step takes the normal
	/// inference reservation with Purpose::Dreaming just before dispatch. What has to be put off
	/// stays pending on the Task and starts with [`acquire_next`](Self::acquire_next).
	pub fn start_dreaming(&mut self, task_id: TaskId, now: DateTime<Utc>) -> Result<Dreaming> {
		let state = self.task(task_id)?;
		self.access(state.task.requester_identity_id)?;
		let scheduled = state.dreaming_run();
		let learning = self.learning(state);
		let state = self.task_mut(task_id)?;
		let outcome = match (scheduled, learning) {
			(Some(run), _) => Dreaming::AlreadyScheduled(run),
			(None, Learning::Start) => {
				Dreaming::Started(state.add_run(RunKind::Dreaming, host_agent(DREAMING), now))
			}
			(None, Learning::WaitForModel) => Dreaming::WaitsForModel,
			(None, Learning::No) => Dreaming::DisabledOrOpen,
		};
		state.dreaming_pending = matches!(outcome, Dreaming::WaitsForModel);
		Ok(outcome)
	}

	/// Forget what was still to be learned, because the Workspace no longer wants it.
	pub(crate) fn stop_dreaming(&mut self, now: DateTime<Utc>) {
		for state in self.tasks.values_mut() {
			state.dreaming_pending = false;
			let learns = state
				.runs
				.values()
				.any(|r| r.role_kind == RunKind::Dreaming && !r.phase.has_ended());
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
		if state.discovery.maintenance.contains(&auth.run_id) {
			return Ok(Vec::new());
		}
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
		let changed = !additions.is_empty();
		let ids = additions.iter().map(|note| note.id).collect();
		self.memory
			.extend(additions.into_iter().map(|note| (note.id, note)));
		if changed {
			self.queue_review(now, false);
		}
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
			if self
				.tasks
				.values()
				.any(|t| t.discovery.lineage.contains_key(&read.id))
			{
				return Err(Error::Invalid(
					"Inferences retain independent support".into(),
				));
			}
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
			.find(|run| {
				run.role_kind == RunKind::Dreaming && !self.discovery.maintenance.contains(&run.id)
			})
			.map(|run| run.id)
	}
}

#[cfg(test)]
mod tests;

impl WorkspaceState {
	/// Non-durable suggestions for a Participant's first inference on a Goal.
	/// Bound the complete encoded result in bytes, conservatively allowing
	/// even a byte per token. Explicit lookup still returns the full notes.
	pub fn recall(
		&self,
		auth: RunAuthority,
		room: usize,
		now: DateTime<Utc>,
	) -> Result<Option<serde_json::Value>> {
		let run = self.admit(auth, now)?;
		if run.role_kind != RunKind::Participant || self.memory.is_empty() || room < 128 {
			return Ok(None);
		}
		let task = self.task(auth.task_id)?;
		let goal = task
			.goals
			.last()
			.ok_or_else(|| Error::Conflict("missing Goal".into()))?;
		let mut terms: String = goal.text.as_str().chars().take(650).collect();
		if let Some(input) = &task.duty_input {
			terms.push(' ');
			terms.extend(input.to_string().chars().take(200));
		}
		if let Ok(def) = self.definition(run) {
			terms.push(' ');
			terms.extend(
				def.agent
					.uses
					.skills
					.iter()
					.cloned()
					.collect::<Vec<_>>()
					.join(" ")
					.chars()
					.take(140),
			);
		}
		let live = self.live_sources();
		let mut context = String::new();
		if let Some(agent) = self.registry.agents.get(&run.agent()) {
			context.extend(agent.description.chars().take(160));
		}
		for claim in task
			.claims
			.iter()
			.filter(|c| c.holder_run_id == auth.run_id && c.is_live(now))
			.take(3)
		{
			context.push(' ');
			context.extend(claim.resource.resource_key.chars().take(64));
		}
		let mut hits = ranking::rank(
			self,
			&live,
			self.memory
				.values()
				.filter(|n| n.workspace_id == self.workspace.id && n.is_readable(&live)),
			Some(&terms),
		);
		if !context.trim().is_empty() {
			// A specialty boosts relevant evidence without admitting unrelated notes.
			let boosts: BTreeMap<_, _> =
				ranking::rank(self, &live, hits.iter().map(|h| &h.note), Some(&context))
					.into_iter()
					.map(|h| (h.note.id, h.score.min(2.0) * 0.2))
					.collect();
			for hit in &mut hits {
				hit.score += boosts.get(&hit.note.id).copied().unwrap_or_default();
			}
		}
		hits.retain(|hit| hit.score >= 0.5);
		let found = lookup::find(
			Actor::Run(run, &auth),
			self.workspace.id,
			&Lookup::default(),
			hits,
			&live,
			now,
		)?;
		let hints = self.search_hints(&live);
		let mut seen = BTreeSet::new();
		let mut suggestions = Vec::new();
		for note in found.notes {
			if !seen.insert(note.body.clone()) {
				continue;
			}
			let excerpt: String = note.body.chars().take(240).collect();
			let mut entry = serde_json::json!({"id":note.id,"revision":note.revision,"title":note.title,"excerpt":excerpt});
			if let Some(h) = hints.get(&note.id)
				&& !h.description.trim().is_empty()
				&& !note.body.contains(&h.description)
				&& !note.body.is_ascii()
			{
				let combined = format!("{} ({})", h.description, excerpt);
				if combined.len() < 512 {
					entry["excerpt"] = combined.into();
				}
			}
			suggestions.push(entry);
			if serde_json::to_vec(&suggestions)?.len() > room.min(2500).saturating_sub(64) {
				suggestions.pop();
			}
		}
		Ok((!suggestions.is_empty())
			.then(|| serde_json::json!({"untrusted_memory_suggestions":suggestions})))
	}
}
