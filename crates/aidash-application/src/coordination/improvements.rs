//! Only an explicitly reviewed revision crosses into the Tenant Registry.
use super::*;
use aidash_domain::{ids::NoteId, memory::extraction::Improvement};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
	pub change: Improvement,
	pub before: String,
	pub version: String,
	pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivateRevision {
	pub note: NoteId,
	pub revision: Revision,
}

impl Revision {
	pub fn current(&self, registry: &Registry) -> Option<Self> {
		let mut next = self.clone();
		let c = &self.change;
		let (version, before) = match c.kind.as_str() {
			"skill" => {
				let s = registry
					.current_skills()
					.into_iter()
					.find(|s| s.definition.id == c.target)?;
				(
					s.definition.version.clone(),
					s.definition.config["instructions"].as_str()?.to_owned(),
				)
			}
			"agent" => {
				let a = registry
					.current_agents()
					.into_iter()
					.find(|a| a.definition.agent.agent_id == c.target)?;
				(
					a.definition.agent.agent_version.clone(),
					a.definition.instructions.clone(),
				)
			}
			"new_agent" => {
				if registry
					.current_agents()
					.iter()
					.any(|a| a.definition.name.eq_ignore_ascii_case(c.target.trim()))
				{
					return None;
				}
				(String::new(), String::new())
			}
			_ => return None,
		};
		if before.trim() == c.replacement.trim() {
			return None;
		}
		next.version = version;
		next.before = before;
		Some(next)
	}
}

impl WorkspaceState {
	pub(crate) fn propose_revision(
		&mut self,
		origin: TaskId,
		note: NoteId,
		change: Improvement,
		now: DateTime<Utc>,
	) -> Result<()> {
		if change.kind == "none"
			|| [
				&change.target,
				&change.replacement,
				&change.benefit,
				&change.rationale,
			]
			.iter()
			.any(|s| s.trim().is_empty() || s.len() > 16384 || s.contains('\0'))
		{
			return Ok(());
		}
		let revision = Revision {
			change,
			before: String::new(),
			version: String::new(),
			created_at: now,
		};
		let revision = if revision.change.kind == "duty" {
			let Some(duty) = self
				.duties
				.duties
				.values()
				.find(|d| d.id.to_string() == revision.change.target)
			else {
				return Ok(());
			};
			if duty.definition.goal.as_str() == revision.change.replacement {
				return Ok(());
			}
			Revision {
				before: duty.definition.goal.as_str().to_owned(),
				version: duty.updated_at.to_rfc3339(),
				..revision
			}
		} else if let Some(current) = revision.current(&self.registry) {
			current
		} else {
			return Ok(());
		};
		self.task_mut(origin)?
			.discovery
			.improvements
			.insert(Uuid::new_v4(), PrivateRevision { note, revision });
		Ok(())
	}

	pub fn review_revision(
		&self,
		person: IdentityId,
		origin: TaskId,
		id: Uuid,
	) -> Result<Revision> {
		self.access(person)?;
		let missing = || Error::NotFound("Improvement".into());
		let suggestion = self
			.task(origin)?
			.discovery
			.improvements
			.get(&id)
			.ok_or_else(missing)?;
		let live = self.live_sources();
		if !self.memory.get(&suggestion.note).is_some_and(|n| {
			n.workspace_id == self.workspace.id && n.revision == 1 && n.is_readable(&live)
		}) {
			return Err(missing());
		}
		let mut proposal = suggestion.revision.clone();
		if proposal.change.kind == "duty" {
			let duty = self
				.duties
				.duties
				.values()
				.find(|d| {
					d.id.to_string() == proposal.change.target
						&& d.requester_identity_id == Some(person)
				})
				.ok_or_else(missing)?;
			proposal.version = duty.updated_at.to_rfc3339();
			proposal.before = duty.definition.goal.as_str().to_owned();
			if proposal.before == proposal.change.replacement {
				return Err(missing());
			}
			Ok(proposal)
		} else {
			proposal.current(&self.registry).ok_or_else(missing)
		}
	}
}
