//! #1439 E2E: stopping, waking and recovering conducted work (#1408, #1396,
//! #1418, #1384, #1430, ADR 0173, 0177, 0194, 0195).
//!
//! Most scenarios hand work to one parked member (a `research` Participant
//! waiting on a person's question), so the Conductor sleeps in a team wait and
//! nothing else moves until the test acts.
use super::conductor_requests::quoted_fields;
use super::work_queue_external_recovery::exhaust_run_lease_recovery;
use super::*;
use aidash_domain::{RunState, WaitingState, context::ContextEvent};
use aidash_server::authorization::services::execution::StepAuthority;
use aidash_server::database::test_root;
use common::native_application as fixture;
use std::future::Future;

fn worker(s: &Scenario) -> Harness {
	Harness {
		federation: s.runtime.clone(),
	}
}

/// The results of every Tool Call `name` in `run`'s context, oldest first.
fn results(run: &Run, name: &str) -> Vec<Value> {
	run.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Tool { call, result, .. } if call.name == name => Some(receipt(result)),
			_ => None,
		})
		.collect()
}

async fn conductor(s: &Scenario) -> Run {
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap()
}

/// The approval mode a Thread holds, if any.
async fn mode_of(s: &Scenario, thread: Uuid) -> Option<String> {
	sqlx::query_scalar("SELECT mode FROM identity_thread_approval_modes WHERE thread_id = $1")
		.bind(thread)
		.fetch_optional(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn run_of(s: &Scenario, task: Uuid) -> Run {
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.expect("the Task has a Run")
}

async fn status_of(s: &Scenario, task: Uuid) -> aidash_domain::TaskStatus {
	test_root(async |outside| s.runtime.store.task(outside, &TEST_FIXTURE, task).await)
		.await
		.unwrap()
		.status
}

/// Tick the worker until `done` holds.
async fn ticks_until<F, Fut>(s: &Scenario, what: &str, mut done: F)
where
	F: FnMut() -> Fut,
	Fut: Future<Output = bool>,
{
	let worker = worker(s);
	for _ in 0..80 {
		if done().await {
			return;
		}
		tick(&worker).await;
	}
	panic!("never reached: {what}");
}

/// A transaction that reads every Tenant's rows.
async fn deployment(s: &Scenario) -> sqlx::Transaction<'static, sqlx::Postgres> {
	begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// `run_activations` rows of `run`: one per wake or recovery claim.
async fn activations(s: &Scenario, run: Uuid) -> i64 {
	let mut tx = deployment(s).await;
	let count = sqlx::query_scalar("SELECT count(*) FROM run_activations WHERE run_id = $1")
		.bind(run)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	count
}

/// Task statuses of the Card's member Threads (the Conductor's own Thread is
/// not one of them).
async fn member_statuses(s: &Scenario) -> Vec<String> {
	sqlx::query_scalar(
		"SELECT tk.status::text FROM tasks tk JOIN threads t ON t.id = tk.thread_id \
		 WHERE t.card_thread_id = $1 AND t.id <> $1",
	)
	.bind(s.thread)
	.fetch_all(s.runtime.store.pool.fixture_driver())
	.await
	.unwrap()
}

fn open(statuses: &[String]) -> usize {
	statuses
		.iter()
		.filter(|status| {
			!matches!(
				status.as_str(),
				"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
			)
		})
		.count()
}

/// Goal-judge requests reach the provider with the deliverable record.
fn judge_calls(s: &Scenario) -> usize {
	s.requests
		.lock()
		.unwrap()
		.iter()
		.filter(|request| request.to_string().contains("aidash_deliverable_record"))
		.count()
}

fn outage(run: &Run) -> bool {
	matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { .. }))
}

fn task_wait(run: &Run) -> Option<(chrono::DateTime<Utc>, u64)> {
	match &run.state {
		RunState::Waiting(wait) => match wait.as_ref() {
			WaitingState::TaskWait {
				wake_at, cursor, ..
			} => Some((*wake_at, *cursor as u64)),
			_ => None,
		},
		_ => None,
	}
}

/// A Conductor that handed `document()`'s one Participant its work and sleeps
/// in a team wait; the Participant asked "Which edition?" and parks. `tail`
/// follows the Participant's question in the script.
async fn handed_over(fixture: &common::ApplicationFixture, tail: Vec<Value>) -> (Scenario, Uuid) {
	let mut script = vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":document().to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Check the report for errors."}),
		),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Which edition?"}),
		),
	];
	script.extend(tail);
	let scenario = Scenario::open(fixture, false, script).await;
	let handed = scenario.advance_until(|r| r.recovery.team_wait).await;
	let child = handed.recovery.team_tasks[0];
	let probe = &scenario;
	ticks_until(probe, "the member's open question", move || async move {
		probe.card().await["participants"][0]["open_questions"] == 1
	})
	.await;
	(scenario, child)
}

/// Answer the member's question so it carries on.
async fn answer_question(s: &Scenario, child: Uuid) {
	let mut tx = deployment(s).await;
	let question: Uuid = sqlx::query_scalar(
		"SELECT pending_human_request_id FROM task_executions \
		 WHERE task_id = $1 AND pending_human_request_id IS NOT NULL",
	)
	.bind(child)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, body) = common::post(
		&s.app,
		&s.token,
		&format!("/api/human-requests/{question}/answer"),
		json!({"edition":"current"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

fn queued_plan(items: &[&str]) -> Value {
	let queued = json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Summarizes one chapter"},
			{"id":"boundary","agent":"research@1.0.0","why":"The independent queue can also be fed by the surrounding team."}
		],
		"threads": [
			{"id":"queue-exit","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["worker","boundary"]],"why":"Queue exit to the surrounding team."},
			{"id":"queue-entry","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["boundary","worker"]],"back":[{"pair":["boundary","worker"],"rounds":1}],"why":"Queue input from the surrounding team."}
		],
		"load_balancing": [{
			"queue": "chapters",
			"members":["worker"],
			"source": {"items": items},
			"completion_criteria": "Each chapter is summarized.",
			"scaling": {"mode": "dynamic"},
			"why": "One child Task per chapter"
		}, {
			"queue": "followup",
			"members": ["boundary"],
			"completion_criteria": "Verify the assigned summary.",
			"why": "Keep the boundary seat queued so the plan has only item Tasks."
		}],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Each chapter returns to the Conductor"
	});
	json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"chapters","deliverable":"Every chapter summary","completion_criteria":"Each chapter is summarized.",
		"topology":queued,"dependencies":[]
	}}]})
}

fn source_plan() -> Value {
	json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"source","deliverable":"Report","completion_criteria":"Cite the report.",
		"topology":document(),"dependencies":[]
	}}]})
}

/// A Conductor with an agreed Goal, parked on a question to the requester, so
/// a test can drive its tools through `StepAuthority`.
fn parked_script() -> Vec<Value> {
	vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call("task_plan_read", json!({})),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Anything else to add?"}),
		),
	]
}

async fn parked_conductor(fixture: &common::ApplicationFixture) -> (Scenario, Run) {
	let scenario = Scenario::open(fixture, false, parked_script()).await;
	let root = scenario.until(RunPhase::Waiting).await;
	(scenario, root)
}

// --- Card stop and `team_stop` (#1408, #1396, #1418 decision 7) ---

