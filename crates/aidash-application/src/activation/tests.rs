use super::*;
use aidash_domain::{
	ReadyState, RunMetadata, RunPhase, activation::Obligation, context::Context,
	run_state::PersistedCapability,
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};

mod capability;

#[fixture]
fn now() -> DateTime<Utc> {
	"2026-10-04T00:00:00Z".parse().unwrap()
}
fn raw(now: DateTime<Utc>) -> RawRun {
	RawRun {
		metadata: RunMetadata {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::from_u128(1),
			task_id: Uuid::from_u128(2),
			thread_id: Uuid::from_u128(3),
			home_node: "aidash://home/brave-otter-k3m9q2xa".into(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			phase: RunPhase::Ready,
			control: RunControl::Active,
			step: 0,
			revision: 7,
			observed_input_seq: 0,
			ledger_worker_ready: false,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: None,
			updated_at: now,
		},
		context: serde_json::to_value(Context::default()).unwrap(),
		pending: aidash_domain::run_state::encode(
			&RunState::Ready(ReadyState {}),
			&Default::default(),
		)
		.unwrap(),
	}
}

#[rstest]
#[case::input(true, false, RunControl::Active, true)]
#[case::operation_completed(false, true, RunControl::Active, true)]
#[case::no_input(false, false, RunControl::Active, false)]
#[case::paused(true, true, RunControl::Paused, false)]
#[tokio::test]
async fn an_operation_wait_wakes_for_input_or_completion_unless_paused(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] input: bool,
	#[case] operation_done: bool,
	#[case] control: RunControl,
	#[case] early: bool,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.metadata.control = control;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Operation {
			operation_id: Uuid::from_u128(12),
			wake_at: now + chrono::Duration::minutes(5),
			resume: Box::new(aidash_domain::ToolCallState::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	repository.0.input.store(input, Ordering::Release);
	repository
		.0
		.operation_done
		.store(operation_done, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let due = due(&mut scope, &row, now, repository.node_id())
		.await
		.unwrap();
	let expected = if control == RunControl::Paused {
		None
	} else if early {
		Some(now)
	} else {
		Some(now + chrono::Duration::minutes(5))
	};
	assert_eq!(due, expected);
}

#[rstest]
#[case::reset_known(false, None, Some(300), Some(300))]
#[case::reset_unknown(false, None, None, None)]
#[case::input_before_reset(true, None, Some(300), Some(0))]
#[case::input_without_reset(true, None, None, Some(0))]
#[case::shared_outage_outlasts_the_reported_reset(false, Some(false), Some(-1), None)]
#[case::shared_outage_ends_before_the_reported_reset(false, Some(true), Some(300), Some(0))]
#[case::input_during_a_shared_outage(true, Some(false), None, Some(0))]
#[tokio::test]
async fn external_allowance_wait_uses_the_shared_outage_the_provider_reset_or_new_input(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] input: bool,
	#[case] released: Option<bool>,
	#[case] reset_in: Option<i64>,
	#[case] expected_in: Option<i64>,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
			resets_at: reset_in.map(|seconds| now + chrono::Duration::seconds(seconds)),
			resume: Box::new(aidash_domain::ToolCallState {
				wait_result: Some(serde_json::json!({
					"status": "allowance_exhausted", "operation_id": Uuid::from_u128(5)
				})),
				..Default::default()
			}),
		})),
		&Default::default(),
	)
	.unwrap();
	assert!(
		row.pending["requires"]
			.as_array()
			.unwrap()
			.contains(&serde_json::json!(
				PersistedCapability::ExternalAgentAllowanceWait
			))
	);
	repository.0.input.store(input, Ordering::Release);
	*repository.0.allowance_released.lock().unwrap() = released;
	repository.0.operation_done.store(true, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		expected_in.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
}

/// Neither time nor a new input ends a profile hold: only this Run's own
/// subscription does, so an open hold never sends the turn again (ADR 0252 §6).
#[rstest]
#[case::open(false, None)]
#[case::resolved(true, Some(0))]
#[tokio::test]
async fn a_profile_hold_wakes_its_run_only_when_its_subscription_is_resolved(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] resolved: bool,
	#[case] expected_in: Option<i64>,
) {
	let hold_id = Uuid::from_u128(77);
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::ProfileHold {
			hold_id,
			hold_generation: 4,
			hold: aidash_domain::external_agent::ProfileHoldKind::SignIn,
			resume: Default::default(),
		})),
		&Default::default(),
	)
	.unwrap();
	assert!(
		row.pending["requires"]
			.as_array()
			.unwrap()
			.contains(&serde_json::json!(PersistedCapability::ProfileHoldWait))
	);
	repository.0.input.store(true, Ordering::Release);
	repository
		.0
		.operation_done
		.store(resolved, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		expected_in.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
}

#[rstest]
#[case::input(true, None, Some(0))]
#[case::task_finished(false, Some(2), Some(2))]
#[case::no_change(false, None, Some(300))]
#[tokio::test]
async fn thread_wait_selects_input_or_a_coalesced_task_event(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] input: bool,
	#[case] event_in: Option<i64>,
	#[case] expected_in: Option<i64>,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: now + chrono::Duration::minutes(5),
			cursor: 4,
			resume: aidash_domain::ResumeState::ToolCall(Box::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	repository.0.input.store(input, Ordering::Release);
	*repository.0.thread_event.lock().unwrap() =
		event_in.map(|seconds| now + chrono::Duration::seconds(seconds));
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let due = due(&mut scope, &row, now, repository.node_id())
		.await
		.unwrap();
	assert_eq!(
		due,
		expected_in.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
}

/// #1418 decision 4: only an event that can end a team wait makes the Run due; other
/// thread events do not.
#[rstest]
#[case::member_step_only(Some(2), None, 300)]
#[case::team_event(Some(2), Some(5), 5)]
#[tokio::test]
async fn a_team_wait_is_due_only_for_events_that_can_end_it(
	#[values(true, false)] team: bool,
	now: DateTime<Utc>,
	repository: Repository,
	#[case] thread_event_in: Option<i64>,
	#[case] team_event_in: Option<i64>,
	#[case] expected_in: i64,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	let recovery = aidash_domain::run_state::RecoveryState {
		team_wait: team,
		handoff_task: Some(Uuid::from_u128(10)),
		team_tasks: vec![Uuid::from_u128(9)],
		..Default::default()
	};
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: now + chrono::Duration::minutes(5),
			cursor: 4,
			resume: aidash_domain::ResumeState::ToolCall(Box::default()),
		})),
		&recovery,
	)
	.unwrap();
	*repository.0.thread_event.lock().unwrap() =
		thread_event_in.map(|seconds| now + chrono::Duration::seconds(seconds));
	*repository.0.team_event.lock().unwrap() =
		team_event_in.map(|seconds| now + chrono::Duration::seconds(seconds));
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let due = due(&mut scope, &row, now, repository.node_id())
		.await
		.unwrap();
	assert_eq!(due, Some(now + chrono::Duration::seconds(expected_in)));
}

#[rstest]
#[tokio::test]
async fn a_thread_wait_on_a_remote_home_is_polled_without_waiting_for_the_ceiling(
	now: DateTime<Utc>,
	repository: Repository,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.metadata.home_node = "aidash://other/brave-otter-k3m9q2xa".into();
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: now + chrono::Duration::hours(1),
			cursor: 0,
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		Some(now + chrono::Duration::seconds(2))
	);
}

#[rstest]
#[tokio::test]
async fn home_owned_human_waits_poll_without_querying_local_requests(
	now: DateTime<Utc>,
	repository: Repository,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.context["binding_snapshot"] = serde_json::json!({"schema_version":1,"agent":{"registry_deployment":"aidash://receiver","id":"fixture","version":"1.0.0"},"remote":true,"bindings":[],"definitions":[]});
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: Uuid::new_v4(),
			answer_by: None,
			resume: aidash_domain::ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let polling = now + chrono::Duration::seconds(2);
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		Some(polling)
	);
	assert_eq!(
		due(&mut scope, &row, polling, repository.node_id())
			.await
			.unwrap(),
		Some(polling)
	);
	assert!(
		!repository
			.0
			.events
			.lock()
			.unwrap()
			.iter()
			.any(|event| event == "answered")
	);
	row.context["binding_snapshot"]["remote"] = serde_json::json!(false);
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		None
	);
	assert!(
		repository
			.0
			.events
			.lock()
			.unwrap()
			.iter()
			.any(|event| event == "answered")
	);
}

#[rstest]
#[tokio::test]
async fn completion_review_ignores_answered_questions_and_wakes_only_on_decision(
	now: DateTime<Utc>,
	repository: Repository,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::CompletionReview {
			review_id: Uuid::new_v4(),
			resume: aidash_domain::ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	repository.0.answered.store(true, Ordering::Release);
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		None
	);
	repository.0.review_decided.store(true, Ordering::Release);
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		Some(now)
	);
}

