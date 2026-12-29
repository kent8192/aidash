//! A receiving Node's command is checked again on the Home, per operation,
//! before any effect (Issue #1127): a command names only its own grant and Run,
//! only tools its Agent bound, only the fields its tool sends, only the
//! Thread and children of its own Task, and inputs inside the tool's bounds.
//! Each refusal leaves the Home's Task unchanged.
use super::*;

pub(super) async fn command(p: &Pair, operation: &str, data: Value) -> (u16, Value) {
	command_as(p, p.grant, p.admission, operation, data).await
}

pub(super) async fn command_as(
	p: &Pair,
	grant: Uuid,
	admission: Uuid,
	operation: &str,
	data: Value,
) -> (u16, Value) {
	common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&node_of(&p.a).parse().unwrap(),
		"",
		"/federation/v0.1/scoped/execution/commands",
		json!({"grant_id":grant,"admission_id":admission,"operation":operation,"data":data}),
	)
	.await
}

async fn home_task(p: &Pair) -> Value {
	aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("to_jsonb(tasks) - 'updated_at'"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(p.task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(p.a.store.control_pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
	.pop()
	.expect("the Home holds the granted Task")
}

/// The admission deadline can pass before the receiver gets a worker slot.
/// Finishing the Task ends the grant, including for the next scoped read.
#[rstest::rstest]
#[tokio::test]
async fn a_run_queued_past_admission_delivers_one_final_answer_then_loses_access(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let queued = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(queued.status.as_str(), "OPEN");
	assert!(queued.owner.is_none());
	lapse_grant(&p).await;
	for _ in 0..10 {
		p.step().await;
		let run = p.run().await;
		assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
		if run.phase().is_terminal() {
			break;
		}
	}
	assert_eq!(p.run().await.phase().as_str(), "COMPLETED");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "COMPLETED");
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let answers = snapshot
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.map(|message| message.content.as_str())
		.collect::<Vec<_>>();
	assert_eq!(answers, ["Scoped remote result"]);
	let (status, body) = command(&p, "task", json!({})).await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

/// A binding and receiver ownership alone do not extend the deadline.
#[rstest::rstest]
#[tokio::test]
async fn an_expired_grant_without_recorded_activation_cannot_end_a_held_task(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	let unrecorded = Query::update()
		.table(Alias::new("authorization_remote_execution"))
		.value("activated_at", None::<chrono::DateTime<chrono::Utc>>)
		.and_where(Expr::col("grant_id").eq(Expr::value(p.grant)))
		.to_string(PostgresQueryBuilder);
	let updated = sqlx::query(&unrecorded)
		.execute(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(updated.rows_affected(), 1);
	lapse_grant(&p).await;
	let before = home_task(&p).await;
	let (status, body) = command(
		&p,
		"transition",
		json!({"run_id":p.admission,"revision":task.revision,"status":"FAILED"}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(home_task(&p).await, before);
	p.close().await;
}

#[rstest::rstest]
#[case("transition", "FAILED")]
#[case("run_message_terminal_transition", "CANCELLED")]
#[tokio::test]
async fn a_held_task_can_end_after_admission_but_cannot_authorize_another_command(
	#[case] operation: &str,
	#[case] ending: &str,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	lapse_grant(&p).await;
	let mut data = json!({"run_id":p.admission,"revision":task.revision,"status":ending});
	if operation == "run_message_terminal_transition" {
		data["through_seq"] = json!(0);
	}
	let (status, body) = command(&p, operation, data).await;
	assert_eq!(status, 200, "{body}");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), ending);
	let (status, body) = command(&p, "task", json!({})).await;
	assert_eq!(status, 403, "{body}");
	p.close().await;
}

/// A lost reply permits a logical retry. Only the first commit supplies the
/// completion and settlement, even if the retry supplies different content.
#[rstest::rstest]
#[case::home_only(2)]
#[case::frozen(3)]
#[tokio::test]
async fn a_lapsed_grant_replays_its_lost_final_completion_reply_then_stays_closed(
	#[case] version: u64,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	if version == 2 {
		p.peers.legacy_home.set(()).unwrap();
	}
	let exchange = p.peers.exchange.get_or_init(Default::default);
	lapse_grant(&p).await;
	*p.drop_reply.lock().await = Some("run_message_complete".into());
	for _ in 0..15 {
		p.step().await;
		let run = p.run().await;
		assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
		if run.phase().is_terminal() {
			break;
		}
	}
	assert!(
		p.drop_reply.lock().await.is_none(),
		"the dropped completion reply fault must be exercised"
	);
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.causes);
	let events = aidash_server::database::test_root(async |outside| {
		aidash_application::ports::execution::ExecutionStore::context_journal(
			&p.b.store.for_run(TEST_FIXTURE),
			outside,
			run.id,
			1,
			run.context.journal.head,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|entry| matches!(
				&entry.event, aidash_domain::context::ContextEvent::Assistant { text, calls, .. }
					if text == "Scoped remote result" && calls.is_empty()
			))
			.count(),
		1,
		"the receiver must retain exactly one final Assistant event"
	);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "COMPLETED");
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let answers = snapshot
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.map(|message| message.content.as_str())
		.collect::<Vec<_>>();
	assert_eq!(answers, ["Scoped remote result"]);
	assert_eq!(
		p.requests.lock().await.len(),
		2,
		"reconciling a lost completion reply must not repeat inference"
	);

	// Ordinary reads and new completion keys remain refused on the ended grant.
	let (status, body) = command(&p, "task", json!({})).await;
	assert_eq!(status, 403, "read on ended grant: {body}");

	let exact = exchange
		.lock()
		.unwrap()
		.lines()
		.filter_map(|line| serde_json::from_str::<Value>(line).ok())
		.find(|input| input["operation"] == "run_message_complete")
		.expect("first completion sent to the Home")["data"]
		.clone();
	assert_eq!(exact["settlement_version"], json!(version));
	assert_eq!(exact.get("settlement").is_some(), version == 3);
	let completion = run.context.final_completion.as_ref().unwrap();
	let before = home_task(&p).await;
	let (status, receipt) = command(&p, "run_message_complete", exact.clone()).await;
	assert_eq!(status, 200);
	assert_eq!(receipt["text"], json!("Scoped remote result"));
	assert_eq!(receipt["message_id"], json!(completion.message_id));

	let mut text = exact.clone();
	text["completion"]["text"] = json!("different answer");
	let mut changed = exact.clone();
	changed["settlement"] = json!({"invalid":true});
	let mut omitted = exact.clone();
	omitted.as_object_mut().unwrap().remove("settlement");
	for retry in [text, changed, omitted] {
		let (status, body) = command(&p, "run_message_complete", retry).await;
		assert_eq!(status, 200);
		assert_eq!(body, receipt);
	}
	assert_eq!(home_task(&p).await, before);
	let after = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(after.messages.len(), snapshot.messages.len());
	let results: Vec<Value> = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("result"))
			.from(Alias::new("authorization_remote_commands"))
			.and_where(Expr::col(Alias::new("grant_id")).eq(Expr::value(p.grant)))
			.and_where(Expr::col(Alias::new("request_key")).eq(Expr::value(format!(
				"run_message_complete:{}",
				run.completion_key()
			))))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(p.a.store.control_pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(results, vec![receipt]);

	let mut new_key = exact.clone();
	new_key["key"] = json!(format!("{}:complete:fresh", p.admission));
	let (status, body) = command(&p, "run_message_complete", new_key).await;
	assert_eq!(status, 403, "uncommitted completion key: {body}");

	let mut altered = exact.clone();
	altered["settlement_version"] = json!(if version == 3 { 2 } else { 3 });
	let (status, body) = command(&p, "run_message_complete", altered).await;
	assert_eq!(status, 409, "altered payload on committed key: {body}");

	let (status, body) = command_as(
		&p,
		p.grant,
		Uuid::new_v4(),
		"run_message_complete",
		exact.clone(),
	)
	.await;
	assert_eq!(status, 403, "wrong admission: {body}");

	// Explicit revocation ends even exact terminal replay.
	let (status, body) =
		p.aa.post_as(
			&p.token,
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "revoke grant: {body}");
	let (status, body) = command(&p, "run_message_complete", exact).await;
	assert_eq!(
		status, 403,
		"revoked grant must refuse terminal replay: {body}"
	);
	p.close().await;
}

/// A terminal transition committed after the admission deadline can replay its
/// exact saved response if the reply was lost, while refusing reads, fresh
/// keys, altered payloads, wrong admissions, and revoked grants.
#[rstest::rstest]
#[case("transition", "FAILED", "CANCELLED")]
#[case("run_message_terminal_transition", "CANCELLED", "FAILED")]
#[tokio::test]
async fn a_lapsed_grant_replays_its_lost_terminal_transition_reply_only_for_the_same_request(
	#[case] operation: &str,
	#[case] ending: &str,
	#[case] altered_ending: &str,
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	p.step().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	assert_eq!(task.status.as_str(), "RUNNING");
	lapse_grant(&p).await;
	let mut data = json!({"run_id":p.admission,"revision":task.revision,"status":ending});
	if operation == "run_message_terminal_transition" {
		data["key"] = json!(Uuid::new_v4().to_string());
		data["keys"] = json!([]);
		data["through_seq"] = json!(0);
	}
	let (status, first_body) = command(&p, operation, data.clone()).await;
	assert_eq!(status, 200, "{first_body}");
	let (status, replay_body) = command(&p, operation, data.clone()).await;
	assert_eq!(
		status, 200,
		"exact terminal transition replay: {replay_body}"
	);
	assert_eq!(replay_body, first_body);

	let (status, body) = command(&p, "task", json!({})).await;
	assert_eq!(status, 403, "read on ended grant: {body}");

	let mut fresh = data.clone();
	if operation == "run_message_terminal_transition" {
		fresh["key"] = json!(Uuid::new_v4().to_string());
	} else {
		fresh["revision"] = json!(task.revision + 1);
	}
	let (status, body) = command(&p, operation, fresh).await;
	assert_eq!(status, 403, "uncommitted transition key: {body}");

	let mut altered = data.clone();
	altered["status"] = json!(altered_ending);
	let (status, body) = command(&p, operation, altered).await;
	assert_eq!(
		status, 409,
		"altered terminal status on committed key: {body}"
	);

	let (status, body) = command_as(&p, p.grant, Uuid::new_v4(), operation, data.clone()).await;
	assert_eq!(status, 403, "wrong admission: {body}");

	let (status, body) =
		p.aa.post_as(
			&p.token,
			&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "revoke grant: {body}");
	let (status, body) = command(&p, operation, data).await;
	assert_eq!(
		status, 403,
		"revoked grant must refuse terminal transition replay: {body}"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_home_refuses_a_command_outside_its_grant_run_fields_or_bounds(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let run = p.admission;
	let task = p.task;
	let before = home_task(&p).await;

	// The grant's own read works, so each refusal below is the command's.
	let (status, body) = command(&p, "task", json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["id"], json!(task));

	// Another grant, another admission, or another Run named in the data.
	let (status, body) = command_as(&p, Uuid::new_v4(), run, "task", json!({})).await;
	assert_eq!(status, 403, "unknown grant: {body}");
	let (status, body) = command_as(&p, p.grant, Uuid::new_v4(), "task", json!({})).await;
	assert_eq!(status, 403, "another admission: {body}");
	let (status, body) = command(&p, "task", json!({"run_id": Uuid::new_v4()})).await;
	assert_eq!(status, 403, "another Run: {body}");

	let assign_root = json!({"run_id": run, "key": "assign-1", "task_id": task, "policy": {}, "reason": "fixture"});
	let (status, body) = command(&p, "task_assign", assign_root.clone()).await;
	assert_eq!(status, 400, "{body}");
	assert_eq!(body["error"], "this tool is not available on this Node");

	// List these tools so the following requests reach the Home's effect checks.
	p.list_forwarded_tools(&[
		"task_assign",
		"thread_search",
		"outbound_get",
		"connection_request",
	])
	.await;
	let cases = [
		// Only the children of the grant's own Task.
		(
			"thread_children",
			json!({"run_id": run, "parent_id": Uuid::new_v4()}),
			403,
			"forbidden",
		),
		// A listed tool that the Run's Agent did not bind is still refused.
		(
			"task_assign",
			assign_root,
			400,
			"Run has no bound operation: task_assign",
		),
		// A new Task is a child of the grant's Task.
		(
			"create_task",
			json!({"run_id": run, "key": "create-1", "task": {"title": "Orphan", "description": "", "requirements": {}, "dependencies": [], "parent_id": Uuid::new_v4()}}),
			403,
			"forbidden",
		),
		// Inputs out of the tool's bounds.
		(
			"workspace_observation",
			json!({"run_id": run, "offset": 0, "limit": 0}),
			400,
			"invalid thread observation limit",
		),
		(
			"thread_record_chunk",
			json!({"run_id": run, "id": task, "kind": "task", "offset": 0, "max_chars": 16001}),
			400,
			"thread chunk exceeds 16000 characters",
		),
		(
			"run_abandon_unassigned",
			json!({"run_id": run, "key": "abandon-1", "ids": []}),
			400,
			"no tasks to abandon",
		),
		// A Run executing for another Home searches this Thread by text only.
		(
			"thread_search",
			json!({"run_id": run, "input": {"query": "fixture", "image": {"file": Uuid::new_v4()}}}),
			400,
			"a Run executing for another Home searches this Thread by text only",
		),
		(
			"outbound_request",
			json!({"run_id": run, "key": "outbound-1", "prompt": "{}"}),
			400,
			"Run has no bound operation: outbound_get",
		),
		// Only the fields the tool sends.
		(
			"connection_request",
			json!({"run_id": run, "key": "connect-1", "prompt": "{}", "extra": true}),
			400,
			"unknown request field: extra",
		),
	];
	let mut mismatched = Vec::new();
	for (operation, data, expected, error) in cases {
		let (status, body) = command(&p, operation, data).await;
		if status != expected || body["error"] != error {
			mismatched.push((operation, status, body, expected, error));
		}
	}
	assert!(mismatched.is_empty(), "{mismatched:#?}");
	assert_eq!(home_task(&p).await, before, "no refusal changed the Task");
	p.close().await;
}