/// The Conductor stops its own team with `team_stop`: the member's Run ends,
/// and neither a new Topology nor a new hand-over is accepted afterwards
/// (#1408). The result says what was discarded.
#[rstest::rstest]
#[tokio::test]
async fn team_stop_ends_the_team_and_a_stopped_team_takes_no_new_work(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, child) = handed_over(
		&fixture,
		vec![
			call("capability_load", json!({"alias":"team_stop"})),
			call(
				"team_stop",
				json!({"reason":"The requester changed the plan."}),
			),
			call(
				"topology_apply",
				json!({"document":document().to_string(),"revision":1}),
			),
			call("work_handoff", json!({"instruction":"Check it again."})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Shall I plan this as Tasks?"}),
			),
		],
	)
	.await;
	// The message arrives while the Conductor waits, so a turn that only catches
	// up on it may come first. That turn must not use up a scripted call.
	scenario.respond_with(|body| super::catch_up_reply(body, "Stop the team."));
	scenario.followup("Please stop the team.").await;
	// The first hand-over's own result is delivered with its wake, not before.
	let refused = |r: &Run, name: &str| {
		results(r, name)
			.iter()
			.any(|result| result.to_string().contains("was stopped"))
	};
	let conductor = scenario
		.advance_until(|r| refused(r, "topology_apply") && refused(r, "work_handoff"))
		.await;

	let stop = results(&conductor, "team_stop");
	assert_eq!(stop[0]["stopped"], true, "{stop:?}");
	assert!(stop[0]["unended_runs"].is_array(), "{stop:?}");
	assert_eq!(
		stop[0]["discarded"]["running_members"], 1,
		"the stop names the member it discards: {stop:?}"
	);
	let probe = &scenario;
	ticks_until(probe, "the member's Run ends", move || async move {
		run_of(probe, child).await.phase() == RunPhase::Cancelled
	})
	.await;
	let task = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, child)
			.await
	})
	.await
	.unwrap();
	assert!(task.status.is_terminal(), "{:?}", task.status);
}

/// `team_stop` on a Thread that never applied a team stops nothing and says
/// so; the Thread stays free to start one.
#[rstest::rstest]
#[tokio::test]
async fn team_stop_on_a_thread_without_a_team_discards_nothing(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("capability_load", json!({"alias": "team_stop"})),
			call("team_stop", json!({"reason":"Nothing was started."})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Anything else to add?"}),
			),
		],
	)
	.await;
	let run = scenario.until(RunPhase::Waiting).await;
	let stop = results(&run, "team_stop");
	assert_eq!(stop.len(), 1, "{stop:?}");
	assert_eq!(stop[0]["stopped"], true, "{stop:?}");
	assert_eq!(stop[0]["unended_runs"], json!([]), "{stop:?}");
	assert_eq!(stop[0]["discarded"]["running_items"], 0, "{stop:?}");
	assert_eq!(stop[0]["discarded"]["running_members"], 0, "{stop:?}");
}

/// Work runs either in the Task Plan or in the Thread's own team (#1408):
/// a Task Plan cannot start Tasks beside a running team, and starts them once
/// the team was stopped.
#[rstest::rstest]
#[tokio::test]
async fn a_task_plan_waits_for_the_roots_own_team_to_stop(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// The stop wakes the Conductor, which has nothing to do but ask.
	let (scenario, child) = handed_over(
		&fixture,
		vec![call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Shall I plan this as Tasks?"}),
		)],
	)
	.await;
	let root = conductor(&scenario).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let plan = source_plan();
	let refused = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan.to_string()}),
			"plan-beside-team",
		)
		.await
		.unwrap_err();
	assert!(
		refused.to_string().contains("own team is still running"),
		"{refused:?}"
	);
	let stopped = authority
		.team_stop(
			&scenario.runtime,
			&root,
			"Make room for the Task Plan.",
			"stop-for-plan",
		)
		.await
		.unwrap();
	assert_eq!(stopped["stopped"], true, "{stopped}");
	assert_eq!(stopped["discarded"]["running_members"], 1, "{stopped}");
	// A team still counts as running until its members' Runs have ended.
	let probe = &scenario;
	ticks_until(probe, "the member's Run ends", move || async move {
		run_of(probe, child).await.phase() == RunPhase::Cancelled
	})
	.await;
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan.to_string()}),
			"plan-after-stop",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
}

