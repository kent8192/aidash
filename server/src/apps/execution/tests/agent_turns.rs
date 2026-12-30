//! How a working model's turn ends (ADR 0018, #1008): a Task with a Goal
//! completes only when the judge answers `met`, a judge that answers `not_yet`
//! three times or cannot answer at all asks a person, an `impossible` verdict
//! still records the Completion but fails the Run, an unpublishable final
//! answer goes back to the model once, and provider-owned results in a Chat
//! reply are kept without private reasoning.
use crate::common;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::goal::Verdict;
use aidash_server::{
	domain::{Run, RunPhase, RunState, WaitingState},
	federation::Federation,
	harness::Harness,
};
use common::native_application as fixture;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use uuid::Uuid;

/// The judge is told apart by the Goal judge instruction its request carries.
fn is_judge(call: &reinhardt_test::msw::RecordedRequest) -> bool {
	call.body_json::<Value>().ok().is_some_and(|body| {
		body["messages"][0]["content"]
			.to_string()
			.contains("You judge whether a task's Goal has been met")
	})
}

/// The captured shell results that a judge request quotes, at any depth.
fn shell_results(value: &Value) -> Vec<Value> {
	match value {
		Value::Object(fields) => match fields.get("aidash_captured_shell_results") {
			Some(Value::Array(results)) => results.clone(),
			_ => fields.values().flat_map(shell_results).collect(),
		},
		Value::Array(items) => items.iter().flat_map(shell_results).collect(),
		Value::String(text) => match serde_json::from_str(text) {
			Ok(inner @ (Value::Object(_) | Value::Array(_))) => shell_results(&inner),
			_ => Vec::new(),
		},
		_ => Vec::new(),
	}
}

/// A completed Chat Completions answer whose message holds `text`.
fn answer(text: &str) -> MockResponse {
	MockResponse::json(json!({
		"choices":[{"finish_reason":"stop","message":{"content":text}}],
		"usage":{"prompt_tokens":3,"completion_tokens":2}
	}))
}

/// The judge's JSON verdict in a code fence, as a model may return it.
/// A `not_yet` verdict also names what is missing and how to correct it.
fn verdict(verdict: &str, reason: &str) -> MockResponse {
	let mut body = json!({"verdict":verdict,"reason":reason});
	if verdict == "not_yet" {
		body["unmet_criterion"] = json!("The report is published");
		body["correction"] = json!("Publish the report");
	}
	answer(&format!("```json\n{body}\n```"))
}

/// One fake provider that answers the working model and the judge from one
/// shared script, so a test can change either mid-Run.
fn provider(
	working: impl Fn(usize) -> MockResponse + Send + Sync + 'static,
	judge: impl Fn(usize) -> MockResponse + Send + Sync + 'static,
) -> MockServiceWorker {
	let server = MockServiceWorker::new();
	let working_calls = Arc::new(AtomicUsize::new(0));
	let judge_calls = Arc::new(AtomicUsize::new(0));
	server.handle(
		rest::post("/v1/chat/completions").respond_with(move |request| {
			let judge_request = request.body_json::<Value>().ok().is_some_and(|body| {
				body["messages"][0]["content"]
					.to_string()
					.contains("You judge whether a task's Goal has been met")
			});
			if judge_request {
				let n = judge_calls.fetch_add(1, Ordering::SeqCst);
				judge(n)
			} else {
				let n = working_calls.fetch_add(1, Ordering::SeqCst);
				working(n)
			}
		}),
	);
	server
}

struct Scenario {
	_fixture: common::ApplicationFixture,
	f: Federation,
	url: String,
	schema: String,
	app: common::TestApplication,
	token: String,
	task: Uuid,
	worker: Harness,
	provider: MockServiceWorker,
}

impl Scenario {
	async fn new(
		fixture: common::ApplicationFixture,
		provider: MockServiceWorker,
		goal: Option<&str>,
	) -> Self {
		let (f, url, schema) = fixture.runtime.parts();
		let app = fixture.application.clone();
		provider.start().await;
		let (_, token, _) = common::bootstrap(&f, &app, &provider.url()).await;
		let task = common::start_agent_on_node(
			&app,
			&token,
			"acme",
			"Goal judgment",
			"Do the work",
			goal,
			"research",
		)
		.await;
		let worker = Harness {
			federation: f.for_workers().await.unwrap(),
		};
		Self {
			_fixture: fixture,
			f,
			url,
			schema,
			app,
			token,
			task,
			worker,
			provider,
		}
	}

