//! One locked Workspace. Apply each synchronous change as a unit, using
//! authoritative rows and the database clock. I/O happens between changes.
use crate::{Error, Result, registry::Registry};
use aidash_domain::{
	Artifact, ArtifactVersionRef, CompletionCandidate, Consent, ExecutionGeneration,
	ExternalOperation, ForbiddenReason, JudgmentAttempt, Message, PodLeave, RunActivity,
	RunActivityContent, RunAuthority, RunId, RunInbox, RunKind, Task, TaskId, TaskRun, TaskStatus,
	Tenant, TenantAccess, TenantMembership, WorkClaim, Workspace, WorkspaceConnection,
	WorkspaceMembership,
	budgets::Reservation,
	egress::EgressGrant,
	external_agent::IsolationFacts,
	ids::{AttemptId, ConnectionId, IdentityId, OperationId},
	offering::Offering,
	task::{
		Actor, AgentRef, Goal, NewTask,
		help::HelpRequest,
		specialist::{Specialist, TaskResources},
	},
	work_claims::WorkClaimRenewal,
	workspace::Access,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
};
use uuid::Uuid;
mod activity;
mod alerts;
mod billing;
mod contexts;
mod demand;
pub mod discovery;
mod discussion;
mod engine;
mod environment;
mod execution;
pub mod images;
pub mod improvements;
mod judgment;
mod participants;
pub use participants::{Participant, ParticipantExecution, PublishedArtifact};
mod scratch;
mod waits;
pub use activity::{CountedCall, CountedReply, ToolStep};
pub use alerts::RunCensus;
pub use billing::{InferenceRoute, InferenceUsage, Spending};
pub use contexts::{CONVERSATION, Contexts};
pub use demand::worker_demand;
pub use engine::RunDefinition;
pub use environment::{
	MAX_RECOVERY_DETAILS_PACKAGES, PodPackageBaseline, RecoveryDetails, SeededPod,
};

#[derive(Clone)]
pub struct WorkspaceState {
	pub workspace: Workspace,
	/// The Tenant, its people and its Registry are read here. Only a transaction of the Tenant
	/// changes them.
	pub tenant: Arc<Tenant>,
	pub tenant_members: Arc<BTreeMap<IdentityId, TenantMembership>>,
	pub registry: Arc<Registry>,
	pub offering: Offering,
	pub isolation: IsolationFacts,
	pub members: BTreeMap<IdentityId, WorkspaceMembership>,
	pub tasks: BTreeMap<TaskId, TaskState>,
	pub files: crate::workspace_files::Files,
	pub duties: crate::duties::Duties,
	pub memory: crate::memory::Memory,
	pub discovery_policy: discovery::Policy,
	pub reservations: BTreeMap<AttemptId, Reservation>,
	pub inference_usage: BTreeMap<AttemptId, InferenceUsage>,
	/// Per-Workspace digest approvals for custom images (`workspace_image_approvals`).
	pub image_approvals: BTreeMap<Uuid, aidash_domain::ImageApproval>,
	/// Tenant audit events recorded atomically during server-side Workspace actions (image approval/withdrawal).
	pub audit: Vec<aidash_domain::AuditEvent>,
}

/// Who a [`Principal`](aidash_domain::identity::Principal) is now, as one transaction read them.
///
/// Decide with it before the next wait. A Worker renews the lease of its Run meanwhile, so what is
/// handed on across a wait is the `Principal`, which is read again.
pub enum Current {
	Person(Access),
	Run(Box<TaskRun>, RunAuthority),
}

impl Current {
	pub fn actor(&self) -> Actor<'_> {
		match self {
			Self::Person(access) => Actor::Person(*access),
			Self::Run(run, authority) => Actor::Run(run, authority),
		}
	}
}