/// #1439 decision 14: a Task Card made for a Task Plan Task works under the
/// Approval Mode of the Card that planned it, on its own Thread and on every
/// member Thread of its team. A parent without a mode leaves the Card alone.
#[rstest::rstest]
#[tokio::test]
async fn a_task_plan_card_inherits_the_parent_cards_approval_mode(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open_in_named_space(&fixture, parked_script()).await;
	let root = scenario.until(RunPhase::Waiting).await;
	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let (status, mode) = admin
		.send(
			"PUT",
			&format!("/api/threads/{}/approval-mode", scenario.thread),
			json!({"mode":"dont_ask"}),
		)
		.await;
	assert_eq!(status, 200, "{mode}");
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":source_plan().to_string()}),
			"moded-plan",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	let card: Uuid =
		serde_json::from_value(scenario.card().await["task_plan"]["cards"]["source"].clone())
			.unwrap();
	let (status, detail) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{card}"),
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(
		detail["thread"]["scratch_space_id"],
		json!(scenario.space.unwrap())
	);
	assert_eq!(mode_of(&scenario, card).await.as_deref(), Some("dont_ask"));
	let members: Vec<Uuid> =
		sqlx::query_scalar("SELECT id FROM threads WHERE card_thread_id = $1 AND id <> $1")
			.bind(card)
			.fetch_all(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(!members.is_empty(), "the Task's team has a member Thread");
	// A planned worker has an intermediate Card without its own Conductor.
	// Its booking must address the root Run, not the worker that books it.
	let (status,duty)=common::post(&scenario.app,&scenario.token,&format!("/api/threads/{}/duties",scenario.thread),
        json!({"title":"Plan updates","mission":"Check the report.","procedure":"Read the report.","goal":"Check the report.","agent":{"id":"research","version":"1.0.0"},"trigger":{"kind":"interval","every_seconds":3600}})).await;
	assert_eq!(status, 200, "{duty}");
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{}/triggers", duty["id"].as_str().unwrap()),
		json!({"kind":"webhook"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	let hook = trigger;
	let trigger: Uuid = serde_json::from_value(hook["id"].clone()).unwrap();
	let worker = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| members.contains(&r.thread_id))
	.unwrap();
	common::duty_tools::book(&scenario.runtime.store, &worker, trigger)
		.await
		.unwrap();
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let target: (Uuid, Uuid) = sqlx::query_as(
		&Query::select()
			.columns(["task_id", "run_id"].map(Alias::new))
			.from(Alias::new("duty_bookings"))
			.and_where(Expr::col("trigger_id").eq(Expr::value(trigger)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(target, (root.task_id, root.id));
	// The event wakes that Conductor, once, although the worker booked it.
	let deliver = || {
		send_event(
			&scenario.app,
			hook["url"].as_str().unwrap(),
			hook["secret"].as_str().unwrap(),
			br#"{"conclusion":"success"}"#,
		)
	};
	let (status, delivered) = deliver().await;
	assert_eq!(status, 200, "{delivered}");
	assert_eq!(delivered["outcome"], "delivered", "{delivered}");
	let wakes = |run: Uuid| {
		let driver = scenario.runtime.store.pool.fixture_driver();
		async move {
			sqlx::query_scalar::<_, String>("SELECT reason FROM run_activations WHERE run_id = $1")
				.bind(run)
				.fetch_all(driver)
				.await
				.unwrap()
				.into_iter()
				.filter(|reason| reason.starts_with("duty_event:"))
				.collect::<Vec<_>>()
		}
	};
	let wake = format!("duty_event:{}", delivered["event_id"].as_str().unwrap());
	assert_eq!(wakes(root.id).await, std::slice::from_ref(&wake));
	assert!(wakes(worker.id).await.is_empty());
	// The booking is spent: the same event sent again reaches neither.
	let (status, again) = deliver().await;
	assert_eq!(status, 200, "{again}");
	assert_eq!(wakes(root.id).await, [wake]);
	assert!(wakes(worker.id).await.is_empty());
	for member in members {
		assert_eq!(
			mode_of(&scenario, member).await.as_deref(),
			Some("dont_ask"),
			"member Thread {member}"
		);
	}
}

/// While a Task Plan has active Tasks the Thread's own team takes no work
/// (`topology_apply`, `work_handoff`); stopping the entry locally ends its
/// member's Run and Task, and the entry reads `stopped` (#1408).
#[rstest::rstest]
#[tokio::test]
async fn an_active_task_plan_refuses_team_work_and_a_local_stop_ends_its_member(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, root) = parked_conductor(&fixture).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":source_plan().to_string()}),
			"active-plan",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	for (operation, input) in [
		("topology_apply", json!({"document":document().to_string()})),
		("work_handoff", json!({"instruction":"Check the report."})),
	] {
		let refused = authority
			.team_call(
				&scenario.runtime,
				&root,
				operation,
				input,
				&format!("beside-plan-{operation}"),
			)
			.await
			.unwrap_err();
		assert!(
			refused.to_string().contains("Task Plan has active Tasks"),
			"{operation}: {refused:?}"
		);
	}

	let stop = json!({"revision":1,"operations":[
		{"operation":"stop","id":"source","reason":"The report was withdrawn."}
	]});
	let stopped = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":stop.to_string()}),
			"stop-source",
		)
		.await
		.unwrap();
	assert_eq!(stopped["revision"], 2, "{stopped}");
	let card_thread: Uuid =
		serde_json::from_value(scenario.card().await["task_plan"]["cards"]["source"].clone())
			.unwrap();
	let worker = worker(&scenario);
	for _ in 0..40 {
		let read = authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_read",
				json!({}),
				"poll",
			)
			.await
			.unwrap();
		if read["plan"]["entries"]["source"]["execution"] == "stopped" {
			break;
		}
		tick(&worker).await;
	}
	let read = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_read",
			json!({}),
			"last",
		)
		.await
		.unwrap();
	assert_eq!(
		read["plan"]["entries"]["source"]["execution"], "stopped",
		"{read}"
	);
	assert_eq!(
		read["plan"]["entries"]["source"]["execution_reason"], "The report was withdrawn.",
		"{read}"
	);
	let tasks: Vec<String> = sqlx::query_scalar(
		"SELECT tk.status::text FROM tasks tk JOIN threads t ON t.id = tk.thread_id \
		 WHERE t.card_thread_id = $1 AND t.id <> $1",
	)
	.bind(card_thread)
	.fetch_all(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(!tasks.is_empty() && open(&tasks) == 0, "{tasks:?}");
}

// --- #1441 through the real worker ---

/// A shared cursor must cover the earlier handoff and the watched team result
/// even when 58 unrelated cancellations follow both before the lease (#2008).
#[rstest::rstest]
#[case::team_only(false)]
#[case::handoff_then_team(true)]
#[tokio::test]
async fn team_wait_events_wake_the_conductor_once_past_the_window(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] with_handoff: bool,
) {
	use aidash_server::database::native::query_scalar;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};

	let (scenario, child) = handed_over(&fixture, vec![]).await;
	let store = &scenario.runtime.store;
	// Keep the real Entry Point Task for the authorized handoff lookup.
	let member = if with_handoff {
		let member = Uuid::new_v4();
		let pending = common::fixture_json_set(
			Expr::col("pending").into(),
			&["recovery", "handoff_task"],
			json!(child),
		);
		let pending =
			common::fixture_json_set(pending, &["recovery", "team_tasks"], json!([member]));
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		common::update_fixture_pending(&mut tx, scenario.run, pending).await;
		tx.commit().await.unwrap();
		member
	} else {
		child
	};
	let before = conductor(&scenario).await;
	let (_, cursor) = task_wait(&before).unwrap();
	assert!(before.recovery.team_wait);
	assert_eq!(before.recovery.team_tasks, [member]);
	assert_eq!(before.recovery.handoff_task, with_handoff.then_some(child));
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());

	// Publish the activation burst while both the member and the Conductor are parked.
	// The scheduler coalesces notifications for two seconds.
	let created_at = Utc::now() - Span::seconds(5);
	let mut insert = Query::insert();
	insert
		.into_table(Alias::new("run_activations"))
		.columns(["run_id", "run_revision", "reason", "tenant", "created_at"].map(Alias::new))
		.returning_col(Alias::new("generation"));
	let mut watched = Vec::new();
	if with_handoff {
		watched.push((child, "COMPLETED"));
	}
	watched.push((member, "CANCELLED"));
	for (task, status) in watched
		.iter()
		.copied()
		.chain((0..58).map(|_| (Uuid::new_v4(), "CANCELLED")))
	{
		insert.values_panic([
			Expr::value(before.id),
			Expr::value(before.revision),
			Expr::value(format!("thread_task:{task}:{status}")),
			Expr::value("acme"),
			Expr::value(created_at),
		]);
	}
	let mut generations = query_scalar::<i64>(&insert.to_string(PostgresQueryBuilder))
		.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(generations.len(), watched.len() + 58);
	generations.sort_unstable();
	assert!(generations[0] > cursor as i64);
	let last_watched = generations[watched.len() - 1];

	assert!(worker(&scenario).worker_once().await.unwrap());
	let resumed = conductor(&scenario).await;
	assert!(
		!resumed.recovery.team_wait,
		"the first lease must end the wait"
	);
	assert!(resumed.recovery.team_tasks.is_empty());
	assert_eq!(resumed.recovery.handoff_task, None);
	assert_eq!(resumed.recovery.thread_event_cursor, Some(last_watched));
	let wake = resumed.state.tool().unwrap().wait_result.as_ref().unwrap();
	assert_eq!(wake["reason"], "thread_event");
	assert_eq!(wake["has_more"], false);
	let changes = wake["changes"].as_array().unwrap();
	assert_eq!(changes.len(), watched.len(), "{wake}");
	for (change, (task, status)) in changes.iter().zip(watched) {
		assert_eq!(change["task_id"], json!(task));
		assert_eq!(change["status"], status);
	}

	// Re-arm the same watch at the cursor saved by the worker. Neither the
	// consumed event nor the newer siblings should make another lease due.
	let token = Uuid::new_v4();
	let mut next = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(next.id, before.id);
	next.recovery.team_wait = true;
	next.recovery.team_tasks = before.recovery.team_tasks;
	next.recovery.handoff_task = before.recovery.handoff_task;
	next.state = before.state;
	let RunState::Waiting(wait) = &mut next.state else {
		panic!("expected a wait")
	};
	let WaitingState::TaskWait { cursor, .. } = wait.as_mut() else {
		panic!("expected a Task wait")
	};
	*cursor = next.recovery.thread_event_cursor.unwrap();
	let saved = store
		.save_run(
			&TEST_FIXTURE,
			&next,
			token,
			aidash_domain::run_state::RunEventKind::WaitingForTeam,
		)
		.await
		.unwrap();
	let restarted = worker(&scenario);
	assert!(!restarted.worker_once().await.unwrap());
	assert_eq!(conductor(&scenario).await.revision, saved.revision);
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
}