	async fn run(&self) -> Run {
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == self.task)
		.unwrap_or_else(|| panic!("the Task {} has no Run", self.task))
	}

	fn judge_calls(&self) -> usize {
		self.provider
			.calls_to("/v1/chat/completions")
			.all()
			.iter()
			.filter(|call| is_judge(call))
			.count()
	}

	fn working_calls(&self) -> usize {
		self.provider
			.calls_to("/v1/chat/completions")
			.all()
			.iter()
			.filter(|call| !is_judge(call))
			.count()
	}

	/// Worker passes until the Run is terminal, waits for a person, or parks at
	/// an outage. A pass runs first so it can take up a stored answer.
	async fn drive(&self) -> Run {
		for _ in 0..40 {
			self.worker.worker_once().await.unwrap();
			let run = self.run().await;
			if matches!(
				run.phase(),
				RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
			) || matches!(&run.state, RunState::Waiting(wait)
				if matches!(wait.as_ref(), WaitingState::Human { .. } | WaitingState::Outage { .. }))
			{
				return run;
			}
		}
		self.run().await
	}

	/// Answer the Run's pending person request.
	async fn answer(&self, run: &Run, answer: Value) {
		let RunState::Waiting(wait) = &run.state else {
			panic!("the Run is not waiting: {run:?}");
		};
		let WaitingState::Human { request_id, .. } = wait.as_ref() else {
			panic!("the Run waits for no person: {run:?}");
		};
		let (status, answered) = common::post(
			&self.app,
			&self.token,
			&format!("/api/human-requests/{request_id}/answer"),
			answer,
		)
		.await;
		assert_eq!(status, 200, "{answered}");
	}

	async fn prompt(&self, run: &Run) -> String {
		let RunState::Waiting(wait) = &run.state else {
			panic!("the Run is not waiting: {run:?}");
		};
		let WaitingState::Human { request_id, .. } = wait.as_ref() else {
			panic!("the Run waits for no person: {run:?}");
		};
		sqlx::query_scalar("SELECT prompt FROM human_requests WHERE id = $1")
			.bind(request_id)
			.fetch_one(self.f.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	async fn cleanup(self) {
		common::cleanup(self.f, &self.url, &self.schema).await;
	}
}

/// A person's child was never delivered to the parent Run. Only the Home
/// knows that it still blocks completion (ADR 0119).
#[rstest::rstest]
#[tokio::test]
async fn an_undelivered_child_holds_the_parent_until_a_person_resolves_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(|_| answer("Ready for review."), |_| unreachable!());
	let s = Scenario::new(fixture, provider, None).await;
	let thread = s.run().await.thread_id;
	let title = "Private supporting task";
	let (status, child) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"parent_id":s.task,"title":title,"description":"Keep for personal review"}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	let id: Uuid = serde_json::from_value(child["id"].clone()).unwrap();

	let waiting = s.drive().await;
	assert_eq!(waiting.phase(), RunPhase::Waiting, "{waiting:?}");
	assert_eq!(s.working_calls(), 1);
	assert!(waiting.context.final_completion.is_none());
	assert!(waiting.context.final_settlement.is_none());
	let prompt = s.prompt(&waiting).await;
	assert!(prompt.contains("subtasks"), "{prompt}");
	assert!(!prompt.contains(title));
	assert!(!prompt.contains(&id.to_string()));
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			s.f.store.task(outside, &TEST_FIXTURE, s.task).await
		})
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Running
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			s.f.store.task(outside, &TEST_FIXTURE, id).await
		})
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Open
	);

	let (status, result) = common::post(
		&s.app,
		&s.token,
		&format!("/api/tasks/{id}/abandon"),
		json!({"revision":child["revision"],"reason":"Reviewed separately"}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	s.answer(
		&waiting,
		json!({"answer":"Continue with the available results"}),
	)
	.await;
	let finished = s.drive().await;
	assert_eq!(finished.phase(), RunPhase::Completed, "{finished:?}");
	assert_eq!(s.working_calls(), 2);
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			s.f.store.task(outside, &TEST_FIXTURE, s.task).await
		})
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Completed
	);
	for request in s.provider.calls_to("/v1/chat/completions").all() {
		let body = request.body_json::<Value>().unwrap().to_string();
		assert!(!body.contains(title));
		assert!(!body.contains(&id.to_string()));
	}
	s.cleanup().await;
}

