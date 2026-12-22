use super::*;
use aidash_application::{
	Error,
	ports::ExecutionRecoveryStore,
	recovery::{AuthorityFailure, ExecutionFailure},
};
use aidash_domain::{
	RecoveryState, Run, RunControl, RunMetadata, RunState, StateVersion, ThinkingState,
	context::Context,
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::{
	collections::VecDeque,
	sync::{
		Mutex,
		atomic::{AtomicBool, Ordering},
	},
};
use tokio::time::Instant;

type Journal = Arc<Mutex<Vec<&'static str>>>;
struct Leases {
	trace: Journal,
	run: Uuid,
	renewals: Mutex<VecDeque<Result<bool>>>,
	controls: Mutex<VecDeque<Result<RunControl>>>,
	times: Mutex<Vec<Instant>>,
	blocked_renewal: Option<Arc<tokio::sync::Notify>>,
	run_drains: Arc<aidash_application::task_group::RunDrains>,
}
#[fixture]
fn leases() -> Leases {
	Leases {
		trace: Arc::new(Mutex::new(vec![])),
		run: Uuid::new_v4(),
		renewals: Mutex::new(VecDeque::new()),
		controls: Mutex::new(VecDeque::new()),
		times: Mutex::new(vec![]),
		blocked_renewal: None,
		run_drains: Arc::new(aidash_application::task_group::RunDrains::new()),
	}
}
#[async_trait]
impl WorkerLeases for Leases {
	async fn current_id(&self, _: Uuid) -> Result<Uuid> {
		self.trace.lock().unwrap().push("lookup");
		Err(Error::Conflict("worker lease lost".into()))
	}
	async fn renew(&self, run: Uuid, _: Uuid, _: i32) -> Result<bool> {
		assert_eq!(run, self.run);
		self.trace.lock().unwrap().push("renew");
		self.times.lock().unwrap().push(Instant::now());
		if let Some(entered) = &self.blocked_renewal {
			let _guard = PendingRenewal(self.trace.clone());
			entered.notify_one();
			return std::future::pending().await;
		}
		self.renewals
			.lock()
			.unwrap()
			.pop_front()
			.unwrap_or(Ok(true))
	}
	fn transient(&self, error: &Error) -> bool {
		matches!(
			error,
			Error::TransactionPending | Error::TemporaryDatabase(_)
		)
	}
	async fn control(&self, run: Uuid) -> Result<RunControl> {
		assert_eq!(run, self.run);
		self.trace.lock().unwrap().push("control");
		self.controls
			.lock()
			.unwrap()
			.pop_front()
			.unwrap_or(Ok(RunControl::Active))
	}
	async fn try_claim_run(
		&self,
		run: Uuid,
		claim_revision: i64,
		claim_token: Uuid,
	) -> Option<aidash_application::task_group::AdmittedRun> {
		self.run_drains
			.try_claim_run(run, claim_revision, claim_token)
			.await
	}
	fn service_drain(
		&self,
		name: &'static str,
	) -> Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.run_drains.service_slot(name)
	}
	fn worker_slot_drain(
		&self,
		slot: usize,
	) -> Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.run_drains.worker_slot_for(slot)
	}
	fn worker_drain(
		&self,
	) -> Arc<tokio::sync::Mutex<aidash_application::task_group::DrainSupervisor>> {
		self.run_drains.worker_slot()
	}
}

struct PendingRenewal(Journal);
impl Drop for PendingRenewal {
	fn drop(&mut self) {
		self.0.lock().unwrap().push("renew-cancelled");
	}
}

