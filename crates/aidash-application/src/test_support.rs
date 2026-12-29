//! Transactional adapter for downstream contract tests. No process-global state.
use crate::{Error, OutsideTx, Result, coordination::WorkspaceState, ports::WorkspaceRepository};
use aidash_domain::{
	RunAuthority, Workspace, WorkspaceId, WorkspaceKind,
	task::{AgentRef, GoalText, NewTask, TaskLimits},
	workspace::WorkspaceSlug,
};
use chrono::{DateTime, Duration, Utc};
use std::sync::Mutex;
use uuid::Uuid;

pub struct MemoryRepository {
	inner: Mutex<(WorkspaceState, DateTime<Utc>)>,
}
impl MemoryRepository {
	pub fn new(state: WorkspaceState) -> Self {
		let now = state.workspace.created_at;
		Self {
			inner: Mutex::new((state, now)),
		}
	}
	pub fn snapshot(&self) -> WorkspaceState {
		self.inner.lock().expect("repository").0.clone()
	}
	pub fn set_time(&self, now: DateTime<Utc>) {
		self.inner.lock().expect("repository").1 = now;
	}
}
#[async_trait::async_trait]
impl WorkspaceRepository for MemoryRepository {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		outside
			.exclusive(async move || {
				let mut current = self.inner.lock().expect("repository");
				if current.0.workspace.id != workspace {
					return Err(Error::NotFound("Workspace".into()));
				}
				let mut next = current.0.clone();
				let result = change(&mut next, current.1)?;
				if next.workspace.id != workspace {
					return Err(Error::Conflict("Workspace identity changed".into()));
				}
				current.0 = next;
				Ok(result)
			})
			.await
	}
}

#[async_trait::async_trait]
impl crate::ports::WorkerScan for MemoryRepository {
	async fn demand(
		&self,
		outside: &mut OutsideTx,
	) -> Result<Vec<aidash_domain::scaling::ActionableUnits>> {
		outside
			.exclusive(async move || {
				let current = self.inner.lock().expect("repository");
				Ok(vec![current.0.actionable_units(current.1)?])
			})
			.await
	}
}

pub fn participants(count: u16, now: DateTime<Utc>) -> (WorkspaceState, Vec<RunAuthority>) {
	let requester = Uuid::new_v4().into();
	let workspace_id = Uuid::new_v4().into();
	let workspace = Workspace::new(
		workspace_id,
		WorkspaceKind::Shared,
		requester,
		WorkspaceSlug::parse("example").unwrap(),
		"Example",
		now,
	)
	.unwrap();
	let mut state = WorkspaceState::new(workspace);
	let task = NewTask {
		id: Uuid::new_v4().into(),
		workspace_id,
		requester,
		title: "Read the report".into(),
		goal: GoalText::parse("List the missing pages").unwrap(),
		limits: TaskLimits {
			initial_participants: count,
			max_concurrency: count.max(8),
			..Default::default()
		},
		duty_event_id: None,
	};
	let agent = AgentRef {
		agent_id: "reader".into(),
		agent_version: "1.0.0".into(),
	};
	state
		.register_agent(
			requester,
			aidash_domain::task::specialist::NewSpecialist {
				agent: agent.clone(),
				name: "Reader".into(),
				instructions: "Check the pages.".into(),
				uses: Default::default(),
			},
			now,
		)
		.unwrap();
	let id = state.start_task(task, &[agent], now).unwrap();
	let runs: Vec<_> = state.tasks[&id].runs.keys().copied().collect();
	let leases = runs
		.into_iter()
		.map(|run| {
			state
				.acquire(id, run, "worker", Duration::hours(1), now)
				.unwrap()
		})
		.collect();
	(state, leases)
}
