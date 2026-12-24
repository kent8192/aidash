//! A receiving Node's command is checked again on the Home, per operation,
//! before any effect (Issue #1127): a command names only its own grant and Run,
//! only tools its Agent bound, only the fields its tool sends, only the
//! Thread and children of its own Task, and inputs inside the tool's bounds.
//! Each refusal leaves the Home's Task unchanged.
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

async fn command(p: &Pair, operation: &str, data: Value) -> (u16, Value) {
	command_as(p, p.grant, p.admission, operation, data).await
}

async fn command_as(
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
