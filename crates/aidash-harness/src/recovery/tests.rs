use super::*;
use aidash_application::{authorization::refusal_note, recovery::AuthorityFailure};
use aidash_domain::{
	RecoveryState, ResumeState, RetryState, Run, StateVersion, ThinkingState,
	context::{Context, recovery::Failure as ContextFailure},
	tool::{AuthorityRefusal, RefusalCheck},
};
use async_trait::async_trait;
use rstest::{fixture, rstest};
use std::sync::Mutex;

#[derive(Debug, PartialEq)]
enum Write {
	Save(String),
	Pause(String, String),
	Refused(String, String, AuthorityRefusal),
	Semantic(SemanticFailure),
	Context(ContextFailure),
}
struct Repository {
	run: Mutex<Option<Run>>,
	writes: Mutex<Vec<Write>>,
	token: Uuid,
	person: bool,
	queue_item: bool,
}
#[async_trait]
impl ExecutionRecoveryStore for Repository {
	async fn work_queue_item(&self, _run: &Run) -> Result<bool> {
		Ok(self.queue_item)
	}
	async fn connection_wait_policy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Option<aidash_application::connection_wait::Policy>> {
		Ok(self
			.person
			.then_some(aidash_application::connection_wait::Policy {
				answer_deadline_seconds: Some(60),
				human_wait_seconds: 900,
			}))
	}
	async fn connection_request(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		run: &Run,
		prompt: &str,
		_key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		Ok(aidash_domain::HumanRequest {
			id: Uuid::now_v7(),
			run_id: run.id,
			thread_id: run.thread_id,
			kind: aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND.into(),
			prompt: prompt.into(),
			response: None,
			created_at: run.updated_at,
			answered_by: None,
			answer_by: None,
		})
	}

	async fn leased_run(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		token: Uuid,
	) -> Result<Option<Run>> {
		Ok((token == self.token)
			.then(|| self.run.lock().unwrap().clone())
			.flatten())
	}
	async fn save(
		&self,
		run: &Run,
		token: Uuid,
		event: aidash_domain::run_state::RunEventKind,
	) -> Result<()> {
		assert_eq!(token, self.token);
		*self.run.lock().unwrap() = Some(run.clone());
		self.writes
			.lock()
			.unwrap()
			.push(Write::Save(event.as_str().into()));
		Ok(())
	}
	async fn pause(
		&self,
		run: &Run,
		token: Uuid,
		reason: &str,
		event: aidash_application::recovery::Pause,
		refusal: Option<&AuthorityRefusal>,
	) -> Result<()> {
		assert_eq!(token, self.token);
		*self.run.lock().unwrap() = Some(run.clone());
		self.writes.lock().unwrap().push(match refusal {
			Some(refusal) => Write::Refused(
				reason.into(),
				event.event().as_str().into(),
				refusal.clone(),
			),
			None => Write::Pause(reason.into(), event.event().as_str().into()),
		});
		Ok(())
	}
	async fn pause_semantic(&self, run: &Run, token: Uuid, reason: SemanticFailure) -> Result<()> {
		assert_eq!(token, self.token);
		*self.run.lock().unwrap() = Some(run.clone());
		self.writes.lock().unwrap().push(Write::Semantic(reason));
		Ok(())
	}
	async fn pause_context(&self, run: &Run, token: Uuid, reason: ContextFailure) -> Result<()> {
		assert_eq!(token, self.token);
		*self.run.lock().unwrap() = Some(run.clone());
		self.writes.lock().unwrap().push(Write::Context(reason));
		Ok(())
	}
}
#[fixture]
fn now() -> DateTime<Utc> {
	"2026-10-02T00:00:00Z".parse().unwrap()
}
#[fixture]
fn repository(now: DateTime<Utc>) -> Repository {
	let token = Uuid::new_v4();
	Repository {
		person: false,
		queue_item: false,
		token,
		writes: Mutex::new(vec![]),
		run: Mutex::new(Some(Run {
			node: "brave-otter-k3m9q2xa".parse().unwrap(),
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: Uuid::new_v4(),
			home_node: "aidash://home".into(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			state_version: StateVersion::default(),
			state: RunState::Thinking(ThinkingState::default()),
			recovery: RecoveryState::default(),
			control: RunControl::Active,
			context: Context::default(),
			step: 2,
			revision: 9,
			observed_input_seq: 7,
			ledger_worker_ready: true,
			control_revision: 0,
			control_source: Default::default(),
			causes: Default::default(),
			lease_owner: Some(token),
			updated_at: now,
		})),
	}
}
#[rstest]
#[tokio::test]
async fn pending_semantic_operations_do_not_consume_retry_allowance(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: two prior unavailable attempts must survive an in-progress replay.
	repository
		.run
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.recovery
		.retry = Some(RetryState {
		count: 2,
		at: now,
		waits: 0,
	});
	// Act
	let metric = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Pending),
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert
	assert!(!metric);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert_eq!(run.recovery.retry.as_ref().unwrap().count, 2);
	assert_eq!(
		run.recovery.retry.as_ref().unwrap().at,
		now + chrono::Duration::seconds(1)
	);
	assert_eq!(run.observed_input_seq, 7);
	assert_eq!(run.revision, 9);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.semantic_retrying".into())]
	);
}
#[rstest]
#[tokio::test]
async fn a_repeated_pending_replay_backs_off_without_consuming_retry_allowance(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: the previous replay already found the memory attempt live.
	{
		let mut run = repository.run.lock().unwrap();
		let recovery = &mut run.as_mut().unwrap().recovery;
		recovery.semantic_reason = Some(SemanticFailure::Pending);
		recovery.retry = Some(RetryState {
			count: 2,
			at: now,
			waits: 0,
		});
	}
	// Act
	let metric = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Pending),
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert: every replay repeats the charged thread embedding, so the
	// next one waits longer, and the outage retry count stays the same.
	assert!(!metric);
	let run = repository.run.lock().unwrap();
	let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
	assert_eq!(retry.count, 2);
	assert_eq!(retry.at, now + chrono::Duration::seconds(30));
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.semantic_retrying".into())]
	);
}
#[rstest]
#[tokio::test]
async fn exhausted_semantic_retries_enter_outage_wait(repository: Repository, now: DateTime<Utc>) {
	repository
		.run
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.recovery
		.retry = Some(RetryState {
		count: 5,
		at: now,
		waits: 0,
	});
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Unavailable),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.outage_waiting".into())]
	);
	assert!(
		matches!(repository.run.lock().unwrap().as_ref().unwrap().state,
		RunState::Waiting(ref wait) if matches!(wait.as_ref(), WaitingState::Outage { service, wake_at, .. } if service == "Semantic context" && *wake_at == now + chrono::Duration::minutes(5)))
	);
	{
		// While the Run waits it retries by itself: it stays `Unavailable` with a
		// scheduled retry, so management offers only `wait` (ADR 0129).
		let run = repository.run.lock().unwrap();
		let recovery = &run.as_ref().unwrap().recovery;
		assert_eq!(recovery.semantic_reason, Some(SemanticFailure::Unavailable));
		assert!(recovery.retry.is_none());
		assert!(recovery.semantic_outage_retries_exhausted());
		assert_eq!(
			aidash_domain::semantic::recovery::Recovery::new(SemanticFailure::Unavailable, true)
				.actions,
			[aidash_domain::semantic::recovery::Action::Wait]
		);
	}
	// Only the bound pauses it as `RetriesExhausted`.
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Unavailable),
			now + aidash_domain::run_state::OUTAGE_BOUND,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.writes.lock().unwrap().last(),
		Some(&Write::Semantic(SemanticFailure::RetriesExhausted))
	);
	assert_eq!(
		repository
			.run
			.lock()
			.unwrap()
			.as_ref()
			.unwrap()
			.recovery
			.semantic_reason,
		Some(SemanticFailure::RetriesExhausted)
	);
}
#[rstest]
#[case(1, None, 2)]
#[case(2, Some(12), 12)]
#[case(5, Some(90), 90)]
#[tokio::test]
async fn tool_retry_jitters_local_backoff_and_honors_the_service_minimum(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] count: u32,
	#[case] retry_after: Option<u64>,
	#[case] seconds: i64,
) {
	assert!(
		aidash_application::OutsideTx::test_root(async |outside| recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::ToolRetry {
				count,
				retry_after: retry_after.map(std::time::Duration::from_secs),
				message: "not delivered".into()
			},
			now
		)
		.await)
		.await
		.unwrap()
	);
	let run = repository.run.lock().unwrap();
	let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
	assert_eq!(retry.count, count);
	if retry_after.is_some() {
		assert_eq!(retry.at, now + chrono::Duration::seconds(seconds));
	} else {
		assert!((seconds * 800..=seconds * 1200).contains(&(retry.at - now).num_milliseconds()));
	}
}

