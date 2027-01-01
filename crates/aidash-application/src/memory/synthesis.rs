use super::*;
use crate::coordination::discovery::TaskProposal;
use aidash_domain::memory::extraction::Conclusion;

impl WorkspaceState {
	// Reuse the durable timed-wait queue. An ended Task supplies a model and
	// execution context, never a recipient or extraction input.
	pub(super) fn queue_review(&mut self, now: DateTime<Utc>, manual: bool) {
		if !self.workspace.dreaming_enabled {
			return;
		}
		let eligible = |t: &&TaskState| {
			self.learning(t) == Learning::Start && self.access(t.task.requester_identity_id).is_ok()
		};
		let pending = self.tasks.values().filter(eligible).find_map(|t| {
			t.discovery
				.maintenance
				.iter()
				.find(|id| t.wait_keys.get(id).is_some_and(|k| k == "memory:review"))
				.map(|id| (t.task.id, *id))
		});
		let Some(host) = pending.map(|v| v.0).or_else(|| {
			self.tasks
				.values()
				.filter(eligible)
				.max_by_key(|t| t.task.updated_at)
				.map(|t| t.task.id)
		}) else {
			return;
		};
		let t = self.tasks.get_mut(&host).expect("selected Task");
		let id = if let Some((_, id)) = pending {
			id
		} else {
			let id = t.add_run(RunKind::Dreaming, host_agent(DREAMING), now);
			t.discovery.maintenance.insert(id);
			let run = t.runs.get_mut(&id).expect("new Run");
			run.phase = aidash_domain::RunPhase::WaitingForOperation;
			run.wait_reason = Some(aidash_domain::WaitReason::ExternalOperation);
			t.wait_keys.insert(id, "memory:review".into());
			id
		};
		let due = t
			.retry_waits
			.entry(id)
			.or_insert(now + chrono::Duration::hours(24));
		let since = *due - chrono::Duration::hours(24);
		if manual
			|| self
				.memory
				.values()
				.filter(|n| n.updated_at >= since && n.deleted_at.is_none())
				.take(8)
				.count() >= 8
		{
			*due = (*due).min(now + chrono::Duration::seconds(10));
		}
	}