struct Scope {
	trace: Journal,
	run: Run,
	blocked: bool,
	resume_failed: bool,
	lease_recoveries: u32,
	/// The step fails on a database outage instead of an authority refusal.
	placement: Option<Uuid>,
	outage: bool,
	lease_lost: bool,
}
impl Scope {
	fn new(leases: &Leases) -> Self {
		Self {
			trace: leases.trace.clone(),
			blocked: false,
			resume_failed: false,
			lease_recoveries: 0,
			placement: None,
			outage: false,
			lease_lost: false,
			run: Run {
				node: "brave-otter-k3m9q2xa".parse().unwrap(),
				id: leases.run,
				task_id: Uuid::new_v4(),
				thread_id: Uuid::new_v4(),
				home_node: "fixture".into(),
				agent_id: "fixture".into(),
				agent_version: "1".into(),
				state_version: StateVersion::default(),
				state: RunState::Thinking(ThinkingState::default()),
				recovery: RecoveryState::default(),
				control: RunControl::Active,
				context: Context::default(),
				step: 0,
				revision: 1,
				observed_input_seq: 0,
				ledger_worker_ready: true,
				control_revision: 0,
				control_source: Default::default(),
				error: None,
				lease_owner: Some(Uuid::nil()),
				lease_until: None,
				updated_at: chrono::Utc::now(),
			},
		}
	}
}
impl Drop for Scope {
	fn drop(&mut self) {
		self.trace.lock().unwrap().push("drop");
	}
}
#[async_trait]
impl ExecutionRecoveryStore for Scope {
	async fn leased_run(&self, token: Uuid) -> Result<Option<Run>> {
		assert_eq!(token, Uuid::nil());
		self.trace.lock().unwrap().push("recover");
		Ok(Some(self.run.clone()))
	}
	async fn save(&self, run: &Run, _: Uuid, event: &str) -> Result<()> {
		assert!(
			self.outage || self.lease_lost,
			"authority failures must pause"
		);
		assert_eq!(run.recovery.lease_recoveries, 0);
		assert_eq!(event, "execution.retrying");
		self.trace.lock().unwrap().push("save");
		Ok(())
	}
	async fn pause(
		&self,
		run: &Run,
		token: Uuid,
		reason: &str,
		event: &str,
		refusal: Option<&aidash_domain::tool::AuthorityRefusal>,
	) -> Result<()> {
		assert_eq!(
			refusal.map(|refusal| refusal.check),
			Some(aidash_domain::tool::RefusalCheck::Unnamed)
		);
		assert_eq!(run.id, self.run.id);
		assert_eq!(token, Uuid::nil());
		assert!(
			reason.ends_with(": an authority check refused this step"),
			"{reason}"
		);
		assert_eq!(event, "execution.authorization_blocked");
		self.trace.lock().unwrap().push("pause");
		Ok(())
	}
	async fn pause_semantic(
		&self,
		_: &Run,
		_: Uuid,
		_: aidash_domain::semantic::Failure,
	) -> Result<()> {
		panic!("authority failures must not become semantic failures")
	}
	async fn pause_context(
		&self,
		_: &Run,
		_: Uuid,
		_: aidash_domain::context::recovery::Failure,
	) -> Result<()> {
		panic!("authority failures must not become context failures")
	}
}
#[async_trait]
impl WorkerStep for Scope {
	fn metadata(&self) -> RunMetadata {
		self.run.metadata()
	}
	fn recovery_store(&self) -> &dyn ExecutionRecoveryStore {
		self
	}
	fn lease_recoveries(&self) -> u32 {
		self.lease_recoveries
	}
	async fn charge_isolated_step(&mut self, _: Uuid) -> Result<()> {
		self.trace.lock().unwrap().push("charge");
		self.lease_recoveries += 1;
		Ok(())
	}
	fn classify_failure(&self, error: Error) -> ExecutionFailure {
		if self.outage {
			assert!(matches!(error, Error::TransactionPending));
			return ExecutionFailure::DatabaseUnavailable;
		}
		assert!(matches!(error, Error::Forbidden));
		ExecutionFailure::Authority(AuthorityFailure::Denied(None))
	}
	async fn cancel_scoped(&mut self, _: Uuid) -> Result<bool> {
		self.trace.lock().unwrap().push("cancel");
		Ok(false)
	}
	async fn admit(&mut self) -> Result<()> {
		self.trace.lock().unwrap().push("admit");
		Ok(())
	}
	async fn invoke(&mut self, _outside: &mut OutsideTx, _: Uuid) -> Result<()> {
		self.trace.lock().unwrap().push("invoke");
		if self.blocked {
			std::future::pending().await
		} else if let Some(space) = self.placement {
			Err(aidash_application::PlacementContention::new(
				space,
				std::io::Error::from(std::io::ErrorKind::WouldBlock),
			)
			.into())
		} else if self.lease_lost {
			Err(Error::Conflict("worker lease lost".into()))
		} else if self.outage {
			Err(Error::TransactionPending)
		} else {
			Err(Error::Forbidden)
		}
	}
	async fn finish_authority(&mut self, result: Result<()>) -> Result<()> {
		self.trace.lock().unwrap().push("finish");
		result
	}
	async fn defer_placement(&mut self, token: Uuid, space: Uuid) -> Result<()> {
		assert_eq!(token, Uuid::nil());
		assert_eq!(self.placement, Some(space));
		self.trace.lock().unwrap().push("defer");
		Ok(())
	}
	async fn resume_visibility(&mut self) -> Result<()> {
		self.trace.lock().unwrap().push("resume");
		if self.resume_failed {
			Err(Error::TransactionPending)
		} else {
			Ok(())
		}
	}
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn transient_renewal_retries_use_capped_exponential_delay(leases: Leases) {
	// Arrange: transient visibility failures retain the original committed token.
	*leases.renewals.lock().unwrap() = (0..5)
		.map(|_| Err(Error::TransactionPending))
		.chain([Ok(true)])
		.collect();
	// Act
	assert!(renew(&leases, leases.run, Uuid::nil(), 60).await.unwrap());
	// Assert
	let times = leases.times.lock().unwrap();
	let delays: Vec<_> = times
		.windows(2)
		.map(|w| w[1].duration_since(w[0]))
		.collect();
	assert_eq!(
		delays,
		[
			Duration::from_millis(250),
			Duration::from_millis(500),
			Duration::from_secs(1),
			Duration::from_secs(2),
			Duration::from_secs(2)
		]
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn permanent_renewal_failure_is_not_retried(leases: Leases) {
	leases
		.renewals
		.lock()
		.unwrap()
		.push_back(Err(Error::Forbidden));
	assert!(matches!(
		renew(&leases, leases.run, Uuid::nil(), 60).await,
		Err(Error::Forbidden)
	));
	assert_eq!(*leases.trace.lock().unwrap(), ["renew"]);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn pending_renewal_does_not_stop_the_step_from_committing(mut leases: Leases) {
	// Arrange: the renewal cannot finish until the step releases its row lock.
	let entered = Arc::new(tokio::sync::Notify::new());
	leases.blocked_renewal = Some(entered.clone());
	let trace = leases.trace.clone();
	let trace_check = leases.trace.clone();
	let run = leases.run;
	// Act: the committed result must finish without waiting for the renewal.
	let result = tokio::time::timeout(
		Duration::from_secs(2),
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let admitted = leases.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
				keepalive(
					outside,
					admitted,
					aidash_application::ports::execution::worker::noop_task_scope(),
					move |_child| {
						Box::pin(async move {
							entered.notified().await;
							trace.lock().unwrap().push("commit");
							Ok(77)
						})
					},
					Arc::new(leases),
					run,
					Uuid::nil(),
					3,
				)
				.await
			},
		)),
	)
	.await
	.expect("the step must progress while its renewal is pending")
	.unwrap();
	// Assert: completion also cancels the pending database operation.
	assert!(matches!(result, Completion::Completed(Ok(77))));
	assert_eq!(
		*trace_check.lock().unwrap(),
		["renew", "commit", "renew-cancelled"]
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn released_step_owner_cancels_without_lookup_resume_or_recovery(leases: Leases) {
	let mut scope = Scope::new(&leases);
	scope.blocked = true;
	leases.renewals.lock().unwrap().push_back(Ok(false));
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 3).await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		*trace.lock().unwrap(),
		["cancel", "admit", "invoke", "renew", "drop"]
	);
}

#[rstest]
#[tokio::test]
async fn recovery_reads_committed_state_after_visibility_resumes(leases: Leases) {
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(
				outside,
				Box::new(Scope::new(&leases)),
				Arc::new(leases),
				Uuid::nil(),
				60,
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		*trace.lock().unwrap(),
		[
			"cancel", "admit", "invoke", "finish", "resume", "recover", "pause", "drop"
		]
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn placement_yields_only_after_rollback_without_database_renewal_or_failure(leases: Leases) {
	let mut scope = Scope::new(&leases);
	scope.placement = Some(Uuid::new_v4());
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 60).await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		*trace.lock().unwrap(),
		[
			"cancel", "admit", "invoke", "finish", "resume", "defer", "drop"
		]
	);
}

/// A step that failed on a database outage renews its lease, waiting for the
/// database, before it records the failure, so the worker keeps its Run (#786).
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_step_failed_by_an_outage_renews_before_it_records_the_failure(leases: Leases) {
	// Arrange
	leases
		.renewals
		.lock()
		.unwrap()
		.extend([Err(Error::TransactionPending), Ok(true)]);
	let mut scope = Scope::new(&leases);
	scope.outage = true;
	// Act
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 60).await
		},
	))
	.await
	.unwrap();
	// Assert
	assert_eq!(
		*trace.lock().unwrap(),
		[
			"cancel", "admit", "invoke", "finish", "renew", "renew", "resume", "recover", "save",
			"drop"
		]
	);
}