#[rstest]
#[case::tool(ExecutionFailure::ToolRetry {
	count: 1,
	retry_after: None,
	message: "not delivered".into(),
})]
// A cancel that commits before the step's save reaches recovery as this one.
#[case::lost_save(ExecutionFailure::DatabaseUnavailable)]
#[case::deferred(ExecutionFailure::Deferred)]
#[case::semantic(ExecutionFailure::Semantic(SemanticFailure::Pending))]
#[case::service(ExecutionFailure::ServiceOutage("Search".into()))]
#[case::allowance(ExecutionFailure::PlanAllowance("used up".into()))]
#[case::media(ExecutionFailure::MediaRoute("no route".into()))]
#[case::authority(ExecutionFailure::Authority(AuthorityFailure::Denied(None)))]
#[tokio::test]
async fn a_cancelled_run_delivers_the_cancel_after_any_failure(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] failure: ExecutionFailure,
) {
	repository.run.lock().unwrap().as_mut().unwrap().control = RunControl::Cancelled;
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| recover(
			outside,
			&repository,
			repository.token,
			failure,
			now
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		vec![Write::Save("execution.failure_pending".into())],
		"the Run is saved once, which releases its lease"
	);
	let run = repository.run.lock().unwrap();
	assert!(
		matches!(&run.as_ref().unwrap().state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Cancelled, .. }))
	);
}
/// A cancellation that races a failed publication after the final completion
/// fence may not destroy the already chosen settlement or its original reply.
#[rstest]
#[tokio::test]
async fn a_cancel_racing_fenced_completion_recovery_keeps_the_saved_answer(
	repository: Repository,
	now: DateTime<Utc>,
) {
	use aidash_domain::{deliverable::Completion, run_state::ToolCallState};
	let text = "Final fenced answer";
	let expected = {
		let mut saved = repository.run.lock().unwrap();
		let run = saved.as_mut().unwrap();
		let mut tool = ToolCallState::default();
		tool.response.text = text.into();
		tool.response_epoch = 7;
		tool.finalizing = true;
		run.state = RunState::ToolCall(Box::new(tool));
		let completion = Completion::new(run.task_id, &run.completion_key(), text.into(), None);
		run.context.final_completion = Some(Box::new(completion.clone()));
		// Represent the persisted checkpoint after begin_final_completion and
		// a subsequent control-plane Cancel while Home.complete is outstanding.
		// The first worker never saved its in-memory Assistant event.
		run.control = RunControl::Cancelled;
		completion
	};

	// This is the production recovery function invoked for a temporary
	// Home.complete failure while the original lease still belongs to the worker.
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DatabaseUnavailable,
			now,
		)
		.await
	})
	.await
	.unwrap();

	let saved = repository.run.lock().unwrap();
	let run = saved.as_ref().unwrap();
	let tool = run
		.state
		.ending_tool()
		.expect("a fenced completion must remain deliverable after cancellation");
	assert!(
		run.recovery
			.retry
			.as_ref()
			.is_some_and(|retry| retry.at > now)
	);
	assert_eq!(run.control, RunControl::Cancelled);
	assert!(tool.finalizing);
	assert_eq!(tool.response_epoch, 7);
	assert_eq!(tool.response.text, text);
	assert_eq!(run.context.final_completion.as_deref(), Some(&expected));
}

#[rstest]
#[case(408, true)]
#[case(429, true)]
#[case(500, true)]
#[case(503, true)]
#[case(400, false)]
#[case(401, false)]
#[tokio::test]
async fn provider_contract_and_transient_failures_have_distinct_recovery(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] status: u16,
	#[case] retries: bool,
) {
	let result = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Inference {
				transport: false,
				status: Some(status),
				message: "provider diagnostic".into(),
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(result, retries);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	if retries {
		assert_eq!(run.recovery.retry.as_ref().unwrap().count, 1);
		assert_eq!(
			run.recovery.retry.as_ref().unwrap().at,
			now + chrono::Duration::seconds(2)
		);
		assert!(matches!(run.state, RunState::Thinking(_)));
	} else {
		assert!(
			matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Failed, .. }))
		);
	}
}
#[rstest]
#[case(
	AuthorityFailure::Denied(None),
	"model call: an authority check refused this step"
)]
#[case(AuthorityFailure::IdentityUnavailable, "identity status unavailable")]
#[tokio::test]
async fn lost_authority_pauses_instead_of_replaying_work(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] failure: AuthorityFailure,
	#[case] reason: &str,
) {
	let failure_kind = matches!(failure, AuthorityFailure::Denied(None));
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Authority(failure),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(!retry);
	let writes = repository.writes.lock().unwrap();
	match (&failure_kind, writes.as_slice()) {
		(true, [Write::Refused(actual, event, refusal)]) => {
			assert_eq!(actual, reason);
			assert_eq!(event, "execution.authorization_blocked");
			assert_eq!(refusal.check, RefusalCheck::Unnamed);
		}
		(false, [Write::Pause(actual, event)]) => {
			assert_eq!(actual, reason);
			assert_eq!(event, "execution.authorization_blocked");
		}
		other => panic!("unexpected writes {other:?}"),
	}
}
#[rstest]
#[tokio::test]
async fn an_unnamed_refusal_takes_its_check_from_the_note_of_the_step(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let retry = refusal_note::within(async {
		refusal_note::set(refusal_note::Note::new(
			RefusalCheck::Catalog,
			Some("catalog.use"),
		));
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::Authority(AuthorityFailure::Denied(None)),
				now,
			)
			.await
		})
		.await
	})
	.await
	.unwrap();
	assert!(!retry);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Refused(
			"model call: Catalog Approval refused catalog.use".into(),
			"execution.authorization_blocked".into(),
			AuthorityRefusal {
				tool: "model call".into(),
				check: RefusalCheck::Catalog,
				action: Some("catalog.use".into()),
				subject: None,
				call: None,
			}
		)]
	);
}

