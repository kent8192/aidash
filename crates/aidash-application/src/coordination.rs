//! One locked Workspace. Apply each synchronous change as a unit, using
//! authoritative rows and the database clock. I/O happens between changes.
use crate::{Error, Result};
use aidash_domain::{
	Artifact, ArtifactVersionRef, CompletionCandidate, ConnectionScope, Consent, ExternalOperation,
	ForbiddenReason, JudgmentAttempt, Message, RunAuthority, RunId, RunInbox, RunKind, Task,
	TaskId, TaskRun, TaskStatus, WorkClaim, Workspace,
	budgets::Reservation,
	egress::EgressGrant,
	ids::{AttemptId, IdentityId, OperationId},
	task::{
		AgentRef, Goal, NewTask,
		help::HelpRequest,
		specialist::{Specialist, WorkingSet},
	},
	work_claims::WorkClaimRenewal,
	workspace::{Access, Membership},
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
mod billing;
mod demand;
mod discussion;
mod execution;
mod judgment;
pub use billing::{InferenceRoute, InferenceUsage};
pub use demand::worker_demand;

#[derive(Clone)]
pub struct WorkspaceState {
	pub workspace: Workspace,
	pub members: BTreeMap<IdentityId, Membership>,
	pub invitations: crate::workspaces::Invitations,
	pub tasks: BTreeMap<TaskId, TaskState>,
	pub files: crate::workspace_files::Files,
	pub duties: crate::duties::Duties,
	pub memory: crate::memory::Memory,
	pub connections: Vec<ConnectionScope>,
	pub reservations: BTreeMap<AttemptId, Reservation>,
	pub inference_usage: BTreeMap<AttemptId, InferenceUsage>,
	pub agents: BTreeMap<AgentRef, crate::definitions::SavedAgent>,
	pub models: BTreeMap<String, crate::definitions::WorkspaceModel>,
	pub skills: BTreeMap<String, crate::definitions::WorkspaceSkill>,
}

/// Private data belongs in task_runs.context_state, never in another Run's input.
#[derive(Clone)]
pub struct TaskState {
	pub task: Task,
	pub goals: Vec<Goal>,
	pub agents: Vec<AgentRef>,
	pub available: WorkingSet,
	pub specialists: BTreeMap<AgentRef, Specialist>,
	pub runs: BTreeMap<RunId, TaskRun>,
	pub contexts: BTreeMap<RunId, Value>,
	pub inboxes: BTreeMap<RunId, RunInbox>,
	pub budget_waits: BTreeMap<RunId, i64>,
	pub wait_keys: BTreeMap<RunId, String>,
	pub wait_inputs: BTreeMap<RunId, Value>,
	pub operation_waits: BTreeMap<RunId, OperationId>,
	pub released_waits: BTreeSet<RunId>,
	pub grants: Vec<EgressGrant>,
	pub help: Vec<HelpRequest>,
	pub claims: Vec<WorkClaim>,
	pub renewals: Vec<WorkClaimRenewal>,
	pub operations: Vec<ExternalOperation>,
	pub consents: Vec<Consent>,
	pub messages: Vec<Message>,
	pub artifacts: Vec<Artifact>,
	pub withdrawn: BTreeSet<ArtifactVersionRef>,
	pub candidates: Vec<CompletionCandidate>,
	pub judgments: Vec<JudgmentAttempt>,
	pub duty_input: Option<Value>,
	pub delivered_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
	pub task: Task,
	pub deliverable: Option<CompletionCandidate>,
}

fn missing(what: &str) -> Error {
	Error::NotFound(what.to_owned())
}
fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

impl WorkspaceState {
	pub fn new(workspace: Workspace) -> Self {
		let members = BTreeMap::from([(workspace.owner_identity_id, workspace.owner_membership())]);
		Self {
			workspace,
			members,
			invitations: Default::default(),
			tasks: BTreeMap::new(),
			duties: Default::default(),
			files: Default::default(),
			memory: Default::default(),
			connections: Vec::new(),
			reservations: BTreeMap::new(),
			inference_usage: BTreeMap::new(),
			agents: BTreeMap::new(),
			models: BTreeMap::new(),
			skills: BTreeMap::new(),
		}
	}
	pub fn access(&self, id: IdentityId) -> Result<Access> {
		let membership = self.members.get(&id).filter(|m| m.identity_id == id);
		Ok(Access::read(&self.workspace, membership)?)
	}
	pub fn task(&self, id: TaskId) -> Result<&TaskState> {
		self.tasks
			.get(&id)
			.filter(|s| s.task.id == id && s.task.workspace_id == self.workspace.id)
			.ok_or_else(|| missing("Task"))
	}
	pub fn task_mut(&mut self, id: TaskId) -> Result<&mut TaskState> {
		self.tasks
			.get_mut(&id)
			.filter(|s| s.task.id == id && s.task.workspace_id == self.workspace.id)
			.ok_or_else(|| missing("Task"))
	}
	pub fn start_task(
		&mut self,
		new: NewTask,
		agents: &[AgentRef],
		now: DateTime<Utc>,
	) -> Result<TaskId> {
		if new.duty_event_id.is_some() {
			return Err(Error::Invalid(
				"Only a recorded Duty event can start a Duty Task".into(),
			));
		}
		let (task, goal) = Task::start(new, now)?;
		self.insert_task(task, goal, agents, now)
	}
	pub(crate) fn insert_task(
		&mut self,
		task: Task,
		goal: Goal,
		agents: &[AgentRef],
		now: DateTime<Utc>,
	) -> Result<TaskId> {
		self.access(task.requester_identity_id)?
			.within(task.workspace_id)?;
		if goal.task_id != task.id
			|| goal.workspace_id != task.workspace_id
			|| goal.revision != task.current_goal_revision
		{
			return Err(denied());
		}
		let id = task.id;
		if self.tasks.contains_key(&id)
			|| task.duty_event_id.is_some_and(|event| {
				self.tasks
					.values()
					.any(|s| s.task.duty_event_id == Some(event))
			}) {
			return Err(Error::Conflict("Task already exists".into()));
		}
		let first = task.first_participants(agents)?;
		let mut available = WorkingSet::default();
		for agent in agents {
			if agent.agent_id.trim().is_empty() || agent.agent_version.trim().is_empty() {
				return Err(Error::Invalid("A Task needs pinned Agent versions".into()));
			}
			let saved = self
				.agents
				.get(agent)
				.filter(|row| {
					row.workspace_id == self.workspace.id && &row.definition.agent == agent
				})
				.ok_or_else(|| missing("Workspace Agent version"))?;
			available = available.join(saved.definition.uses.clone());
		}
		let mut state = TaskState {
			task,
			goals: vec![goal],
			agents: agents.to_owned(),
			available,
			specialists: BTreeMap::new(),
			runs: BTreeMap::new(),
			contexts: BTreeMap::new(),
			inboxes: BTreeMap::new(),
			budget_waits: BTreeMap::new(),
			wait_keys: BTreeMap::new(),
			wait_inputs: BTreeMap::new(),
			operation_waits: BTreeMap::new(),
			released_waits: BTreeSet::new(),
			grants: Vec::new(),
			help: Vec::new(),
			claims: Vec::new(),
			renewals: Vec::new(),
			operations: Vec::new(),
			consents: Vec::new(),
			messages: Vec::new(),
			artifacts: Vec::new(),
			withdrawn: BTreeSet::new(),
			candidates: Vec::new(),
			judgments: Vec::new(),
			duty_input: None,
			delivered_at: None,
		};
		for agent in first {
			state.add_run(RunKind::Participant, agent, now);
		}
		self.tasks.insert(id, state);
		Ok(id)
	}
}

impl TaskState {
	pub fn run(&self, id: RunId) -> Result<&TaskRun> {
		self.runs
			.get(&id)
			.filter(|r| {
				r.id == id && r.task_id == self.task.id && r.workspace_id == self.task.workspace_id
			})
			.ok_or_else(|| missing("Run"))
	}
	pub(crate) fn add_run(&mut self, kind: RunKind, agent: AgentRef, now: DateTime<Utc>) -> RunId {
		let id = Uuid::new_v4().into();
		self.insert_run(TaskRun::ready(id, &self.task, kind, agent, now));
		id
	}
	fn insert_run(&mut self, mut run: TaskRun) {
		run.is_task_local_specialist =
			run.role_kind == RunKind::Participant && self.specialists.contains_key(&run.agent());
		self.inboxes
			.insert(run.id, RunInbox::new(run.workspace_id, run.task_id, run.id));
		self.runs.insert(run.id, run);
	}
	pub fn outcome(&self) -> Option<Outcome> {
		if self.task.status.is_open() || self.delivered_at.is_some() {
			return None;
		}
		let deliverable = self
			.task
			.deliverable_candidate_id
			.and_then(|id| self.candidates.iter().find(|c| c.id == id).cloned());
		Some(Outcome {
			task: self.task.clone(),
			deliverable,
		})
	}
	/// Only after the recipient acknowledges the idempotent Task delivery.
	pub fn mark_delivered(&mut self, now: DateTime<Utc>) -> Result<bool> {
		if self.task.status.is_open() {
			return Err(Error::Conflict("Task is still open".into()));
		}
		if self.delivered_at.is_some() {
			return Ok(false);
		}
		self.delivered_at = Some(now);
		Ok(true)
	}
}

#[cfg(test)]
mod tests;