/// A Goal judge that answers `met` completes the Task, and its request carries
/// the Goal and the working transcript. Without a Goal the same fixed reply
/// completes the Task at once (the judge is never asked).
#[rstest::rstest]
#[case::goal_met(true)]
#[case::no_goal(false)]
#[tokio::test]
async fn a_met_goal_completes_the_task_and_an_absent_goal_needs_no_judge(
	#[case] with_goal: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let goal = "Publish the report";
	let provider = provider(
		|_| answer("The report is published."),
		|_| verdict("met", "the transcript shows the published report"),
	);
	let s = Scenario::new(fixture, provider, with_goal.then_some(goal)).await;
	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	assert_eq!(s.working_calls(), 1, "{run:?}");
	if with_goal {
		assert_eq!(s.judge_calls(), 1, "{run:?}");
		let judged = s
			.provider
			.calls_to("/v1/chat/completions")
			.all()
			.into_iter()
			.find(is_judge)
			.expect("the judge was asked");
		let body: Value = judged.body_json().unwrap();
		assert!(body.to_string().contains(goal), "{body}");
		assert!(
			body.to_string().contains("The report is published."),
			"{body}"
		);
		let record = run
			.context
			.goal_judging
			.last
			.as_ref()
			.expect("the verdict is kept on the Run");
		assert_eq!(record.judgment.verdict, Verdict::Met, "{run:?}");
		assert_eq!(record.run_id, run.id);
		let completion = run
			.context
			.final_completion
			.as_ref()
			.expect("the Completion is kept");
		assert_eq!(
			completion.verdict.as_ref().map(|verdict| verdict.verdict),
			Some(Verdict::Met),
			"{run:?}"
		);
	} else {
		assert_eq!(s.judge_calls(), 0, "a Task without a Goal needs no judge");
	}
	let task = aidash_server::database::test_root(async |outside| {
		s.f.store.task(outside, &TEST_FIXTURE, s.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status, aidash_domain::TaskStatus::Completed);
	s.cleanup().await;
}

/// ADR 0274: a command that the Goal names has no mechanical verdict. The judge
/// decides, and it sees both the failed command and the later one that quotes it.
#[rstest::rstest]
#[tokio::test]
async fn a_failed_command_reaches_the_goal_judge_beside_a_later_one_that_quotes_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let provider = provider(|_| answer("Done."), |_| verdict("met", "Done"));
	let s = Scenario::new(fixture, provider, Some("Run `cargo test` successfully")).await;
	let run = s.run().await;
	let base = chrono::Utc::now();
	for (command, exit_code, created_at) in [
		("cargo test", 1, base),
		("echo 'cargo test'", 0, base + chrono::TimeDelta::seconds(1)),
	] {
		let id = Uuid::new_v4();
		let insert = Query::insert()
			.into_table(Alias::new("core_operations"))
			.columns(
				[
					"id",
					"area_id",
					"run_id",
					"credential_id",
					"tenant",
					"principal",
					"request_key",
					"digest",
					"kind",
					"state",
					"epoch",
					"generation",
					"revision",
					"policy_revision",
					"subjects",
					"input",
					"result",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(id).into(),
				Expr::value(Uuid::new_v4()).into(),
				Expr::value(run.id).into(),
				Expr::value(Uuid::new_v4()).into(),
				Expr::value("acme").into(),
				Expr::value("agent").into(),
				Expr::value(id.to_string()).into(),
				Expr::value("fixture").into(),
				Expr::value("shell").into(),
				Expr::value("completed").into(),
				Expr::value(1_i64).into(),
				Expr::value(1_i64).into(),
				Expr::value(1_i64).into(),
				Expr::value(1_i64).into(),
				Expr::value(json!([])).into(),
				Expr::value(json!({"command":command})).into(),
				Expr::value(json!({"exit_code":exit_code})).into(),
				Expr::value(created_at).into(),
			])
			.unwrap()
			.to_string(PostgresQueryBuilder);
		sqlx::query(&insert)
			.execute(s.f.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	let record = run.context.goal_judging.last.as_ref().unwrap();
	assert_eq!(record.judgment.verdict, Verdict::Met);
	assert!(
		record.model.is_some(),
		"a model gave the verdict: {record:?}"
	);
	assert_eq!(s.judge_calls(), 1);
	let judged = s
		.provider
		.calls_to("/v1/chat/completions")
		.all()
		.into_iter()
		.find(is_judge)
		.expect("the judge was asked");
	let results = shell_results(&judged.body_json().unwrap());
	let seen: Vec<_> = results
		.iter()
		.map(|result| {
			(
				result["command"].as_str().unwrap(),
				result["exit_code"].as_i64(),
			)
		})
		.collect();
	assert!(seen.contains(&("cargo test", Some(1))), "{seen:?}");
	assert!(seen.contains(&("echo 'cargo test'", Some(0))), "{seen:?}");
	s.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn replaying_a_failed_completion_preserves_its_failure(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::{TaskStatus, deliverable::Completion};
	use aidash_server::federation::Home;

	let provider = provider(|_| answer("Done."), |_| verdict("met", "Done"));
	let s = Scenario::new(fixture, provider, None).await;
	let run = s.run().await;
	let task = aidash_server::database::test_root(async |outside| {
		s.f.store.task(outside, &TEST_FIXTURE, s.task).await
	})
	.await
	.unwrap();
	s.f.store
		.transition(
			&TEST_FIXTURE,
			task.id,
			task.revision,
			task.owner.as_deref().unwrap(),
			TaskStatus::Running,
		)
		.await
		.unwrap();

	let key = run.completion_key();
	let mut completion = Completion::new(task.id, &key, "Publish failed".into(), None);
	completion.harness_failure = Some("Drive publication failed".into());
	let home = Home::new(s.f.clone(), run);
	let committed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.complete(outside, &key, &completion, &[]).await
		}))
		.await
		.unwrap();
	let replay =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home.complete(outside, &key, &completion, &[]).await
		}))
		.await
		.unwrap();

	assert_eq!(replay, committed);
	assert!(replay.failed());
	assert_eq!(
		aidash_server::database::test_root(async |outside| s
			.f
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed
	);
	s.cleanup().await;
}