#[rstest]
#[tokio::test]
async fn a_refused_tool_pauses_naming_the_tool_and_the_check(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let refusal = AuthorityRefusal {
		tool: "task_delegate".into(),
		check: RefusalCheck::Policy,
		action: Some("task.delegate".into()),
		subject: None,
		call: None,
	};
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Authority(AuthorityFailure::Denied(Some(refusal.clone()))),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(!retry);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Refused(
			"task_delegate: task.delegate was denied".into(),
			"execution.authorization_blocked".into(),
			refusal,
		)]
	);
}
#[rstest]
#[tokio::test]
async fn unacknowledged_terminal_delivery_remains_durable(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: the tool failed earlier; only its Home acknowledgement is pending.
	repository.run.lock().unwrap().as_mut().unwrap().state =
		RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: now,
			last_delivery_error: None,
		}));
	// Act
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("home unavailable".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert
	assert!(!retry);
	{
		let mut state = repository.run.lock().unwrap();
		let run = state.as_mut().unwrap();
		assert!(
			matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: FailureTarget::Failed, last_delivery_error: Some(error), .. } if error == "home unavailable"))
		);
		assert!(
			!run.recovery
				.failure_delivery_budget
				.as_ref()
				.unwrap()
				.stopped
		);
		run.revision += 42;
	}
	// Passing the absolute deadline stops automatic retries regardless of row revision bumps.
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("home unavailable".into()),
			now + chrono::Duration::minutes(15),
		)
		.await
	})
	.await
	.unwrap();
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert_eq!(run.control, RunControl::Paused);
	assert!(
		run.recovery
			.failure_delivery_budget
			.as_ref()
			.unwrap()
			.stopped
	);
}
/// The boundary an adapter named survives into the Run's cause, where its
/// settlement reads it (ADR 0253).
#[rstest]
#[tokio::test]
async fn a_typed_boundary_ends_the_run_with_that_boundary(
	repository: Repository,
	now: DateTime<Utc>,
) {
	use aidash_domain::settlement::{BoundaryFailure, PlacementFailureCode};
	let boundary = BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration);
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Boundary {
				failure: boundary.clone(),
				message: "the Task Pod moved".into(),
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(!retry);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert!(run.state.failure_delivery());
	assert_eq!(
		run.causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::HarnessFailure)
	);
	assert_eq!(
		run.causes
			.terminal_cause
			.as_ref()
			.and_then(|cause| cause.failure.as_ref()),
		Some(&boundary)
	);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.failure_pending".into())]
	);
}

#[rstest]
#[tokio::test]
async fn a_new_lease_owner_prevents_any_recovery_write(repository: Repository, now: DateTime<Utc>) {
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			Uuid::new_v4(),
			ExecutionFailure::Other("late error".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(!retry);
	assert!(repository.writes.lock().unwrap().is_empty());
	assert!(matches!(
		repository.run.lock().unwrap().as_ref().unwrap().state,
		RunState::Thinking(_)
	));
}
#[rstest]
#[tokio::test]
async fn a_stale_reused_retrieval_is_dropped_and_retrieved_again(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange: the Run reused a cached retrieval the Home no longer vouches for.
	repository
		.run
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.context
		.source_observation = Some(
		aidash_domain::context::sources::SourceObservation::new(
			"retrieval-key".into(),
			"bindings".into(),
			serde_json::json!({"memory":null,"semantic_memory":{}}),
		)
		.unwrap(),
	);
	// Act
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Stale),
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert: the next attempt finds no cache, so it retrieves once more.
	assert!(!retry);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.semantic_retrying".into())]
	);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert!(run.context.source_observation.is_none());
	assert_eq!(run.recovery.semantic_reason, Some(SemanticFailure::Stale));
	let retry = run.recovery.retry.as_ref().unwrap();
	assert_eq!(
		(retry.count, retry.at),
		(1, now + chrono::Duration::seconds(1))
	);
}
#[rstest]
#[tokio::test]
async fn repeated_stale_retrievals_pause_after_the_bounded_retries(
	repository: Repository,
	now: DateTime<Utc>,
) {
	repository
		.run
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.recovery
		.retry = Some(RetryState {
		count: 5,
		at: now,
		waits: 0,
	});
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Semantic(SemanticFailure::Stale),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Semantic(SemanticFailure::RetriesExhausted)]
	);
}
#[rstest]
#[case(ContextFailure::ContextUnreducible)]
#[case(ContextFailure::DeciderUnapproved)]
#[case(ContextFailure::DeciderCallsExhausted)]
#[case(ContextFailure::DeciderUnavailable)]
#[case(ContextFailure::SummaryUnavailable)]
#[case(ContextFailure::SummaryInvalid)]
#[case(ContextFailure::OverflowRetriesExhausted)]
#[case(ContextFailure::OutputTruncated)]
#[case(ContextFailure::Refused)]
#[tokio::test]
async fn typed_context_failures_pause_without_scheduling_a_retry(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] reason: ContextFailure,
) {
	// Arrange: even with retry allowance left, a context failure is final.
	repository
		.run
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.recovery
		.retry = Some(RetryState {
		count: 1,
		at: now,
		waits: 0,
	});
	// Act
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Context(reason),
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert
	assert!(!retry);
	assert_eq!(*repository.writes.lock().unwrap(), [Write::Context(reason)]);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert_eq!(run.recovery.context_reason, Some(reason));
	assert_eq!(run.recovery.retry.as_ref().unwrap().count, 1);
	assert_eq!(run.recovery.retry.as_ref().unwrap().at, now);
	assert!(matches!(run.state, RunState::Thinking(_)));
	assert!(!ExecutionFailure::Context(reason).retryable());
	assert_eq!(
		ExecutionFailure::Context(reason).message(),
		reason.to_string()
	);
}
#[rstest]
#[tokio::test]
async fn a_decider_outage_retries_as_new_decisions_then_waits(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Each retry waits 2, 4, 8, 16 and 32 s and counts as the step's next
	// outage retry, which the next decision commits to (ADR 0066).
	for retries in 1..=5_u32 {
		let retry = aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::DeciderOutage,
				now,
			)
			.await
		})
		.await
		.unwrap();
		assert!(!retry);
		let run = repository.run.lock().unwrap();
		let run = run.as_ref().unwrap();
		assert_eq!(run.recovery.decider_retry, retries);
		assert_eq!(
			run.recovery.retry.as_ref().unwrap().at,
			now + chrono::Duration::seconds(2_i64.pow(retries))
		);
		assert_eq!(run.recovery.context_reason, None);
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DeciderOutage,
			now,
		)
		.await
	})
	.await
	.unwrap();
	let writes = repository.writes.lock().unwrap();
	assert_eq!(writes.len(), 6);
	assert!(
		writes[..5]
			.iter()
			.all(|write| *write == Write::Save("execution.decider_retrying".into()))
	);
	assert_eq!(writes[5], Write::Save("execution.outage_waiting".into()));
	let run = repository.run.lock().unwrap();
	assert_eq!(
		run.as_ref().unwrap().recovery.context_reason,
		Some(ContextFailure::DeciderUnavailable)
	);
	assert!(!ExecutionFailure::DeciderOutage.retryable());
}