#[rstest]
#[tokio::test]
async fn expired_lease_conflict_reclaims_and_retries_without_recovery(leases: Leases) {
	let mut scope = Scope::new(&leases);
	scope.lease_lost = true;
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 60).await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		*trace.lock().unwrap(),
		[
			"cancel", "admit", "invoke", "finish", "renew", "resume", "recover", "save", "drop"
		]
	);
}

/// If another worker took the Run while the step failed, the failure is theirs.
#[rstest]
#[tokio::test(start_paused = true)]
async fn a_step_failed_by_an_outage_leaves_a_run_taken_over(leases: Leases) {
	// Arrange
	leases.renewals.lock().unwrap().push_back(Ok(false));
	let mut scope = Scope::new(&leases);
	scope.outage = true;
	// Act
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 60).await
		},
	))
	.await
	.unwrap();
	// Assert
	assert_eq!(
		*trace.lock().unwrap(),
		["cancel", "admit", "invoke", "finish", "renew", "drop"]
	);
}

#[rstest]
#[tokio::test]
async fn failed_visibility_resume_prevents_recovery(leases: Leases) {
	let mut scope = Scope::new(&leases);
	scope.resume_failed = true;
	let trace = leases.trace.clone();
	assert!(matches!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				advance(outside, Box::new(scope), Arc::new(leases), Uuid::nil(), 60).await
			}
		))
		.await,
		Err(Error::TransactionPending)
	));
	assert_eq!(
		*trace.lock().unwrap(),
		["cancel", "admit", "invoke", "finish", "resume", "drop"]
	);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn committed_control_read_errors_do_not_cancel_inference(leases: Leases) {
	*leases.controls.lock().unwrap() = VecDeque::from([
		Err(Error::Unavailable("database offline".into())),
		Ok(RunControl::Active),
		Ok(RunControl::Paused),
		Ok(RunControl::Cancelled),
	]);
	let started = Instant::now();
	wait_for_cancellation(&leases, leases.run).await.unwrap();
	assert_eq!(started.elapsed(), Duration::from_millis(750));
	assert_eq!(
		*leases.trace.lock().unwrap(),
		["control", "control", "control", "control"]
	);
}