/// An outbound read of a Run executing for another Home waits on the Home's person. Nothing here
/// decides it, so the Run wakes to ask the Home again at the polling cadence instead of at once,
/// which re-ran the call in a loop; a pending local approval still waits until it expires and a
/// decided one is due at once.
#[rstest]
#[case::awaiting_home("awaiting_home", Some(2))]
#[case::pending_here("pending", Some(600))]
#[case::approved("approved", Some(0))]
#[case::denied("denied", Some(0))]
#[tokio::test]
async fn an_approval_awaiting_the_home_is_polled_not_rerun_at_once(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] state: &str,
	#[case] seconds: Option<i64>,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.metadata.updated_at = now;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Approval {
			approval: aidash_domain::run_state::ApprovalRef::Capability {
				approval_id: Uuid::from_u128(9),
			},
			resume: Box::default(),
		})),
		&Default::default(),
	)
	.unwrap();
	*repository.0.approval.lock().unwrap() = Some(Approval {
		state: state.parse().unwrap(),
		expires_at: Some(now + chrono::Duration::seconds(600)),
	});
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		seconds.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
}

/// A model's question waits for its answer, and past the person's Answer
/// Deadline the Run is due so its step can continue without one.
#[rstest]
#[case::deadline_ahead(Some(60), false, Some(60))]
#[case::no_deadline(None, false, None)]
#[case::answered_before_the_deadline(Some(60), true, Some(0))]
#[tokio::test]
async fn a_question_with_an_answer_deadline_is_due_then_and_an_answered_one_at_once(
	now: DateTime<Utc>,
	repository: Repository,
	#[case] seconds: Option<i64>,
	#[case] answered: bool,
	#[case] due_in: Option<i64>,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: Uuid::from_u128(9),
			answer_by: seconds.map(|seconds| now + chrono::Duration::seconds(seconds)),
			resume: aidash_domain::ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	repository.0.answered.store(answered, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};

	let due = due(&mut scope, &row, now, repository.node_id())
		.await
		.unwrap();

	assert_eq!(
		due,
		due_in.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
}

struct State {
	now: DateTime<Utc>,
	run: Mutex<Option<RawRun>>,
	rows: Mutex<Option<Vec<RawRun>>>,
	obligation: Mutex<Option<Obligation>>,
	publications: Mutex<Vec<Obligation>>,
	busy_obligation: Mutex<Option<Uuid>>,
	events: Mutex<Vec<String>>,
	visibility: AtomicUsize,
	committed: AtomicBool,
	newer: AtomicBool,
	review_decided: AtomicBool,
	answered: AtomicBool,
	/// Whether the Run accepted input after the sequence asked about.
	input: AtomicBool,
	operation_done: AtomicBool,
	allowance_released: Mutex<Option<bool>>,
	thread_event: Mutex<Option<DateTime<Utc>>>,
	team_event: Mutex<Option<DateTime<Utc>>>,
	dependencies: AtomicBool,
	claimable: AtomicBool,
	repairable: AtomicBool,
	commit_error: AtomicBool,
	quarantine_error: AtomicBool,
	/// What the worker leasing through this fake advertises; tests swap it to roll a fleet.
	capabilities: Mutex<&'static [PersistedCapability]>,
	deferred: Mutex<Vec<Option<DateTime<Utc>>>>,
	/// Whether this process reached the database again within a lease period.
	holds_recoveries: AtomicBool,
	/// The owning Tenant's Lease Recovery limit; `None` keeps the default.
	lease_recovery_limit: Mutex<Option<u32>>,
	/// The capability approval record a Run waits on, when one exists.
	approval: Mutex<Option<Approval>>,
	/// What the shared Outage answers a Run that asks for its turn.
	outage_turn: Mutex<OutageTurn>,
	/// Lease clocks by Run, kept apart from the Run as the database keeps them.
	leases: Mutex<std::collections::HashMap<Uuid, DateTime<Utc>>>,
	/// Runs whose single-row lock probe returns `None` to simulate lock contention.
	locked_candidates: Mutex<std::collections::HashSet<Uuid>>,
}
impl State {
	fn record(&self, event: impl Into<String>) {
		self.events.lock().unwrap().push(event.into());
	}
}
#[derive(Clone)]
struct Repository(Arc<State>);
#[fixture]
fn repository(now: DateTime<Utc>) -> Repository {
	Repository(Arc::new(State {
		now,
		run: Mutex::new(Some(raw(now))),
		rows: Mutex::new(None),
		obligation: Mutex::new(Some(Obligation {
			id: Uuid::from_u128(4),
			generation: 8,
			run_id: Uuid::from_u128(1),
			run_revision: 7,
			state: "pending".into(),
			publication_epoch: 3,
			reason: "handoff".into(),
		})),
		publications: Mutex::new(vec![]),
		busy_obligation: Mutex::new(None),
		events: Mutex::new(vec![]),
		visibility: AtomicUsize::new(0),
		committed: AtomicBool::new(false),
		newer: AtomicBool::new(false),
		review_decided: AtomicBool::new(false),
		answered: AtomicBool::new(false),
		input: AtomicBool::new(false),
		operation_done: AtomicBool::new(false),
		allowance_released: Mutex::new(None),
		thread_event: Mutex::new(None),
		team_event: Mutex::new(None),
		dependencies: AtomicBool::new(false),
		claimable: AtomicBool::new(true),
		repairable: AtomicBool::new(true),
		commit_error: AtomicBool::new(false),
		quarantine_error: AtomicBool::new(false),
		capabilities: Mutex::new(PersistedCapability::supported()),
		deferred: Mutex::new(vec![]),
		holds_recoveries: AtomicBool::new(false),
		lease_recovery_limit: Mutex::new(None),
		approval: Mutex::new(None),
		outage_turn: Mutex::new(OutageTurn::Now),
		leases: Mutex::default(),
		locked_candidates: Mutex::default(),
	}))
}
struct Scope {
	state: Arc<State>,
	committed: bool,
}
impl Drop for Scope {
	fn drop(&mut self) {
		if !self.committed {
			self.state.record("rollback");
		}
	}
}
#[async_trait]
impl SchedulingScope for Scope {
	fn capabilities(&self) -> &[PersistedCapability] {
		*self.state.capabilities.lock().unwrap()
	}
	fn holds_recoveries(&self) -> bool {
		self.state.holds_recoveries.load(Ordering::Acquire)
	}
	async fn lease_recovery_limit(&mut self, _run: Uuid) -> Result<u32> {
		Ok(self
			.state
			.lease_recovery_limit
			.lock()
			.unwrap()
			.unwrap_or(LEASE_RECOVERY_LIMIT))
	}
	async fn now(&mut self) -> Result<DateTime<Utc>> {
		self.state.record("now");
		Ok(self.state.now)
	}
	async fn lease_until(&mut self, run: Uuid) -> Result<Option<DateTime<Utc>>> {
		Ok(self.state.leases.lock().unwrap().get(&run).copied())
	}
	async fn candidates(&mut self, target: Option<Uuid>, _: RecoveryCursor) -> Result<Vec<RawRun>> {
		self.state.record(format!(
			"candidates:{}",
			target.map_or("all".into(), |id| id.to_string())
		));
		Ok(self
			.state
			.rows
			.lock()
			.unwrap()
			.clone()
			.unwrap_or_else(|| self.state.run.lock().unwrap().clone().into_iter().collect())
			.into_iter()
			.filter(|r| target.is_none_or(|id| r.id == id))
			.collect())
	}
	async fn lock_candidate(&mut self, candidate: &RawRun) -> Result<Option<RawRun>> {
		self.state
			.record(format!("lock_candidate:{}", candidate.metadata.id));
		if self
			.state
			.locked_candidates
			.lock()
			.unwrap()
			.contains(&candidate.metadata.id)
		{
			return Ok(None);
		}
		let stored = self
			.state
			.rows
			.lock()
			.unwrap()
			.clone()
			.unwrap_or_else(|| self.state.run.lock().unwrap().clone().into_iter().collect());
		Ok(stored.into_iter().find(|row| {
			row.metadata.id == candidate.metadata.id
				&& row.metadata.revision == candidate.metadata.revision
		}))
	}
	async fn completion_review_decided(&mut self, _: Uuid) -> Result<bool> {
		Ok(self.state.review_decided.load(Ordering::Acquire))
	}
	async fn human_answered(&mut self, _: Uuid) -> Result<bool> {
		self.state.record("answered");
		Ok(self.state.answered.load(Ordering::Acquire))
	}
	async fn input_after(
		&mut self,
		_: Uuid,
		seq: i64,
		_: aidash_domain::run_input::InputWakeFilter,
	) -> Result<bool> {
		self.state.record(format!("input_after:{seq}"));
		Ok(self.state.input.load(Ordering::Acquire))
	}
	async fn profile_hold_resolved(
		&mut self,
		run: Uuid,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<bool> {
		self.state
			.record(format!("profile_hold:{run}:{hold_id}:{hold_generation}"));
		Ok(self.state.operation_done.load(Ordering::Acquire))
	}
	async fn external_agent_allowance_released(
		&mut self,
		_: Uuid,
		operation: Uuid,
	) -> Result<Option<bool>> {
		assert_eq!(operation, Uuid::from_u128(5));
		Ok(*self.state.allowance_released.lock().unwrap())
	}
	async fn operation_finished(&mut self, _: Uuid, _: Uuid) -> Result<bool> {
		Ok(self.state.operation_done.load(Ordering::Acquire))
	}
	async fn next_wait_event(
		&mut self,
		_: Uuid,
		_: i64,
		filter: &aidash_domain::WaitFilter,
	) -> Result<Option<DateTime<Utc>>> {
		Ok(if filter.tasks().is_none() {
			*self.state.thread_event.lock().unwrap()
		} else {
			*self.state.team_event.lock().unwrap()
		})
	}
	async fn outage_turn(&mut self, _: Uuid, id: &str, _: DateTime<Utc>) -> Result<OutageTurn> {
		self.state.record(format!("outage_turn:{id}"));
		Ok(self.state.outage_turn.lock().unwrap().clone())
	}
	async fn approval(&mut self, _: Uuid) -> Result<Option<Approval>> {
		self.state.record("approval");
		Ok(self
			.state
			.approval
			.lock()
			.unwrap()
			.as_ref()
			.map(|approval| Approval {
				state: approval.state,
				expires_at: approval.expires_at,
			}))
	}
	async fn dependencies_ready(&mut self, _: Uuid) -> Result<bool> {
		self.state.record("dependencies");
		Ok(self.state.dependencies.load(Ordering::Acquire))
	}
	async fn lease(
		&mut self,
		run: &Run,
		token: Uuid,
		seconds: i32,
		_: &str,
	) -> Result<Option<Run>> {
		self.state.record("lease");
		if !self.state.claimable.load(Ordering::Acquire) {
			return Ok(None);
		}
		let mut run = run.clone();
		run.lease_owner = Some(token);
		self.state.leases.lock().unwrap().insert(
			run.id,
			self.state.now + chrono::Duration::seconds(seconds.into()),
		);
		run.revision += 1;
		Ok(Some(run))
	}
	async fn repair_lease(
		&mut self,
		run: &RunMetadata,
		_: Uuid,
		_: i32,
	) -> Result<Option<RunMetadata>> {
		self.state.record("repair_lease");
		Ok(self
			.state
			.repairable
			.load(Ordering::Acquire)
			.then(|| run.clone()))
	}
	async fn invalid_state(
		&mut self,
		_: &RunMetadata,
		_: Uuid,
		state: &RunState,
		reason: &str,
		node: &str,
	) -> Result<()> {
		assert_eq!(node, "aidash://home");
		assert_eq!(reason, "invalid execution context");
		assert!(
			matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Failed, .. }))
		);
		self.state.record("invalid_state");
		Ok(())
	}
	async fn crash_loop(
		&mut self,
		_: &RunMetadata,
		_: Uuid,
		state: &RunState,
		reason: &str,
		_: &str,
		lease_recoveries: u32,
	) -> Result<()> {
		assert!(
			matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Failed, .. }))
		);
		self.state
			.record(format!("crash_loop:{lease_recoveries}:{reason}"));
		Ok(())
	}
	async fn cancel_unloadable(
		&mut self,
		_: &RunMetadata,
		_: Uuid,
		state: &RunState,
	) -> Result<()> {
		assert!(
			matches!(state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Cancelled, .. }))
		);
		self.state.record("cancel_unloadable");
		Ok(())
	}
}
#[async_trait]
impl ClaimScope for Scope {
	async fn lock_run(&mut self, _: Uuid) -> Result<Option<RawRun>> {
		self.state.record("lock_run");
		Ok(self.state.run.lock().unwrap().clone())
	}
	async fn read_run(&mut self, _: Uuid) -> Result<RawRun> {
		self.state.record("read_run");
		Ok(self.state.run.lock().unwrap().clone().unwrap())
	}
	async fn lock_obligation(&mut self, id: Uuid) -> Result<Option<Obligation>> {
		self.state.record("lock_obligation");
		if *self.state.busy_obligation.lock().unwrap() == Some(id) {
			return Err(crate::Error::ActivationObligationBusy);
		}
		Ok(self.state.obligation.lock().unwrap().clone())
	}
	async fn newer_transition(&mut self, _: &Obligation, _: &RawRun) -> Result<bool> {
		self.state.record("newer");
		Ok(self.state.newer.load(Ordering::Acquire))
	}
	async fn settle(&mut self, _: Uuid, reason: &str) -> Result<()> {
		self.state.record(format!("settle:{reason}"));
		Ok(())
	}
	async fn record_claim(&mut self, _: Uuid, _: &Run, _: Uuid, _: i32) -> Result<()> {
		self.state.record("record_claim");
		Ok(())
	}
	async fn defer(&mut self, _: Uuid, due: Option<DateTime<Utc>>) -> Result<()> {
		self.state.record("defer");
		self.state.deferred.lock().unwrap().push(due);
		Ok(())
	}
}
struct Visibility(Arc<State>);
impl Drop for Visibility {
	fn drop(&mut self) {
		self.0.visibility.fetch_sub(1, Ordering::AcqRel);
		self.0.record("visibility_drop");
	}
}
#[async_trait]
impl VisibilityScope for Visibility {
	async fn advance(self: Box<Self>, _: &mut crate::OutsideTx, _: Run, _: Uuid) -> Result<()> {
		assert_eq!(self.0.visibility.load(Ordering::Acquire), 1);
		assert!(self.0.committed.load(Ordering::Acquire));
		self.0.record("advance");
		Ok(())
	}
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
		_outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn VisibilityScope>> {
		self.0.record("visibility");
		self.0.visibility.fetch_add(1, Ordering::AcqRel);
		Ok(Box::new(Visibility(self.0.clone())))
	}
	async fn claim_envelope(
		&self,
		_: &mut crate::OutsideTx,
		envelope: &Envelope,
	) -> Result<Handoff> {
		self.0.record("scope");
		let mut scope = Scope {
			state: self.0.clone(),
			committed: false,
		};
		let handoff =
			claim_with_scope(&mut scope, self.node_id(), self.lease_seconds(), envelope).await?;
		if !matches!(handoff, Handoff::Invalid) {
			self.0.record("commit");
			if self.0.commit_error.load(Ordering::Acquire) {
				self.0.record("rollback");
				return Err(crate::Error::TransactionPending);
			}
			scope.committed = true;
			self.0.committed.store(true, Ordering::Release);
		}
		Ok(handoff)
	}
	async fn recover(&self, _: &mut crate::OutsideTx) -> Result<Option<(Run, Uuid)>> {
		self.0.record("recover");
		Ok(None)
	}
	async fn reconcile(
		&self,
		_: &mut crate::OutsideTx,
		_: RecoveryCursor,
	) -> Result<ReconcilePage> {
		Ok(ReconcilePage {
			inserted: 0,
			next: None,
		})
	}
	async fn publish_batch(
		&self,
		_: &mut crate::OutsideTx,
		_: Uuid,
		position: Option<StreamPosition>,
	) -> Result<Vec<Obligation>> {
		assert_eq!(self.0.visibility.load(Ordering::Acquire), 1);
		self.0.record(format!(
			"publish_batch:{}",
			position.map_or(-1, |p| p.first_sequence as i64)
		));
		Ok(self.0.publications.lock().unwrap().clone())
	}
	async fn published(
		&self,
		_: &mut crate::OutsideTx,
		row: &Obligation,
		_: Uuid,
		sequence: u64,
		stream: Option<DateTime<Utc>>,
	) -> Result<()> {
		assert_eq!(self.0.visibility.load(Ordering::Acquire), 0);
		assert_eq!(sequence, 100 + row.publication_epoch as u64);
		assert_eq!(stream, Some(stream_created()));
		if *self.0.busy_obligation.lock().unwrap() == Some(row.id) {
			return Err(crate::Error::ActivationObligationBusy);
		}
		self.0
			.record(format!("published:{}", row.publication_epoch));
		Ok(())
	}
	async fn quarantine(
		&self,
		_: &mut crate::OutsideTx,
		_: &[u8],
		reason: QuarantineReason,
		sequence: Option<u64>,
	) -> Result<()> {
		assert_eq!(sequence, Some(11));
		self.0.record(format!("quarantine:{}", reason.as_str()));
		if self.0.quarantine_error.load(Ordering::Acquire) {
			Err(crate::Error::Internal("storage unavailable".into()))
		} else {
			Ok(())
		}
	}
	async fn observe(&self, _: &mut crate::OutsideTx) -> Result<()> {
		Ok(())
	}
}
struct Delivery {
	state: Arc<State>,
	payload: Vec<u8>,
	ack_error: bool,
}
fn delivery(repository: &Repository) -> Delivery {
	Delivery {
		state: repository.0.clone(),
		payload: serde_json::to_vec(
			&repository
				.0
				.obligation
				.lock()
				.unwrap()
				.as_ref()
				.unwrap()
				.envelope(repository.node_id()),
		)
		.unwrap(),
		ack_error: false,
	}
}
#[async_trait]
impl ActivationDelivery for Delivery {
	fn payload(&self) -> &[u8] {
		&self.payload
	}
	fn sequence(&self) -> Option<u64> {
		Some(11)
	}
	async fn acknowledge(&self) -> Result<()> {
		assert!(self.state.committed.load(Ordering::Acquire));
		assert_eq!(self.state.visibility.load(Ordering::Acquire), 1);
		self.state.record("ack");
		if self.ack_error {
			Err(unavailable())
		} else {
			Ok(())
		}
	}
	async fn defer(&self) -> Result<()> {
		assert!(!self.state.committed.load(Ordering::Acquire));
		self.state.record("nak");
		Ok(())
	}
	async fn discard(&self) -> Result<()> {
		self.state.record("term");
		Ok(())
	}
}