#[rstest]
#[tokio::test]
async fn decider_wait_preserves_start_and_pauses_after_twenty_four_hours(
	repository: Repository,
	now: DateTime<Utc>,
) {
	for _ in 0..6 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::DeciderOutage,
				now,
			)
			.await
		})
		.await
		.unwrap();
	}
	{
		let mut saved = repository.run.lock().unwrap();
		let run = saved.as_mut().unwrap();
		let RunState::Waiting(wait) = run.state.clone() else {
			panic!("expected outage wait")
		};
		let WaitingState::Outage {
			started_at,
			wake_at,
			resume,
			..
		} = *wait
		else {
			panic!("expected outage")
		};
		assert_eq!(started_at, now);
		assert_eq!(wake_at, now + chrono::Duration::minutes(5));
		run.state = resume.into_state();
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DeciderOutage,
			now + chrono::Duration::minutes(5),
		)
		.await
	})
	.await
	.unwrap();
	{
		let mut saved = repository.run.lock().unwrap();
		let run = saved.as_mut().unwrap();
		let RunState::Waiting(wait) = run.state.clone() else {
			panic!("expected another wait")
		};
		let WaitingState::Outage {
			started_at,
			wake_at,
			resume,
			..
		} = *wait
		else {
			panic!("expected outage")
		};
		assert_eq!(started_at, now);
		assert_eq!(wake_at, now + chrono::Duration::minutes(10));
		run.state = resume.into_state();
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DeciderOutage,
			now + chrono::Duration::hours(24),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.writes.lock().unwrap().last(),
		Some(&Write::Context(ContextFailure::DeciderUnavailable))
	);
}
#[rstest]
#[tokio::test]
async fn a_node_that_did_not_answer_is_retried_then_waits_naming_it(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let failure = || ExecutionFailure::NodeUnreachable {
		node: "aidash://other/sibling".into(),
		retry: true,
	};
	for retries in 1..=5_u32 {
		let retry = aidash_application::OutsideTx::test_root(async |outside| {
			recover(outside, &repository, repository.token, failure(), now).await
		})
		.await
		.unwrap();
		assert!(!retry);
		let run = repository.run.lock().unwrap();
		let run = run.as_ref().unwrap();
		assert_eq!(run.recovery.node_retry, retries);
		assert_eq!(
			run.recovery.retry.as_ref().unwrap().at,
			now + chrono::Duration::seconds(2_i64.pow(retries))
		);
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, failure(), now).await
	})
	.await
	.unwrap();
	let writes = repository.writes.lock().unwrap();
	assert_eq!(writes.len(), 6);
	assert!(
		writes[..5]
			.iter()
			.all(|write| *write == Write::Save("execution.node_retrying".into()))
	);
	// Not answering is not a refusal: the Run waits and names the Node (ADR 0129).
	assert_eq!(writes[5], Write::Save("execution.outage_waiting".into()));
	let run = repository.run.lock().unwrap();
	assert!(matches!(
		&run.as_ref().unwrap().state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { service, wake_at, .. }
			if service == "Node aidash://other/sibling" && *wake_at == now + chrono::Duration::minutes(5))
	));
	assert!(!failure().retryable());
}

#[rstest]
#[tokio::test]
async fn a_node_that_did_not_answer_after_a_tools_effect_is_retried_like_any_other(
	repository: Repository,
	now: DateTime<Utc>,
) {
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::NodeUnreachable {
				node: "aidash://other/sibling".into(),
				retry: false,
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Taking the step up again reconciles the STARTED call; it does not repeat it.
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.node_retrying".into())]
	);
}

#[rstest]
#[tokio::test]
async fn a_node_outage_pauses_once_its_wait_reaches_the_bound(
	repository: Repository,
	now: DateTime<Utc>,
) {
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.recovery.node_retry = 5;
		run.recovery.outage = Some(aidash_domain::run_state::OutageTracking {
			service: "Node aidash://other/sibling".into(),
			started_at: now - aidash_domain::run_state::OUTAGE_BOUND,
			short_retries_exhausted: false,
		});
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::NodeUnreachable {
				node: "aidash://other/sibling".into(),
				retry: true,
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	let writes = repository.writes.lock().unwrap();
	let [Write::Pause(reason, event)] = writes.as_slice() else {
		panic!("the bound pauses: {writes:?}")
	};
	assert!(reason.contains("aidash://other/sibling"), "{reason}");
	assert_eq!(event, "execution.node_unreachable");
}

#[rstest]
#[case::local_failure(false)]
#[case::shared_dependency(true)]
#[tokio::test]
async fn a_reached_plan_usage_limit_waits_an_hour_instead_of_failing(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] shared_dependency: bool,
) {
	let failure = || {
		if shared_dependency {
			ExecutionFailure::DependencyWait(aidash_application::recovery::DependencyWait {
				service: "Provider".into(),
				reason: "plan_allowance".into(),
				asked: None,
				outage_id: None,
				probes: true,
				started_at: now,
				next_try: now + chrono::Duration::hours(1),
			})
		} else {
			ExecutionFailure::PlanAllowance("usage limit reached".into())
		}
	};
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, failure(), now).await
	})
	.await
	.unwrap();
	{
		let writes = repository.writes.lock().unwrap();
		assert_eq!(*writes, [Write::Save("execution.outage_waiting".into())]);
		let run = repository.run.lock().unwrap();
		assert!(matches!(
			&run.as_ref().unwrap().state,
			RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage {
				wake_at, service, cadence: OutageCadence::PlanAllowance, ..
			} if *wake_at == now + chrono::Duration::hours(1) && service == PLAN_ALLOWANCE)
		));
	}
	// After 24 hours the wait becomes a pause a person lifts (ADR 0129).
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		let RunState::Waiting(wait) = run.state.clone() else {
			panic!("expected a wait")
		};
		let WaitingState::Outage { resume, .. } = *wait else {
			panic!("expected an Outage Wait")
		};
		run.state = resume.into_state();
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			failure(),
			now + aidash_domain::run_state::OUTAGE_BOUND,
		)
		.await
	})
	.await
	.unwrap();
	let writes = repository.writes.lock().unwrap();
	assert!(
		matches!(writes.last(), Some(Write::Pause(_, event)) if event == "execution.plan_allowance_exhausted"),
		"{writes:?}"
	);
}

/// A Run that meets the same shared Outage again keeps its row unless the saved
/// wake would miss its own probe (#1709).
#[rstest]
#[case::member_keeps_its_safety_net(false, 200, 300, 0, 300)]
#[case::member_whose_wake_passed_sleeps_again(false, 200, -1, 1, 200)]
#[case::representative_moves_a_late_wake_forward(true, 2, 300, 1, 2)]
#[case::representative_keeps_the_same_probe(true, 300, 300, 0, 300)]
#[tokio::test]
async fn the_same_shared_outage_writes_only_a_wake_that_changes(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] probes: bool,
	#[case] next_try: i64,
	#[case] saved_wake: i64,
	#[case] saves: usize,
	#[case] expected_wake: i64,
) {
	let at = |seconds| now + chrono::Duration::seconds(seconds);
	let wait = |next_try, probes| {
		ExecutionFailure::DependencyWait(DependencyWait {
			service: "Provider".into(),
			reason: "unavailable".into(),
			asked: None,
			outage_id: Some("outage-1".into()),
			probes,
			started_at: now,
			next_try,
		})
	};
	let first = now - chrono::Duration::minutes(1);
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			wait(at(saved_wake), true),
			first,
		)
		.await
	})
	.await
	.unwrap();
	repository.writes.lock().unwrap().clear();

	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			wait(at(next_try), probes),
			now,
		)
		.await
	})
	.await
	.unwrap();

	assert_eq!(repository.writes.lock().unwrap().len(), saves);
	let run = repository.run.lock().unwrap();
	assert!(
		matches!(
			&run.as_ref().unwrap().state,
			RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { wake_at, .. }
				if *wake_at == at(expected_wake))
		),
		"{run:?}"
	);
}