struct Probe(Arc<AtomicBool>);
impl Drop for Probe {
	fn drop(&mut self) {
		self.0.store(true, Ordering::Release);
	}
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn terminal_heartbeat_uses_claimed_run_and_cancels_lost_work(leases: Leases) {
	let dropped = Arc::new(AtomicBool::new(false));
	let probe = Probe(dropped.clone());
	leases.renewals.lock().unwrap().push_back(Ok(false));
	let trace = leases.trace.clone();
	let run = leases.run;
	assert!(matches!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let admitted = leases.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
				keepalive(
					outside,
					admitted,
					aidash_application::ports::execution::worker::noop_task_scope(),
					move |_child| {
						Box::pin(async move {
							let _probe = probe;
							std::future::pending::<Result<()>>().await
						})
					},
					Arc::new(leases),
					run,
					Uuid::nil(),
					3,
				)
				.await
			}
		))
		.await
		.unwrap(),
		Completion::Lost
	));
	assert!(dropped.load(Ordering::Acquire));
	assert_eq!(*trace.lock().unwrap(), ["renew"]);
}

struct Burst(Mutex<VecDeque<RunMetadata>>);
#[async_trait]
impl TerminalRepository for Burst {
	async fn claim_failure(
		&self,
		_: Uuid,
		_: i32,
	) -> Result<Option<Box<dyn aidash_application::ports::execution::terminal::FailureScope>>> {
		Ok(None)
	}
	async fn pending_inputs(&self) -> Result<Option<RunMetadata>> {
		Ok(self.0.lock().unwrap().front().cloned())
	}
	async fn deliver_inputs(&self, run: &RunMetadata) -> Result<()> {
		let delivered = self.0.lock().unwrap().pop_front();
		assert_eq!(delivered.map(|delivered| delivered.id), Some(run.id));
		Ok(())
	}
	async fn defer_inputs(&self, _: Uuid) -> Result<()> {
		panic!("a healthy delivery is never deferred")
	}
}
#[rstest]
#[tokio::test(start_paused = true)]
async fn terminal_delivery_drains_a_burst_without_per_run_sleep(leases: Leases) {
	let burst = (0..24)
		.map(|_| RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			home_node: "aidash://delivery-home".into(),
			agent_id: "fixture".into(),
			agent_version: "1".into(),
			phase: aidash_domain::RunPhase::Completed,
			control: RunControl::Active,
			step: 1,
			revision: 1,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			error: None,
			lease_owner: None,
			lease_until: None,
			updated_at: chrono::Utc::now(),
		})
		.collect();
	let repository = Arc::new(Burst(Mutex::new(burst)));
	let (stop, stopping) = watch::channel(false);
	let delivery = tokio::spawn({
		let repository = repository.clone();
		async move {
			let leases = Arc::new(leases);
			OutsideTx::with_owner(OutsideTx::with_root(
				|_| {},
				async move |outside| {
					deliver_terminal_until(outside, repository, leases, 30, stopping).await
				},
			))
			.await
		}
	});
	let drained = tokio::time::timeout(TERMINAL_IDLE, async {
		while !repository.0.lock().unwrap().is_empty() {
			tokio::time::sleep(Duration::from_millis(1)).await;
		}
	})
	.await;
	stop.send_replace(true);
	assert!(
		drained.is_ok(),
		"healthy delivery sleeps between Runs: {} left",
		repository.0.lock().unwrap().len()
	);
	delivery.await.unwrap().unwrap();
}