/// Three `not_yet` verdicts with the same evidence stop the Run and
/// ask a person: the Goal feedback was shown to the model each time. After the
/// person answers, a `met` verdict completes the Task.
#[rstest::rstest]
#[tokio::test]
async fn three_not_yet_verdicts_ask_a_person_and_the_answer_lets_the_run_finish(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(
		|n| answer(&format!("Attempt {n}: still working.")),
		|n| {
			if n < 3 {
				verdict("not_yet", "the report is not published yet")
			} else {
				verdict("met", "the report is published")
			}
		},
	);
	let s = Scenario::new(fixture, provider, Some("Publish the report")).await;
	let waiting = s.drive().await;
	assert!(
		matches!(&waiting.state, RunState::Waiting(wait)
			if matches!(wait.as_ref(), WaitingState::Human { .. })),
		"{waiting:?}"
	);
	assert_eq!(s.working_calls(), 3, "{waiting:?}");
	assert_eq!(s.judge_calls(), 3, "{waiting:?}");
	let budget = waiting.context.goal_judging.budget.as_ref().unwrap();
	assert_eq!((budget.stalled(), budget.total()), (3, 3));
	let prompt = s.prompt(&waiting).await;
	assert!(
		prompt.contains("The Goal was judged not yet met three times"),
		"{prompt}"
	);
	// The last working request carried the judge's guidance as Goal feedback.
	let fed = s
		.provider
		.calls_to("/v1/chat/completions")
		.all()
		.into_iter()
		.rev()
		.find(|call| !is_judge(call))
		.expect("a working call");
	assert!(
		fed.body_json::<Value>()
			.unwrap()
			.to_string()
			.contains("the Goal is not yet met"),
		"the model must hear why the Goal is not met"
	);

	s.answer(
		&waiting,
		json!({"answer":"The report is at https://example.com/report"}),
	)
	.await;
	let finished = s.drive().await;
	assert_eq!(finished.phase(), RunPhase::Completed, "{finished:?}");
	assert_eq!(s.working_calls(), 4, "{finished:?}");
	assert_eq!(s.judge_calls(), 4, "{finished:?}");
	let budget = finished.context.goal_judging.budget.as_ref().unwrap();
	assert_eq!((budget.stalled(), budget.total()), (0, 3));
	assert!(finished.context.goal_judging.pending_goal_request.is_none());
	let record = finished.context.goal_judging.last.as_ref().unwrap();
	assert_eq!(record.judgment.verdict, Verdict::Met);
	s.cleanup().await;
}