/// Private data belongs in task_runs.context_state, never in another Run's input.
#[derive(Clone)]
pub struct TaskState {
	pub task: Task,
	pub goals: Vec<Goal>,
	pub agents: Vec<AgentRef>,
	pub available: TaskResources,
	pub specialists: BTreeMap<AgentRef, Specialist>,
	pub runs: BTreeMap<RunId, TaskRun>,
	/// When each Run came into the phase that it is in
	/// ([`note_phase_changes`](WorkspaceState::note_phase_changes)).
	pub run_phase_changed_at: BTreeMap<RunId, DateTime<Utc>>,
	pub contexts: Contexts,
	pub inboxes: BTreeMap<RunId, RunInbox>,
	pub wait_keys: BTreeMap<RunId, String>,
	pub wait_inputs: BTreeMap<RunId, Value>,
	/// When a Run asks its model again. Nothing else wakes it.
	pub retry_waits: BTreeMap<RunId, DateTime<Utc>>,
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
	/// Whether the ended Task still has to be learned from. It outlives the delivery of the
	/// outcome.
	pub dreaming_pending: bool,
	pub discovery: discovery::Discovery,
	/// Steps recorded in this transaction. Earlier ones stay in storage.
	pub activities: Vec<RunActivity>,
	/// What these steps took in and gave out, and news of earlier ones.
	pub activity_contents: Vec<RunActivityContent>,
	/// OS package changes observed in this transaction (persisted atomically to `run_package_events`).
	pub package_events: Vec<(RunId, aidash_domain::OsPackageChange)>,
	/// What came to an end in this transaction, for the metrics of the process.
	pub counted_calls: Vec<CountedCall>,
	pub counted_replies: Vec<CountedReply>,
	/// Post-lease Execution Pod transitions to apply atomically when this transaction commits.
	pub pod_leaves: BTreeMap<RunId, (ExecutionGeneration, PodLeave)>,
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
	/// An empty Workspace in `tenant`, whose only person is the one who made it.
	pub fn new(tenant: Tenant, workspace: Workspace) -> Self {
		let owner = tenant.owner_membership();
		Self {
			workspace,
			tenant_members: Arc::new(BTreeMap::from([(owner.identity_id, owner)])),
			tenant: Arc::new(tenant),
			registry: Default::default(),
			offering: Offering::default(),
			isolation: IsolationFacts::default(),
			members: BTreeMap::new(),
			tasks: BTreeMap::new(),
			duties: Default::default(),
			files: Default::default(),
			memory: Default::default(),
			discovery_policy: Default::default(),
			reservations: BTreeMap::new(),
			inference_usage: BTreeMap::new(),
			image_approvals: BTreeMap::new(),
			audit: Vec::new(),
		}
	}
	/// What a person may do in the Tenant around the Workspace, whether or not they are in it.
	pub fn tenant_access(&self, id: IdentityId) -> Result<TenantAccess> {
		let member = self.tenant_members.get(&id);
		Ok(TenantAccess::read(
			&self.tenant,
			member.filter(|m| m.identity_id == id),
		)?)
	}
	pub fn access(&self, id: IdentityId) -> Result<Access> {
		let joined = self.members.get(&id).filter(|m| m.identity_id == id);
		Ok(Access::read(
			&self.workspace,
			self.tenant_access(id)?,
			joined,
		)?)
	}
	/// A Connection of the Tenant as this Workspace may use it now.
	pub fn connection(&self, id: ConnectionId) -> Result<WorkspaceConnection<'_>> {
		let connection = self.registry.connection(id)?;
		if connection
			.scope
			.operations
			.contains(crate::registry::IMAGE_IMPORT)
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
		}
		let here = connection.scope.for_workspace(&self.workspace)?;
		if !connection.is_active() {
			return Err(missing("active Connection"));
		}
		Ok(here)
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
	/// Without `agents`, all that are offered work on it ([`default_agents`]).
	///
	/// [`default_agents`]: Self::default_agents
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
		let agents = if agents.is_empty() {
			self.default_agents()?
		} else {
			agents.to_owned()
		};
		let first = task.first_participants(&agents)?;
		let mut available = TaskResources::default();
		for agent in &agents {
			let saved = self.offered_agent(agent)?;
			available.add(saved.engine.clone(), saved.uses.clone());
		}
		let mut state = TaskState {
			task,
			goals: vec![goal],
			agents,
			available,
			specialists: BTreeMap::new(),
			runs: BTreeMap::new(),
			run_phase_changed_at: BTreeMap::new(),
			contexts: Contexts::default(),
			inboxes: BTreeMap::new(),
			wait_keys: BTreeMap::new(),
			wait_inputs: BTreeMap::new(),
			retry_waits: BTreeMap::new(),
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
			dreaming_pending: false,
			discovery: Default::default(),
			activities: Vec::new(),
			activity_contents: Vec::new(),
			package_events: Vec::new(),
			counted_calls: Vec::new(),
			counted_replies: Vec::new(),
			pod_leaves: BTreeMap::new(),
		};
		if state.task.duty_event_id.is_some() {
			state.discovery.starting = first.clone();
			let mut seen = BTreeSet::new();
			state.agents.retain(|agent| seen.insert(agent.clone()));
		}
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
		self.inboxes.insert(
			run.id,
			RunInbox::new(run.workspace_id, run.task_id, run.id).joined_at(self.last_task_seq()),
		);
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