#[tokio::test]
async fn isolated_step_waits_for_active_steps_and_blocks_new_steps() {
	let gate = Arc::new(RwLock::new(()));
	let normal = gate.read().await;
	let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
	let isolated_gate = gate.clone();
	let isolated_tx = started_tx.clone();
	let mut isolated = Box::pin(async move {
		step_with_gate(&isolated_gate, true, async move {
			isolated_tx.send("isolated").unwrap();
			release_rx.await.unwrap();
		})
		.await;
	});
	// Poll the writer once so it is queued before the next reader arrives.
	tokio::select! {
		biased;
		_ = &mut isolated => panic!("isolated step ran while a normal step held the gate"),
		_ = tokio::task::yield_now() => {},
	}
	let isolated = tokio::spawn(isolated);
	let next_gate = gate.clone();
	let next = tokio::spawn(async move {
		step_with_gate(&next_gate, false, async move {
			started_tx.send("normal").unwrap();
		})
		.await;
	});
	tokio::task::yield_now().await;
	assert!(started_rx.try_recv().is_err());
	drop(normal);
	assert_eq!(
		tokio::time::timeout(Duration::from_secs(1), started_rx.recv())
			.await
			.unwrap(),
		Some("isolated")
	);
	assert!(started_rx.try_recv().is_err());
	release_tx.send(()).unwrap();
	assert_eq!(
		tokio::time::timeout(Duration::from_secs(1), started_rx.recv())
			.await
			.unwrap(),
		Some("normal")
	);
	isolated.await.unwrap();
	next.await.unwrap();
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn lease_is_renewed_while_waiting_for_isolation(leases: Leases) {
	let gate = Arc::new(RwLock::new(()));
	let normal = gate.read().await;
	let work_gate = gate.clone();
	let trace = leases.trace.clone();
	let run = leases.run;
	let supervised = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let admitted = leases.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
			keepalive(
				outside,
				admitted,
				aidash_application::ports::execution::worker::noop_task_scope(),
				move |_child| {
					Box::pin(
						async move { step_with_gate(&work_gate, true, async { Ok(()) }).await },
					)
				},
				Arc::new(leases),
				run,
				Uuid::nil(),
				3,
			)
			.await
		},
	));
	tokio::pin!(supervised);
	tokio::select! { _ = &mut supervised => panic!("isolated step ran early"), _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
	assert!(trace.lock().unwrap().contains(&"renew"));
	drop(normal);
	assert!(matches!(
		supervised.await.unwrap(),
		Completion::Completed(Ok(()))
	));
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn lost_lease_cancels_a_step_waiting_for_isolation(leases: Leases) {
	let gate = Arc::new(RwLock::new(()));
	let normal = gate.read().await;
	*leases.renewals.lock().unwrap() = [Ok(false)].into_iter().collect();
	let started = Arc::new(AtomicBool::new(false));
	let started_flag = started.clone();
	let work_gate = gate.clone();
	let run = leases.run;
	assert!(matches!(
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let admitted = leases.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
				keepalive(
					outside,
					admitted,
					aidash_application::ports::execution::worker::noop_task_scope(),
					move |_child| {
						Box::pin(async move {
							step_with_gate(&work_gate, true, async move {
								started_flag.store(true, Ordering::Release);
								Ok(())
							})
							.await
						})
					},
					Arc::new(leases),
					run,
					Uuid::nil(),
					3,
				)
				.await
			}
		))
		.await
		.unwrap(),
		Completion::Lost
	));
	assert!(!started.load(Ordering::Acquire));
	drop(normal);
	assert!(gate.try_write().is_ok());
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn isolated_step_is_charged_only_after_it_holds_the_gate(leases: Leases) {
	let gate: &'static RwLock<()> = Box::leak(Box::new(RwLock::new(())));
	let normal = gate.read().await;
	let mut scope = Scope::new(&leases);
	scope.lease_recoveries = 1;
	let trace = leases.trace.clone();
	let step = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let meta = scope.metadata();
			let admitted = leases
				.try_claim_run(meta.id, meta.revision, Uuid::nil())
				.await
				.unwrap();
			advance_step(
				outside,
				admitted,
				gate,
				Box::new(scope),
				Arc::new(leases),
				Uuid::nil(),
				3,
			)
			.await
		},
	));
	tokio::pin!(step);
	// A claim waiting behind another step must not be charged: if the process
	// dies now, its next claim leaves the count unchanged.
	tokio::select! { _ = &mut step => panic!("isolated step ran early"), _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
	assert!(!trace.lock().unwrap().contains(&"charge"));
	drop(normal);
	step.await.unwrap();
	let trace = trace.lock().unwrap();
	let steps: Vec<_> = trace
		.iter()
		.filter(|event| **event != "renew")
		.copied()
		.collect();
	assert_eq!(steps[..3], ["charge", "cancel", "admit"]);
}

