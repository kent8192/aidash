use super::*;
use aidash_application::{
	coordination::{InferenceRoute, WorkspaceState},
	test_support::{MemoryRepository, participants},
};
use aidash_domain::{
	RunAuthority, RunPhase,
	budgets::{NewReservation, Payment, Purpose, ReservationState},
	task::{
		Stall,
		run::{RECLAIM_AFTER_WARNING, STALL_WARNING_AFTER},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};
use uuid::Uuid;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const LONG: Duration = Duration::hours(2);

/// Counts what would lock the Tenant.
struct Counted {
	inner: MemoryRepository,
	locks: AtomicUsize,
}

#[async_trait]
impl WorkspaceRepository for Counted {
	async fn transact<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		change: impl for<'a> FnOnce(&'a mut WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.locks.fetch_add(1, Ordering::SeqCst);
		self.inner.transact(outside, workspace, change).await
	}

	async fn read_workspace<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		inspect: impl for<'a> FnOnce(&'a WorkspaceState, DateTime<Utc>) -> Result<T> + Send,
	) -> Result<T> {
		self.inner.read_workspace(outside, workspace, inspect).await
	}
}

/// A Workspace whose one Run is at work, with a lease that outlives every test.
fn at_work() -> (WorkspaceState, RunAuthority) {
	let (mut state, runs) = participants(1, NOW);
	let auth = runs[0];
	let run = state.task_mut(auth.task_id).unwrap();
	let run = run.runs.get_mut(&auth.run_id).unwrap();
	run.lease_expires_at = Some(NOW + LONG);
	(state, auth)
}

/// How often one pass at `now` locks the Tenant, which outcomes it finds, and what it leaves.
async fn pass(state: WorkspaceState, now: DateTime<Utc>) -> (usize, Vec<TaskId>, WorkspaceState) {
	let workspace = state.workspace.id;
	let repo = Counted {
		inner: MemoryRepository::new(state),
		locks: AtomicUsize::new(0),
	};
	repo.inner.set_time(now);
	let found = OutsideTx::test_root(async |outside| {
		let found = keep_up(outside, &repo, workspace).await.unwrap();
		let locks = repo.locks.swap(0, Ordering::SeqCst);
		// Nothing is left for the next pass.
		assert_eq!(keep_up(outside, &repo, workspace).await.unwrap(), found);
		assert_eq!(repo.locks.load(Ordering::SeqCst), 0);
		(locks, found)
	})
	.await;
	(found.0, found.1, repo.inner.snapshot())
}

/// Regression (#2099): each Worker Pod locked the Tenant every second for as long as a Run worked.
#[tokio::test]
async fn a_run_that_gets_on_is_looked_at_without_a_lock() {
	let (state, _) = at_work();
	let last = NOW + STALL_WARNING_AFTER - Duration::seconds(1);
	let (locks, outcomes, _) = pass(state, last).await;
	assert_eq!((locks, outcomes), (0, vec![]));
}

#[tokio::test]
async fn a_stall_is_warned_of_once_and_then_reclaimed() {
	let (state, auth) = at_work();
	let warned = NOW + STALL_WARNING_AFTER;
	let (locks, _, state) = pass(state, warned).await;
	let run = &state.tasks[&auth.task_id].runs[&auth.run_id];
	assert_eq!((locks, run.stall_warned_at), (1, Some(warned)));
	assert_eq!(run.stall(warned), Stall::None);

	let (locks, _, state) = pass(state, warned + RECLAIM_AFTER_WARNING).await;
	let run = &state.tasks[&auth.task_id].runs[&auth.run_id];
	assert_eq!((locks, run.phase), (1, RunPhase::Retired));
}

/// Whoever takes the Run over goes on with it.
#[tokio::test]
async fn a_lost_lease_is_no_stall() {
	let (state, auth) = at_work();
	let (locks, _, state) = pass(state, NOW + LONG).await;
	let run = &state.tasks[&auth.task_id].runs[&auth.run_id];
	assert_eq!((locks, run.phase), (0, RunPhase::Running));
}

#[tokio::test]
async fn a_call_that_outlived_its_lease_is_reconciled() {
	let (mut state, auth) = at_work();
	let call = NewReservation {
		attempt_id: Uuid::new_v4().into(),
		tenant_id: state.tenant.id,
		authority: auth,
		purpose: Purpose::Participant,
		request_digest: "b".repeat(64),
		payment: Payment::Included,
	};
	let id = call.attempt_id;
	let route = InferenceRoute {
		model: "Local".into(),
		connection_id: None,
	};
	state.reserve_inference(call, route, NOW).unwrap();
	let (locks, _, state) = pass(state, NOW).await;
	assert_eq!(locks, 0, "its Run still waits for it");
	let (locks, _, state) = pass(state, NOW + LONG).await;
	assert_eq!(
		(locks, state.reservations[&id].state),
		(1, ReservationState::Unknown)
	);
}

#[tokio::test]
async fn an_outcome_is_named_until_it_is_delivered() {
	let (mut state, auth) = at_work();
	let owner = state.tenant.owner_identity_id;
	state.stop_task(auth.task_id, owner, NOW).unwrap();
	let (_, outcomes, mut state) = pass(state, NOW).await;
	assert_eq!(outcomes, [auth.task_id]);
	let task = state.task_mut(auth.task_id).unwrap();
	task.mark_delivered(NOW).unwrap();
	assert_eq!(pass(state, NOW).await.1, []);
}