/// Repeated terminal activations of a pending handoff must not fill the window
/// ahead of an older watched member and let `handoff_only` advance past it (#2008).
#[rstest::rstest]
#[tokio::test]
async fn older_member_survives_a_handoff_burst_and_both_deliver_once(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::database::native::query_scalar;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};

	let (scenario, child) = handed_over(&fixture, vec![]).await;
	let store = &scenario.runtime.store;
	let member = Uuid::new_v4();
	let pending = common::fixture_json_set(
		Expr::col("pending").into(),
		&["recovery", "handoff_task"],
		json!(child),
	);
	let pending = common::fixture_json_set(pending, &["recovery", "team_tasks"], json!([member]));
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	common::update_fixture_pending(&mut tx, scenario.run, pending).await;
	tx.commit().await.unwrap();

	let before = conductor(&scenario).await;
	let (_, cursor) = task_wait(&before).unwrap();
	assert!(before.recovery.team_wait);
	assert_eq!(before.recovery.team_tasks, [member]);
	assert_eq!(before.recovery.handoff_task, Some(child));

	let created_at = Utc::now() - Span::seconds(5);
	let mut insert = Query::insert();
	insert
		.into_table(Alias::new("run_activations"))
		.columns(["run_id", "run_revision", "reason", "tenant", "created_at"].map(Alias::new))
		.returning_col(Alias::new("generation"));
	insert.values_panic([
		Expr::value(before.id),
		Expr::value(before.revision),
		Expr::value(format!("thread_task:{member}:CANCELLED")),
		Expr::value("acme"),
		Expr::value(created_at),
	]);
	for status in std::iter::repeat_n("FAILED", 34).chain(std::iter::once("COMPLETED")) {
		insert.values_panic([
			Expr::value(before.id),
			Expr::value(before.revision),
			Expr::value(format!("thread_task:{child}:{status}")),
			Expr::value("acme"),
			Expr::value(created_at),
		]);
	}
	let mut generations = query_scalar::<i64>(&insert.to_string(PostgresQueryBuilder))
		.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(generations.len(), 36);
	generations.sort_unstable();
	assert!(generations[0] > cursor as i64);
	let last_handoff = *generations.last().unwrap();

	assert!(worker(&scenario).worker_once().await.unwrap());
	let resumed = conductor(&scenario).await;
	assert!(
		!resumed.recovery.team_wait,
		"the older watched member must not be left waiting behind the handoff burst"
	);
	assert!(resumed.recovery.team_tasks.is_empty());
	assert_eq!(resumed.recovery.handoff_task, None);
	assert_eq!(resumed.recovery.thread_event_cursor, Some(last_handoff));
	let wake = resumed.state.tool().unwrap().wait_result.as_ref().unwrap();
	assert_eq!(wake["reason"], "thread_event");
	assert_eq!(wake["has_more"], false);
	let changes = wake["changes"].as_array().unwrap();
	assert_eq!(changes.len(), 2, "{wake}");
	assert_eq!(changes[0]["task_id"], json!(member));
	assert_eq!(changes[0]["status"], "CANCELLED");
	assert_eq!(changes[1]["task_id"], json!(child));
	assert_eq!(changes[1]["status"], "COMPLETED");

	// A fresh Worker at the saved cursor sees no pending member or duplicate delivery.
	let token = Uuid::new_v4();
	let mut next = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(next.id, before.id);
	next.recovery.team_wait = true;
	next.recovery.team_tasks = before.recovery.team_tasks;
	next.recovery.handoff_task = before.recovery.handoff_task;
	next.state = before.state;
	let RunState::Waiting(wait) = &mut next.state else {
		panic!("expected a wait")
	};
	let WaitingState::TaskWait { cursor, .. } = wait.as_mut() else {
		panic!("expected a Task wait")
	};
	*cursor = next.recovery.thread_event_cursor.unwrap();
	let saved = store
		.save_run(
			&TEST_FIXTURE,
			&next,
			token,
			aidash_domain::run_state::RunEventKind::WaitingForTeam,
		)
		.await
		.unwrap();
	let restarted = worker(&scenario);
	assert!(!restarted.worker_once().await.unwrap());
	assert_eq!(conductor(&scenario).await.revision, saved.revision);
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
}

/// A team wait that resumes without news is not scheduled again: the first
/// `wake_at` and cursor stay, no activation row is added, and the Conductor
/// asks the model nothing while its member waits for a person (ADR 0195).
#[rstest::rstest]
#[tokio::test]
async fn a_waiting_conductor_is_not_reactivated_without_news(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, _child) = handed_over(&fixture, vec![]).await;
	let worker = worker(&scenario);
	for _ in 0..10 {
		tick(&worker).await;
	}
	let before = conductor(&scenario).await;
	let wait = task_wait(&before).expect("a team wait");
	let rows = activations(&scenario, scenario.run).await;
	let attempts = scenario.attempts().await;
	let inferences = scenario.inference_attempts().await;
	for _ in 0..30 {
		tick(&worker).await;
	}
	let after = conductor(&scenario).await;
	assert_eq!(after.phase(), RunPhase::Waiting);
	assert!(after.recovery.team_wait);
	assert_eq!(
		task_wait(&after),
		Some(wait),
		"a quiet resume keeps the first wake_at and cursor"
	);
	assert_eq!(
		activations(&scenario, scenario.run).await,
		rows,
		"a wake without news added activations"
	);
	assert_eq!(scenario.attempts().await, attempts);
	assert_eq!(scenario.inference_attempts().await, inferences);
}

/// A Task Plan Task made only of Work Queue items has no member Task, yet the
/// Conductor that ends a turn while it runs waits instead of running the Goal
/// judge (ADR 0195).
#[rstest::rstest]
#[tokio::test]
async fn the_goal_judge_does_not_run_while_a_queue_only_plan_task_runs(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Summarize both chapters."})),
			call(
				"task_plan_apply",
				json!({"document":queued_plan(&["ch-1", "ch-2"]).to_string()}),
			),
			say("The chapters are being summarized."),
		],
	)
	.await;
	// The queue's item Runs share the provider: they park on a question, and
	// only the Conductor's own requests (and the judge's) read the script.
	scenario.respond_with(|body| {
		if let Some(reply) = super::catch_up_reply(body, "Report how far the chapters are.") {
			return Some(reply);
		}
		let conductor = body["tools"].to_string().contains("task_plan_apply")
			|| body.to_string().contains("aidash_deliverable_record");
		(!conductor).then(|| {
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition?"}),
			)
		})
	});
	// Applying the plan parks the Conductor on its Tasks. The requester's
	// question wakes it, and it ends that turn with text while they still run.
	scenario.advance_until(|r| r.recovery.team_wait).await;
	scenario.followup("How far are the chapters?").await;
	let run = scenario
		.advance_until(|r| {
			scenario.responses.lock().unwrap().is_empty() && r.phase() == RunPhase::Waiting
		})
		.await;
	let worker = worker(&scenario);
	for _ in 0..4 {
		tick(&worker).await;
	}
	assert_eq!(
		judge_calls(&scenario),
		0,
		"the Goal judge ran while a plan Task still ran"
	);
	let after = conductor(&scenario).await;
	assert_eq!(after.phase(), RunPhase::Waiting, "{:?}", run.phase());
	assert!(
		scenario.card().await["task_plan"]["plan"]["entries"]["chapters"]["execution"]
			.as_str()
			.is_some_and(|execution| execution == "running" || execution == "failed"),
		"{}",
		scenario.card().await
	);
}

/// A star of three members: the hub asks the writer and the reviewer, each of
/// whom returns its work, and the hub returns last.
fn star_script() -> Vec<Value> {
	let ids = ["lead", "writer", "reviewer"];
	let mut doc = document();
	let member = doc["participants"][0].clone();
	doc["participants"] = json!(ids.map(|id| {
		let mut p = member.clone();
		p["id"] = json!(id);
		p
	}));
	doc["entry_points"] = json!(["lead"]);
	doc["exit_points"] = json!(["lead"]);
	doc["threads"] = json!(["writer", "reviewer"].map(|to| json!({
		"id":format!("to-{to}"),"participants":["lead",to],"writers":["lead",to],
		"ask":[["lead",to]],"pass":[],"why":"standard"
	})));
	let mut script = vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Check the report."})),
	];
	for to in ["writer", "reviewer"] {
		script.push(call(
			"ask",
			json!({"thread":format!("to-{to}"),"to":to,"content":"Review your section."}),
		));
		script.push(call(
			"work_return",
			json!({"content":format!("Checked by {to}.")}),
		));
	}
	script.extend([
		call("work_return", json!({"content":"Both sections checked."})),
		say("Both sections checked."),
		say(r#"{"verdict":"met","reason":"Both checks completed."}"#),
	]);
	script
}

/// A member that returns its work stays RUNNING while the team still has
/// outstanding work: its Task is not completed under a hub that may ask it
/// again (ADR 0195).
#[rstest::rstest]
#[tokio::test]
async fn a_member_that_returned_its_work_stays_running_while_the_team_still_works(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let script = star_script();
	let total = script.len();
	let scenario = Scenario::open(&fixture, false, script).await;
	let worker = worker(&scenario);
	let mut observed = 0;
	for _ in 0..200 {
		if conductor(&scenario).await.phase().is_terminal() {
			break;
		}
		let left = scenario.responses.lock().unwrap().len();
		// The writer's `work_return` is consumed (index 4), the reviewer's (6) not yet.
		if left == total - 5 || left == total - 6 {
			let statuses = member_statuses(&scenario).await;
			assert_eq!(
				open(&statuses),
				3,
				"a member that returned while the team still works must stay RUNNING: {statuses:?}"
			);
			observed += 1;
		}
		tick(&worker).await;
	}
	assert!(observed > 0, "never saw the team between the two returns");
	scenario.until(RunPhase::Completed).await;
}