	/// Limit cross-Task reading independently of the extraction input.
	pub fn learning_sample(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<Vec<&Note>> {
		if self.admit(auth, now)?.role_kind != RunKind::Dreaming || !self.workspace.dreaming_enabled
		{
			return Err(Error::Unauthorized);
		}
		let live = self.live_sources();
		let mut rows: Vec<_> = self
			.memory
			.values()
			.filter(|n| n.workspace_id == self.workspace.id && n.is_readable(&live))
			.collect();
		rows.sort_by_key(|n| std::cmp::Reverse((n.updated_at, n.id)));
		let last = self
			.tasks
			.values()
			.filter(|s| !s.discovery.lineage.is_empty())
			.flat_map(|s| s.discovery.lineage.keys())
			.filter_map(|id| self.memory.get(id))
			.map(|n| n.updated_at)
			.max();
		let changed = rows
			.iter()
			.filter(|n| last.is_none_or(|at| n.updated_at > at))
			.count();
		if !self.tasks[&auth.task_id]
			.discovery
			.maintenance
			.contains(&auth.run_id)
			&& (changed == 0
				|| (changed < 8 && last.is_some_and(|at| now - at < chrono::Duration::hours(24))))
		{
			return Ok(Vec::new());
		}
		rows.truncate(20);
		Ok(rows)
	}

	pub fn synthesize(
		&mut self,
		auth: RunAuthority,
		sample: &[(NoteId, i64)],
		conclusions: Vec<Conclusion>,
		now: DateTime<Utc>,
	) -> Result<()> {
		if conclusions.is_empty() {
			return Ok(());
		}
		let live = self.live_sources();
		let actor = Principal::Run(auth);
		if self.admit(auth, now)?.role_kind != RunKind::Dreaming || !self.workspace.dreaming_enabled
		{
			return Err(Error::Unauthorized);
		}
		for (index, conclusion) in conclusions.into_iter().take(5).enumerate() {
			let id = NoteId::from(Uuid::new_v5(
				&auth.run_id.get(),
				format!("inference-{index}").as_bytes(),
			));
			if self.memory.contains_key(&id) {
				continue;
			}
			let mut refs = BTreeMap::new();
			let mut leaves = BTreeSet::new();
			let mut valid = true;
			for position in conclusion.support {
				let Some(&(key, revision)) = sample.get(position) else {
					valid = false;
					break;
				};
				let Some(note) = self.memory.get(&key).filter(|n| {
					n.workspace_id == self.workspace.id
						&& n.revision == revision
						&& n.is_readable(&live)
				}) else {
					valid = false;
					break;
				};
				refs.insert(key, revision);
				if let Some(ancestors) = self
					.tasks
					.values()
					.find_map(|t| t.discovery.lineage.get(&key))
				{
					refs.extend(ancestors);
				} else {
					leaves.insert((note.source, note.source.is_none().then_some(key)));
				}
			}
			if !valid || refs.len() > 128 || refs.contains_key(&id) {
				continue;
			}
			for key in refs.keys() {
				if !self
					.tasks
					.values()
					.any(|t| t.discovery.lineage.contains_key(key))
				{
					let note = &self.memory[key];
					leaves.insert((note.source, note.source.is_none().then_some(*key)));
				}
			}
			if leaves.len() < 2 {
				continue;
			}
			let content = NoteContent {
				title: conclusion.title.clone(),
				body: conclusion.text.clone(),
				tags: ["inference".to_owned()].into(),
			};
			if content.validate().is_err() {
				continue;
			}
			let note = Note::create(
				NewNote {
					id,
					content,
					source: Some(SourceItem::of_task(auth.task_id)),
				},
				&self.workspace,
				self.memory_actor(&actor, now)?,
				&live,
				now,
			)?;
			self.memory.insert(id, note);
			self.task_mut(auth.task_id)?
				.discovery
				.lineage
				.insert(id, refs);
			if let Some(change) = conclusion.improvement {
				self.propose_revision(auth.task_id, id, change, now)?;
			}
			if !self.tasks[&auth.task_id]
				.discovery
				.maintenance
				.contains(&auth.run_id)
				&& let Ok(request) = conclusion.proposed_goal.try_into()
				&& conclusion.text.len() <= 4096
			{
				self.suggest_work(
					auth.task_id,
					TaskProposal {
						title: conclusion.title,
						request,
						reason: conclusion.text,
						created_at: now,
						evidence: [(id, 1)].into(),
						decision: None,
					},
				)?;
			}
		}
		Ok(())
	}
}

use aidash_domain::memory::extraction::SearchHints;
impl WorkspaceState {
	pub fn enrich(
		&mut self,
		auth: RunAuthority,
		sample: &[(NoteId, i64)],
		hints: Vec<SearchHints>,
		now: DateTime<Utc>,
	) -> Result<()> {
		if self.admit(auth, now)?.role_kind != RunKind::Dreaming || !self.workspace.dreaming_enabled
		{
			return Err(Error::Unauthorized);
		}
		let live = self.live_sources();
		for hint in hints.into_iter().take(20) {
			let Some(&(id, rev)) = sample.get(hint.observation) else {
				continue;
			};
			let Some(note) = self.memory.get(&id).filter(|n| {
				n.workspace_id == self.workspace.id && n.revision == rev && n.is_readable(&live)
			}) else {
				continue;
			};
			if hint.description.len() > 300
				|| hint.keywords.len() > 20
				|| hint.keywords.iter().any(|k| k.len() > 100)
				|| hint.original.len() > 100
				|| hint.english.len() > 100
				|| !hint.english.is_ascii()
				|| !note.content.body.contains(&hint.original)
			{
				continue;
			}
			self.task_mut(auth.task_id)?
				.discovery
				.hints
				.insert(id, (rev, hint));
		}
		Ok(())
	}
	pub(super) fn search_hints(&self, live: &LiveSources) -> BTreeMap<NoteId, &SearchHints> {
		self.tasks
			.values()
			.flat_map(|t| &t.discovery.hints)
			.filter_map(|(id, (revision, hint))| {
				let n = self.memory.get(id)?;
				(n.workspace_id == self.workspace.id
					&& n.revision == *revision
					&& n.is_readable(live))
				.then_some((*id, hint))
			})
			.collect()
	}
}
