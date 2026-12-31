use super::*;
use aidash_application::Error;
use aidash_domain::scaling::ActionableUnits;
use std::sync::{
	Mutex,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::{
	sync::Semaphore,
	task::JoinSet,
	time::{Instant, sleep, timeout},
};
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(500);
const SLOTS: usize = 64;

/// The database that all Slots of one process look at.
struct Pool {
	work: Mutex<Vec<(WorkspaceId, ActionableUnits)>>,
	looks: AtomicUsize,
	tries: Mutex<Vec<WorkspaceId>>,
	/// Each try needs a permit, as it needs the lock of the Tenant.
	lock: Semaphore,
	/// A Run that was taken stays at work until it gets a permit.
	done: Semaphore,
	at_work: AtomicUsize,
	is_down: AtomicBool,
}

impl Pool {
	fn new(work: Vec<(WorkspaceId, ActionableUnits)>, locks: usize) -> Arc<Self> {
		Arc::new(Self {
			work: Mutex::new(work),
			looks: AtomicUsize::new(0),
			tries: Mutex::default(),
			lock: Semaphore::new(locks),
			done: Semaphore::new(0),
			at_work: AtomicUsize::new(0),
			is_down: AtomicBool::new(false),
		})
	}

	fn looks(&self) -> usize {
		self.looks.load(Ordering::SeqCst)
	}

	fn tries(&self) -> usize {
		self.tries.lock().unwrap().len()
	}

	fn at_work(&self) -> usize {
		self.at_work.load(Ordering::SeqCst)
	}

	fn start(self: &Arc<Self>, slots: usize) -> (watch::Sender<bool>, JoinSet<Result<()>>) {
		let (stop, _) = watch::channel(false);
		let feed = Feed::new(POLL, slots);
		let mut started = JoinSet::new();
		for _ in 0..slots {
			let (feed, job, stopping) = (feed.clone(), self.clone(), stop.subscribe());
			started.spawn(OutsideTx::test_root(async move |outside| {
				run(outside, feed, job, stopping).await
			}));
		}
		(stop, started)
	}

	async fn drain(&self, stop: watch::Sender<bool>, mut started: JoinSet<Result<()>>) {
		stop.send_replace(true);
		self.lock.add_permits(10_000);
		self.done.add_permits(10_000);
		while let Some(ended) = started.join_next().await {
			ended.unwrap().unwrap();
		}
	}
}

#[async_trait]
impl Slots for Pool {
	async fn acquirable(&self, _: &mut OutsideTx) -> Result<Vec<(WorkspaceId, u64)>> {
		self.looks.fetch_add(1, Ordering::SeqCst);
		sleep(Duration::from_millis(5)).await;
		if self.is_down.load(Ordering::SeqCst) {
			return Err(Error::Unavailable("no database".into()));
		}
		let work = self.work.lock().unwrap();
		Ok(work
			.iter()
			.map(|(ws, units)| (*ws, units.acquirable_runs()))
			.filter(|(_, count)| *count > 0)
			.collect())
	}

	async fn serve(&self, _: &mut OutsideTx, turn: Turn) -> Result<()> {
		let ws = turn.workspace();
		self.tries.lock().unwrap().push(ws);
		self.lock.acquire().await.unwrap().forget();
		let is_taken = {
			let mut work = self.work.lock().unwrap();
			let units = &mut work.iter_mut().find(|(id, _)| *id == ws).unwrap().1;
			let is_taken = units.ready_runs > 0;
			units.ready_runs -= u64::from(is_taken);
			units.active_runs += u64::from(is_taken);
			is_taken
		};
		drop(turn);
		if is_taken {
			self.at_work.fetch_add(1, Ordering::SeqCst);
			self.done.acquire().await.unwrap().forget();
		}
		Ok(())
	}
}

fn units(ready_runs: u64, active_runs: u64) -> ActionableUnits {
	ActionableUnits {
		ready_runs,
		active_runs,
		..ActionableUnits::NONE
	}
}

fn some_workspace() -> WorkspaceId {
	Uuid::new_v4().into()
}

/// Regression (#2099): 108 idle Slots locked the Tenant twice a second each, because 20 Runs were
/// at work.
#[tokio::test(start_paused = true)]
async fn runs_at_work_give_idle_slots_nothing_to_do() {
	let pool = Pool::new(vec![(some_workspace(), units(0, 20))], 10_000);
	let (stop, started) = pool.start(SLOTS);
	sleep(Duration::from_secs(10)).await;
	assert_eq!(pool.tries(), 0, "nobody may lock the Tenant");
	assert!((19..=20).contains(&pool.looks()), "{} scans", pool.looks());
	pool.drain(stop, started).await;
}

#[tokio::test(start_paused = true)]
async fn one_ready_run_brings_one_of_64_idle_slots() {
	let pool = Pool::new(vec![(some_workspace(), units(1, 20))], 10_000);
	let (stop, started) = pool.start(SLOTS);
	sleep(Duration::from_secs(5)).await;
	assert_eq!((pool.tries(), pool.at_work()), (1, 1));
	pool.drain(stop, started).await;
}

/// While the lock of the Tenant is held, every scan still counts the Run that a Slot is after.
#[tokio::test(start_paused = true)]
async fn a_slot_that_waits_for_the_tenant_is_not_joined_by_others() {
	let pool = Pool::new(vec![(some_workspace(), units(2, 0))], 0);
	let (stop, started) = pool.start(SLOTS);
	sleep(Duration::from_secs(25)).await;
	assert_eq!((pool.tries(), pool.at_work()), (2, 0));
	pool.lock.add_permits(2);
	sleep(Duration::from_secs(5)).await;
	assert_eq!((pool.tries(), pool.at_work()), (2, 2));
	pool.drain(stop, started).await;
}

#[tokio::test(start_paused = true)]
async fn enough_work_fills_all_slots_by_one_scan() {
	let pool = Pool::new(vec![(some_workspace(), units(1_000, 0))], 10_000);
	let (stop, started) = pool.start(SLOTS);
	sleep(Duration::from_millis(50)).await;
	assert_eq!((pool.looks(), pool.at_work()), (1, SLOTS));
	// Whoever is done goes on with what is left.
	pool.done.add_permits(10);
	sleep(POLL + Duration::from_millis(50)).await;
	assert_eq!((pool.tries(), pool.at_work()), (SLOTS + 10, SLOTS + 10));
	pool.drain(stop, started).await;
}

/// A Workspace where nothing can be taken after all, or with a thousand Runs, is not all there is.
#[tokio::test(start_paused = true)]
async fn a_single_slot_gets_to_every_workspace() {
	let [stuck, busy, small] = std::array::from_fn(|_| some_workspace());
	let never = ActionableUnits {
		released_waits: 5,
		..ActionableUnits::NONE
	};
	let work = vec![
		(stuck, never),
		(busy, units(1_000, 0)),
		(small, units(1, 0)),
	];
	let pool = Pool::new(work, 10_000);
	pool.done.add_permits(10_000);
	let (stop, started) = pool.start(1);
	timeout(Duration::from_secs(5), async {
		loop {
			let is_served = [stuck, busy, small].map(|ws| pool.tries.lock().unwrap().contains(&ws));
			if is_served == [true; 3] {
				break;
			}
			sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap();
	pool.drain(stop, started).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_scan_is_not_repeated_by_every_slot_and_recovers() {
	let pool = Pool::new(vec![(some_workspace(), units(3, 0))], 10_000);
	pool.is_down.store(true, Ordering::SeqCst);
	let (stop, started) = pool.start(SLOTS);
	sleep(Duration::from_secs(5)).await;
	assert!(pool.looks() <= 10, "{} scans", pool.looks());
	assert_eq!(pool.tries(), 0);
	pool.is_down.store(false, Ordering::SeqCst);
	sleep(Duration::from_secs(1)).await;
	assert_eq!(pool.at_work(), 3);
	pool.drain(stop, started).await;
}

#[tokio::test(start_paused = true)]
async fn draining_ends_idle_slots_at_once_and_waits_for_the_runs_at_work() {
	let pool = Pool::new(vec![(some_workspace(), units(1, 0))], 10_000);
	let (stop, mut started) = pool.start(SLOTS);
	sleep(Duration::from_secs(1)).await;
	let (looks, start) = (pool.looks(), Instant::now());
	stop.send_replace(true);
	for _ in 1..SLOTS {
		started.join_next().await.unwrap().unwrap().unwrap();
	}
	assert_eq!(start.elapsed(), Duration::ZERO);
	assert_eq!(pool.looks(), looks, "no scan begins after that");
	assert!(started.try_join_next().is_none());
	pool.done.add_permits(1);
	started.join_next().await.unwrap().unwrap().unwrap();
}