/// ADR 0195: once the team settles, every member that returned its work is
/// COMPLETED. The settle step runs only for Task Plan teams (`plan_root`), so
/// a Thread's own team keeps its members RUNNING in a one-hour team wait after
/// the Conductor completed: Pod capacity stays held.
#[rstest::rstest]
#[tokio::test]
async fn a_settled_root_team_leaves_no_running_member(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, star_script()).await;
	scenario.until(RunPhase::Completed).await;
	let worker = worker(&scenario);
	for _ in 0..20 {
		if open(&member_statuses(&scenario).await) == 0 {
			break;
		}
		tick(&worker).await;
	}
	let statuses = member_statuses(&scenario).await;
	assert_eq!(open(&statuses), 0, "{statuses:?}");
}

/// #1430: a member returns its work while the Conductor sleeps. The Conductor
/// wakes, passes step admission and finishes; it is never paused by the system,
/// and the member's own output is not among its own read dependencies.
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_woken_by_a_members_return_is_not_system_paused(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Report the amount."})),
			call("topology_apply", json!({"document":document().to_string()})),
			call("work_handoff", json!({"instruction":"Report the amount."})),
			call("work_return", json!({"content":"The amount is 120 yen."})),
			say("The participant reported 120 yen."),
			say(r#"{"verdict":"met","reason":"The amount was reported."}"#),
		],
	)
	.await;
	let handed = scenario.advance_until(|r| r.recovery.team_wait).await;
	let child = handed.recovery.team_tasks[0];
	let done = scenario.until(RunPhase::Completed).await;
	assert_eq!(
		done.control,
		aidash_domain::RunControl::Active,
		"{:?}",
		done.causes
	);
	assert!(done.causes.current_wait.is_none(), "{:?}", done.causes);
	let member = run_of(&scenario, child).await;
	let mut tx = deployment(&scenario).await;
	let own_reads: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_run_reads r \
		 JOIN authorization_run_outputs o ON o.run_id = r.run_id \
		   AND o.resource_kind = r.resource_kind AND o.resource_id = r.resource_id \
		 WHERE r.run_id = $1",
	)
	.bind(member.id)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		own_reads, 0,
		"a Run's own outputs are not its read dependencies"
	);
}

// --- Goal judge (#1418 decisions 2 and 8) ---

/// Three `not_yet` verdicts in a row, with no tool call in between, send the
/// question to the requester instead of a fourth turn.
#[rstest::rstest]
#[tokio::test]
async fn three_not_yet_verdicts_ask_the_requester_for_guidance(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let not_yet = || {
		say(
			r#"{"verdict":"not_yet","reason":"Read the report first.","unmet_criterion":"The report is explained","correction":"Read the report"}"#,
		)
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Explain the report."})),
			say("Draft one."),
			not_yet(),
			say("Draft two."),
			not_yet(),
			say("Draft three."),
			not_yet(),
		],
	)
	.await;
	let run = scenario
		.advance_until(|r| r.phase() == RunPhase::Waiting)
		.await;
	assert_eq!(scenario.requests.lock().unwrap().len(), 7);
	let mut tx = deployment(&scenario).await;
	let question: Option<Uuid> =
		sqlx::query_scalar("SELECT pending_human_request_id FROM task_executions WHERE id = $1")
			.bind(run.id)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
	tx.commit().await.unwrap();
	assert!(question.is_some(), "the requester was asked: {run:?}");
}

// --- Recovery (#786, ADR 0184, ADR 0194) ---

/// A worker takes the woken Conductor and dies; another worker recovers it
/// once. The team wait, its Task list and the member's open question survive,
/// and the Conductor answers exactly once.
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_recovered_after_a_lost_lease_keeps_its_team_wait(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, child) = handed_over(
		&fixture,
		vec![
			say("The team is still checking."),
			call("work_return", json!({"content":"No errors found."})),
			say("The participant checked the report."),
			say(r#"{"verdict":"met","reason":"The report was checked."}"#),
		],
	)
	.await;
	let before = conductor(&scenario).await;
	let attempts = scenario.attempts().await;
	scenario.followup("Please also check the dates.").await;
	let store = &scenario.runtime.store;
	let leased = store
		.lease_run(Uuid::new_v4(), 600)
		.await
		.unwrap()
		.expect("the woken Conductor is due");
	assert_eq!(leased.id, scenario.run, "only the Conductor was woken");
	let mut tx = deployment(&scenario).await;
	sqlx::query("UPDATE run_leases SET until = now() - interval '1 second' WHERE run_id = $1")
		.bind(scenario.run)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let probe = &scenario;
	ticks_until(
		probe,
		"another worker takes the Conductor over",
		move || async move { probe.attempts().await > attempts },
	)
	.await;
	let worker = worker(&scenario);
	for _ in 0..5 {
		tick(&worker).await;
	}
	assert_eq!(
		scenario.attempts().await,
		attempts + 1,
		"the recovered step answered more than once"
	);
	let after = conductor(&scenario).await;
	assert_eq!(after.phase(), RunPhase::Waiting);
	assert!(after.recovery.team_wait);
	assert_eq!(after.recovery.team_tasks, before.recovery.team_tasks);
	assert!(!run_of(&scenario, child).await.phase().is_terminal());

	answer_question(&scenario, child).await;
	scenario.until(RunPhase::Completed).await;
}

/// The provider is out while the woken Conductor answers. It waits out the
/// outage without losing its team wait or touching the member, then answers
/// and the conduct finishes (ADR 0184).
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_waits_out_a_provider_outage_without_losing_its_team(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, child) = handed_over(
		&fixture,
		vec![
			http_failure(503, None),
			say("The team is still checking."),
			call("work_return", json!({"content":"No errors found."})),
			say("The participant checked the report."),
			say(r#"{"verdict":"met","reason":"The report was checked."}"#),
		],
	)
	.await;
	let before = conductor(&scenario).await;
	let sent = scenario.requests.lock().unwrap().len();
	scenario.followup("Please also check the dates.").await;
	let waiting = scenario.advance_until(outage).await;
	assert_eq!(waiting.control, aidash_domain::RunControl::Active);
	assert!(waiting.recovery.team_wait);
	assert_eq!(waiting.recovery.team_tasks, before.recovery.team_tasks);
	assert_eq!(
		scenario.requests.lock().unwrap().len(),
		sent + 1,
		"one request met the outage"
	);
	assert!(!run_of(&scenario, child).await.phase().is_terminal());

	// The retry is the same step: the Conductor answers and sleeps again.
	let resumed = scenario
		.advance_until(|r| scenario.responses.lock().unwrap().len() == 3 && task_wait(r).is_some())
		.await;
	assert!(resumed.recovery.team_wait);
	assert_eq!(resumed.recovery.team_tasks, before.recovery.team_tasks);
	answer_question(&scenario, child).await;
	scenario.until(RunPhase::Completed).await;
}

/// The reply to a turn that only catches up on Run messages. A return and the
/// user's restart message can cross a page boundary; that turn has its own reads
/// and summary and must not consume the next handoff or the Goal verdict.
fn catch_up_reply(read: &mut std::collections::BTreeSet<String>, body: &Value) -> Option<Value> {
	let context = common::captured_context(body);
	let snapshot = &context["snapshot"];
	if !snapshot["turn_instructions"]
		.to_string()
		.contains("Run-message catch-up")
	{
		return None;
	}
	let page = snapshot["run_messages"].as_array().into_iter().flatten();
	let references = page
		.filter(|m| m["requires_thread_read"] == true)
		.map(|m| &m["record"]["id"])
		.chain(
			snapshot["deferred_run_message_reads"]
				.as_array()
				.into_iter()
				.flatten(),
		);
	for id in references {
		if read.insert(id.as_str().expect("message id").to_owned()) {
			return Some(call("thread_read", json!({"kind":"message","id":id})));
		}
	}
	Some(say(
		"Check the report again after restarting the stopped worker.",
	))
}