#[rstest]
#[tokio::test]
async fn a_budget_at_its_hard_limit_stops_or_sleeps_without_spending_an_attempt(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Act: a Stop Budget pauses the Run for a person.
	let stop = ExecutionFailure::Budget {
		stop: true,
		message: "Budget at its Hard Limit".into(),
	};
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, stop, now).await
	})
	.await
	.unwrap();
	// Assert
	{
		let writes = repository.writes.lock().unwrap();
		assert!(
			matches!(writes.last(), Some(Write::Pause(_, event)) if event == "execution.budget_exhausted"),
			"{writes:?}"
		);
		assert!(
			repository
				.run
				.lock()
				.unwrap()
				.as_ref()
				.unwrap()
				.recovery
				.retry
				.is_none()
		);
	}
	// Act: a Sleep Budget waits an hour at a time, past the Outage bound.
	let sleep = || ExecutionFailure::Budget {
		stop: false,
		message: "Budget at its Hard Limit".into(),
	};
	let later = now + aidash_domain::run_state::OUTAGE_BOUND + chrono::Duration::days(3);
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, sleep(), later).await
	})
	.await
	.unwrap();
	// Assert
	let writes = repository.writes.lock().unwrap();
	assert_eq!(
		writes.last(),
		Some(&Write::Save("execution.outage_waiting".into()))
	);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert!(matches!(
		&run.state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { wake_at, .. }
			if *wake_at == later + chrono::Duration::hours(1))
	));
	assert!(
		run.recovery
			.retry
			.as_ref()
			.is_none_or(|retry| retry.count == 0)
	);
}

#[rstest]
#[tokio::test]
async fn closed_native_memory_is_retried_then_waited_out(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let failure = || ExecutionFailure::ServiceOutage("Native memory".into());
	for _ in 0..5 {
		assert!(
			aidash_application::OutsideTx::test_root(async |outside| recover(
				outside,
				&repository,
				repository.token,
				failure(),
				now
			)
			.await)
			.await
			.unwrap()
		);
	}
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| recover(
			outside,
			&repository,
			repository.token,
			failure(),
			now
		)
		.await)
		.await
		.unwrap()
	);
	let writes = repository.writes.lock().unwrap();
	assert!(
		writes[..5]
			.iter()
			.all(|write| *write == Write::Save("execution.retrying".into()))
	);
	assert_eq!(writes[5], Write::Save("execution.outage_waiting".into()));
	let run = repository.run.lock().unwrap();
	assert!(matches!(
		&run.as_ref().unwrap().state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { service, .. }
			if service == "Native memory")
	));
	assert!(run.as_ref().unwrap().recovery.retry.is_none());
}

#[rstest]
#[case::service("Native memory", ExecutionFailure::ServiceOutage("Native memory".into()))]
#[case::semantic(
	SEMANTIC_CONTEXT_OUTAGE,
	ExecutionFailure::Semantic(SemanticFailure::Unavailable)
)]
#[tokio::test]
async fn an_outage_after_its_wake_waits_again_without_more_short_retries(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] service: &str,
	#[case] failure: ExecutionFailure,
) {
	// The resumed step retains the outage, with a fresh generic retry budget.
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.recovery.outage = Some(OutageTracking {
			service: service.into(),
			started_at: now - chrono::Duration::minutes(5),
			short_retries_exhausted: true,
		});
	}
	let later = now + chrono::Duration::minutes(5);
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| recover(
			outside,
			&repository,
			repository.token,
			failure,
			later,
		)
		.await)
		.await
		.unwrap()
	);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.outage_waiting".into())]
	);
	let run = repository.run.lock().unwrap();
	assert!(matches!(
		&run.as_ref().unwrap().state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { started_at, wake_at, .. }
			if *started_at == now - chrono::Duration::minutes(5) && *wake_at == later + chrono::Duration::minutes(5))
	));
}

#[rstest]
#[tokio::test]
async fn a_decider_or_node_wait_keeps_no_generic_retry_count(
	repository: Repository,
	now: DateTime<Utc>,
) {
	for _ in 0..6 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::DeciderOutage,
				now,
			)
			.await
		})
		.await
		.unwrap();
	}
	// Its own count carries it; a generic count restored at the wake-up would
	// cut the retries of an unrelated failure on the woken step.
	let run = repository.run.lock().unwrap();
	let recovery = &run.as_ref().unwrap().recovery;
	assert_eq!(recovery.decider_retry, OUTAGE_RETRIES + 1);
	assert!(recovery.retry.is_none(), "{recovery:?}");
}

/// A check at worker entry (the Run-visibility check) runs before a woken wait
/// resumes its step, so it can fail while the stored state is still `Waiting`.
#[rstest]
#[tokio::test]
async fn an_outage_found_as_its_outage_wait_wakes_moves_the_next_check(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let failure = || ExecutionFailure::NodeUnreachable {
		node: "aidash://other/sibling".into(),
		retry: true,
	};
	for _ in 0..6 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(outside, &repository, repository.token, failure(), now).await
		})
		.await
		.unwrap();
	}
	// The wait wakes and the same Node fails worker entry; the stored state is
	// not taken back to the step first.
	let wake = now + chrono::Duration::minutes(5);
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, failure(), wake).await
	})
	.await
	.unwrap();
	{
		let run = repository.run.lock().unwrap();
		let RunState::Waiting(wait) = &run.as_ref().unwrap().state else {
			panic!("the Run keeps waiting")
		};
		let WaitingState::Outage {
			service,
			started_at,
			wake_at,
			resume,
			..
		} = wait.as_ref()
		else {
			panic!("an Outage Wait: {wait:?}")
		};
		assert_eq!(service, "Node aidash://other/sibling");
		assert_eq!(*started_at, now);
		assert_eq!(*wake_at, wake + chrono::Duration::minutes(5));
		assert!(matches!(resume, ResumeState::Thinking(_)), "{resume:?}");
	}
	assert_eq!(
		repository.writes.lock().unwrap().last(),
		Some(&Write::Save("execution.outage_waiting".into()))
	);
	// Another service failing at that wake-up is the one the wait now names.
	let decider = wake + chrono::Duration::minutes(5);
	for _ in 0..6 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::DeciderOutage,
				decider,
			)
			.await
		})
		.await
		.unwrap();
	}
	assert!(matches!(
		&repository.run.lock().unwrap().as_ref().unwrap().state,
		RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { service, started_at, resume: ResumeState::Thinking(_), .. }
			if service == "Decider" && *started_at == decider)
	));
	// At the bound of that outage the Run pauses as before.
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DeciderOutage,
			decider + aidash_domain::run_state::OUTAGE_BOUND,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		repository.writes.lock().unwrap().last(),
		Some(&Write::Context(ContextFailure::DeciderUnavailable))
	);
}

#[rstest]
#[case::timer(WaitingState::Timer {
	wake_at: "2026-10-02T00:00:00Z".parse().unwrap(),
	resume: ResumeState::Thinking(ThinkingState::default()),
})]
#[case::person(WaitingState::Human {
	request_id: Uuid::nil(),
	answer_by: None,
	resume: ResumeState::Thinking(ThinkingState::default()),
})]
#[case::dependencies(WaitingState::Dependencies {
	wake_at: "2026-10-02T00:00:00Z".parse().unwrap(),
	resume: Default::default(),
})]
#[tokio::test]
async fn an_outage_found_as_another_wait_wakes_keeps_that_wait(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] wait: WaitingState,
) {
	let kind = std::mem::discriminant(&wait);
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.state = RunState::Waiting(Box::new(wait));
		// The short retries are spent; this failure starts the Outage Wait.
		run.recovery.node_retry = OUTAGE_RETRIES;
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::NodeUnreachable {
				node: "aidash://other/sibling".into(),
				retry: true,
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.outage_waiting".into())]
	);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	// What the Run waits for stays; it is woken no earlier than the next check.
	assert!(
		matches!(&run.state, RunState::Waiting(stored) if std::mem::discriminant(stored.as_ref()) == kind),
		"{:?}",
		run.state
	);
	assert_eq!(
		run.recovery.retry.as_ref().map(|retry| retry.at),
		Some(now + chrono::Duration::minutes(5))
	);
	assert_eq!(
		run.recovery.outage.as_ref().map(|outage| outage.started_at),
		Some(now)
	);
}