#[rstest]
#[case::ack_success(false)]
#[case::ack_failure(true)]
#[tokio::test]
async fn committed_lease_advances_even_when_ack_fails(
	repository: Repository,
	#[case] ack_error: bool,
) {
	// Arrange
	let mut message = delivery(&repository);
	message.ack_error = ack_error;
	// Act
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			receive(outside, &repository, &message, || {
				repository.0.record("progress")
			})
			.await
		},
	))
	.await
	.unwrap();
	let (run, token, visibility) = result.claimed.unwrap();
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| visibility.advance(outside, *run, token).await,
	))
	.await
	.unwrap();
	// Assert
	assert_eq!(result.ack_failed, ack_error);
	assert!(result.progressed);
	let events = repository.0.events.lock().unwrap();
	let position = |event: &str| events.iter().position(|e| e == event).unwrap();
	assert!(position("lock_run") < position("lock_obligation"));
	assert!(position("lease") < position("record_claim"));
	assert!(position("record_claim") < position("commit"));
	assert!(position("commit") < position("progress"));
	assert!(position("progress") < position("ack"));
	assert!(position("ack") < position("advance"));
	assert!(position("advance") < position("visibility_drop"));
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
}

#[rstest]
#[tokio::test]
async fn unknown_commit_is_nacked_without_ack_or_effect(repository: Repository) {
	// Arrange
	repository.0.commit_error.store(true, Ordering::Release);
	// Act
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			receive(outside, &repository, &delivery(&repository), || {
				repository.0.record("progress")
			})
			.await
		},
	))
	.await;
	// Assert
	assert!(matches!(result, Err(crate::Error::TransactionPending)));
	let events = repository.0.events.lock().unwrap();
	assert!(events.iter().any(|e| e == "nak"));
	assert!(events.iter().any(|e| e == "rollback"));
	assert!(
		!events
			.iter()
			.any(|e| matches!(e.as_str(), "progress" | "ack" | "advance"))
	);
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
}

