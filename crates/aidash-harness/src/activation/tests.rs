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
	positions: Mutex<Vec<Option<StreamPosition>>>,
	run: Mutex<Option<Run>>,
	recoveries: AtomicUsize,
	visibility: AtomicUsize,
	pulls: AtomicUsize,
	peak_pulls: AtomicUsize,
	fetch_error: Notify,
	disconnected: AtomicBool,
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
		positions: Mutex::default(),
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
		fetch_error: Notify::new(),
		disconnected: AtomicBool::new(false),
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
	async fn visibility(
		&self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<dyn VisibilityScope>> {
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
	async fn reconcile(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: RecoveryCursor,
	) -> Result<ReconcilePage> {
		Ok(ReconcilePage {
			inserted: 0,
			next: None,
		})
	}
	async fn publish_batch(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: Uuid,
		position: Option<StreamPosition>,
	) -> Result<Vec<Obligation>> {
		self.0.positions.lock().unwrap().push(position);
		Ok(Vec::new())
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
			test_fixed_recovery: false,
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
	tasks.spawn(worker_slot(runtime, Arc::new(repository.clone()), stopping));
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
impl ActivationConnector for Transport {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>> {
		Ok(Arc::new(Transport(self.0.clone())))
	}
}
#[async_trait]
impl ActivationTransport for Transport {
	fn disconnected(&self) -> bool {
		self.0.disconnected.load(Ordering::Acquire)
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
		self.0.fetch_error.notified().await;
		Err(activation::unavailable())
	}
}

#[rstest]
#[case::fetch_error(false)]
#[case::disconnect(true)]
#[tokio::test(start_paused = true)]
async fn idle_pulls_keep_the_transport_ready_until_an_outage(
	repository: Repository,
	#[case] disconnect: bool,
) {
	*repository.0.run.lock().unwrap() = None;
	let mut runtime = driver(&repository);
	let driver = Arc::get_mut(&mut runtime).unwrap();
	driver.settings.recovery = Duration::from_secs(60);
	driver.connector = Arc::new(Transport(repository.0.clone()));
	let (stop, stopping) = watch::channel(false);
	let mut broker = runtime.broker.subscribe();
	#[derive(Default)]
	struct Logs(Mutex<Vec<u8>>);
	impl std::io::Write for &Logs {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	let logs = Arc::new(Logs::default());
	let subscriber = tracing_subscriber::fmt()
		.with_writer(logs.clone())
		.without_time()
		.finish();
	crate::test_tracing::install();
	let _guard = tracing::subscriber::set_default(subscriber);
	let supervisor = tokio::spawn(publisher_slot(runtime.clone(), stopping.clone()));
	broker.changed().await.unwrap();
	// The supervisor has seen delivery progress on this connection.
	runtime.progress.store(true, Ordering::Release);
	let worker = tokio::spawn(worker_slot(runtime, Arc::new(repository.clone()), stopping));
	tokio::time::sleep(Duration::from_millis(950)).await;
	let idle = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
	assert!(idle.contains("event_driven"), "{idle}");
	assert!(!idle.contains("activation broker unavailable"), "{idle}");
	assert!(!idle.contains("fallback"), "{idle}");
	assert_eq!(repository.0.recoveries.load(Ordering::Acquire), 1);
	assert_eq!(repository.0.pulls.load(Ordering::Acquire), 1);

	if disconnect {
		repository.0.disconnected.store(true, Ordering::Release);
	} else {
		repository.0.fetch_error.notify_one();
	}
	tokio::time::timeout(Duration::from_millis(500), broker.changed())
		.await
		.unwrap()
		.unwrap();
	assert!(broker.borrow().is_none());
	assert!(String::from_utf8_lossy(&logs.0.lock().unwrap()).contains("fallback"));
	stop.send_replace(true);
	worker.await.unwrap().unwrap();
	supervisor.await.unwrap();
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
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(runtime, Arc::new(repository.clone()), stopping));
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
#[tokio::test]
async fn a_delayed_pull_failure_cannot_retire_a_replacement(repository: Repository) {
	let runtime = driver(&repository);
	let transport = |first| -> Arc<dyn ActivationTransport> {
		Arc::new(RotatingTransport {
			first,
			read: AtomicBool::new(false),
			fail_status: false,
		})
	};
	let first = transport(true);
	let replacement = transport(false);
	runtime.install(first.clone());
	assert!(runtime.first_failure(&first));
	assert!(!runtime.first_failure(&first));
	runtime.install(replacement.clone());
	assert!(!runtime.first_failure(&first));
	assert!(!runtime.failed.load(Ordering::Acquire));
	let current = runtime.broker.borrow().clone().unwrap();
	assert_eq!(current.status().await.unwrap().position.first_sequence, 1);
	assert!(runtime.first_failure(&replacement));
}

/// One worker slot on its own root, as the server runs it.
fn worker_slot(
	runtime: Arc<Runtime>,
	repository: Arc<dyn ActivationRepository>,
	stopping: watch::Receiver<bool>,
) -> impl Future<Output = Result<()>> + Send + 'static {
	let slot = aidash_application::task_group::RunDrains::new().worker_slot_for(0);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			aidash_application::task_group::run_under_drain_slot(outside, &slot, move |child| {
				Box::pin(runtime.worker(child, repository, stopping))
			})
			.await
			.unwrap_or(Ok(()))
		},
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
			test_fixed_recovery: false,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	for _ in 0..4 {
		tasks.spawn(worker_slot(
			runtime.clone(),
			Arc::new(repository.clone()),
			stopping.clone(),
		));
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
async fn slow_idle_scan_waits_a_full_cadence_after_completion(mut repository: Repository) {
	// Arrange: an empty scan that lasts as long as the fallback cadence (1s).
	let state = Arc::get_mut(&mut repository.0).unwrap();
	*state.run.get_mut().unwrap() = None;
	state.recover_delay = Duration::from_secs(1);
	let runtime = Runtime::new(
		Arc::new(repository.clone()),
		Arc::new(Connector(repository.0.clone())),
		Settings {
			recovery: Duration::from_secs(5),
			fallback: Duration::from_secs(1),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(
		runtime.clone(),
		Arc::new(repository.clone()),
		stopping,
	));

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
			let guard = runtime.try_start_recovery().unwrap();
			assert!(recover_once(&runtime).await.unwrap().is_none());
			guard.finish_idle(Duration::ZERO);
		}
	});
	barrier.wait().await;
	for _ in 0..2 {
		let slot = runtime.clone();
		assert!(
			tokio::spawn(async move { slot.try_start_recovery().is_none() })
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
	let guard = runtime.try_start_recovery().unwrap();
	assert!(recover_once(&runtime).await.unwrap().is_some());
	guard.finish_claimed();
}
struct WakeState {
	run: Run,
	obligation: Obligation,
	next_outcome: Mutex<Option<RecoveryOutcome>>,
	recoveries: AtomicUsize,
	audits: AtomicUsize,
	audit_claim: Mutex<Option<Run>>,
	/// Pages the running audit walk still has after the next one.
	audit_pages: AtomicUsize,
	/// Recovery finds a due Run on every scan.
	backlog: AtomicBool,
	advances: AtomicUsize,
	admit_held: AtomicUsize,
	peak_admit_while_idle: AtomicUsize,
	scan_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
	pending_delivery: Mutex<Option<Vec<u8>>>,
	acked: AtomicUsize,
}

impl WakeState {
	fn new() -> Arc<Self> {
		let now = "2026-10-04T00:00:00Z".parse().unwrap();
		let run = Run {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::from_u128(1),
			task_id: Uuid::from_u128(2),
			thread_id: Uuid::from_u128(3),
			home_node: "aidash://home".into(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			state_version: StateVersion::default(),
			state: RunState::Ready(ReadyState {}),
			recovery: Default::default(),
			control: RunControl::Active,
			context: Context::default(),
			step: 0,
			revision: 7,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: now,
		};
		let obligation = Obligation {
			id: Uuid::from_u128(4),
			generation: 8,
			run_id: run.id,
			run_revision: run.revision,
			state: "pending".into(),
			publication_epoch: 1,
			reason: "handoff".into(),
		};
		Arc::new(Self {
			run,
			obligation,
			next_outcome: Mutex::new(None),
			recoveries: AtomicUsize::new(0),
			audits: AtomicUsize::new(0),
			audit_claim: Mutex::new(None),
			audit_pages: AtomicUsize::new(0),
			backlog: AtomicBool::new(false),
			advances: AtomicUsize::new(0),
			admit_held: AtomicUsize::new(0),
			peak_admit_while_idle: AtomicUsize::new(0),
			scan_barrier: Mutex::new(None),
			pending_delivery: Mutex::new(None),
			acked: AtomicUsize::new(0),
		})
	}
	fn raw_run(&self) -> aidash_domain::run_state::RawRun {
		aidash_domain::run_state::RawRun {
			metadata: aidash_domain::RunMetadata {
				node: self.run.node.clone(),
				id: self.run.id,
				task_id: self.run.task_id,
				thread_id: self.run.thread_id,
				home_node: self.run.home_node.clone(),
				agent_id: self.run.agent_id.clone(),
				agent_version: self.run.agent_version.clone(),
				phase: self.run.phase(),
				control: self.run.control,
				step: self.run.step,
				revision: self.run.revision,
				observed_input_seq: self.run.observed_input_seq,
				ledger_worker_ready: self.run.ledger_worker_ready,
				control_revision: self.run.control_revision,
				control_source: self.run.control_source,
				causes: self.run.causes.clone(),
				lease_owner: self.run.lease_owner,
				updated_at: self.run.updated_at,
			},
			context: serde_json::to_value(&self.run.context).unwrap(),
			pending: self.run.stored_pending().unwrap(),
		}
	}
}

struct WakePermit(Arc<WakeState>);
impl Drop for WakePermit {
	fn drop(&mut self) {
		self.0.admit_held.fetch_sub(1, Ordering::AcqRel);
	}
}

struct WakeVisibility(Arc<WakeState>);
#[async_trait]
impl VisibilityScope for WakeVisibility {
	async fn advance(self: Box<Self>, _: &mut OutsideTx, _: Run, _: Uuid) -> Result<()> {
		self.0.advances.fetch_add(1, Ordering::AcqRel);
		Ok(())
	}
}

struct WakeClaimScope(Arc<WakeState>);
#[async_trait]
impl SchedulingScope for WakeClaimScope {
	async fn now(&mut self) -> Result<chrono::DateTime<chrono::Utc>> {
		Ok(self.0.run.updated_at)
	}
	async fn lease_until(&mut self, _: Uuid) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
		Ok(None)
	}
	async fn candidates(
		&mut self,
		_: Option<Uuid>,
		_: RecoveryCursor,
	) -> Result<Vec<aidash_domain::run_state::RawRun>> {
		Ok(vec![self.0.raw_run()])
	}
	async fn lock_candidate(
		&mut self,
		_: &aidash_domain::run_state::RawRun,
	) -> Result<Option<aidash_domain::run_state::RawRun>> {
		Ok(Some(self.0.raw_run()))
	}
	async fn completion_review_decided(&mut self, _: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn human_answered(&mut self, _: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn input_after(
		&mut self,
		_: Uuid,
		_: i64,
		_: aidash_domain::run_input::InputWakeFilter,
	) -> Result<bool> {
		Ok(false)
	}
	async fn operation_finished(&mut self, _: Uuid, _: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn profile_hold_resolved(&mut self, _: Uuid, _: Uuid, _: u64) -> Result<bool> {
		Ok(false)
	}
	async fn external_agent_allowance_released(
		&mut self,
		_: Uuid,
		_: Uuid,
	) -> Result<Option<bool>> {
		Ok(None)
	}
	async fn next_wait_event(
		&mut self,
		_: Uuid,
		_: i64,
		_: &aidash_domain::WaitFilter,
	) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
		Ok(None)
	}
	async fn approval(&mut self, _: Uuid) -> Result<Option<Approval>> {
		Ok(None)
	}
	async fn dependencies_ready(&mut self, _: Uuid) -> Result<bool> {
		Ok(false)
	}
	async fn lease(&mut self, run: &Run, token: Uuid, _: i32, _: &str) -> Result<Option<Run>> {
		let mut claimed = run.clone();
		claimed.lease_owner = Some(token);
		claimed.revision += 1;
		Ok(Some(claimed))
	}
	async fn repair_lease(
		&mut self,
		run: &aidash_domain::RunMetadata,
		_: Uuid,
		_: i32,
	) -> Result<Option<aidash_domain::RunMetadata>> {
		Ok(Some(run.clone()))
	}
	async fn invalid_state(
		&mut self,
		_: &aidash_domain::RunMetadata,
		_: Uuid,
		_: &RunState,
		_: &str,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
	async fn crash_loop(
		&mut self,
		_: &aidash_domain::RunMetadata,
		_: Uuid,
		_: &RunState,
		_: &str,
		_: &str,
		_: u32,
	) -> Result<()> {
		Ok(())
	}
	async fn cancel_unloadable(
		&mut self,
		_: &aidash_domain::RunMetadata,
		_: Uuid,
		_: &RunState,
	) -> Result<()> {
		Ok(())
	}
}
#[async_trait]
impl ClaimScope for WakeClaimScope {
	async fn lock_run(&mut self, _: Uuid) -> Result<Option<aidash_domain::run_state::RawRun>> {
		Ok(Some(self.0.raw_run()))
	}
	async fn read_run(&mut self, _: Uuid) -> Result<aidash_domain::run_state::RawRun> {
		Ok(self.0.raw_run())
	}
	async fn lock_obligation(&mut self, _: Uuid) -> Result<Option<Obligation>> {
		Ok(Some(self.0.obligation.clone()))
	}
	async fn newer_transition(
		&mut self,
		_: &Obligation,
		_: &aidash_domain::run_state::RawRun,
	) -> Result<bool> {
		Ok(false)
	}
	async fn settle(&mut self, _: Uuid, _: &str) -> Result<()> {
		Ok(())
	}
	async fn record_claim(&mut self, _: Uuid, _: &Run, _: Uuid, _: i32) -> Result<()> {
		Ok(())
	}
	async fn defer(&mut self, _: Uuid, _: Option<chrono::DateTime<chrono::Utc>>) -> Result<()> {
		Ok(())
	}
}

#[derive(Clone)]
struct WakeRepo(Arc<WakeState>);
#[async_trait]
impl ActivationRepository for WakeRepo {
	async fn admit_step(&self) -> Result<StepPermit> {
		self.0.admit_held.fetch_add(1, Ordering::AcqRel);
		Ok(Box::new(WakePermit(self.0.clone())))
	}
	fn publication_pool_size(&self) -> usize {
		16
	}
	fn node_id(&self) -> &str {
		"aidash://home"
	}
	fn lease_seconds(&self) -> i32 {
		30
	}
	async fn visibility(
		&self,
		_outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<dyn VisibilityScope>> {
		Ok(Box::new(WakeVisibility(self.0.clone())))
	}
	async fn claim_envelope(
		&self,
		_: &mut OutsideTx,
		envelope: &Envelope,
	) -> Result<aidash_application::activation::Handoff> {
		aidash_application::activation::claim_with_scope(
			&mut WakeClaimScope(self.0.clone()),
			self.node_id(),
			self.lease_seconds(),
			envelope,
		)
		.await
	}
	async fn recover(&self, _: &mut OutsideTx) -> Result<Option<(Run, Uuid)>> {
		Ok(None)
	}
	async fn recover_outcome(&self, _: &mut OutsideTx) -> Result<RecoveryOutcome> {
		let call = self.0.recoveries.fetch_add(1, Ordering::AcqRel);
		if call == 0 {
			let barrier = self.0.scan_barrier.lock().unwrap().take();
			if let Some(barrier) = barrier {
				barrier.wait().await;
				barrier.wait().await;
			}
		}
		if let Some(outcome) = self.0.next_outcome.lock().unwrap().take() {
			return Ok(outcome);
		}
		if self.0.backlog.load(Ordering::Acquire) {
			tokio::time::sleep(Duration::from_millis(10)).await;
			return Ok(RecoveryOutcome::Claimed(
				Box::new(self.0.run.clone()),
				Uuid::new_v4(),
			));
		}
		Ok(RecoveryOutcome::Idle {
			now: chrono::Utc::now(),
			deadlines: WakeDeadlines::default(),
			unclaimable_due: false,
		})
	}
	async fn audit_waiting(&self, _: &mut OutsideTx) -> Result<AuditPass> {
		self.0.audits.fetch_add(1, Ordering::AcqRel);
		let more = self
			.0
			.audit_pages
			.fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
				left.checked_sub(1)
			})
			.is_ok();
		Ok(AuditPass {
			claimed: self
				.0
				.audit_claim
				.lock()
				.unwrap()
				.take()
				.map(|run| (run, Uuid::new_v4())),
			complete: !more,
		})
	}
	async fn reconcile(&self, _: &mut OutsideTx, _: RecoveryCursor) -> Result<ReconcilePage> {
		Ok(ReconcilePage {
			inserted: 0,
			next: None,
		})
	}
	async fn publish_batch(
		&self,
		_: &mut OutsideTx,
		_: Uuid,
		_: Option<StreamPosition>,
	) -> Result<Vec<Obligation>> {
		Err(unexpected())
	}
	async fn published(
		&self,
		_: &mut OutsideTx,
		_: &Obligation,
		_: Uuid,
		_: u64,
		_: Option<chrono::DateTime<chrono::Utc>>,
	) -> Result<()> {
		Err(unexpected())
	}
	async fn quarantine(
		&self,
		_: &mut OutsideTx,
		_: &[u8],
		_: QuarantineReason,
		_: Option<u64>,
	) -> Result<()> {
		Err(unexpected())
	}
	async fn observe(&self, _: &mut OutsideTx) -> Result<()> {
		Ok(())
	}
}

struct WakeConnector;
#[async_trait]
impl ActivationConnector for WakeConnector {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>> {
		std::future::pending().await
	}
}

struct WakeDelivery {
	state: Arc<WakeState>,
	payload: Vec<u8>,
}
#[async_trait]
impl ActivationDelivery for WakeDelivery {
	fn payload(&self) -> &[u8] {
		&self.payload
	}
	fn sequence(&self) -> Option<u64> {
		Some(1)
	}
	async fn acknowledge(&self) -> Result<()> {
		self.state.acked.fetch_add(1, Ordering::AcqRel);
		Ok(())
	}
	async fn defer(&self) -> Result<()> {
		Ok(())
	}
	async fn discard(&self) -> Result<()> {
		Ok(())
	}
}

struct WakeTransport(Arc<WakeState>);
#[async_trait]
impl ActivationTransport for WakeTransport {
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
		self.0
			.peak_admit_while_idle
			.fetch_max(self.0.admit_held.load(Ordering::Acquire), Ordering::AcqRel);
		Ok(self
			.0
			.pending_delivery
			.lock()
			.unwrap()
			.take()
			.map(|payload| {
				Box::new(WakeDelivery {
					state: self.0.clone(),
					payload,
				}) as Box<dyn ActivationDelivery>
			}))
	}
}

#[tokio::test(start_paused = true)]
async fn bounded_idle_sleep_respects_deadlines_caps_and_anti_spin_floor() {
	let state = WakeState::new();
	let now = chrono::Utc::now();
	// Event-driven mode with next_wake_at = now + 5s sleeps 5s (neither 60s nor 100ms).
	*state.next_outcome.lock().unwrap() = Some(RecoveryOutcome::Idle {
		now,
		deadlines: WakeDeadlines {
			next_wake_at: Some(now + chrono::Duration::seconds(5)),
			activation_due_at: None,
			lease_until: None,
		},
		unclaimable_due: false,
	});
	let repo = WakeRepo(state.clone());
	let runtime = Runtime::new(
		Arc::new(repo.clone()),
		Arc::new(WakeConnector),
		Settings {
			recovery: Duration::from_secs(60),
			fallback: Duration::from_secs(1),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	);
	runtime
		.broker
		.send_replace(Some(Arc::new(WakeTransport(state.clone()))));
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(
		runtime.clone(),
		Arc::new(repo.clone()),
		stopping,
	));

	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 1);

	tokio::time::advance(Duration::from_millis(4_900)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 1);

	// Past-due unclaimable row on the 5s scan enforces the 250ms anti-spin floor.
	*state.next_outcome.lock().unwrap() = Some(RecoveryOutcome::Idle {
		now,
		deadlines: WakeDeadlines {
			next_wake_at: Some(now - chrono::Duration::seconds(5)),
			activation_due_at: None,
			lease_until: None,
		},
		unclaimable_due: true,
	});
	tokio::time::advance(Duration::from_millis(100)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 2);

	tokio::time::advance(Duration::from_millis(200)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(
		state.recoveries.load(Ordering::Acquire),
		2,
		"past-due unclaimable row must wait the 250ms minimum retry floor"
	);

	tokio::time::advance(Duration::from_millis(50)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 3);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn notify_recovery_prevents_lost_wakeup_mid_scan_and_while_sleeping() {
	let state = WakeState::new();
	let barrier = Arc::new(tokio::sync::Barrier::new(2));
	*state.scan_barrier.lock().unwrap() = Some(barrier.clone());
	let repo = WakeRepo(state.clone());
	let runtime = Runtime::new(
		Arc::new(repo.clone()),
		Arc::new(WakeConnector),
		Settings {
			recovery: Duration::from_secs(60),
			fallback: Duration::from_secs(60),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(runtime.clone(), Arc::new(repo), stopping));

	// Notify arrives mid-scan before finish_idle(60s): wake_epoch prevents sleeping 60s.
	barrier.wait().await;
	runtime.notify_recovery();
	barrier.wait().await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(
		state.recoveries.load(Ordering::Acquire),
		2,
		"mid-scan notify must trigger an immediate follow-up scan instead of sleeping 60s"
	);

	// Now the worker sleeps on the 60s cap; notify wakes it without waiting 60s.
	runtime.notify_recovery();
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 3);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn nats_targeted_claim_is_independent_of_60s_recovery_sleep_and_releases_admit_permit() {
	let state = WakeState::new();
	let repo = WakeRepo(state.clone());
	let runtime = Runtime::new(
		Arc::new(repo.clone()),
		Arc::new(WakeConnector),
		Settings {
			recovery: Duration::from_secs(60),
			fallback: Duration::from_secs(1),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	);
	runtime
		.broker
		.send_replace(Some(Arc::new(WakeTransport(state.clone()))));
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(runtime.clone(), Arc::new(repo), stopping));

	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.recoveries.load(Ordering::Acquire), 1);
	assert_eq!(state.admit_held.load(Ordering::Acquire), 0);

	// Queue a targeted NATS delivery while recovery is asleep for 60s.
	let payload = serde_json::to_vec(&state.obligation.envelope("aidash://home")).unwrap();
	*state.pending_delivery.lock().unwrap() = Some(payload);
	tokio::time::advance(Duration::from_millis(50)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}

	assert_eq!(state.advances.load(Ordering::Acquire), 1);
	assert_eq!(state.acked.load(Ordering::Acquire), 1);
	assert_eq!(
		state.recoveries.load(Ordering::Acquire),
		1,
		"targeted NATS delivery must not wait for or wake the 60s recovery sleep"
	);
	assert_eq!(
		state.peak_admit_while_idle.load(Ordering::Acquire),
		0,
		"idle fetch/sleep must not hold a step admission permit"
	);
	assert_eq!(state.admit_held.load(Ordering::Acquire), 0);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn safety_net_audit_runs_every_60s_and_advances_recovered_run() {
	let state = WakeState::new();
	*state.audit_claim.lock().unwrap() = Some(state.run.clone());
	let repo = WakeRepo(state.clone());
	let runtime = Runtime::new(
		Arc::new(repo.clone()),
		Arc::new(WakeConnector),
		Settings {
			recovery: Duration::from_secs(60),
			fallback: Duration::from_secs(60),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	);
	let (stop, stopping) = watch::channel(false);
	let mut tasks = JoinSet::new();
	tasks.spawn(worker_slot(runtime.clone(), Arc::new(repo), stopping));

	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.audits.load(Ordering::Acquire), 0);

	tokio::time::advance(Duration::from_secs(59)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.audits.load(Ordering::Acquire), 0);

	tokio::time::advance(Duration::from_secs(1)).await;
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	assert_eq!(state.audits.load(Ordering::Acquire), 1);
	assert_eq!(state.advances.load(Ordering::Acquire), 1);

	stop.send_replace(true);
	while let Some(result) = tasks.join_next().await {
		result.unwrap().unwrap();
	}
}

fn idle_runtime(state: &Arc<WakeState>) -> Arc<Runtime> {
	Runtime::new(
		Arc::new(WakeRepo(state.clone())),
		Arc::new(WakeConnector),
		Settings {
			recovery: Duration::from_secs(60),
			fallback: Duration::from_secs(60),
			status: Duration::from_secs(30),
			test_pause_file: None,
			test_after_ack_pause_file: None,
			test_fixed_recovery: false,
		},
		true,
	)
}

#[tokio::test(start_paused = true)]
async fn an_overdue_audit_runs_beside_an_endless_backlog_and_finishes_its_walk() {
	let state = WakeState::new();
	state.backlog.store(true, Ordering::Release);
	state.audit_pages.store(3, Ordering::Release);
	let runtime = idle_runtime(&state);
	let (stop, stopping) = watch::channel(false);
	let worker = tokio::spawn(worker_slot(
		runtime,
		Arc::new(WakeRepo(state.clone())),
		stopping,
	));

	tokio::time::sleep(Duration::from_secs(62)).await;

	// One slot walked all four pages without waiting for another interval, and
	// recovery kept claiming between them.
	assert_eq!(state.audits.load(Ordering::Acquire), 4);
	let before = state.recoveries.load(Ordering::Acquire);
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert!(state.recoveries.load(Ordering::Acquire) > before);
	assert_eq!(state.audits.load(Ordering::Acquire), 4);

	stop.send_replace(true);
	worker.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn local_commits_wake_idle_recovery_once_per_burst() {
	let state = WakeState::new();
	let runtime = idle_runtime(&state);
	let commits = Arc::new(Notify::new());
	let follower = tokio::spawn({
		let (runtime, commits) = (runtime.clone(), commits.clone());
		async move { runtime.follow(&commits).await }
	});
	let (stop, stopping) = watch::channel(false);
	let worker = tokio::spawn(worker_slot(
		runtime,
		Arc::new(WakeRepo(state.clone())),
		stopping,
	));
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(state.recoveries.load(Ordering::Acquire), 1);

	commits.notify_waiters();
	tokio::time::sleep(Duration::from_millis(10)).await;
	assert_eq!(state.recoveries.load(Ordering::Acquire), 2);

	// Signals during the pause collapse into one more scan and are not lost.
	commits.notify_waiters();
	commits.notify_waiters();
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(state.recoveries.load(Ordering::Acquire), 3);

	follower.abort();
	stop.send_replace(true);
	worker.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_time_a_scan_took_is_not_added_to_a_known_deadline() {
	let state = WakeState::new();
	let barrier = Arc::new(tokio::sync::Barrier::new(2));
	*state.scan_barrier.lock().unwrap() = Some(barrier.clone());
	let now = chrono::Utc::now();
	*state.next_outcome.lock().unwrap() = Some(RecoveryOutcome::Idle {
		now,
		deadlines: WakeDeadlines {
			next_wake_at: Some(now + chrono::Duration::seconds(5)),
			activation_due_at: None,
			lease_until: None,
		},
		unclaimable_due: false,
	});
	let runtime = idle_runtime(&state);
	let (stop, stopping) = watch::channel(false);
	let worker = tokio::spawn(worker_slot(
		runtime,
		Arc::new(WakeRepo(state.clone())),
		stopping,
	));

	barrier.wait().await;
	tokio::time::sleep(Duration::from_secs(3)).await;
	barrier.wait().await;
	tokio::time::sleep(Duration::from_millis(1_900)).await;
	assert_eq!(state.recoveries.load(Ordering::Acquire), 1);
	tokio::time::sleep(Duration::from_millis(200)).await;
	assert_eq!(state.recoveries.load(Ordering::Acquire), 2);

	stop.send_replace(true);
	worker.await.unwrap().unwrap();
}

struct Rotation {
	block_replacement: bool,
	connections: AtomicUsize,
	fail_status: bool,
}

#[async_trait]
impl ActivationConnector for Rotation {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>> {
		let first = self.connections.fetch_add(1, Ordering::AcqRel) == 0;
		if !first && self.block_replacement {
			std::future::pending::<()>().await;
		}
		Ok(Arc::new(RotatingTransport {
			first,
			read: AtomicBool::new(false),
			fail_status: self.fail_status,
		}))
	}
}

struct RotatingTransport {
	first: bool,
	read: AtomicBool,
	fail_status: bool,
}

#[async_trait]
impl ActivationTransport for RotatingTransport {
	fn rotation_due(&self) -> bool {
		self.first && self.read.load(Ordering::Acquire)
	}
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
		self.read.store(true, Ordering::Release);
		if !self.first && self.fail_status {
			return Err(activation::unavailable());
		}
		Ok(StreamStatus {
			position: StreamPosition {
				created: if self.first {
					"2026-10-04T00:00:00Z"
				} else {
					"2026-10-05T00:00:00Z"
				}
				.parse()
				.unwrap(),
				first_sequence: if self.first { 80 } else { 1 },
			},
			messages: 0,
			bytes: 0,
			oldest: None,
			consumer_pending: None,
		})
	}
	async fn fetch(&self) -> Result<Option<Box<dyn ActivationDelivery>>> {
		Err(unexpected())
	}
}

async fn publisher_slot(runtime: Arc<Runtime>, stopping: watch::Receiver<bool>) {
	let drains = Arc::new(aidash_application::task_group::RunDrains::new());
	let slot = drains.service_slot("activation");
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			aidash_application::task_group::run_under_drain_slot(outside, &slot, move |child| {
				Box::pin(runtime.run(child, stopping))
			})
			.await
			.unwrap()
			.unwrap();
		},
	))
	.await;
}

#[rstest]
#[case::recreated(false, false, Some(1))]
#[case::no_position(true, false, None)]
#[case::stalled_replacement(false, true, None)]
#[tokio::test(start_paused = true)]
async fn rotation_refreshes_position_and_never_blocks_shutdown(
	repository: Repository,
	#[case] fail_status: bool,
	#[case] block_replacement: bool,
	#[case] expected: Option<u64>,
) {
	let mut runtime = driver(&repository);
	let rotation = Arc::new(Rotation {
		block_replacement,
		connections: AtomicUsize::new(0),
		fail_status,
	});
	Arc::get_mut(&mut runtime).unwrap().connector = rotation.clone();
	let (stop, stopping) = watch::channel(false);
	let publisher = publisher_slot(runtime, stopping);
	let observe = async {
		tokio::time::sleep(Duration::from_secs(1)).await;
		stop.send_replace(true);
	};
	tokio::time::timeout(Duration::from_secs(2), async {
		tokio::join!(publisher, observe);
	})
	.await
	.expect("shutdown must cancel a stalled certificate replacement");
	assert_eq!(rotation.connections.load(Ordering::Acquire), 2);
	let positions = repository.0.positions.lock().unwrap();
	assert_eq!(positions[0].map(|p| p.first_sequence), Some(80));
	if block_replacement {
		assert_eq!(positions.len(), 1);
	} else {
		assert_eq!(positions[1].map(|p| p.first_sequence), expected);
	}
}