#[rstest]
#[tokio::test]
async fn transport_failures_still_retry(repository: Repository, now: DateTime<Utc>) {
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Inference {
				transport: true,
				status: None,
				message: "connection reset".into(),
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(retry);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.retrying".into())]
	);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert_eq!(run.recovery.retry.as_ref().unwrap().count, 1);
	assert_eq!(run.recovery.context_reason, None);
}

#[rstest]
#[case::first(true, false, false, true)]
#[case::already_waited(true, true, false, false)]
#[case::service(false, false, false, false)]
#[case::later_success(true, false, true, false)]
#[tokio::test]
async fn failure_defers_for_an_unsatisfied_connection_once_per_resource(
	mut repository: Repository,
	now: DateTime<Utc>,
	#[case] person: bool,
	#[case] waited: bool,
	#[case] succeeded: bool,
	#[case] defers: bool,
) {
	use aidash_domain::{context::ContextEvent, provider::ToolCall};
	use serde_json::json;
	let resource = "https://mcp.example";
	repository.person = person;
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		let call = ToolCall {
			id: "call".into(),
			name: "crm".into(),
			arguments: json!({}),
		};
		run.context.push(ContextEvent::tool(
			call.clone(),
			json!({"error":"connection_required","resource":resource}),
		));
		aidash_application::connection_wait::record_refusal(
			run,
			"crm",
			aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
				resource: resource.into(),
			},
			vec![],
		);
		if succeeded {
			run.context
				.push(ContextEvent::tool(call, json!({"ok":true})));
			aidash_application::connection_wait::record_success(run, "crm");
		}
		if waited {
			run.recovery.connection_waited.insert(resource.into());
		}
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("task cannot continue".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert_eq!(run.recovery.connection_wait.is_some(), defers);
	if defers {
		assert!(run.recovery.connection_waited.contains(resource));
		assert!(
			matches!(&run.state,RunState::Waiting(wait) if matches!(wait.as_ref(),WaitingState::Human {resume:aidash_domain::ResumeState::Thinking(_),..}))
		);
		assert_eq!(
			*repository.writes.lock().unwrap(),
			[Write::Save(
				"execution.failure_deferred_for_connection".into()
			)]
		);
	} else {
		assert!(run.state.failure_delivery());
	}
}

#[rstest]
#[tokio::test]
async fn a_pin_time_connection_finding_can_defer_failure_without_any_tool_call(
	mut repository: Repository,
	now: DateTime<Utc>,
) {
	use aidash_domain::agent_plugin::*;
	repository.person = true;
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.context.plugin_tools = Some(PluginTools {
			servers: vec![],
			findings: vec![PluginFinding {
				plugin: "acme".to_owned().try_into().unwrap(),
				finding: Finding {
					component: Component::Server("docs".into()),
					outcome: Outcome::Skipped,
					reason: Reason::ServerUnavailable,
					detail: "connection_required".into(),
				},
				connection: Some(ConnectionCause::ConnectionRequired {
					resource: "https://mcp.example".into(),
				}),
			}],
		});
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("no usable tools".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	let saved = repository.run.lock().unwrap().clone().unwrap();
	assert!(saved.recovery.connection_wait.is_some());
	// A resumed failure must not ask for the same resource again, even after compaction.
	{
		let mut run = repository.run.lock().unwrap();
		run.as_mut().unwrap().state = RunState::Thinking(Default::default());
		run.as_mut().unwrap().recovery.connection_wait = None;
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("still cannot continue".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		repository
			.run
			.lock()
			.unwrap()
			.as_ref()
			.unwrap()
			.state
			.failure_delivery()
	);
}

#[rstest]
#[tokio::test]
async fn a_connection_shaped_tool_body_is_not_a_failure_deferral_candidate(
	mut repository: Repository,
	now: DateTime<Utc>,
) {
	repository.person = true;
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.context.push(aidash_domain::context::ContextEvent::tool(
			aidash_domain::provider::ToolCall {
				id: "call".into(),
				name: "crm".into(),
				arguments: serde_json::json!({}),
			},
			serde_json::json!({"error":"connection_required","resource":"https://mcp.example"}),
		));
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Other("task cannot continue".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		repository
			.run
			.lock()
			.unwrap()
			.as_ref()
			.unwrap()
			.state
			.failure_delivery()
	);
}

#[rstest]
#[case("task_delegate", true)]
#[case("plugin__remote__ask", true)]
#[case("", false)]
#[case("two words", false)]
#[case("line\nbreak", false)]
#[case("<script>", false)]
#[case(&"x".repeat(65), false)]
fn only_a_plain_tool_name_is_shown_as_the_stage(#[case] name: &str, #[case] plain: bool) {
	assert_eq!(plain_tool_name(name), plain);
}

/// Database and Pod capacity waits spend no attempts.
#[rstest]
#[case::database(false)]
#[case::pod_capacity(true)]
#[tokio::test]
async fn waiting_for_resources_spends_no_retry_allowance(
	#[case] capacity: bool,
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Arrange
	{
		let mut run = repository.run.lock().unwrap();
		run.as_mut().unwrap().recovery.retry = Some(RetryState {
			count: 2,
			at: now,
			waits: 0,
		});
	}
	// Act
	for _ in 0..8 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				if capacity {
					ExecutionFailure::TaskPodCapacityPending(aidash_application::CapacityPending {
						reason: "storage 0.0 GiB free".into(),
						waited_seconds: 0,
					})
				} else {
					ExecutionFailure::DatabaseUnavailable
				},
				now,
			)
			.await
		})
		.await
		.unwrap();
	}
	// Assert
	let run = repository.run.lock().unwrap();
	let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
	assert_eq!(retry.count, 2);
	if capacity {
		assert_eq!(retry.at, now + chrono::Duration::seconds(1));
		assert_eq!(retry.waits, 0);
	} else {
		// #1847: the eighth consecutive database wait backs off 30 s ± 50%.
		assert_eq!(retry.waits, 8);
		let delay = retry.at - now;
		assert!(
			delay >= chrono::Duration::seconds(15) && delay <= chrono::Duration::seconds(45),
			"{delay}"
		);
	}
}

/// #1847: consecutive database waits back off from 1 to 30 seconds, each
/// shortened by up to half and never lengthened.
#[rstest]
#[case::first_wait_shortest(1, 0, 500)]
#[case::first_wait_longest(1, 500, 1000)]
#[case::first_wait_never_passes_a_second(1, 1000, 999)]
#[case::third_wait(3, 500, 4000)]
#[case::sixth_wait(6, 500, 30000)]
#[case::later_waits_stay_at_thirty(40, 500, 30000)]
#[case::zero_counts_as_first(0, 500, 1000)]
fn database_waits_back_off_with_jitter(
	#[case] waits: u32,
	#[case] entropy: u128,
	#[case] milliseconds: i64,
) {
	assert_eq!(
		database_wait_delay(waits, entropy),
		chrono::Duration::milliseconds(milliseconds)
	);
}