#[rstest]
#[case::stored(false)]
#[case::storage_failure(true)]
#[tokio::test]
async fn quarantine_is_durable_before_term(repository: Repository, #[case] storage_failure: bool) {
	// Arrange
	let mut message = delivery(&repository);
	message.payload = b"not JSON".to_vec();
	repository
		.0
		.quarantine_error
		.store(storage_failure, Ordering::Release);
	// Act
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			receive(outside, &repository, &message, || {
				repository.0.record("progress")
			})
			.await
		},
	))
	.await;
	// Assert
	assert_eq!(result.is_err(), storage_failure);
	let events = repository.0.events.lock().unwrap();
	assert_eq!(events[0], "quarantine:malformed");
	assert_eq!(events.iter().any(|e| e == "term"), !storage_failure);
	assert!(
		!events
			.iter()
			.any(|e| matches!(e.as_str(), "scope" | "visibility" | "ack"))
	);
}

#[rstest]
#[case::claimed("claimed")]
#[case::settled("settled")]
#[case::deferred("deferred")]
#[tokio::test]
async fn recorded_redelivery_never_releases_another_execution(
	repository: Repository,
	#[case] state: &str,
) {
	// Arrange
	repository
		.0
		.obligation
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.state = state.into();
	// Act
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| receive(outside, &repository, &delivery(&repository), || {}).await,
	))
	.await
	.unwrap();
	// Assert
	assert!(result.claimed.is_none());
	assert!(result.progressed);
	let events = repository.0.events.lock().unwrap();
	assert!(events.iter().any(|e| e == "ack"));
	assert!(
		!events
			.iter()
			.any(|e| matches!(e.as_str(), "lease" | "advance" | "defer"))
	);
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
}

#[rstest]
#[tokio::test]
async fn supersession_requires_a_newer_durable_obligation(repository: Repository) {
	// Arrange
	repository
		.0
		.obligation
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.run_revision = 6;
	repository.0.newer.store(true, Ordering::Release);
	// Act
	let envelope = repository
		.0
		.obligation
		.lock()
		.unwrap()
		.as_ref()
		.unwrap()
		.envelope(repository.node_id());
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| claim(outside, &repository, &envelope).await,
	))
	.await
	.unwrap();
	// Assert
	assert!(matches!(result, Handoff::Recorded));
	let events = repository.0.events.lock().unwrap();
	assert!(events.iter().any(|e| e == "settle:newer_transition"));
	assert!(!events.iter().any(|e| e == "lease"));
}

#[rstest]
#[case::paused(RunControl::Paused, false, None)]
#[case::cancelled(RunControl::Cancelled, false, Some(0))]
#[case::live_owner(RunControl::Active, true, Some(60))]
#[tokio::test]
async fn ownership_and_control_precede_state_decoding(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] control: RunControl,
	#[case] owned: bool,
	#[case] expected: Option<i64>,
) {
	// Arrange
	let mut row = raw(now);
	row.metadata.control = control;
	row.context = serde_json::json!("broken");
	row.pending = serde_json::json!("broken");
	if owned {
		row.metadata.lease_owner = Some(Uuid::new_v4());
		repository
			.0
			.leases
			.lock()
			.unwrap()
			.insert(row.metadata.id, now + chrono::Duration::seconds(60));
	}
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	// Act
	let result = due(&mut scope, &row, now, repository.node_id())
		.await
		.unwrap();
	// Assert
	assert_eq!(
		result,
		expected.map(|seconds| now + chrono::Duration::seconds(seconds))
	);
	assert!(repository.0.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::fenced(true)]
#[case::lost_fence(false)]
#[tokio::test]
async fn malformed_context_requires_a_repair_lease_before_writes(
	repository: Repository,
	#[case] repairable: bool,
) {
	// Arrange
	repository.0.run.lock().unwrap().as_mut().unwrap().context = serde_json::json!(null);
	repository.0.repairable.store(repairable, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	// Act
	let result = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap();
	// Assert
	assert!(result.is_none());
	let events = repository.0.events.lock().unwrap();
	assert!(events.iter().any(|e| e == "repair_lease"));
	assert_eq!(events.iter().any(|e| e == "invalid_state"), repairable);
	assert!(!events.iter().any(|e| e == "lease"));
}

#[rstest]
#[case::full_batch(128, true)]
#[case::last_batch(127, false)]
#[tokio::test]
async fn blocked_recovery_rows_advance_the_keyset_cursor(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] count: usize,
	#[case] more: bool,
) {
	// Arrange
	let rows: Vec<_> = (1..=count)
		.map(|index| {
			let mut row = raw(now);
			row.metadata.id = Uuid::from_u128(index as u128);
			row.metadata.control = RunControl::Paused;
			row
		})
		.collect();
	let last = rows.last().unwrap().metadata.id;
	*repository.0.rows.lock().unwrap() = Some(rows);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let mut cursor = None;
	// Act
	let result = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut cursor,
	)
	.await
	.unwrap();
	// Assert
	assert!(result.is_none());
	assert_eq!(cursor, more.then_some((now, last)));
}

#[rstest]
#[tokio::test]
async fn failure_delivery_remains_outside_normal_leasing(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.context = serde_json::json!(null);
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: now,
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	*repository.0.run.lock().unwrap() = Some(row);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	// Act
	let result = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap();
	// Assert
	assert!(result.is_none());
	assert!(
		!repository
			.0
			.events
			.lock()
			.unwrap()
			.iter()
			.any(|e| matches!(e.as_str(), "repair_lease" | "lease"))
	);
}

struct SendGuard<'a>(&'a AtomicUsize);
impl Drop for SendGuard<'_> {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::AcqRel);
	}
}
struct Transport {
	state: Arc<State>,
	in_flight: AtomicUsize,
	peak: AtomicUsize,
	backpressure: bool,
}
#[async_trait]
impl ActivationTransport for Transport {
	fn disconnected(&self) -> bool {
		false
	}
	fn connected(&self) -> bool {
		true
	}
	async fn publish(&self, _: &Envelope, epoch: i64) -> Result<Publish> {
		assert_eq!(self.state.visibility.load(Ordering::Acquire), 0);
		let active = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
		self.peak.fetch_max(active, Ordering::AcqRel);
		let _send = SendGuard(&self.in_flight);
		tokio::time::sleep(Duration::from_millis(1)).await;
		Ok(if self.backpressure && epoch == 1 {
			Publish::Backpressured
		} else {
			Publish::Stored {
				sequence: 100 + epoch as u64,
			}
		})
	}
	async fn status(&self) -> Result<StreamStatus> {
		Err(crate::Error::Invalid("unexpected status".into()))
	}
	async fn fetch(&self) -> Result<Option<Box<dyn ActivationDelivery>>> {
		Err(crate::Error::Invalid("unexpected pull".into()))
	}
}

