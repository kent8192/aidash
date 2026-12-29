use super::*;
use aidash_application::{
	Error,
	ports::WorkspaceRepository,
	test_support::{MemoryRepository, participants},
};
use aidash_domain::{RunAuthority, task::run::STALL_WARNING_AFTER};
use std::{
	sync::atomic::{AtomicBool, Ordering},
	time::Duration,
};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, timeout};

struct Stalls {
	workspaces: Vec<(RunAuthority, MemoryRepository)>,
	entered: mpsc::UnboundedSender<Option<WorkspaceId>>,
	release: Semaphore,
	lose_session: AtomicBool,
}

impl Stalls {
	fn new(count: usize) -> (Arc<Self>, mpsc::UnboundedReceiver<Option<WorkspaceId>>) {
		let (entered, events) = mpsc::unbounded_channel();
		let now = chrono::Utc::now();
		let workspaces = (0..count)
			.map(|_| {
				let (state, runs) = participants(1, now);
				let repo = MemoryRepository::new(state);
				repo.set_time(now + STALL_WARNING_AFTER);
				(runs[0], repo)
			})
			.collect();
		(
			Arc::new(Self {
				workspaces,
				entered,
				release: Semaphore::new(0),
				lose_session: AtomicBool::new(false),
			}),
			events,
		)
	}

	async fn drive(self: Arc<Self>, stop: watch::Receiver<bool>) -> Result<()> {
		OutsideTx::test_root(async move |outside| {
			run(
				outside,
				Passes::new("stall detection", Duration::from_millis(300)),
				self,
				NonZeroUsize::new(2).unwrap(),
				stop,
			)
			.await
		})
		.await
	}
}

#[async_trait]
impl Maintenance for Stalls {
	async fn due(&self, outside: &mut OutsideTx) -> Result<Vec<WorkspaceId>> {
		outside
			.exclusive(async || {
				self.entered.send(None).unwrap();
				// Two due records may name the same Workspace.
				Ok(self
					.workspaces
					.iter()
					.flat_map(|(run, _)| [run.workspace_id; 2])
					.collect())
			})
			.await
	}

	async fn maintain(&self, outside: &mut OutsideTx, workspace: WorkspaceId) -> Result<()> {
		self.entered.send(Some(workspace)).unwrap();
		self.release.acquire().await.unwrap().forget();
		if self.lose_session.swap(false, Ordering::Relaxed) {
			return outside
				.exclusive_disposing("lost session", async || (Ok(()), false))
				.await;
		}
		let (run, repo) = self
			.workspaces
			.iter()
			.find(|(run, _)| run.workspace_id == workspace)
			.unwrap();
		repo.transact(outside, workspace, |state, now| {
			state.detect_stall(run.task_id, run.run_id, now).map(drop)
		})
		.await
	}
}

#[tokio::test(start_paused = true)]
async fn stop_drains_only_admitted_workspaces_with_distinct_roots() {
	let (job, mut events) = Stalls::new(3);
	let (stop, receiver) = watch::channel(false);
	let worker = tokio::spawn(job.clone().drive(receiver));
	timeout(Duration::from_secs(2), async {
		assert_eq!(events.recv().await, Some(None));
		let mut entered = HashSet::new();
		for _ in 0..2 {
			entered.insert(events.recv().await.unwrap().unwrap());
		}
		assert_eq!(entered.len(), 2);
		tokio::task::yield_now().await;
		assert!(events.is_empty());
		stop.send_replace(true);
		tokio::task::yield_now().await;
		assert!(!worker.is_finished());
		job.release.add_permits(2);
		worker.await.unwrap().unwrap();
		assert!(events.is_empty());
		for (run, repo) in &job.workspaces {
			let state = repo.snapshot();
			let current = state.task(run.task_id).unwrap().run(run.run_id).unwrap();
			assert_eq!(
				current.stall_warned_at.is_some(),
				entered.contains(&run.workspace_id)
			);
		}
	})
	.await
	.unwrap();
}

#[tokio::test(start_paused = true)]
async fn empty_scans_wait_and_a_closed_stop_channel_ends_the_loop() {
	let (job, mut events) = Stalls::new(0);
	let (stop, receiver) = watch::channel(false);
	let worker = tokio::spawn(job.drive(receiver));
	let start = Instant::now();
	assert_eq!(events.recv().await, Some(None));
	assert_eq!(events.recv().await, Some(None));
	assert!((Duration::from_millis(300)..=Duration::from_millis(301)).contains(&start.elapsed()));
	drop(stop);
	worker.await.unwrap().unwrap();
	assert!(events.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_lost_workspace_session_backs_off_then_runs_with_a_fresh_owner() {
	let (job, mut events) = Stalls::new(1);
	let (run, repo) = &job.workspaces[0];
	job.lose_session.store(true, Ordering::Relaxed);
	job.release.add_permits(1);
	let (stop, receiver) = watch::channel(false);
	let worker = tokio::spawn(job.clone().drive(receiver));
	let start = Instant::now();
	timeout(Duration::from_secs(2), async {
		for _ in 0..2 {
			assert_eq!(events.recv().await, Some(None));
			assert_eq!(events.recv().await, Some(Some(run.workspace_id)));
		}
	})
	.await
	.unwrap();
	assert!(start.elapsed() >= Duration::from_millis(600));
	stop.send_replace(true);
	job.release.add_permits(1);
	worker.await.unwrap().unwrap();
	let state = repo.snapshot();
	assert!(
		state
			.task(run.task_id)
			.unwrap()
			.run(run.run_id)
			.unwrap()
			.stall_warned_at
			.is_some()
	);
}

#[tokio::test]
async fn a_stopped_or_poisoned_loop_never_starts_a_scan() {
	let (job, events) = Stalls::new(1);
	let (stop, receiver) = watch::channel(true);
	job.clone().drive(receiver).await.unwrap();
	stop.send_replace(false);
	let result = OutsideTx::test_root(async |outside| {
		outside
			.exclusive_disposing("lost session", async || ((), false))
			.await;
		run(
			outside,
			Passes::new("stalls", Duration::from_secs(1)),
			job,
			NonZeroUsize::MIN,
			stop.subscribe(),
		)
		.await
	})
	.await;
	assert!(matches!(result, Err(Error::TemporaryDatabase(_))));
	assert!(events.is_empty());
}