/// #1847: any retry that does not wait for the database starts the count again.
#[rstest]
#[case::deferred(ExecutionFailure::Deferred)]
#[case::capacity(ExecutionFailure::TaskPodCapacityPending(aidash_application::CapacityPending {
	reason: "storage 0.0 GiB free".into(),
	waited_seconds: 0,
}))]
#[tokio::test]
async fn another_kind_of_retry_resets_database_waits(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] interruption: ExecutionFailure,
) {
	// Arrange
	for _ in 0..3 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::DatabaseUnavailable,
				now,
			)
			.await
		})
		.await
		.unwrap();
	}
	// Act
	let deferred = matches!(interruption, ExecutionFailure::Deferred);
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(outside, &repository, repository.token, interruption, now).await
	})
	.await
	.unwrap();
	if deferred {
		let saved = repository.run.lock().unwrap();
		let retry = saved.as_ref().unwrap().recovery.retry.as_ref().unwrap();
		assert_eq!(retry.waits, 0);
		assert_eq!(retry.at - now, chrono::Duration::seconds(1));
	}
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DatabaseUnavailable,
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert
	let run = repository.run.lock().unwrap();
	let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
	assert_eq!(retry.waits, 1);
	assert!(retry.at - now <= chrono::Duration::milliseconds(1500));
}

/// #728: the Run shows why it waits, not the error of an earlier step.
#[rstest]
#[tokio::test]
async fn waiting_on_the_database_says_so(repository: Repository, now: DateTime<Utc>) {
	// Arrange
	{
		let mut run = repository.run.lock().unwrap();
		run.as_mut().unwrap().causes.wait(
			aidash_domain::run_state::WaitKind::Provider,
			"an earlier step failed",
			Some(aidash_domain::run_state::TransientError::Provider),
		);
	}
	// Act
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::DatabaseUnavailable,
			now,
		)
		.await
	})
	.await
	.unwrap();
	// Assert
	let run = repository.run.lock().unwrap();
	let causes = &run.as_ref().unwrap().causes;
	assert_eq!(
		causes.current_wait,
		Some(aidash_domain::run_state::CurrentWait {
			kind: aidash_domain::run_state::WaitKind::Database,
			detail: "the database is temporarily unavailable".into(),
		})
	);
	assert_eq!(
		causes.last_transient_error,
		Some(aidash_domain::run_state::TransientError::Database)
	);
	assert_eq!(causes.terminal_cause, None);
}

#[rstest]
#[tokio::test]
async fn a_queue_items_throttle_waits_without_spending_an_attempt(
	mut repository: Repository,
	now: DateTime<Utc>,
) {
	repository.queue_item = true;
	for round in 0..8 {
		let result = aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::Throttle {
					status: 429,
					retry_after: (round % 2 == 0).then_some(std::time::Duration::from_secs(45)),
					message: "slow down".into(),
				},
				now,
			)
			.await
		})
		.await
		.unwrap();
		assert!(result);
		let run = repository.run.lock().unwrap();
		let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
		assert_eq!(retry.count, 0, "no attempt is spent");
		assert_eq!(
			retry.at,
			now + chrono::Duration::seconds(if round % 2 == 0 { 45 } else { 30 })
		);
		assert!(matches!(run.as_ref().unwrap().state, RunState::Thinking(_)));
	}
}

#[rstest]
#[tokio::test]
async fn another_runs_throttle_retries_no_sooner_than_retry_after_and_counts_attempts(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let result = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Throttle {
				status: 429,
				retry_after: Some(std::time::Duration::from_secs(20)),
				message: "slow down".into(),
			},
			now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(result);
	let run = repository.run.lock().unwrap();
	let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
	assert_eq!(retry.count, 1);
	assert_eq!(retry.at, now + chrono::Duration::seconds(20));
}

#[rstest]
#[tokio::test]
async fn tool_retry_follows_outage_cadence_past_five_retries_and_pauses_after_24h(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let mut current_time = now;
	for (count, expected_secs) in [
		(1_u32, 2_i64),
		(2, 4),
		(3, 8),
		(4, 16),
		(5, 32),
		(6, 300),
		(7, 300),
	] {
		let retrying = aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::ToolRetry {
					count,
					retry_after: None,
					message: "peer silent".into(),
				},
				current_time,
			)
			.await
		})
		.await
		.unwrap();
		assert!(
			retrying,
			"attempt {count} must continue past 5 short retries"
		);
		let run = repository.run.lock().unwrap();
		let run = run.as_ref().unwrap();
		let retry = run.recovery.retry.as_ref().unwrap();
		assert_eq!(retry.count, count);
		let min_at = current_time + chrono::Duration::milliseconds(expected_secs * 800);
		let max_at = current_time + chrono::Duration::milliseconds(expected_secs * 1200);
		assert!(
			retry.at >= min_at && retry.at <= max_at,
			"attempt {count}: retry.at {} outside [{min_at}, {max_at}]",
			retry.at
		);
		assert_eq!(
			run.recovery.outage.as_ref().map(|o| o.started_at),
			Some(now),
			"outage started_at stays anchored across retries"
		);
		current_time = retry.at;
	}

	// Retry-After longer than jittered backoff is respected.
	let retry_after_now = now + chrono::Duration::hours(1);
	let retrying = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::ToolRetry {
				count: 8,
				retry_after: Some(std::time::Duration::from_secs(600)),
				message: "peer silent".into(),
			},
			retry_after_now,
		)
		.await
	})
	.await
	.unwrap();
	assert!(retrying);
	{
		let run = repository.run.lock().unwrap();
		let retry = run.as_ref().unwrap().recovery.retry.as_ref().unwrap();
		assert!(retry.at >= retry_after_now + chrono::Duration::seconds(600));
	}

	// Reaching the 24-hour outage bound pauses the Run instead of retrying forever.
	let at_bound = now + aidash_domain::run_state::OUTAGE_BOUND - chrono::Duration::seconds(10);
	let paused = !aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::ToolRetry {
				count: 9,
				retry_after: None,
				message: "peer silent".into(),
			},
			at_bound,
		)
		.await
	})
	.await
	.unwrap();
	assert!(paused, "exceeding 24h OUTAGE_BOUND must pause the Run");
	let writes = repository.writes.lock().unwrap();
	assert_eq!(
		writes.last(),
		Some(&Write::Pause(
			"peer silent".into(),
			"execution.service_unavailable".into()
		))
	);
}

#[rstest]
#[case::failed(RunControl::Active, FailureTarget::Failed)]
#[case::cancelled(RunControl::Cancelled, FailureTarget::Failed)]
#[tokio::test]
async fn a_declared_could_not_survives_a_database_failure_and_a_cancel(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] control: RunControl,
	#[case] target: FailureTarget,
) {
	// Arrange: the Agent declared could_not, then the save that would have
	// ended the Run hit a database failure no wait can fix, so the stored Run
	// has the declaration and no cause yet (#1848).
	let reason = "the source files are encrypted";
	{
		let mut run = repository.run.lock().unwrap();
		let run = run.as_mut().unwrap();
		run.control = control;
		run.context.task_outcome = Some(aidash_domain::goal::OutcomeDeclaration {
			outcome: aidash_domain::goal::TaskOutcome::CouldNot,
			reason: Some(reason.into()),
		});
	}

	// Act
	let retry = aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Database("duplicate key value violates unique constraint".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();

	// Assert: the Run delivers the failure, still ended by the declaration.
	assert!(!retry);
	let run = repository.run.lock().unwrap();
	let run = run.as_ref().unwrap();
	assert!(
		matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::FailureDelivery { target: delivered, .. } if *delivered == target)),
		"{:?}",
		run.state
	);
	assert_eq!(
		run.causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot)
	);
	assert_eq!(run.causes.end_detail(), Some(reason));
	assert_eq!(
		run.causes.current_wait.as_ref().map(|wait| wait.kind),
		Some(aidash_domain::run_state::WaitKind::Delivery)
	);
	// A restart reads the cause back from what the save wrote.
	let saved = run
		.worker_snapshot(aidash_domain::run_state::RunEventKind::FailurePending)
		.unwrap();
	assert_eq!(
		saved.causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot)
	);
	assert_eq!(
		*repository.writes.lock().unwrap(),
		[Write::Save("execution.failure_pending".into())]
	);
}