/// A judge that cannot answer twice asks a person with the retry detail; the
/// Run does not complete on the working model's claim. The judge tries again
/// after the person answers.
#[rstest::rstest]
#[case::server_error(true)]
#[case::invalid_json(false)]
#[tokio::test]
async fn a_judge_that_fails_twice_asks_a_person(
	#[case] server_error: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(
		|_| answer("Everything is done."),
		move |_| {
			if server_error {
				MockResponse::json(json!({"error":{"message":"judge failed"}})).with_status(500)
			} else {
				answer("not a judgment")
			}
		},
	);
	let s = Scenario::new(fixture, provider, Some("Publish the report")).await;
	let waiting = s.drive().await;
	assert!(
		matches!(&waiting.state, RunState::Waiting(wait)
			if matches!(wait.as_ref(), WaitingState::Human { .. })),
		"{waiting:?}"
	);
	assert_eq!(s.judge_calls(), 2, "the judge is retried once: {waiting:?}");
	let prompt = s.prompt(&waiting).await;
	assert!(prompt.contains("could not give a verdict"), "{prompt}");
	assert_eq!(s.working_calls(), 1, "{waiting:?}");
	s.answer(&waiting, json!({"answer":"Use the report in the Thread"}))
		.await;
	// The fake judge keeps failing, so the Run asks again rather than completing
	// on a judgment that never arrived.
	let again = s.drive().await;
	assert!(
		matches!(&again.state, RunState::Waiting(wait)
			if matches!(wait.as_ref(), WaitingState::Human { .. })),
		"{again:?}"
	);
	assert_eq!(s.judge_calls(), 4, "{again:?}");
	assert_eq!(again.phase(), RunPhase::Waiting);
	s.cleanup().await;
}

/// An unavailable Goal judge waits for the shared Provider probe, then resumes
/// judgment with the working model's existing answer.
#[rstest::rstest]
#[tokio::test]
async fn a_goal_judge_waits_for_a_shared_provider_outage_to_recover(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(
		|_| answer("The report is published."),
		|attempt| {
			if attempt == 0 {
				MockResponse::json(json!({"error":{"message":"judge unavailable"}}))
					.with_status(503)
			} else {
				verdict("met", "the transcript shows the published report")
			}
		},
	);
	let s = Scenario::new(fixture, provider, Some("Publish the report")).await;
	let mut waiting = s.drive().await;
	assert!(
		matches!(&waiting.state, RunState::Waiting(wait)
			if matches!(wait.as_ref(), WaitingState::Outage { service, cause, .. }
				if service == "Provider" && cause.as_deref() == Some("unavailable"))),
		"{waiting:?}"
	);
	assert_eq!(s.judge_calls(), 1);
	assert_eq!(s.working_calls(), 1);
	common::advance_provider_retry(&s.f.store, &mut waiting, false).await;

	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	assert_eq!(s.judge_calls(), 2);
	assert_eq!(s.working_calls(), 1);
	s.cleanup().await;
}