#[rstest]
#[tokio::test]
async fn backpressure_retains_unaccepted_rows_and_sends_at_most_eight(repository: Repository) {
	// Arrange
	let original = repository.0.obligation.lock().unwrap().clone().unwrap();
	*repository.0.publications.lock().unwrap() = (1..=20)
		.map(|epoch| Obligation {
			publication_epoch: epoch,
			..original.clone()
		})
		.collect();
	let transport = Arc::new(Transport {
		state: repository.0.clone(),
		in_flight: AtomicUsize::new(0),
		peak: AtomicUsize::new(0),
		backpressure: true,
	});
	let repository = Arc::new(repository);
	// Act
	let position = StreamPosition {
		created: stream_created(),
		first_sequence: 7,
	};
	let repo_port: Arc<dyn ActivationRepository> = repository.clone();
	let transport_port: Arc<dyn ActivationTransport> = transport.clone();
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| publish(outside, repo_port, transport_port, Some(position)).await,
	))
	.await
	.unwrap();
	// Assert
	assert!(matches!(result, Publication::Backpressured));
	assert_eq!(transport.peak.load(Ordering::Acquire), 8);
	let events = repository.0.events.lock().unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|e| e.starts_with("published:"))
			.count(),
		19
	);
	assert!(!events.iter().any(|e| e == "published:1"));
	assert!(events.iter().any(|e| e == "publish_batch:7"));
	assert_eq!(repository.0.visibility.load(Ordering::Acquire), 0);
}

/// The creation time the publication tests report for the activation stream.
fn stream_created() -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

#[rstest]
#[case::first(0, false)]
#[case::waited_behind_isolation(1, false)]
#[case::fifth(5, false)]
#[case::sixth(6, true)]
#[tokio::test]
async fn consecutive_lease_recoveries_are_bounded(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] count: u32,
	#[case] fails: bool,
) {
	let mut row = raw(now);
	row.metadata.lease_owner = Some(Uuid::new_v4());
	repository
		.0
		.leases
		.lock()
		.unwrap()
		.insert(row.metadata.id, now);
	row.pending["recovery"]["lease_recoveries"] = serde_json::json!(count);
	*repository.0.run.lock().unwrap() = Some(row);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap();
	let events = repository.0.events.lock().unwrap();
	if fails {
		assert!(claimed.is_none());
		assert!(events.iter().any(|event| event == "repair_lease"));
		assert!(events.iter().any(|event| event == "crash_loop:5:This step was taken over from its worker 5 times in a row because the worker stopped, stalled or was cut off from the database, so Aidash stopped retrying it."));
		assert!(!events.iter().any(|event| event == "lease"));
	} else {
		// Only the first recovery is charged at claim; an Isolated Step charges
		// the later ones itself once it holds the gate.
		assert_eq!(claimed.unwrap().recovery.lease_recoveries, count.max(1));
		assert!(events.iter().any(|event| event == "lease"));
	}
}

/// A Tenant may set its own limit from 1 to 20 (#1009).
#[rstest]
#[case::within_the_limit(2, false)]
#[case::above_the_limit(3, true)]
#[tokio::test]
async fn a_tenant_sets_its_own_lease_recovery_limit(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] count: u32,
	#[case] fails: bool,
) {
	*repository.0.lease_recovery_limit.lock().unwrap() = Some(2);
	let mut row = raw(now);
	row.metadata.lease_owner = Some(Uuid::new_v4());
	repository
		.0
		.leases
		.lock()
		.unwrap()
		.insert(row.metadata.id, now);
	row.pending["recovery"]["lease_recoveries"] = serde_json::json!(count);
	*repository.0.run.lock().unwrap() = Some(row);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap();
	let events = repository.0.events.lock().unwrap();
	assert_eq!(claimed.is_none(), fails);
	assert_eq!(
		events.iter().any(|event| event
			.starts_with("crash_loop:2:This step was taken over from its worker 2 times in a row")),
		fails
	);
}

#[rstest]
#[tokio::test]
async fn cancelled_run_bypasses_crash_loop_bound(repository: Repository, now: DateTime<Utc>) {
	let mut row = raw(now);
	row.metadata.lease_owner = Some(Uuid::new_v4());
	row.metadata.control = RunControl::Cancelled;
	row.pending["recovery"]["lease_recoveries"] = serde_json::json!(LEASE_RECOVERY_LIMIT + 1);
	*repository.0.run.lock().unwrap() = Some(row);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(claimed.control, RunControl::Cancelled);
}

/// Right after a database outage, a Run whose expired lease still names an owner
/// is left for that owner to renew; Runs with no owner and cancelled Runs are
/// claimed as before, and once the hold ends the Run is recovered (#786).
#[rstest]
#[case::owned_during_hold(true, RunControl::Active, true, false)]
#[case::ownerless_during_hold(false, RunControl::Active, true, true)]
#[case::cancelled_during_hold(true, RunControl::Cancelled, true, true)]
#[case::owned_after_hold(true, RunControl::Active, false, true)]
#[tokio::test]
async fn an_expired_lease_is_left_to_its_owner_after_an_outage(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] owned: bool,
	#[case] control: RunControl,
	#[case] holds: bool,
	#[case] claims: bool,
) {
	// Arrange
	let mut row = raw(now);
	if owned {
		row.metadata.lease_owner = Some(Uuid::new_v4());
		repository
			.0
			.leases
			.lock()
			.unwrap()
			.insert(row.metadata.id, now - chrono::Duration::seconds(5));
	}
	row.metadata.control = control;
	*repository.0.run.lock().unwrap() = Some(row);
	repository
		.0
		.holds_recoveries
		.store(holds, Ordering::Release);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	// Act
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap();
	// Assert
	assert_eq!(claimed.is_some(), claims);
	let events = repository.0.events.lock().unwrap();
	assert_eq!(events.iter().any(|event| event == "lease"), claims);
	if owned && control == RunControl::Active && claims {
		assert_eq!(claimed.unwrap().recovery.lease_recoveries, 1);
	}
}

/// A notification for a Run left to its owner comes back after one lease period
/// instead of being renotified at once, which would spin for the whole hold.
#[rstest]
#[tokio::test]
async fn a_notification_for_a_held_run_comes_back_after_the_hold(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange
	let mut row = raw(now);
	row.metadata.lease_owner = Some(Uuid::new_v4());
	repository
		.0
		.leases
		.lock()
		.unwrap()
		.insert(row.metadata.id, now - chrono::Duration::seconds(5));
	*repository.0.run.lock().unwrap() = Some(row);
	repository.0.holds_recoveries.store(true, Ordering::Release);
	let envelope = repository
		.0
		.obligation
		.lock()
		.unwrap()
		.as_ref()
		.unwrap()
		.envelope(repository.node_id());
	// Act
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| claim(outside, &repository, &envelope).await,
	))
	.await
	.unwrap();
	// Assert
	assert!(matches!(result, Handoff::Recorded));
	assert!(
		!repository
			.0
			.events
			.lock()
			.unwrap()
			.iter()
			.any(|e| e == "lease")
	);
	assert_eq!(
		*repository.0.deferred.lock().unwrap(),
		vec![Some(now + chrono::Duration::seconds(30))]
	);
}

#[rstest]
#[case::turn_now(Some("outage-1"), OutageTurn::Now, 0)]
#[case::representative_due(
	Some("outage-1"),
	OutageTurn::At {
		due: DateTime::from_timestamp(1_791_072_060, 0).unwrap(),
		kind: "Provider".into(),
	},
	60
)]
#[case::representative_retry_after_the_outage_bound(
	Some("outage-1"),
	OutageTurn::At {
		due: DateTime::from_timestamp(1_991_072_060, 0).unwrap(),
		kind: "Provider".into(),
	},
	24 * 3600
)]
#[case::not_turn_uses_safety_net(
	Some("outage-1"),
	OutageTurn::Wait { kind: "Provider".into() },
	3600
)]
#[case::uncoordinated_uses_wake_at(None, OutageTurn::Now, 3600)]
#[tokio::test]
async fn outage_wait_due_checks_outage_turn_or_falls_back_to_wake_at(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] outage_id: Option<&str>,
	#[case] turn: OutageTurn,
	#[case] expected_seconds: i64,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Outage {
			service: "Provider".into(),
			started_at: now,
			wake_at: now + chrono::Duration::seconds(3600),
			cadence: aidash_domain::run_state::OutageCadence::PlanAllowance,
			cause: Some("plan_allowance".into()),
			asked: None,
			outage_id: outage_id.map(str::to_owned),
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	*repository.0.outage_turn.lock().unwrap() = turn;
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let expected = match expected_seconds {
		60 => DateTime::from_timestamp(1_791_072_060, 0).unwrap(),
		seconds => now + chrono::Duration::seconds(seconds),
	};
	assert_eq!(
		due(&mut scope, &row, now, repository.node_id())
			.await
			.unwrap(),
		Some(expected)
	);
}