/// Whether a member of the team, not its Conductor, asks for this reply.
fn from_member(body: &Value) -> bool {
	body["tools"].as_array().is_some_and(|tools| {
		tools
			.iter()
			.any(|tool| tool["function"]["name"] == "work_return")
	})
}

pub(super) fn script_restarting_worker(s: &Scenario) {
	script_member_replies(
		s,
		VecDeque::from([
			call("work_return", json!({"content":"First pass complete."})),
			call("work_return", json!({"content":"Report checked."})),
		]),
	);
}

pub(super) fn script_member_replies(s: &Scenario, mut members: VecDeque<Value>) {
	let mut read = std::collections::BTreeSet::new();
	s.respond_with(move |body| {
		catch_up_reply(&mut read, body).or_else(|| {
			from_member(body).then(|| members.pop_front().expect("unexpected member turn"))
		})
	});
}

// An assignment still held at cancellation would stop the whole team (ADR 0216).
pub(super) async fn wait_for_return(s: &Scenario, task: Uuid) {
	ticks_until(s, "the worker returned its assignment", || async {
		let member = run_of(s, task).await;
		// A successful return parks at the Tool Call. Its context result is
		// appended only when the next assignment wakes the member.
		if member.recovery.team_wait
			&& let RunState::Waiting(wait) = &member.state
			&& let WaitingState::TaskWait {
				resume: aidash_domain::run_state::ResumeState::ToolCall(call),
				..
			} = wait.as_ref()
		{
			call.response
				.tool_calls
				.get(call.cursor)
				.is_some_and(|tool| tool.name == "work_return")
		} else {
			false
		}
	})
	.await;
}

async fn cancel_member(scenario: &Scenario, task: Uuid) {
	let old_run = run_of(scenario, task).await;
	let (status, stopped) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{}/control", old_run.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
}

/// Cancelling the sole holder orphans the assignment (ADR 0216).
/// Only a new Task Plan can take the work from that stopped team.
#[rstest::rstest]
#[tokio::test]
async fn cancelling_the_only_holder_restarts_work_through_the_plan(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document().to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			call(
				"topology_apply",
				json!({"document":document().to_string(),"revision":1}),
			),
			call(
				"task_plan_apply",
				json!({"document":source_plan().to_string()}),
			),
		],
	)
	.await;
	let waiting = scenario.advance_until(|r| r.recovery.team_wait).await;
	let holder = waiting.recovery.team_tasks[0];
	cancel_member(&scenario, holder).await;
	let restarted = scenario
		.advance_until(|r| {
			r.recovery.team_wait
				&& !r.recovery.team_tasks.is_empty()
				&& !r.recovery.team_tasks.contains(&holder)
		})
		.await;
	let applied = results(&restarted, "topology_apply");
	assert!(
		applied
			.iter()
			.any(|result| result.to_string().contains("was stopped")),
		"{applied:?}"
	);
	let card = scenario.card().await;
	assert!(card["task_plan"]["cards"]["source"].is_string(), "{card}");
}

#[rstest::rstest]
#[tokio::test]
async fn restarting_before_the_first_ask_keeps_only_undelivered_seat_instructions(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use super::topology::member_inputs;

	let team = star_with_link();
	let mut book = json!(aidash_domain::playbook::Playbook::from_topology(
		&serde_json::from_value(team.clone()).unwrap(),
		"Check a report",
	));
	let worker_instruction = "Summarize the findings in a table.";
	let helper_instruction = "Cite the page number for every total.";
	let seats = &mut book["tasks"][0]["topology"]["participants"];
	seats[0]["instruction"] = json!(worker_instruction);
	seats[1]["instruction"] = json!(helper_instruction);
	let ask = |text: &str| {
		call(
			"ask",
			json!({"thread":"exchange","to":"helper","content":text}),
		)
	};
	let first_question = "Check the subtotal.";
	let second_question = "Check the grand total.";
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call(
				"topology_apply",
				json!({"document":team.to_string(),"revision":1}),
			),
			call(
				"work_handoff",
				json!({"instruction":"Check the report again."}),
			),
			say("The worker checked the report."),
			say(r#"{"verdict":"met","reason":"The worker checked the report."}"#),
		],
		Start::Playbook(book, true),
	)
	.await;
	script_member_replies(
		&scenario,
		VecDeque::from([
			call("work_return", json!({"content":"First pass complete."})),
			ask(first_question),
			call("work_return", json!({"content":"Subtotal checked."})),
			ask(second_question),
			call("work_return", json!({"content":"Grand total checked."})),
			call("work_return", json!({"content":"Report checked."})),
		]),
	);
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let card = scenario.card().await;
	let worker = card["participants"]
		.as_array()
		.unwrap()
		.iter()
		.find(|p| p["id"] == "worker")
		.unwrap();
	let old_task = serde_json::from_value(worker["current_work"]["id"].clone()).unwrap();
	assert!(
		member_inputs(&scenario, "worker")
			.await
			.iter()
			.any(|input| input.contains(worker_instruction))
	);
	// Restart an idle seat here. Cancelling a holder stops the whole team.
	wait_for_return(&scenario, old_task).await;
	cancel_member(&scenario, old_task).await;
	scenario
		.followup("The worker stopped. Start it again.")
		.await;
	scenario
		.advance_until(|r| r.recovery.team_wait && !r.recovery.team_tasks.contains(&old_task))
		.await;
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 2, "{card}");
	assert_eq!(
		card["task_plan"]["playbooks"]["use"], "as_written",
		"{card}"
	);
	scenario.until(RunPhase::Completed).await;

	let helper = member_inputs(&scenario, "helper").await;
	let first = helper
		.iter()
		.find(|input| input.contains(first_question))
		.expect("the helper received the first ask");
	assert!(first.contains(helper_instruction), "{first}");
	assert!(
		helper.iter().any(|input| input.contains(second_question)),
		"{helper:?}"
	);
	assert_eq!(
		helper.join("\n").matches(helper_instruction).count(),
		1,
		"{helper:?}"
	);
	let worker = member_inputs(&scenario, "worker").await;
	assert_eq!(
		worker.join("\n").matches(worker_instruction).count(),
		1,
		"{worker:?}"
	);
}

/// `from: "fresh"` restarts the worker as a new Task, as an ordinary restart
/// does, and the Conductor continues with it (ADR 0194).
#[rstest::rstest]
#[tokio::test]
async fn a_fresh_restart_replaces_the_stopped_worker_with_a_new_task(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = document();
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			call(
				"topology_apply",
				json!({"document":team.to_string(),"revision":1,"from":"fresh"}),
			),
			call(
				"work_handoff",
				json!({"instruction":"Check the report again."}),
			),
			say("The worker checked the report."),
			say(r#"{"verdict":"met","reason":"The worker checked the report."}"#),
		],
	)
	.await;
	script_restarting_worker(&scenario);
	let first = scenario.advance_until(|r| r.recovery.team_wait).await;
	let old_task = first.recovery.team_tasks[0];
	wait_for_return(&scenario, old_task).await;
	cancel_member(&scenario, old_task).await;
	scenario
		.followup("The worker stopped. Start it again from scratch.")
		.await;
	let second = scenario
		.advance_until(|r| r.recovery.team_wait && r.recovery.team_tasks != [old_task])
		.await;
	let new_task = second.recovery.team_tasks[0];
	assert_ne!(new_task, old_task);
	let old = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, old_task)
			.await
	})
	.await
	.unwrap();
	assert_eq!(old.status, aidash_domain::TaskStatus::Cancelled);
	let applied = results(&second, "topology_apply");
	assert!(
		applied
			.iter()
			.all(|result| !result.to_string().contains("error")),
		"{applied:?}"
	);
	scenario.until(RunPhase::Completed).await;
	assert!(scenario.responses.lock().unwrap().is_empty());
}