#[rstest]
#[tokio::test]
async fn ordinary_step_is_never_charged(leases: Leases) {
	let gate: &'static RwLock<()> = Box::leak(Box::new(RwLock::new(())));
	let trace = leases.trace.clone();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let scope = Scope::new(&leases);
			let meta = scope.metadata();
			let admitted = leases
				.try_claim_run(meta.id, meta.revision, Uuid::nil())
				.await
				.unwrap();
			advance_step(
				outside,
				admitted,
				gate,
				Box::new(scope),
				Arc::new(leases),
				Uuid::nil(),
				60,
			)
			.await
		},
	))
	.await
	.unwrap();
	assert!(!trace.lock().unwrap().contains(&"charge"));
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn step_log_distinguishes_a_lost_lease_from_concurrent_tool_time(leases: Leases) {
	use aidash_domain::RunPhase;
	use tokio::time::{advance as tick, sleep};

	#[derive(Clone, Default)]
	struct Log(Arc<Mutex<Vec<u8>>>);
	impl std::io::Write for Log {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	let log = Log::default();
	let writer = log.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_ansi(false)
		.without_time()
		.with_writer(move || writer.clone())
		.finish();
	let _capture = tracing::subscriber::set_default(subscriber);
	let leases = Arc::new(leases);
	let mut step = Scope::new(&leases);
	step.blocked = true;
	leases.renewals.lock().unwrap().push_back(Ok(false));
	timings::with_lease(
		Duration::from_millis(23),
		OutsideTx::with_owner(OutsideTx::with_root(|_| {}, {
			let leases = leases.clone();
			async move |outside| advance(outside, Box::new(step), leases, Uuid::nil(), 3).await
		})),
	)
	.await
	.unwrap();

	timings::record(RunPhase::ToolCall, 2, async {
		// Two calls overlap from 3 to 7 ms. The second is cancelled at 11 ms.
		let second = async {
			tick(Duration::from_millis(3)).await;
			let mut pending = std::pin::pin!(timings::tool(std::future::pending::<()>()));
			assert!(futures_util::poll!(pending.as_mut()).is_pending());
			tick(Duration::from_millis(4)).await;
			tokio::task::yield_now().await;
			tick(Duration::from_millis(4)).await;
		};
		tokio::join!(biased; timings::tool(sleep(Duration::from_millis(7))), second);
		Ok(())
	})
	.await
	.unwrap();

	let outside = timings::read_recheck();
	timings::record(RunPhase::Thinking, 3, async {
		{
			let _building = timings::context();
			tick(Duration::from_millis(2)).await;
			let _read = timings::read_recheck();
			drop(outside);
			tick(Duration::from_millis(5)).await;
		}
		timings::model(tick(Duration::from_millis(13))).await;
		Ok(())
	})
	.await
	.unwrap();

	// Calls on tasks of their own time into the parent's step: an overlap
	// counts once, and an aborted call keeps the time it took.
	timings::record(RunPhase::ToolCall, 4, async {
		let finished =
			tokio::spawn(timings::share().during(timings::tool(sleep(Duration::from_millis(7)))));
		let aborted =
			tokio::spawn(timings::share().during(timings::tool(std::future::pending::<()>())));
		finished.await.unwrap();
		tick(Duration::from_millis(4)).await;
		aborted.abort();
		assert!(aborted.await.unwrap_err().is_cancelled());
		Ok(())
	})
	.await
	.unwrap();

	// A durable placement wait returns Ok to release the worker. It must
	// still be distinguishable from an ordinary step without inference.
	let mut deferred = Scope::new(&leases);
	deferred.run.revision = 2;
	deferred.placement = Some(Uuid::new_v4());
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| advance(outside, Box::new(deferred), leases, Uuid::nil(), 60).await,
	))
	.await
	.unwrap();

	let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
	let lines: Vec<_> = output
		.lines()
		.filter(|line| line.contains("worker step timings"))
		.collect();
	assert_eq!(lines.len(), 5, "{output}");
	assert!(
		lines[0].contains("lease_ms=23") && lines[0].contains("no_model_reason=\"lease_lost\""),
		"{output}"
	);
	assert!(
		lines[1].contains("tool_calls=2") && lines[1].contains("tool_call_ms=11"),
		"{output}"
	);
	assert!(
		lines[1].contains("no_model_reason=\"tool_execution\"") && !lines[1].contains("lease_ms="),
		"{output}"
	);
	assert!(
		lines[2].contains("model_call_ms=13") && !lines[2].contains("no_model_reason"),
		"{output}"
	);
	assert!(
		lines[2].contains("context_build_ms=7") && lines[2].contains("read_recheck_ms=5"),
		"{output}"
	);
	assert!(lines[2].contains("tool_calls=0"), "{output}");
	assert!(
		lines[3].contains("tool_calls=2") && lines[3].contains("tool_call_ms=11"),
		"{output}"
	);
	assert!(
		lines[4].contains("outcome=\"placement_wait\"")
			&& lines[4].contains("no_model_reason=\"placement_wait\""),
		"{output}"
	);
}

