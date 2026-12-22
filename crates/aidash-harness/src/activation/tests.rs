use super::*;
use aidash_application::{Error, OutsideTx};
use aidash_domain::{
	ReadyState, Run, RunControl, RunState, StateVersion,
	activation::{Envelope, Obligation, QuarantineReason},
	context::Context,
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::{Mutex, atomic::AtomicUsize};
use tokio::{sync::Notify, task::JoinSet};
use uuid::Uuid;

struct State {
	run: Mutex<Option<Run>>,
	recoveries: AtomicUsize,
	visibility: AtomicUsize,
	pulls: AtomicUsize,
	peak_pulls: AtomicUsize,
	entered: Notify,
	release: Notify,
	connecting: Notify,
	recover_delay: Duration,
	first_scan: Option<Arc<tokio::sync::Barrier>>,
}
#[derive(Clone)]
struct Repository(Arc<State>);
#[fixture]
fn repository() -> Repository {
	let now = "2026-10-04T00:00:00Z".parse().unwrap();
	Repository(Arc::new(State {
		run: Mutex::new(Some(Run {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			home_node: "aidash://home".into(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			state_version: StateVersion::default(),
			state: RunState::Ready(ReadyState {}),
			recovery: Default::default(),
			control: RunControl::Active,
			context: Context::default(),
			step: 0,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: now,
		})),
		recoveries: AtomicUsize::new(0),
		visibility: AtomicUsize::new(0),
		pulls: AtomicUsize::new(0),
		peak_pulls: AtomicUsize::new(0),
		entered: Notify::new(),
		release: Notify::new(),
		connecting: Notify::new(),
		first_scan: None,
		recover_delay: Duration::ZERO,
	}))
}
struct Visibility(Arc<State>);
impl Drop for Visibility {
	fn drop(&mut self) {
		self.0.visibility.fetch_sub(1, Ordering::AcqRel);
	}
}
#[async_trait]
impl VisibilityScope for Visibility {
	async fn advance(self: Box<Self>, _: &mut OutsideTx, _: Run, _: Uuid) -> Result<()> {
		self.0.entered.notify_one();
		self.0.release.notified().await;
		Ok(())
	}
}
fn unexpected() -> Error {
	Error::Invalid("unexpected activation test operation".into())
}
#[async_trait]
impl ActivationRepository for Repository {
	fn publication_pool_size(&self) -> usize {
		16
	}
	fn node_id(&self) -> &str {
		"aidash://home"
	}
	fn lease_seconds(&self) -> i32 {
		30
	}
	async fn visibility(&self) -> Result<Box<dyn VisibilityScope>> {
		self.0.visibility.fetch_add(1, Ordering::AcqRel);
		Ok(Box::new(Visibility(self.0.clone())))
	}
	async fn claim_envelope(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &aidash_domain::activation::Envelope,
	) -> Result<aidash_application::activation::Handoff> {
		Err(unexpected())
	}
	async fn recover(
		&self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<(Run, Uuid)>> {
		// A recovery claim must not overlap a fetch from the same finite slot.
		assert_eq!(self.0.pulls.load(Ordering::Acquire), 0);
		if self.0.recoveries.fetch_add(1, Ordering::AcqRel) == 0
			&& let Some(barrier) = &self.0.first_scan
		{
			barrier.wait().await;
			barrier.wait().await;
			return Ok(None);
		}
		if !self.0.recover_delay.is_zero() {
			tokio::time::sleep(self.0.recover_delay).await;
		}
		Ok(self
			.0
			.run
			.lock()
			.unwrap()
			.take()
			.map(|run| (run, Uuid::new_v4())))
	}
	async fn reconcile(&self, _: &mut aidash_application::OutsideTx) -> Result<u64> {
		Ok(0)
	}
	async fn publish_batch(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
		_: Option<StreamPosition>,
	) -> Result<Vec<Obligation>> {
		Err(unexpected())
	}
	async fn published(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &Obligation,
		_: Uuid,
		_: u64,
		_: Option<chrono::DateTime<chrono::Utc>>,
	) -> Result<()> {
		Err(unexpected())
	}
	async fn quarantine(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &[u8],
		_: QuarantineReason,
		_: Option<u64>,
	) -> Result<()> {
		Err(unexpected())
	}
	async fn observe(&self, _: &mut aidash_application::OutsideTx) -> Result<()> {
		Ok(())
	}
}
struct Connector(Arc<State>);
#[async_trait]
impl ActivationConnector for Connector {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>> {
		self.0.connecting.notify_one();
		std::future::pending().await
	}
}
fn driver(repository: &Repository) -> Arc<Runtime> {
	Runtime::new(
		Arc::new(repository.clone()),
		Arc::new(Connector(repository.0.clone())),
		Settings {
			recovery: Duration::from_millis(200),
			fallback: Duration::from_millis(100),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
		},
		true,
	)
}

#[rstest]
#[tokio::test]
async fn a_blocked_connector_cannot_hold_worker_slots_or_prevent_drain(repository: Repository) {
	// Arrange: connection establishment never completes; recovery has one durable step.
	let runtime = driver(&repository);
	let drains = Arc::new(aidash_application::task_group::RunDrains::new());
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn({
		let runtime = runtime.clone();
		let stopping = stopping.clone();
		let slot = drains.service_slot("activation");
		async move {
			OutsideTx::with_owner(OutsideTx::with_root(
				|_| {},
				async move |outside| {
					aidash_application::task_group::run_under_drain_slot(
						outside,
						&slot,
						move |child| Box::pin(runtime.run(child, stopping)),
					)
					.await
					.unwrap_or(Ok(()))
				},
			))
			.await
		}
	});
	tasks.spawn({
		let repository = Arc::new(repository.clone());
		let slot = drains.worker_slot_for(0);
		async move {
			OutsideTx::with_owner(OutsideTx::with_root(
				|_| {},
				async move |outside| {
					aidash_application::task_group::run_under_drain_slot(
						outside,
						&slot,
						move |child| Box::pin(runtime.worker(child, repository, stopping)),
					)
					.await
					.unwrap_or(Ok(()))
				},
			))
			.await
		}
	});
	// Act: shutdown arrives during the owned step, which must finish first.
	tokio::time::timeout(Duration::from_secs(1), repository.0.connecting.notified())
		.await
		.unwrap();
	tokio::time::timeout(Duration::from_secs(1), repository.0.entered.notified())
		.await
		.unwrap();
	stop.send_replace(true);
	tokio::task::yield_now().await;
	// Assert: visibility remains owned while the step drains.
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 1);
	assert_eq!(repository.0.recoveries.load(Ordering::Acquire), 1);
	repository.0.release.notify_one();
	tokio::time::timeout(Duration::from_secs(1), async {
		while let Some(result) = tasks.join_next().await {
			result.unwrap().unwrap();
		}
	})
	.await
	.unwrap();
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
	assert_eq!(repository.0.recoveries.load(Ordering::Acquire), 1);
}

struct Pull(Arc<State>);
impl Drop for Pull {
	fn drop(&mut self) {
		self.0.pulls.fetch_sub(1, Ordering::AcqRel);
	}
}
struct Transport(Arc<State>);
#[async_trait]
impl ActivationTransport for Transport {
	fn disconnected(&self) -> bool {
		false
	}
	fn connected(&self) -> bool {
		true
	}
	async fn publish(&self, _: &Envelope, _: i64) -> Result<Publish> {
		Err(unexpected())
	}
	async fn status(&self) -> Result<StreamStatus> {
		Err(unexpected())
	}
	async fn fetch(&self) -> Result<Option<Box<dyn ActivationDelivery>>> {
		let active = self.0.pulls.fetch_add(1, Ordering::AcqRel) + 1;
		self.0.peak_pulls.fetch_max(active, Ordering::AcqRel);
		let _pull = Pull(self.0.clone());
		std::future::pending().await
	}
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn finite_pulls_expire_before_the_same_slot_returns_to_recovery(repository: Repository) {
	// Arrange: a broker never supplies a message and no Run is ready.
	*repository.0.run.lock().unwrap() = None;
	let runtime = driver(&repository);
	runtime
		.broker
		.send_replace(Some(Arc::new(Transport(repository.0.clone()))));
	let (stop, stopping) = watch::channel(false);
	let drains = aidash_application::task_group::RunDrains::new();
	let slot = drains.worker_slot_for(0);
	let mut tasks = JoinSet::new();
	tasks.spawn({
		let repository = Arc::new(repository.clone());
		async move {
			OutsideTx::with_owner(OutsideTx::with_root(
				|_| {},
				async move |outside| {
					aidash_application::task_group::run_under_drain_slot(
						outside,
						&slot,
						move |child| Box::pin(runtime.worker(child, repository, stopping)),
					)
					.await
					.unwrap_or(Ok(()))
				},
			))
			.await
		}
	});
	// Act: cross the recovery deadline twice without speculative prefetch.
	for _ in 0..12 {
		tokio::task::yield_now().await;
		tokio::time::advance(Duration::from_millis(50)).await;
	}
	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}
	// Assert: cancellation releases each pull before any following recovery claim.
	assert!(repository.0.recoveries.load(Ordering::Acquire) >= 2);
	assert_eq!(repository.0.peak_pulls.load(Ordering::Acquire), 1);
	assert_eq!(repository.0.pulls.load(Ordering::Acquire), 0);
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
}

/// The instants at which a worker meets the lock, every `every` for `total`.
fn contended_every(start: Instant, every: Duration, total: Duration) -> Vec<Instant> {
	let mut at = vec![];
	let mut elapsed = Duration::ZERO;
	while elapsed <= total {
		at.push(start + elapsed);
		elapsed += every;
	}
	at
}

#[test]
fn contention_that_keeps_returning_warns_after_one_minute() {
	// Arrange: a deferred delivery returns after 250 ms and the worker sleeps
	// 100 ms, so a contended pass comes about every 350 ms with idle passes
	// (which record nothing) between them.
	let start = Instant::now();
	let mut contention = Contention::default();

	// Act
	let warned = contended_every(start, Duration::from_millis(350), Duration::from_secs(90))
		.into_iter()
		.filter(|at| contention.contended(*at))
		.map(|at| at - start)
		.collect::<Vec<_>>();

	// Assert
	assert_eq!(warned.len(), 1, "{warned:?}");
	assert!(
		(Duration::from_secs(60)..Duration::from_secs(61)).contains(&warned[0]),
		"{warned:?}"
	);
}

#[test]
fn two_isolated_contentions_do_not_add_up_to_a_long_one() {
	// Arrange
	let start = Instant::now();
	let mut contention = Contention::default();

	// Act: one contention, then silence, then another 30 seconds later.
	let first = contention.contended(start);
	let second = contention.contended(start + Duration::from_secs(30));
	let still_second =
		contention.contended(start + Duration::from_secs(30) + Duration::from_millis(350));

	// Assert
	assert!(!first && !second && !still_second);
}

#[test]
fn a_new_contention_after_a_silence_warns_again() {
	// Arrange: the first contention warns.
	let start = Instant::now();
	let mut contention = Contention::default();
	let first = contended_every(start, Duration::from_secs(1), Duration::from_secs(61));
	assert_eq!(
		first
			.into_iter()
			.filter(|at| contention.contended(*at))
			.count(),
		1
	);

	// Act: a second one begins after a silence.
	let later = start + Duration::from_secs(120);
	let second = contended_every(later, Duration::from_secs(1), Duration::from_secs(61))
		.into_iter()
		.filter(|at| contention.contended(*at))
		.count();

	// Assert
	assert_eq!(second, 1);
}

#[test]
fn a_delivery_that_went_through_ends_the_contention() {
	// Arrange: 40 seconds of contention.
	let start = Instant::now();
	let mut contention = Contention::default();
	for at in contended_every(start, Duration::from_secs(1), Duration::from_secs(40)) {
		assert!(!contention.contended(at));
	}

	// Act: a claim succeeds, then the lock is contended again for 40 seconds.
	contention.clear();
	let resumed = start + Duration::from_secs(41);
	let warned = contended_every(resumed, Duration::from_secs(1), Duration::from_secs(40))
		.into_iter()
		.filter(|at| contention.contended(*at))
		.count();

	// Assert: neither stretch alone reached one minute.
	assert_eq!(warned, 0);
}

#[rstest]
fn a_delayed_pull_failure_cannot_retire_a_replacement(repository: Repository) {
	let runtime = driver(&repository);
	let transport =
		|| -> Arc<dyn ActivationTransport> { Arc::new(Transport(repository.0.clone())) };
	let first = transport();
	let replacement = transport();
	runtime.install(first.clone());
	assert!(runtime.first_failure(&first));
	assert!(!runtime.first_failure(&first));
	runtime.install(replacement.clone());
	assert!(!runtime.first_failure(&first));
	assert!(!runtime.failed.load(Ordering::Acquire));
	assert!(runtime.first_failure(&replacement));
}

/// One worker slot with a transaction capability of its own.
fn worker_slot(
	runtime: &Arc<Runtime>,
	repository: &Repository,
	stopping: watch::Receiver<bool>,
) -> impl Future<Output = Result<()>> + Send + 'static {
	let runtime = runtime.clone();
	let repository = Arc::new(repository.clone());
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| runtime.worker(outside, repository, stopping).await,
	))
}