fn ocr_pipeline() -> Value {
	let seats = ["dispatcher", "ocr", "checker", "collector"];
	let participants: Vec<_> = seats
		.iter()
		.map(|id| {
			json!({
				"id": id, "agent": "research@1.0.0", "why": "Process a scanned page"
			})
		})
		.collect();
	let threads: Vec<_> = seats
		.windows(2)
		.map(|pair| {
			json!({
				"id": format!("from-{}", pair[0]), "participants": pair, "writers": pair,
				"pass": [pair], "ask": [], "why": "Send the page to the next stage"
			})
		})
		.collect();
	json!({
		"participants": participants, "threads": threads,
		"entry_points":["dispatcher"], "exit_points":["collector"], "why_entry_exit":"One combined result",
		"load_balancing":[{"queue":"pages","members":["ocr","checker"],"completion_criteria":"Page verified", "why":"One page per item"}]
	})
}

#[rstest::rstest]
#[case::plain_final_answer(false, false)]
#[case::refused_return_and_idle_collector(true, false)]
#[case::corrected_return(false, true)]
#[tokio::test]
async fn orphaned_work_and_host_return_wake_the_conductor(
	#[case] pipeline: bool,
	#[case] corrected: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = source_plan();
	let task = &mut plan["operations"][0]["task"];
	task["id"] = json!("verified-ocr");
	task["deliverable"] = json!("Verified transcription of page 30");
	if pipeline {
		task["topology"] = ocr_pipeline();
	}
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the scanned report."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			call("task_plan_read", json!({})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Review the outcome?"}),
			),
		],
	)
	.await;
	let mut replies = VecDeque::new();
	if pipeline {
		replies.push_back(call("work_return", json!({"content":"Page 30"})));
	}
	replies.push_back(say("First draft"));
	replies.push_back(say("Second draft"));
	if corrected {
		replies.push_back(call("work_return", json!({"content":"Verified page 30"})));
	}
	replies.push_back(say(
		"Page 30 could not be read because file_read was refused.",
	));
	scenario.respond_with(move |request| {
		if request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		}) {
			replies.pop_front()
		} else {
			None
		}
	});
	let waiting = scenario.advance_until(|r| r.recovery.team_wait).await;
	let members = waiting.recovery.team_tasks;
	assert_eq!(members.len(), if pipeline { 2 } else { 1 });
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_read").is_some())
		.await;
	let read = root_tool_result(&root, "task_plan_read").unwrap();
	let entry = &read["plan"]["entries"]["verified-ocr"];
	assert_eq!(
		entry["execution"],
		if pipeline { "failed" } else { "finished" },
		"{read}"
	);
	assert_eq!(judge_calls(&scenario), 0);
	assert_eq!(read["results"], json!([]));
	let members_view = entry["members"].as_array().expect("plan member details");
	assert_eq!(members_view.len(), members.len());
	let holder = members_view
		.iter()
		.find(|m| corrected || m["completion_message_id"].is_string())
		.expect("holder completion");
	let id = serde_json::from_value(holder["task_id"].clone()).unwrap();
	assert!(members.contains(&id));
	let participant = run_of(&scenario, id).await;
	let notices = participant
		.context
		.events()
		.filter(|event| {
			matches!(
				event,
				ContextEvent::GoalFeedback {
					notice: aidash_domain::agent_result::GoalNotice::HoldingWork { .. }
				}
			)
		})
		.count();
	assert_eq!(notices, 2);
	assert_eq!(holder["thread_id"], json!(participant.thread_id));
	// The guide quotes the notice. Inspect actual deliveries to the Conductor.
	let host_returns = async || {
		let prefix = format!(
			"{}host-return:",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX
		);
		test_root(async |outside| {
			scenario
				.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.filter(|input| input.idempotency_key.starts_with(&prefix))
		.map(|input| {
			assert!(
				input
					.content
					.contains("Ended without work_return; the host returned its last message."),
				"{}",
				input.content
			);
			quoted_fields(&input.content, "host_returned").unwrap()
		})
		.collect::<Vec<_>>()
	};
	if corrected {
		assert_eq!(
			root_tool_result(&participant, "work_return").unwrap()["sent"],
			true
		);
		let s = &scenario;
		ticks_until(
			s,
			"the worker to finish after correcting its return",
			move || async move { run_of(s, id).await.phase() == RunPhase::Completed },
		)
		.await;
		assert_eq!(run_of(s, id).await.recovery.held_work_notices, 0);
		assert!(host_returns().await.is_empty());
		return;
	}
	let completion = &holder["completion_message_id"];
	let wake = root_tool_result(&root, "task_plan_apply").unwrap();
	assert!(
		wake["changes"]
			.as_array()
			.unwrap()
			.iter()
			.any(|change| change["completion_message_id"] == *completion
				&& change["thread_id"] == holder["thread_id"]),
		"{wake}"
	);
	if pipeline {
		assert!(host_returns().await.is_empty());
		assert_eq!(holder["status"], "FAILED");
		let reason = holder["outcome_reason"].as_str().unwrap();
		assert!(
			reason.contains("dispatcher") && reason.contains("holding work"),
			"{reason}"
		);
		let collector = members.into_iter().find(|other| *other != id).unwrap();
		let s = &scenario;
		ticks_until(s, "the idle collector to stop", move || async move {
			run_of(s, collector).await.phase() == RunPhase::Cancelled
		})
		.await;
		return;
	}
	assert_eq!(holder["status"], "COMPLETED");
	assert!(holder["outcome"].is_null());
	assert!(!read.to_string().contains("file_read was refused"));
	assert_eq!(
		host_returns().await,
		[json!({
			"returned_by":"host",
			"completion_message_id":completion
		})]
	);
	scenario.responses.lock().unwrap().push_front(call(
		"thread_read",
		json!({
			"kind":"message","thread_id":holder["thread_id"],"id":completion
		}),
	));
	let root = scenario
		.advance_until(|r| root_tool_result(r, "thread_read").is_some())
		.await;
	let message = root_tool_result(&root, "thread_read").unwrap();
	assert!(
		message.to_string().contains("file_read was refused"),
		"{message}"
	);
	{
		let mut responses = scenario.responses.lock().unwrap();
		responses.push_front(call(
			"task_plan_confirm",
			json!({"task":"verified-ocr", "result":"read-error", "message":completion}),
		));
		responses.push_front(call(
			"capability_load",
			json!({"alias": "task_plan_confirm"}),
		));
	}
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_confirm").is_some())
		.await;
	assert_eq!(
		root_tool_result(&root, "task_plan_confirm").unwrap()["version"],
		*completion
	);
}

/// The Run of a Conductor can fail while a seat of its plan is still at work. An ended
/// Run takes no input, so what the seat returns stays on the Conductor's Thread, and
/// the seat completes.
#[rstest::rstest]
#[case::returned(
	call("work_return", json!({"content":"Report checked."})),
	"Report checked."
)]
#[case::host_returned(
	say("Report checked."),
	"Ended without work_return; the host returned its last message."
)]
#[tokio::test]
async fn a_member_returns_its_work_after_its_conductor_has_failed(
	#[case] reply: Value,
	#[case] told: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange: the member waits for a person when the Conductor's Run fails.
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the scanned report."})),
			call(
				"task_plan_apply",
				json!({"document":source_plan().to_string()}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition?"}),
			),
		],
	)
	.await;
	let s = &scenario;
	let waiting = s.advance_until(|r| r.recovery.team_wait).await;
	let member = waiting.recovery.team_tasks[0];
	ticks_until(s, "the member's open question", move || async move {
		matches!(
			&run_of(s, member).await.state,
			RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Human { .. })
		)
	})
	.await;
	s.followup("Is there any news?").await;
	exhaust_run_lease_recovery(s, s.run).await;

	// Act
	s.respond_with(move |request| from_member(request).then(|| reply.clone()));
	answer_question(s, member).await;
	ticks_until(s, "the member's Task to end", move || async move {
		status_of(s, member).await.is_terminal()
	})
	.await;

	// Assert
	assert_eq!(
		status_of(s, member).await,
		aidash_domain::TaskStatus::Completed
	);
	let mut tx = deployment(s).await;
	// What this Run may read when a person lets it go on.
	let left: Vec<String> = sqlx::query_scalar(
		"SELECT m.content FROM messages m JOIN authorization_run_inputs i \
		   ON i.resource_kind = 'message' AND i.resource_id = m.id \
		 WHERE m.thread_id = $1 AND i.run_id = $2",
	)
	.bind(s.thread)
	.bind(s.run)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(
		left.iter().any(|content| content.contains(told)),
		"{left:?}"
	);
	let inputs = test_root(async |outside| {
		s.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, s.run)
			.await
	})
	.await
	.unwrap();
	assert!(!inputs.iter().any(|input| input.content.contains(told)));
}