#[rstest]
#[tokio::test]
async fn keepalive_drop_holds_run_drain_until_blocked_child_cleans_up_and_guards_successor(
	leases: Leases,
) {
	let leases = Arc::new(leases);
	let run = leases.run;
	let run_drains = leases.run_drains.clone();
	let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
	let (cleanup_done_tx, cleanup_done_rx) = tokio::sync::oneshot::channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel();

	let admitted = run_drains.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
	let active_sup = admitted.supervisor().clone();
	let work_leases = leases.clone();
	let mut parent = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			keepalive(
				outside,
				admitted,
				aidash_application::ports::execution::worker::noop_task_scope(),
				move |_child| {
					Box::pin(async move {
						let hold = aidash_application::task_group::current_disposal_hold()
							.expect("keepalive work must hold a DrainSupervisor DisposalHold");
						let _ = entered_tx.send(());
						tokio::spawn(async move {
							let _ = release_rx.await;
							drop(hold);
							let _ = cleanup_done_tx.send(());
						});
						std::future::pending::<Result<()>>().await
					})
				},
				work_leases,
				run,
				Uuid::nil(),
				60,
			)
			.await
		},
	)));

	tokio::select! {
		outcome = &mut parent => panic!("keepalive finished unexpectedly: ok={}", outcome.is_ok()),
		res = entered_rx => res.unwrap(),
	}
	drop(parent);

	assert!(active_sup.active_count() >= 1);

	let mut next_gen = Box::pin(run_drains.try_claim_run(run, 2, Uuid::new_v4()));
	assert!(
		tokio::time::timeout(Duration::from_millis(100), &mut next_gen)
			.await
			.is_err(),
		"next generation must stay fenced while DisposalHold is still active"
	);

	release_tx.send(()).unwrap();
	let next_admitted = tokio::time::timeout(Duration::from_secs(2), next_gen)
		.await
		.expect("next generation advances once DisposalHold drops")
		.expect("strictly newer revision must be admitted");
	cleanup_done_rx.await.unwrap();
	assert_eq!(active_sup.active_count(), 0);
	assert!(!next_admitted.supervisor().same_instance(&active_sup));

	assert!(active_sup.is_draining());
	assert!(!next_admitted.supervisor().is_draining());
}