/// An `impossible` verdict records the Completion but fails the Run and its
/// Task: the Completion keeps the judge's reason and no further model turn is
/// asked.
#[rstest::rstest]
#[tokio::test]
async fn an_impossible_goal_fails_the_run_after_recording_the_completion(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(
		|_| answer("I cannot do this."),
		|_| verdict("impossible", "the required source does not exist"),
	);
	let s = Scenario::new(fixture, provider, Some("Quote the missing source")).await;
	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
	assert_eq!(s.working_calls(), 1, "{run:?}");
	assert_eq!(s.judge_calls(), 1, "{run:?}");
	let completion = run
		.context
		.final_completion
		.as_ref()
		.expect("the Completion is recorded");
	assert_eq!(
		completion.verdict.as_ref().map(|verdict| verdict.verdict),
		Some(Verdict::Impossible),
		"{run:?}"
	);
	let task = aidash_server::database::test_root(async |outside| {
		s.f.store.task(outside, &TEST_FIXTURE, s.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status, aidash_domain::TaskStatus::Failed);
	s.cleanup().await;
}

/// What the model replies with as a final answer (`Answer` JSON).
fn final_answer(attachments: Value) -> MockResponse {
	answer(&json!({"text":"The report is done.","attachments":attachments}).to_string())
}

/// A final answer whose attachment list cannot be published goes back to the
/// model once with the reason; the corrected answer completes the Task, while
/// the same mistake again fails the Run with that reason.
#[rstest::rstest]
#[case::corrected(false)]
#[case::repeated(true)]
#[tokio::test]
async fn an_unpublishable_final_answer_is_told_to_the_model_once(
	#[case] repeated: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = provider(
		move |n| {
			if n == 0 || repeated {
				final_answer(json!(["/absolute/path"]))
			} else {
				final_answer(json!([]))
			}
		},
		|_| verdict("met", "the report is published"),
	);
	let s = Scenario::new(fixture, provider, None).await;
	let run = s.drive().await;
	assert_eq!(s.working_calls(), 2, "{run:?}");
	let told = s
		.provider
		.calls_to("/v1/chat/completions")
		.all()
		.into_iter()
		.nth(1)
		.expect("a second working call");
	assert!(
		told.body_json::<Value>()
			.unwrap()
			.to_string()
			.contains("The final answer was not published"),
		"the model must be told why its answer could not be published"
	);
	if repeated {
		assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
		assert!(
			run.causes
				.end_detail()
				.unwrap_or_default()
				.contains("INVALID_PATH"),
			"{run:?}"
		);
		assert!(run.context.final_completion.is_none(), "{run:?}");
	} else {
		assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
		let completion = run.context.final_completion.as_ref().expect("a Completion");
		assert_eq!(completion.text, "The report is done.");
	}
	s.cleanup().await;
}

/// Provider-owned results in a Chat reply reach the Run, without private
/// reasoning: a URL citation is kept, a file citation is not a citation the
/// Run can show, and `reasoning_details` is stripped wherever it appears.
#[rstest::rstest]
#[tokio::test]
async fn a_chat_reply_keeps_provider_url_citations_without_private_reasoning(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = MockServiceWorker::new();
	provider.handle(
		rest::post("/v1/chat/completions").respond(MockResponse::json(json!({
			"choices":[{"finish_reason":"stop","message":{
				"content":"Found it",
				"annotations":[
					{"type":"url_citation","url_citation":{"url":"https://example.com/source","title":"Source",
						"reasoning_details":"private-annotation-trace"},"reasoning":"private-annotation-reasoning"},
					{"type":"file_citation","file_citation":{"file_id":"private-file"}}
				]
			}}],
			"usage":{"prompt_tokens":5,"completion_tokens":2,"server_tool_use":{"web_search_requests":1}}
		}))),
	);
	let s = Scenario::new(fixture, provider, None).await;
	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	let activity: Vec<_> = run
		.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Assistant {
				provider_activity, ..
			} => Some(provider_activity.iter()),
			_ => None,
		})
		.flatten()
		.collect();
	assert_eq!(activity.len(), 1, "{activity:?}");
	assert_eq!(activity[0]["type"], "url_citation");
	assert_eq!(
		activity[0]["url_citation"]["url"],
		"https://example.com/source"
	);
	let text = activity[0].to_string();
	assert!(!text.contains("private-annotation"), "{text}");
	assert!(!text.contains("private-file"), "{text}");
	s.cleanup().await;
}