#[rstest]
#[tokio::test]
async fn futile_outage_claim_defers_without_leasing_the_run(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let mut row = raw(now);
	row.metadata.phase = RunPhase::Waiting;
	let wake_at = now + chrono::Duration::hours(1);
	row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Outage {
			service: "ChatGPT plan usage limit".into(),
			started_at: now,
			wake_at,
			cadence: aidash_domain::run_state::OutageCadence::PlanAllowance,
			cause: Some("plan_allowance".into()),
			asked: None,
			outage_id: Some("outage-1".into()),
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	*repository.0.run.lock().unwrap() = Some(row);
	*repository.0.outage_turn.lock().unwrap() = OutageTurn::Wait {
		kind: "Provider".into(),
	};
	let mut obligation = repository.0.obligation.lock().unwrap().take().unwrap();
	obligation.reason = "outage".into();
	let envelope = obligation.envelope(repository.node_id());
	*repository.0.obligation.lock().unwrap() = Some(obligation);

	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| claim(outside, &repository, &envelope).await,
	))
	.await
	.unwrap();
	assert!(matches!(result, Handoff::Recorded));
	let events = repository.0.events.lock().unwrap();
	assert!(!events.iter().any(|e| e == "lease"));
	assert!(!events.iter().any(|e| e == "record_claim"));
	assert!(events.iter().any(|e| e == "defer"));
	assert_eq!(*repository.0.deferred.lock().unwrap(), vec![Some(wake_at)]);
}

#[rstest]
#[tokio::test]
async fn sweep_busy_obligation_defers_without_ack_then_claims_the_same_delivery(
	repository: Repository,
) {
	let message = delivery(&repository);
	let id = repository.0.obligation.lock().unwrap().as_ref().unwrap().id;
	*repository.0.busy_obligation.lock().unwrap() = Some(id);
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			receive(outside, &repository, &message, || {
				panic!("no claim committed")
			})
			.await
		},
	))
	.await;
	assert!(matches!(
		result,
		Err(crate::Error::ActivationObligationBusy)
	));
	{
		let events = repository.0.events.lock().unwrap();
		assert!(events.iter().any(|e| e == "rollback"));
		assert!(events.iter().any(|e| e == "nak"));
		assert!(
			!events
				.iter()
				.any(|e| matches!(e.as_str(), "ack" | "lease" | "commit" | "advance"))
		);
	}
	*repository.0.busy_obligation.lock().unwrap() = None;
	let retry = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			receive(outside, &repository, &message, || {
				repository.0.record("progress")
			})
			.await
		},
	))
	.await
	.unwrap();
	assert!(retry.claimed.is_some());
	let events = repository.0.events.lock().unwrap();
	assert_eq!(events.iter().filter(|e| e.as_str() == "ack").count(), 1);
}

#[rstest]
#[tokio::test]
async fn sweep_busy_publish_receipt_preserves_the_epoch_and_drains_sibling_sends(
	repository: Repository,
) {
	let first = repository.0.obligation.lock().unwrap().clone().unwrap();
	let second = Obligation {
		id: Uuid::new_v4(),
		publication_epoch: 4,
		..first.clone()
	};
	*repository.0.publications.lock().unwrap() = vec![first.clone(), second];
	*repository.0.busy_obligation.lock().unwrap() = Some(first.id);
	let transport = Arc::new(Transport {
		state: repository.0.clone(),
		in_flight: AtomicUsize::new(0),
		peak: AtomicUsize::new(0),
		backpressure: false,
	});
	let repository = Arc::new(repository);
	let position = StreamPosition {
		created: stream_created(),
		first_sequence: 7,
	};
	let repo_port: Arc<dyn ActivationRepository> = repository.clone();
	let transport_port: Arc<dyn ActivationTransport> = transport.clone();
	let result = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| publish(outside, repo_port, transport_port, Some(position)).await,
	))
	.await
	.unwrap();
	assert!(matches!(result, Publication::Published(1)));
	{
		let events = repository.0.events.lock().unwrap();
		assert!(events.iter().any(|e| e == "published:4"));
		assert!(!events.iter().any(|e| e == "published:3"));
	}
	*repository.0.busy_obligation.lock().unwrap() = None;
	*repository.0.publications.lock().unwrap() = vec![first];
	let repo_port: Arc<dyn ActivationRepository> = repository.clone();
	let transport_port: Arc<dyn ActivationTransport> = transport.clone();
	let retry = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| publish(outside, repo_port, transport_port, Some(position)).await,
	))
	.await
	.unwrap();
	assert!(matches!(retry, Publication::Published(1)));
	let events = repository.0.events.lock().unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|e| e.as_str() == "published:3")
			.count(),
		1
	);
}

#[rstest]
#[tokio::test]
async fn waiting_runs_are_never_locked_while_checking_due_and_only_due_run_is_locked(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: an un-due WAITING Run precedes a due READY Run.
	let mut waiting = raw(now);
	waiting.metadata.id = Uuid::from_u128(10);
	waiting.metadata.phase = RunPhase::Waiting;
	waiting.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: now + chrono::Duration::hours(1),
			cursor: 0,
			resume: aidash_domain::ResumeState::ToolCall(Box::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut ready = raw(now);
	ready.metadata.id = Uuid::from_u128(11);
	*repository.0.rows.lock().unwrap() = Some(vec![waiting.clone(), ready.clone()]);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};

	// Act
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut None,
	)
	.await
	.unwrap()
	.unwrap();

	// Assert: only the chosen READY Run is locked; the un-due WAITING Run is not.
	assert_eq!(claimed.id, ready.metadata.id);
	let events = repository.0.events.lock().unwrap();
	assert!(
		!events
			.iter()
			.any(|e| e == &format!("lock_candidate:{}", waiting.metadata.id))
	);
	assert!(
		events
			.iter()
			.any(|e| e == &format!("lock_candidate:{}", ready.metadata.id))
	);
}

#[rstest]
#[tokio::test]
async fn locked_full_page_stops_when_next_scan_returns_only_already_seen_runs(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: a full 128-row READY page where every candidate is locked and the
	// fake ignores cursors (simulating a vanished cursor restarting from the front).
	let rows: Vec<_> = (1..=128)
		.map(|index| {
			let mut row = raw(now);
			row.metadata.id = Uuid::from_u128(index as u128);
			row
		})
		.collect();
	{
		let mut locked = repository.0.locked_candidates.lock().unwrap();
		for row in &rows {
			locked.insert(row.metadata.id);
		}
	}
	*repository.0.rows.lock().unwrap() = Some(rows);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	let mut cursor = None;

	// Act
	let claimed = lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		repository.node_id(),
		&mut cursor,
	)
	.await
	.unwrap();

	// Assert: stops after the duplicate page instead of looping forever.
	assert!(claimed.is_none());
	assert_eq!(cursor, None);
	let events = repository.0.events.lock().unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|e| e.as_str() == "candidates:all")
			.count(),
		2
	);
}
/// Offers one page per call, whatever the cursor is.
struct PagedDiscovery {
	pages: Vec<Vec<RawRun>>,
	calls: usize,
	earliest: Option<DateTime<Utc>>,
}
#[async_trait]
impl DiscoveryScope for PagedDiscovery {
	async fn now(&mut self) -> Result<DateTime<Utc>> {
		Ok("2026-10-04T00:00:00Z".parse().unwrap())
	}
	async fn lease_until(&mut self, _: Uuid) -> Result<Option<DateTime<Utc>>> {
		Ok(None)
	}
	async fn candidates(&mut self, _: RecoveryCursor) -> Result<Vec<RawRun>> {
		let page = self.pages.get(self.calls).cloned().unwrap_or_default();
		self.calls += 1;
		Ok(page)
	}
	async fn earliest_future_wake(&mut self, _: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
		Ok(self.earliest)
	}
	async fn placement_eligible(&mut self, _: Uuid, _: Uuid, _: DateTime<Utc>) -> Result<bool> {
		Ok(true)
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
	) -> Result<Option<DateTime<Utc>>> {
		Ok(None)
	}
	async fn approval(&mut self, _: Uuid) -> Result<Option<Approval>> {
		Ok(None)
	}
	async fn dependencies_ready(&mut self, _: Uuid) -> Result<bool> {
		Ok(false)
	}
}

#[rstest]
#[case::new_round(false)]
#[case::rewound(true)]
#[tokio::test]
async fn discover_reports_earliest_future_wake_and_bounds_lookahead(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] rewound: bool,
) {
	let future_run = |id: u128, mins: i64| {
		let mut r = raw(now);
		r.metadata.id = Uuid::from_u128(id);
		r.metadata.phase = RunPhase::Waiting;
		r.pending = aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: now + chrono::Duration::minutes(mins),
				resume: aidash_domain::ResumeState::Ready(ReadyState {}),
			})),
			&Default::default(),
		)
		.unwrap();
		r
	};
	let page1: Vec<_> = (1..=128).map(|i| future_run(i, 60)).collect();
	let page2: Vec<_> = (129..=256).map(|i| future_run(i, 15)).collect();
	let page3 = vec![raw(now)];
	let mut scope = PagedDiscovery {
		pages: vec![page1, page2, page3],
		calls: 0,
		earliest: Some(now + chrono::Duration::minutes(5)),
	};

	let batch = discover(
		&mut scope,
		repository.node_id(),
		None,
		rewound.then_some(now),
	)
	.await
	.unwrap();
	assert!(batch.candidates.is_empty());
	// Bounded lookahead reads at most 1 + DISCOVERY_LOOKAHEAD_PAGES = 2 full nonproductive pages.
	assert_eq!(scope.calls, 1 + DISCOVERY_LOOKAHEAD_PAGES);
	assert_eq!(batch.false_positives, 256);
	assert_eq!(batch.next_wake_at, Some(now + chrono::Duration::minutes(5)));
	assert!(batch.next_cursor.is_some());
}