#[rstest]
#[tokio::test]
async fn a_database_failure_ends_the_run_with_its_own_text(
	repository: Repository,
	now: DateTime<Utc>,
) {
	// Act
	aidash_application::OutsideTx::test_root(async |outside| {
		recover(
			outside,
			&repository,
			repository.token,
			ExecutionFailure::Database("duplicate key value violates unique constraint".into()),
			now,
		)
		.await
	})
	.await
	.unwrap();

	// Assert: a genuine database failure is kept, not turned into a wait.
	let run = repository.run.lock().unwrap();
	let causes = &run.as_ref().unwrap().causes;
	assert_eq!(
		causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::DatabaseError)
	);
	assert!(
		causes
			.end_detail()
			.is_some_and(|detail| detail.contains("duplicate key value")),
		"{causes:?}"
	);
}

#[rstest]
#[tokio::test]
async fn only_the_continuously_throttled_item_pauses_at_the_bound(
	mut repository: Repository,
	now: DateTime<Utc>,
) {
	repository.queue_item = true;
	let throttle = || ExecutionFailure::Throttle {
		status: 429,
		retry_after: Some(std::time::Duration::from_secs(100_000)),
		message: "busy".into(),
	};
	let deadline = now + chrono::Duration::hours(24);
	for time in [now, deadline - chrono::Duration::seconds(1)] {
		assert!(
			aidash_application::OutsideTx::test_root(async |outside| recover(
				outside,
				&repository,
				repository.token,
				throttle(),
				time
			)
			.await)
			.await
			.unwrap()
		);
		let run = repository.run.lock().unwrap().clone().unwrap();
		assert_eq!(run.recovery.retry.as_ref().unwrap().at, deadline);
		assert!(
			!pause_exhausted_item(&repository, &run, repository.token, time)
				.await
				.unwrap()
		);
		let saved = run.worker_snapshot(RunEventKind::Retrying).unwrap();
		let (_, recovery) = aidash_domain::run_state::decode(run.phase(), saved.pending).unwrap();
		repository.run.lock().unwrap().as_mut().unwrap().recovery = recovery;
	}
	let run = repository.run.lock().unwrap().clone().unwrap();
	let progressed = run.worker_snapshot(RunEventKind::ModelCompleted).unwrap();
	let (_, recovery) = aidash_domain::run_state::decode(run.phase(), progressed.pending).unwrap();
	assert!(!recovery.item_throttle_exhausted(deadline));
	assert!(
		pause_exhausted_item(&repository, &run, repository.token, deadline)
			.await
			.unwrap()
	);
	assert!(
		matches!(repository.writes.lock().unwrap().last(),Some(Write::Pause(_,event)) if event=="execution.throttle_exhausted")
	);
}

#[rstest]
#[tokio::test]
async fn a_throttle_report_at_the_deadline_pauses_instead_of_retrying(
	mut repository: Repository,
	now: DateTime<Utc>,
) {
	repository.queue_item = true;
	for (hours, retry) in [(0, true), (24, false)] {
		assert_eq!(
			aidash_application::OutsideTx::test_root(async |outside| recover(
				outside,
				&repository,
				repository.token,
				ExecutionFailure::Throttle {
					status: 429,
					retry_after: None,
					message: "busy".into()
				},
				now + chrono::Duration::hours(hours)
			)
			.await)
			.await
			.unwrap(),
			retry
		);
	}
	assert!(
		matches!(repository.writes.lock().unwrap().last(),Some(Write::Pause(_,event)) if event=="execution.throttle_exhausted")
	);
}

/// A refusal only a person can fix gets the short retries and then that person,
/// never the 24 h Outage Wait. Each retry reads nothing but the stored Run, so
/// a restarted worker continues the same schedule (#2188).
#[rstest]
#[tokio::test]
async fn a_refusal_only_a_person_can_fix_reaches_them_after_62_seconds(
	repository: Repository,
	now: DateTime<Utc>,
) {
	let failure = || ExecutionFailure::OperatorNeeded("image_missing: no such image".into());
	let mut at = now;
	for seconds in [2, 4, 8, 16, 32] {
		assert!(
			aidash_application::OutsideTx::test_root(async |outside| recover(
				outside,
				&repository,
				repository.token,
				failure(),
				at
			)
			.await)
			.await
			.unwrap()
		);
		let stored = {
			let mut run = repository.run.lock().unwrap();
			// What a restarted worker would load.
			let restored: Run =
				serde_json::from_value(serde_json::to_value(run.as_ref().unwrap()).unwrap())
					.unwrap();
			*run = Some(restored.clone());
			restored
		};
		let retry_at = stored.recovery.retry.expect("a scheduled retry").at;
		assert_eq!(retry_at - at, chrono::Duration::seconds(seconds));
		at = retry_at;
	}
	assert_eq!(at - now, chrono::Duration::seconds(62));
	assert!(
		!aidash_application::OutsideTx::test_root(async |outside| recover(
			outside,
			&repository,
			repository.token,
			failure(),
			at
		)
		.await)
		.await
		.unwrap()
	);
	let writes = repository.writes.lock().unwrap();
	assert_eq!(writes.len(), 6);
	assert!(
		matches!(&writes[5], Write::Pause(reason, event)
			if reason.contains("image_missing") && reason.ends_with("An operator is needed.")
				&& event == "execution.service_unavailable"),
		"{:?}",
		writes[5]
	);
}

#[rstest]
#[case::active(RunControl::Active)]
#[case::cancelled(RunControl::Cancelled)]
#[tokio::test]
async fn failure_delivery_refusal_survives_reload(
	repository: Repository,
	now: DateTime<Utc>,
	#[case] control: RunControl,
) {
	{
		let mut guard = repository.run.lock().unwrap();
		let run = guard.as_mut().unwrap();
		run.control = control;
		run.state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: now,
			last_delivery_error: None,
		}));
		run.causes.end(TerminalCause::new(TerminalKind::CouldNot));
	}
	for attempt in 0..4 {
		aidash_application::OutsideTx::test_root(async |outside| {
			recover(
				outside,
				&repository,
				repository.token,
				if attempt == 1 {
					ExecutionFailure::DatabaseUnavailable
				} else {
					ExecutionFailure::Other(format!("refused at attempt {attempt}"))
				},
				now + chrono::Duration::seconds(5 * attempt),
			)
			.await
		})
		.await
		.unwrap();
		let mut guard = repository.run.lock().unwrap();
		let run = guard.as_mut().unwrap();
		(run.state, run.recovery) =
			aidash_domain::run_state::decode(run.phase(), run.stored_pending().unwrap()).unwrap();
		assert!(run.state.failure_delivery());
		if attempt < 3 {
			assert_eq!(run.control, control);
			assert_eq!(
				match &run.state {
					RunState::Waiting(wait) => wait.deadline(),
					_ => None,
				},
				Some(now + chrono::Duration::seconds(5 * (attempt + 1)))
			);
		}
		assert_eq!(run.causes.ended_by(), Some(TerminalKind::CouldNot));
	}
	let guard = repository.run.lock().unwrap();
	let run = guard.as_ref().unwrap();
	if control == RunControl::Cancelled {
		assert_eq!(run.control, RunControl::Cancelled);
		assert_eq!(
			match &run.state {
				RunState::Waiting(wait) => wait.deadline(),
				_ => None,
			},
			Some(now + chrono::Duration::seconds(3615))
		);
		return;
	}
	assert_eq!(run.control, RunControl::Paused);
	assert!(run.causes.wait_detail().unwrap().contains("Resume"));
}
