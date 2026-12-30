//! Two people of a Shared Tenant, an Open Workspace and a Task in it, with short names for what the
//! checks do often.
use aidash_domain::Error;
use aidash_domain::artifact::{Artifact, CompletedRange, NewArtifact};
use aidash_domain::budgets::{Allowance, Budgets, TenantBudget};
use aidash_domain::candidate::Submission;
use aidash_domain::ids::*;
use aidash_domain::refusal::WorkRefusal;
use aidash_domain::task::{
	AgentRef, Goal, GoalText, Leave, NewTask, RunAuthority, RunKind, Task, TaskLimits, TaskRun,
};
use aidash_domain::tenant::{
	Tenant, TenantAccess, TenantKind, TenantMembership, TenantRole, TenantSlug,
};
use aidash_domain::workspace::{Access, Workspace, WorkspaceSlug};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

pub const OWNER: IdentityId = IdentityId::new(Uuid::from_u128(0xA1));
pub const REQUESTER: IdentityId = IdentityId::new(Uuid::from_u128(0xA2));
pub const LEASE: Duration = Duration::minutes(2);
/// Budgets that stop nothing.
pub const UNLIMITED: Budgets = Budgets {
	tenant: TenantBudget(Allowance::UNLIMITED),
	workspace: None,
	task: None,
};

/// `minutes` after the start of every check.
pub fn at(minutes: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
}

pub fn id<T: From<Uuid>>(n: u128) -> T {
	Uuid::from_u128(n).into()
}

fn tenant(n: u128, kind: TenantKind, owner: IdentityId) -> Tenant {
	Tenant::new(
		id(n),
		kind,
		owner,
		TenantSlug::parse("acme").unwrap(),
		"Acme",
		at(0),
	)
	.unwrap()
}

pub fn shared_tenant() -> Tenant {
	tenant(0x18, TenantKind::Shared, OWNER)
}

pub fn personal_tenant(owner: IdentityId) -> Tenant {
	tenant(0x19, TenantKind::Personal, owner)
}

/// What `person` may do in `tenant` with `role`.
pub fn role_in(tenant: &Tenant, person: IdentityId, role: TenantRole) -> TenantAccess {
	let membership = TenantMembership {
		identity_id: person,
		role,
		..tenant.owner_membership()
	};
	TenantAccess::read(tenant, Some(&membership)).unwrap()
}

/// An Open Workspace of `tenant`.
pub fn workspace_of(tenant: &Tenant, n: u128) -> Workspace {
	Workspace::new(
		id(n),
		role_in(tenant, tenant.owner_identity_id, TenantRole::Owner),
		WorkspaceSlug::parse("team").unwrap(),
		"Team",
		at(0),
	)
	.unwrap()
}

/// Where the Task is.
pub fn shared_workspace() -> Workspace {
	workspace_of(&shared_tenant(), 0x10)
}

/// Another Workspace of the same Tenant.
pub fn sibling_workspace() -> Workspace {
	workspace_of(&shared_tenant(), 0x12)
}

pub fn personal_workspace(owner: IdentityId) -> Workspace {
	workspace_of(&personal_tenant(owner), 0x11)
}

/// The access of `person` to the Workspace of the Task.
pub fn access(person: IdentityId, role: TenantRole) -> Access {
	Access::read(
		&shared_workspace(),
		role_in(&shared_tenant(), person, role),
		None,
	)
	.unwrap()
}

pub fn owner() -> Access {
	access(OWNER, TenantRole::Owner)
}

pub fn requester() -> Access {
	access(REQUESTER, TenantRole::Member)
}

/// A Member who has nothing to do with the Task.
pub fn bystander() -> Access {
	access(id(0xA3), TenantRole::Member)
}

pub fn agent(name: &str) -> AgentRef {
	AgentRef {
		agent_id: name.into(),
		agent_version: "1.0.0".into(),
	}
}

pub fn task_with(limits: TaskLimits) -> (Task, Goal) {
	Task::start(
		NewTask {
			id: id(0x20),
			workspace_id: shared_workspace().id,
			requester: REQUESTER,
			title: "Read the book".into(),
			goal: GoalText::parse("Summarize all 12 pages.").unwrap(),
			limits,
			duty_event_id: None,
		},
		at(0),
	)
	.unwrap()
}

pub fn task() -> Task {
	task_with(TaskLimits::default()).0
}

/// A participant that a Worker executes since `now`, with the authority it holds.
pub fn working(task: &Task, n: u128, now: DateTime<Utc>) -> (TaskRun, RunAuthority) {
	working_as(task, n, RunKind::Participant, now)
}

pub fn working_as(
	task: &Task,
	n: u128,
	kind: RunKind,
	now: DateTime<Utc>,
) -> (TaskRun, RunAuthority) {
	let mut run = TaskRun::ready(id(n), task, kind, agent("reader"), now);
	let authority = run.acquire("worker-1", LEASE, now).unwrap();
	(run, authority)
}

/// The same Run a while later: its Worker kept the lease alive.
pub fn kept_alive(run: &mut TaskRun, authority: &RunAuthority, now: DateTime<Utc>) {
	run.lease_expires_at = Some(now + LEASE);
	assert!(run.admits(authority, now).is_ok());
}

pub fn retire(run: &mut TaskRun, authority: &RunAuthority, now: DateTime<Utc>) {
	run.leave(authority, Leave::Retire, now).unwrap();
}

/// Why a rule of the shared work refused.
pub fn refusal(error: Error) -> WorkRefusal {
	error
		.work_refusal()
		.cloned()
		.unwrap_or_else(|| panic!("{error:?}"))
}

pub fn digest_of(content: &str) -> String {
	aidash_domain::registry::digest(&serde_json::json!(content))
}

pub fn new_artifact(n: u128, content: &str) -> NewArtifact {
	NewArtifact {
		id: id(n),
		name: "summary.md".into(),
		sha256: digest_of(content),
		size_bytes: content.len() as i64,
		storage_key: format!("artifacts/{}", digest_of(content)),
		media_type: "text/markdown".into(),
		input_version: None,
		completed_range: None,
		files_manifest: None,
	}
}

pub fn publish(
	new: NewArtifact,
	newest: Option<&Artifact>,
	task: &Task,
	author: (&TaskRun, &RunAuthority),
	now: DateTime<Utc>,
) -> Artifact {
	Artifact::publish(new, newest, task, author.0, author.1, None, now).unwrap()
}

/// Pages `from` to `through` of the input `book@1`.
pub fn pages(n: u128, from: u64, through: u64) -> NewArtifact {
	NewArtifact {
		input_version: Some("book@1".into()),
		completed_range: Some(CompletedRange::new("page", from, through).unwrap()),
		..new_artifact(n, &format!("pages {from} to {through}"))
	}
}

pub fn submission(n: u128, task: &Task, answer: &str, versions: &[&Artifact]) -> Submission {
	Submission {
		id: id(n),
		goal_revision: task.current_goal_revision,
		answer_text: answer.into(),
		artifact_versions: versions.iter().map(|a| a.reference()).collect(),
		replaces: None,
	}
}