#[rstest]
#[tokio::test]
async fn claim_discovered_locks_only_chosen_candidate_and_skips_contended(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let target = raw(now);
	*repository.0.rows.lock().unwrap() = Some(vec![target.clone()]);
	let ref_ = CandidateRef {
		id: target.metadata.id,
		revision: target.metadata.revision,
		updated_at: target.metadata.updated_at,
	};
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};
	repository
		.0
		.locked_candidates
		.lock()
		.unwrap()
		.insert(target.metadata.id);
	assert!(matches!(
		claim_discovered(&mut scope, ref_, Uuid::new_v4(), 30, repository.node_id())
			.await
			.unwrap(),
		ClaimAttempt::Skipped
	));
	repository.0.locked_candidates.lock().unwrap().clear();
	let ClaimAttempt::Claimed(claimed) =
		claim_discovered(&mut scope, ref_, Uuid::new_v4(), 30, repository.node_id())
			.await
			.unwrap()
	else {
		panic!("expected claimed run");
	};
	assert_eq!(claimed.id, target.metadata.id);
}

#[rstest]
#[case::empty_event_driven(None, None, None, 60_000, 60_000)]
#[case::empty_fallback(None, None, None, 1_000, 1_000)]
#[case::next_wake_earliest(Some(5_000), Some(12_000), Some(30_000), 60_000, 5_000)]
#[case::activation_due_earliest(Some(20_000), Some(3_000), Some(30_000), 60_000, 3_000)]
#[case::lease_until_earliest(Some(20_000), Some(12_000), Some(2_000), 60_000, 2_000)]
#[case::event_driven_caps_far_future(Some(3_600_000), None, None, 60_000, 60_000)]
#[case::fallback_caps_future_deadline(Some(10_000), None, None, 1_000, 1_000)]
fn bounded_recovery_sleep_picks_earliest_source_and_respects_caps(
	now: DateTime<Utc>,
	#[case] next_wake_ms: Option<i64>,
	#[case] activation_ms: Option<i64>,
	#[case] lease_ms: Option<i64>,
	#[case] cap_ms: u64,
	#[case] expected_ms: u64,
) {
	let offset = |ms: Option<i64>| ms.map(|v| now + chrono::Duration::milliseconds(v));
	let deadlines = WakeDeadlines {
		next_wake_at: offset(next_wake_ms),
		activation_due_at: offset(activation_ms),
		lease_until: offset(lease_ms),
	};
	let sleep = bounded_recovery_sleep(now, deadlines, false, Duration::from_millis(cap_ms));
	assert_eq!(sleep, Duration::from_millis(expected_ms));
}

#[rstest]
#[case::past_due(Some(-5_000), false, 60_000, 250)]
#[case::due_now(Some(0), false, 60_000, 250)]
#[case::too_soon(Some(10), false, 60_000, 250)]
#[case::unclaimable_with_future_deadline(Some(10_000), true, 60_000, 250)]
#[case::short_test_cap_bounds_floor(Some(-1_000), true, 200, 200)]
fn bounded_recovery_sleep_applies_anti_spin_floor(
	now: DateTime<Utc>,
	#[case] next_wake_ms: Option<i64>,
	#[case] unclaimable_due: bool,
	#[case] cap_ms: u64,
	#[case] expected_ms: u64,
) {
	let deadlines = WakeDeadlines {
		next_wake_at: next_wake_ms.map(|v| now + chrono::Duration::milliseconds(v)),
		activation_due_at: None,
		lease_until: None,
	};
	let sleep = bounded_recovery_sleep(
		now,
		deadlines,
		unclaimable_due,
		Duration::from_millis(cap_ms),
	);
	assert_eq!(sleep, Duration::from_millis(expected_ms));
}

#[rstest]
#[tokio::test]
async fn discover_merges_all_wake_deadline_sources(repository: Repository, now: DateTime<Utc>) {
	struct DeadlineDiscovery {
		now: DateTime<Utc>,
		deadlines: WakeDeadlines,
	}
	#[async_trait]
	impl DiscoveryScope for DeadlineDiscovery {
		async fn now(&mut self) -> Result<DateTime<Utc>> {
			Ok(self.now)
		}
		async fn lease_until(&mut self, _: Uuid) -> Result<Option<DateTime<Utc>>> {
			Ok(None)
		}
		async fn candidates(&mut self, _: RecoveryCursor) -> Result<Vec<RawRun>> {
			Ok(Vec::new())
		}
		async fn earliest_future_wake(
			&mut self,
			_: DateTime<Utc>,
		) -> Result<Option<DateTime<Utc>>> {
			Ok(self.deadlines.earliest())
		}
		async fn wake_deadlines(&mut self, _: DateTime<Utc>) -> Result<WakeDeadlines> {
			Ok(self.deadlines)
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
		) -> Result<Option<DateTime<Utc>>> {
			Ok(None)
		}
		async fn approval(&mut self, _: Uuid) -> Result<Option<Approval>> {
			Ok(None)
		}
		async fn dependencies_ready(&mut self, _: Uuid) -> Result<bool> {
			Ok(false)
		}
	}

	let deadlines = WakeDeadlines {
		next_wake_at: Some(now + chrono::Duration::seconds(30)),
		activation_due_at: Some(now + chrono::Duration::seconds(12)),
		lease_until: Some(now + chrono::Duration::seconds(7)),
	};
	let mut scope = DeadlineDiscovery { now, deadlines };

	let batch = discover(&mut scope, repository.node_id(), None, None)
		.await
		.unwrap();

	assert!(batch.candidates.is_empty());
	assert_eq!(batch.now, now);
	assert_eq!(batch.deadlines, deadlines);
	assert_eq!(batch.next_wake_at, deadlines.lease_until);
}

#[rstest]
#[tokio::test]
async fn audit_waiting_walks_multiple_pages_with_independent_cursor(
	repository: Repository,
	now: DateTime<Utc>,
) {
	struct AuditDiscovery {
		now: DateTime<Utc>,
		rows: Vec<RawRun>,
		answered_req: Uuid,
		offered: Vec<Uuid>,
	}
	#[async_trait]
	impl DiscoveryScope for AuditDiscovery {
		async fn offered(&mut self, runs: &[Uuid]) -> Result<Vec<Uuid>> {
			Ok(runs
				.iter()
				.copied()
				.filter(|id| self.offered.contains(id))
				.collect())
		}
		fn capabilities(&self) -> &[PersistedCapability] {
			&[]
		}
		async fn now(&mut self) -> Result<DateTime<Utc>> {
			Ok(self.now)
		}
		async fn lease_until(&mut self, _: Uuid) -> Result<Option<DateTime<Utc>>> {
			Ok(None)
		}
		async fn candidates(&mut self, _: RecoveryCursor) -> Result<Vec<RawRun>> {
			panic!("audit_waiting must not query the normal candidate union");
		}
		async fn earliest_future_wake(
			&mut self,
			_: DateTime<Utc>,
		) -> Result<Option<DateTime<Utc>>> {
			Ok(None)
		}
		async fn waiting_audit_page(&mut self, after: AuditCursor) -> Result<Vec<RawRun>> {
			Ok(self
				.rows
				.iter()
				.filter(|r| after.is_none_or(|cursor| r.metadata.id > cursor))
				.take(RECONCILE_BATCH_SIZE as usize)
				.cloned()
				.collect())
		}
		async fn completion_review_decided(&mut self, id: Uuid) -> Result<bool> {
			Ok(id == self.answered_req)
		}
		async fn human_answered(&mut self, id: Uuid) -> Result<bool> {
			Ok(id == self.answered_req)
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
		) -> Result<Option<DateTime<Utc>>> {
			Ok(None)
		}
		async fn approval(&mut self, _: Uuid) -> Result<Option<Approval>> {
			Ok(None)
		}
		async fn dependencies_ready(&mut self, _: Uuid) -> Result<bool> {
			Ok(false)
		}
	}

	let answered_req = Uuid::from_u128(999);
	let mut rows: Vec<RawRun> = (1..=128)
		.map(|index| {
			let mut row = raw(now);
			row.metadata.id = Uuid::from_u128(index);
			row.metadata.phase = RunPhase::Waiting;
			row.pending = aidash_domain::run_state::encode(
				&RunState::Waiting(Box::new(WaitingState::Timer {
					wake_at: now + chrono::Duration::hours(1),
					resume: aidash_domain::ResumeState::Ready(ReadyState {}),
				})),
				&Default::default(),
			)
			.unwrap();
			row
		})
		.collect();

	// Page 2 holds one overlooked due WAITING row, one failure_delivery row, and one incapable row.
	let mut missed = raw(now);
	missed.metadata.id = Uuid::from_u128(129);
	missed.metadata.phase = RunPhase::Waiting;
	missed.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: answered_req,
			answer_by: None,
			resume: aidash_domain::ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let missed_id = missed.metadata.id;
	rows.push(missed);

	let mut failure_delivery = raw(now);
	failure_delivery.metadata.id = Uuid::from_u128(130);
	failure_delivery.metadata.phase = RunPhase::Waiting;
	failure_delivery.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: now,
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	rows.push(failure_delivery);

	let mut incapable = raw(now);
	incapable.metadata.id = Uuid::from_u128(131);
	incapable.metadata.phase = RunPhase::Waiting;
	incapable.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
			resets_at: Some(now),
			resume: Box::default(),
		})),
		&Default::default(),
	)
	.unwrap();
	rows.push(incapable);

	let mut scope = AuditDiscovery {
		now,
		rows,
		answered_req,
		offered: Vec::new(),
	};

	let first = audit_waiting(&mut scope, repository.node_id(), None)
		.await
		.unwrap();
	assert_eq!(first.scanned, 128);
	assert!(first.missed.is_empty());
	assert_eq!(first.next_cursor, Some(Uuid::from_u128(128)));

	let second = audit_waiting(&mut scope, repository.node_id(), first.next_cursor)
		.await
		.unwrap();
	assert_eq!(second.scanned, 3);
	assert_eq!(second.missed, [missed_id]);
	assert_eq!(second.candidates.len(), 1);
	assert_eq!(second.candidates[0].id, missed_id);
	assert_eq!(second.next_cursor, None);

	// A due Run that recovery offers anyway is claimed, but no producer missed it.
	scope.offered.push(missed_id);
	let ordinary = audit_waiting(&mut scope, repository.node_id(), first.next_cursor)
		.await
		.unwrap();
	assert_eq!(ordinary.candidates.len(), 1);
	assert!(ordinary.missed.is_empty());
}