#[rstest]
#[tokio::test]
async fn keepalive_returns_lost_when_drain_and_advance_cancels_active_generation(leases: Leases) {
	let leases = Arc::new(leases);
	let run = leases.run;
	let run_drains = leases.run_drains.clone();
	let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
	let work_leases = leases.clone();
	let admitted = run_drains.try_claim_run(run, 1, Uuid::nil()).await.unwrap();
	let previous = admitted.supervisor().clone();

	let old_keepalive = tokio::spawn(async move {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				keepalive(
					outside,
					admitted,
					aidash_application::ports::execution::worker::noop_task_scope(),
					move |_child| {
						Box::pin(async move {
							let _ = entered_tx.send(());
							std::future::pending::<Result<()>>().await
						})
					},
					work_leases,
					run,
					Uuid::nil(),
					60,
				)
				.await
			},
		))
		.await
	});

	entered_rx.await.unwrap();
	let next = run_drains
		.try_claim_run(run, 2, Uuid::new_v4())
		.await
		.expect("strictly newer revision must overtake prior generation");
	assert!(!next.supervisor().same_instance(&previous));
	assert_eq!(previous.active_count(), 0);

	let outcome = tokio::time::timeout(Duration::from_secs(2), old_keepalive)
		.await
		.expect("old keepalive must exit cleanly after generation takeover")
		.expect("old keepalive must not panic on supervisor-driven cancellation")
		.unwrap();
	assert!(matches!(outcome, Completion::Lost));
}

#[rstest]
#[tokio::test]
async fn keepalive_propagates_genuine_child_panic_even_under_supervisor(leases: Leases) {
	let leases = Arc::new(leases);
	let run = leases.run;
	let admitted = leases.try_claim_run(run, 1, Uuid::nil()).await.unwrap();

	let handle = tokio::spawn(async move {
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				keepalive(
					outside,
					admitted,
					aidash_application::ports::execution::worker::noop_task_scope(),
					move |_child| {
						Box::pin(async move {
							panic!("keepalive child exploded");
							#[allow(unreachable_code)]
							Ok::<(), Error>(())
						})
					},
					leases,
					run,
					Uuid::nil(),
					60,
				)
				.await
			},
		))
		.await
	});

	let join_error = match tokio::time::timeout(Duration::from_secs(2), handle)
		.await
		.expect("keepalive must join and propagate genuine child panic")
	{
		Err(error) => error,
		Ok(_) => panic!("genuine child panic must propagate instead of becoming Completion::Lost"),
	};
	assert!(join_error.is_panic());
	let payload = join_error.into_panic();
	let message = payload
		.downcast_ref::<&str>()
		.copied()
		.or_else(|| payload.downcast_ref::<String>().map(String::as_str))
		.unwrap_or("");
	assert!(
		message.contains("keepalive child exploded"),
		"unexpected panic payload: {message}"
	);
}