async fn recover_once(runtime: &Runtime) -> Result<Option<(Run, Uuid)>> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| runtime.repository.recover(outside).await,
	))
	.await
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn idle_worker_slots_share_one_recovery_scan_per_cadence(repository: Repository) {
	// Arrange: no due Run and no broker (fallback cadence = 1s) with 4 worker slots.
	*repository.0.run.lock().unwrap() = None;
	let runtime = Runtime::new(
		Arc::new(repository.clone()),
		Arc::new(Connector(repository.0.clone())),
		Settings {
			recovery: Duration::from_secs(5),
			fallback: Duration::from_secs(1),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	for _ in 0..4 {
		tasks.spawn(worker_slot(&runtime, &repository, stopping.clone()));
	}

	// Act: let all 4 slots run for 900ms (within one fallback cadence).
	for _ in 0..9 {
		tokio::task::yield_now().await;
		tokio::time::advance(Duration::from_millis(100)).await;
	}
	let first_window = repository.0.recoveries.load(Ordering::Acquire);

	// Act: cross the next 1s fallback boundary.
	for _ in 0..3 {
		tokio::task::yield_now().await;
		tokio::time::advance(Duration::from_millis(100)).await;
	}
	let second_window = repository.0.recoveries.load(Ordering::Acquire);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}

	// Assert: all 4 slots together issue one empty recovery scan per cadence, not 4.
	assert_eq!(first_window, 1, "4 idle slots must share the startup scan");
	assert_eq!(
		second_window, 2,
		"4 idle slots must share the next fallback scan"
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn slow_idle_scan_waits_a_full_cadence_after_completion() {
	// Arrange: an empty scan that lasts as long as the fallback cadence (1s).
	let mut state = State {
		run: Mutex::new(None),
		recoveries: AtomicUsize::new(0),
		visibility: AtomicUsize::new(0),
		pulls: AtomicUsize::new(0),
		peak_pulls: AtomicUsize::new(0),
		entered: Notify::new(),
		release: Notify::new(),
		connecting: Notify::new(),
		first_scan: None,
		recover_delay: Duration::from_secs(1),
	};
	let _ = &mut state;
	let repository = Repository(Arc::new(state));
	let runtime = Runtime::new(
		Arc::new(repository.clone()),
		Arc::new(Connector(repository.0.clone())),
		Settings {
			recovery: Duration::from_secs(5),
			fallback: Duration::from_secs(1),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(&runtime, &repository, stopping));

	// Act: let the first 1s scan finish, then advance 500ms (< cadence).
	for _ in 0..15 {
		tokio::task::yield_now().await;
		tokio::time::advance(Duration::from_millis(100)).await;
	}
	let after_completion = repository.0.recoveries.load(Ordering::Acquire);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}

	// Assert: the next scan waits a full cadence after the slow scan finishes.
	assert_eq!(after_completion, 1);
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn refused_slots_preserve_owner(mut repository: Repository, #[case] cancel: bool) {
	let barrier = Arc::new(tokio::sync::Barrier::new(2));
	Arc::get_mut(&mut repository.0).unwrap().first_scan = Some(barrier.clone());
	let runtime = driver(&repository);
	let owner = tokio::spawn({
		let runtime = runtime.clone();

		async move {
			let guard = runtime.try_start_recovery(Duration::ZERO).unwrap();
			assert!(recover_once(&runtime).await.unwrap().is_none());
			guard.finish_idle();
		}
	});
	barrier.wait().await;
	for _ in 0..2 {
		let slot = runtime.clone();
		assert!(
			tokio::spawn(async move { slot.try_start_recovery(Duration::ZERO).is_none() })
				.await
				.unwrap()
		);
	}
	assert_eq!(repository.0.recoveries.load(Ordering::Acquire), 1);
	assert!(runtime.recovery_window(Duration::ZERO).1);
	if cancel {
		owner.abort();
		assert!(owner.await.unwrap_err().is_cancelled());
	} else {
		barrier.wait().await;
		owner.await.unwrap();
	}
	let guard = runtime.try_start_recovery(Duration::ZERO).unwrap();
	assert!(recover_once(&runtime).await.unwrap().is_some());
	guard.finish_claimed();
}