#[rstest]
#[tokio::test]
async fn a_resumed_scan_passes_over_runs_that_changed_in_its_round(repository: Repository) {
	let round: DateTime<Utc> = "2026-10-03T00:00:00Z".parse().unwrap();
	let run = |id, minutes| {
		let mut run = raw(round + chrono::Duration::minutes(minutes));
		run.metadata.id = Uuid::from_u128(id);
		run
	};
	// Runs 5 and 6 are due again after every step. Run 4 waits in front of the cursor.
	let (older, waiting, busy, busy_too) = (run(4, -3), run(7, -1), run(5, 1), run(6, 2));
	let position = Some((round - chrono::Duration::minutes(2), Uuid::from_u128(5)));
	let ids = |batch: &DiscoveryBatch| -> Vec<Uuid> {
		batch
			.candidates
			.iter()
			.map(|candidate| candidate.id)
			.collect()
	};

	// While older Runs follow the cursor, the round goes on with those alone.
	let mut scope = PagedDiscovery {
		pages: vec![vec![waiting.clone(), busy.clone(), busy_too.clone()]],
		calls: 0,
		earliest: None,
	};
	let batch = discover(&mut scope, repository.node_id(), position, Some(round))
		.await
		.unwrap();
	assert_eq!(ids(&batch), [waiting.metadata.id]);
	assert_eq!(batch.round, round);

	// Then the next round begins at the front, with every due Run.
	let mut scope = PagedDiscovery {
		pages: vec![
			vec![busy.clone(), busy_too.clone()],
			vec![older.clone(), busy.clone(), busy_too.clone()],
		],
		calls: 0,
		earliest: None,
	};
	let batch = discover(&mut scope, repository.node_id(), position, Some(round))
		.await
		.unwrap();
	assert_eq!(
		ids(&batch),
		[older.metadata.id, busy.metadata.id, busy_too.metadata.id]
	);
	assert_eq!(batch.round, batch.now);
}

#[rstest]
#[tokio::test]
async fn a_rewound_scan_offers_new_runs_as_soon_as_other_slots_drain_the_round(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Another slot took the remaining candidate. Only a new arrival is left.
	let arriving = raw(now);
	let mut scope = PagedDiscovery {
		pages: vec![vec![arriving.clone()], vec![arriving.clone()]],
		calls: 0,
		earliest: None,
	};
	let round = now - chrono::Duration::seconds(1);
	let batch = discover(&mut scope, repository.node_id(), None, Some(round))
		.await
		.unwrap();
	assert_eq!(scope.calls, 2);
	assert_eq!(batch.round, now);
	assert_eq!(batch.candidates.len(), 1);
	assert_eq!(batch.candidates[0].id, arriving.metadata.id);
}

#[rstest]
#[tokio::test]
async fn full_pages_of_changed_runs_do_not_hide_the_front(repository: Repository) {
	let round: DateTime<Utc> = "2026-10-03T00:00:00Z".parse().unwrap();
	let page = |first: u128| -> Vec<RawRun> {
		(first..first + RECONCILE_BATCH_SIZE as u128)
			.map(|id| {
				let mut run = raw(round + chrono::Duration::minutes(1));
				run.metadata.id = Uuid::from_u128(id);
				run
			})
			.collect()
	};
	let older = raw(round - chrono::Duration::minutes(1));
	let mut scope = PagedDiscovery {
		pages: vec![page(1_000), page(2_000), vec![older.clone()]],
		calls: 0,
		earliest: None,
	};
	let position = Some((round, Uuid::from_u128(900)));
	let batch = discover(&mut scope, repository.node_id(), position, Some(round))
		.await
		.unwrap();
	assert_eq!(batch.candidates[0].id, older.metadata.id);
}

#[rstest]
#[tokio::test]
async fn due_matches_cancelled_failure_delivery_backoff_and_card_writer_rules(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let future = now + chrono::Duration::minutes(10);
	let past = now - chrono::Duration::seconds(5);
	let mut scope = Scope {
		state: repository.0.clone(),
		committed: false,
	};

	let make = |phase: RunPhase, control: RunControl, pending: serde_json::Value| {
		let mut row = raw(now);
		row.metadata.phase = phase;
		row.metadata.control = control;
		row.pending = pending;
		row
	};

	// 1. Immediate first cancellation of FailureDelivery (no error yet) is due now.
	let first_stop = make(
		RunPhase::Waiting,
		RunControl::Cancelled,
		aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: future,
				last_delivery_error: None,
			})),
			&Default::default(),
		)
		.unwrap(),
	);
	assert_eq!(
		due(&mut scope, &first_stop, now, repository.node_id())
			.await
			.unwrap(),
		Some(now)
	);

	// 2. Stopped retry with a future deadline waits until wake_at.
	let future_retry = make(
		RunPhase::Waiting,
		RunControl::Cancelled,
		aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: future,
				last_delivery_error: Some("Home refused".into()),
			})),
			&Default::default(),
		)
		.unwrap(),
	);
	assert_eq!(
		due(&mut scope, &future_retry, now, repository.node_id())
			.await
			.unwrap(),
		Some(future)
	);

	// 3. Due retry (past wake_at) reports past wake_at (<= now).
	let due_retry = make(
		RunPhase::Waiting,
		RunControl::Cancelled,
		aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: past,
				last_delivery_error: Some("Home unavailable".into()),
			})),
			&Default::default(),
		)
		.unwrap(),
	);
	assert_eq!(
		due(&mut scope, &due_retry, now, repository.node_id())
			.await
			.unwrap(),
		Some(past)
	);

	// 4. Ordinary cancelled Run (even with a future recovery retry floor) is due now.
	let ordinary_cancelled = make(
		RunPhase::Waiting,
		RunControl::Cancelled,
		aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: future,
				resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
			})),
			&aidash_domain::RecoveryState {
				retry: Some(aidash_domain::run_state::RetryState {
					count: 1,
					at: future,
					waits: 0,
				}),
				..Default::default()
			},
		)
		.unwrap(),
	);
	assert_eq!(
		due(&mut scope, &ordinary_cancelled, now, repository.node_id())
			.await
			.unwrap(),
		Some(now)
	);

	// 5. Malformed cancelled FailureDelivery is due now for repair.
	let mut broken = future_retry.clone();
	broken.pending["data"]["last_delivery_error"] = serde_json::json!(5);
	assert_eq!(
		due(&mut scope, &broken, now, repository.node_id())
			.await
			.unwrap(),
		Some(now)
	);

	// 6. Settle wait belongs exclusively to Card Writer even when cancelled.
	let settle = make(
		RunPhase::Waiting,
		RunControl::Cancelled,
		aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::Settle {
				request_id: Uuid::new_v4(),
				resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
			})),
			&Default::default(),
		)
		.unwrap(),
	);
	assert_eq!(
		due(&mut scope, &settle, now, repository.node_id())
			.await
			.unwrap(),
		None
	);
}
