//! Two people, a Shared Workspace and a Task in it, with short names for what the checks do often.
use aidash_domain::Error;
use aidash_domain::artifact::{Artifact, CompletedRange, NewArtifact};
use aidash_domain::candidate::Submission;
use aidash_domain::ids::*;
use aidash_domain::refusal::WorkRefusal;
use aidash_domain::task::{
	AgentRef, Goal, GoalText, Leave, NewTask, RunAuthority, RunKind, Task, TaskLimits, TaskRun,
};
use aidash_domain::workspace::{Access, Membership, Workspace, WorkspaceKind, WorkspaceRole};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

pub const OWNER: IdentityId = IdentityId::new(Uuid::from_u128(0xA1));
pub const REQUESTER: IdentityId = IdentityId::new(Uuid::from_u128(0xA2));
pub const LEASE: Duration = Duration::minutes(2);

/// `minutes` after the start of every check.
pub fn at(minutes: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::minutes(minutes)
}

pub fn id<T: From<Uuid>>(n: u128) -> T {
	Uuid::from_u128(n).into()
}

pub fn shared_workspace() -> Workspace {
	Workspace::new(
		id(0x10),
		WorkspaceKind::Shared,
		OWNER,
		"team".to_owned().try_into().unwrap(),
		"Team",
		at(0),
	)
	.unwrap()
}

pub fn personal_workspace(owner: IdentityId) -> Workspace {
	Workspace::new(
		id(0x11),
		WorkspaceKind::Personal,
		owner,
		"mine".to_owned().try_into().unwrap(),
		"Mine",
		at(0),
	)
	.unwrap()
}

pub fn member_of(workspace: &Workspace, person: IdentityId) -> Membership {
	Membership {
		workspace_id: workspace.id,
		identity_id: person,
		role: WorkspaceRole::Member,
		joined_at: at(0),
	}
}

pub fn owner() -> Access {
	let workspace = shared_workspace();
	Access::read(&workspace, Some(&workspace.owner_membership())).unwrap()
}

pub fn requester() -> Access {
	let workspace = shared_workspace();
	Access::read(&workspace, Some(&member_of(&workspace, REQUESTER))).unwrap()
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