/// A provider rejection whose body cannot be read whole is still a rejection:
/// the Run fails after one request, never repeats the provider's private text,
/// and does not retry a 4xx.
#[rstest::rstest]
#[tokio::test]
async fn an_oversized_provider_rejection_fails_once_without_the_private_body(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let provider = MockServiceWorker::new();
	provider
		.handle(rest::post("/v1/chat/completions").respond(
			MockResponse::text("private-provider-detail ".repeat(2_000)).with_status(400),
		));
	let s = Scenario::new(fixture, provider, None).await;
	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
	assert_eq!(s.working_calls(), 1, "a 4xx is not retried: {run:?}");
	assert_eq!(s.judge_calls(), 0);
	let error = run.causes.end_detail().unwrap_or_default().to_owned();
	assert!(error.contains("400"), "{error}");
	assert!(!error.contains("private-provider-detail"), "{error}");
	s.cleanup().await;
}

/// Exercise the HTTP Task entry point, native journal, actual provider adapter
/// and terminal settlement together. The provider is a local scripted fixture.
#[rstest::rstest]
#[tokio::test]
async fn ordinary_judgment_investigates_the_working_journal_without_publishing_a_tool_turn(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let source = Arc::new(std::sync::OnceLock::<Uuid>::new());
	let target = source.clone();
	fn tools(calls: Value) -> MockResponse {
		MockResponse::json(
			json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":calls}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}),
		)
	}
	let scripted = provider(
		|n| {
			if n == 0 {
				tools(
					json!([{"id":"context","type":"function","function":{"name":"thread_read","arguments":"{}"}}]),
				)
			} else {
				answer("Synthetic handoff.")
			}
		},
		move |n| {
			if n == 0 {
				let run = *target.get().unwrap();
				tools(json!([
					{"id":"lookup","type":"function","function":{"name":"journal_read","arguments":json!({"run":run,"from":1,"through":1}).to_string()}},
					{"id":"not-a-tool","type":"function","function":{"name":"drive_publish","arguments":json!({"run":run,"body":"synthetic-private-argument"}).to_string()}}
				]))
			} else {
				verdict("met", "criteria_satisfied 0 synthetic-private-verdict")
			}
		},
	);
	let s = Scenario::new(fixture, scripted, Some("Review the synthetic handoff.")).await;
	source.set(s.run().await.id).unwrap();
	let run = s.drive().await;
	assert_eq!(run.phase(), RunPhase::Completed);
	assert_eq!(s.working_calls(), 2);
	assert_eq!(s.judge_calls(), 2);
	let state = run.context.investigation.as_ref().unwrap();
	assert_eq!(state.spent, 2);
	assert_eq!(state.turn, 1);
	assert_eq!(state.observations.len(), 2);
	assert_eq!(state.observations[0].operation, "journal_read");
	assert_eq!(state.observations[0].source_run, Some(run.id));
	assert_eq!(state.observations[1].operation, "refused");
	let inspection = json!(run.context.inspection());
	assert_eq!(inspection["judgment_run"]["judgment"]["verdict"], "met");
	assert!(!inspection.to_string().contains("synthetic-private"));
	let completion = run.context.final_completion.as_ref().unwrap();
	assert_eq!(completion.verdict.as_ref().unwrap().verdict, Verdict::Met);
	assert!(!json!(completion).to_string().contains("synthetic-private"));
	let calls = s.provider.calls_to("/v1/chat/completions").all();
	let judge = calls
		.iter()
		.filter(|c| is_judge(c))
		.map(|c| c.body_json::<Value>().unwrap())
		.collect::<Vec<_>>();
	assert!(judge[0].to_string().contains("Synthetic handoff."));
	assert!(!judge[0]["tools"].to_string().contains("drive_publish"));
	assert!(judge[1].to_string().contains("refused"));
	assert!(!judge[1].to_string().contains("synthetic-private-argument"));
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			s.f.store.task(outside, &TEST_FIXTURE, s.task).await
		})
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Completed
	);
	s.cleanup().await;
}