#[rstest::rstest]
#[tokio::test]
async fn cancelling_a_holder_records_orphaned_work_without_host_return(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the scanned report."})),
			call(
				"task_plan_apply",
				json!({"document":source_plan().to_string()}),
			),
			call("task_plan_read", json!({})),
		],
	)
	.await;
	let waiting = scenario.advance_until(|r| r.recovery.team_wait).await;
	let worker = run_of(&scenario, waiting.recovery.team_tasks[0]).await;
	let (status, stopped) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{}/control", worker.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_read").is_some())
		.await;
	let read = root_tool_result(&root, "task_plan_read").unwrap();
	let entry = &read["plan"]["entries"]["source"];
	assert_eq!(entry["execution"], "failed", "{read}");
	let holder = &entry["members"][0];
	assert_eq!(holder["status"], "CANCELLED");
	assert!(
		holder["outcome_reason"]
			.as_str()
			.unwrap()
			.contains("cancelled")
	);
	assert!(holder["completion_message_id"].is_null());
	assert_eq!(read["results"], json!([]));
}

/// A team Aidash stops because its holder ended lets go of its Duties as one the
/// Conductor stops does, while the Root Task goes on (#1659, ADR 0266).
#[rstest::rstest]
#[tokio::test]
async fn a_team_that_loses_its_holder_ends_its_duty_seats(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange: a team that waits for the Watcher of its own Duty.
	let (scenario, root) = parked_conductor(&fixture).await;
	let mut plan = source_plan();
	plan["operations"][0]["task"]["topology"]["duties"] = json!([{
		"kind":"seat","id":"arrivals","why":"It watches for the report.","duty":{
			"title":"Report watch","mission":"Watch for the report.",
			"agent":{"id":"research","version":"1.0.0"},
			"watcher":{"script":{"language":"python","source":"print('{}')"},"every_seconds":3600}},
		"wait":{"condition":"The report arrived.","matches":{"state":"arrived"}},
	}]);
	let applied =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap()
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_apply",
				json!({"document":plan.to_string()}),
				"plan-with-a-duty",
			)
			.await
			.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	let card = scenario.card().await;
	let wait = &card["task_plan"]["observations"][0];
	assert_eq!(wait["released"], false, "{card}");
	let duty = wait["duty_id"].as_str().unwrap().to_owned();

	// Act: the holder ends without returning its work.
	let holder: Uuid = serde_json::from_value(applied["team_tasks"][0].clone()).unwrap();
	let holder = run_of(&scenario, holder).await;
	let (status, stopped) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{}/control", holder.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
	let harness = worker(&scenario);
	for _ in 0..50 {
		let card = scenario.card().await;
		if card["task_plan"]["plan"]["entries"]["source"]["execution"] == "failed" {
			break;
		}
		tick(&harness).await;
	}
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();

	// Assert
	let card = scenario.card().await;
	assert_eq!(
		card["task_plan"]["plan"]["entries"]["source"]["execution"], "failed",
		"{card}"
	);
	assert_eq!(
		card["task_plan"]["observations"][0]["released"], true,
		"{card}"
	);
	let (status, ended) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty}"),
	)
	.await;
	assert_eq!(status, 200, "{ended}");
	assert_eq!(ended["duty"]["halt"], "thread_ended", "{ended}");
	let task = test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, root.task_id)
			.await
	})
	.await
	.unwrap();
	assert!(!task.status.is_terminal(), "{:?}", task.status);
}

#[rstest::rstest]
#[tokio::test]
async fn orphaned_work_with_an_empty_answer_overrides_a_done_declaration(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the scanned report."})),
			call(
				"task_plan_apply",
				json!({"document":source_plan().to_string()}),
			),
			call(
				"task_outcome",
				json!({"outcome":"done","reason":"Stopped searching."}),
			),
			say("First draft"),
			say("Second draft"),
			say(r#"{"text":"","attachments":[]}"#),
			call("task_plan_read", json!({})),
		],
	)
	.await;
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_read").is_some())
		.await;
	let read = root_tool_result(&root, "task_plan_read").unwrap();
	let entry = &read["plan"]["entries"]["source"];
	assert_eq!(entry["execution"], "failed", "{read}");
	let holder = &entry["members"][0];
	assert_eq!(holder["status"], "FAILED");
	let id = serde_json::from_value(holder["task_id"].clone()).unwrap();
	let participant = run_of(&scenario, id).await;
	let declaration = root_tool_result(&participant, "task_outcome").unwrap();
	assert_eq!(declaration["outcome"], "done", "{declaration}");
	assert_eq!(holder["outcome"], "done");
	assert_eq!(
		holder["outcome_reason"],
		"ended without work_return and without a final message"
	);
	assert_eq!(read["results"], json!([]));
}

/// A worker stops after `goal_propose` committed its change and before the call's
/// journal row was written. The next worker answers from Aidash's record: nobody is
/// asked and the Goal is not proposed twice (ADR 0258).
#[rstest::rstest]
#[tokio::test]
async fn a_stopped_workers_goal_proposal_is_settled_from_aidashs_record(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange: the write that finishes the journal row does not return.
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			say("The goal is agreed."),
		],
	)
	.await;
	let pool = scenario.runtime.store.pool.fixture_driver();
	let owner = common::owner_pool(pool).await;
	sqlx::raw_sql(
		"CREATE FUNCTION hold_finished_call() RETURNS trigger LANGUAGE plpgsql AS $$
		 BEGIN PERFORM pg_sleep(120); RETURN NEW; END $$;
		 CREATE TRIGGER hold_finished_call BEFORE UPDATE ON invocations FOR EACH ROW
		 WHEN (NEW.status = 'COMPLETED' AND NEW.tool = 'goal_propose')
		 EXECUTE FUNCTION hold_finished_call();",
	)
	.execute(&owner)
	.await
	.unwrap();
	let held = "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
		AND wait_event = 'PgSleep'";
	let stopping = worker(&scenario);

	// Act: drop the worker while its write waits, and end its connection so that
	// the write never lands.
	tokio::select! {
		() = async { loop { tick(&stopping).await } } => unreachable!(),
		() = async {
			for _ in 0..1200 {
				if sqlx::query_scalar::<_, i32>(held)
					.fetch_optional(pool)
					.await
					.unwrap()
					.is_some()
				{
					return;
				}
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
			}
			panic!("the finished call was never written");
		} => {}
	}
	sqlx::query(&format!(
		"SELECT pg_terminate_backend(pid) FROM ({held}) AS held"
	))
	.execute(pool)
	.await
	.unwrap();
	sqlx::raw_sql(
		"DROP TRIGGER hold_finished_call ON invocations; DROP FUNCTION hold_finished_call();",
	)
	.execute(&owner)
	.await
	.unwrap();
	let mut tx = deployment(&scenario).await;
	sqlx::query("UPDATE run_leases SET until = now() - interval '1 second' WHERE run_id = $1")
		.bind(scenario.run)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let run = scenario
		.advance_until(|run| !results(run, "goal_propose").is_empty())
		.await;

	// Assert
	assert_eq!(
		results(&run, "goal_propose"),
		[json!({"goal":"Check the report."})]
	);
	let mut tx = deployment(&scenario).await;
	let asked: i64 = sqlx::query_scalar("SELECT count(*) FROM human_requests WHERE run_id = $1")
		.bind(scenario.run)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(
		asked, 0,
		"Aidash's record settled the call without a person"
	);
	let records: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM subnode_operation_receipts WHERE run_id = $1 AND call_key LIKE '%:call'",
	)
	.bind(scenario.run)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(records, 1, "the change was committed once");
}
