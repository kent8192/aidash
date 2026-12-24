//! Shell commands in the Execution Pod (#745, #756, #766): the capability
//! worker ensures the Pod, submits with the Run credential (ADR 0136) and
//! records what the Runner reports. A refusal or lost reply is never replayed
//! as a new command, and a command the Runner never held ends without effects.
use super::runner::refusal;
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

fn shell_input(command: &str) -> Value {
	json!({"idempotency_key":Uuid::new_v4(),"command":command,"expected_revision":1,"timeout_seconds":30})
}

#[rstest::rstest]
#[tokio::test]
async fn a_rolling_update_pins_the_local_shell_only_with_catalog_approval(#[future] pod: Pod) {
	use aidash_domain::registry::rules::digest;
	use common::{expect, get};

	let p = pod.await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let shell = aidash_server::database::test_root(async |outside| {
		p.f.registry
			.get(outside, &tenant, "aidash.shell", "1.1.0")
			.await
	})
	.await
	.unwrap();
	let mut other = shell.clone();
	other
		.description
		.insert("en".into(), "Shell from another Pod".into());
	common::store_other_build_declaration(&p.f.store, &other).await;

	let approval = async |enabled: bool, revision: i64| {
		expect(
			p.post(
				"/api/authorization/acme/catalog",
				json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"scope":"node",
				"entry":{"id":shell.id,"version":shell.version},
				"enabled":enabled,"expected_revision":revision,"carry_over":false}),
			)
			.await,
			200,
		);
	};
	let path = "/api/registry/aidash.shell/1.1.0";
	let list_shell = async || {
		let tools = expect(get(&p.app, &p.token, "/api/registry?kind=tool").await, 200);
		tools
			.as_array()
			.unwrap()
			.iter()
			.filter(|entry| entry["id"] == shell.id && entry["version"] == shell.version)
			.cloned()
			.collect::<Vec<_>>()
	};

	// The fixture Agent binds the shell bundle. Its approval cannot replace
	// the approval for the shell operation itself.
	approval(false, 1).await;
	expect(get(&p.app, &p.token, path).await, 403);
	assert!(list_shell().await.is_empty());
	expect(
		p.post(
			&format!("/api/tasks/{}/delegate", p.task),
			json!({"node_id":p.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
		)
		.await,
		403,
	);
	assert!(
		aidash_server::database::test_root(async |outside| p
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);

	approval(true, 2).await;
	let single = expect(get(&p.app, &p.token, path).await, 200);
	assert_eq!(single, json!(shell));
	assert_eq!(list_shell().await, [single]);
	let run = p.admit().await;
	let snapshot = run.context.binding_snapshot.unwrap();
	let pinned = snapshot
		.definitions
		.iter()
		.find(|entry| entry.identity.id == shell.id)
		.unwrap();
	assert_eq!(pinned.definition, shell);
	assert_eq!(pinned.digest, digest(&json!(shell)));
	assert_eq!(
		aidash_server::database::test_root(async |outside| p
			.f
			.registry
			.get(outside, &tenant, &shell.id, &shell.version)
			.await)
		.await
		.unwrap(),
		other
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_command_ensures_the_pod_and_records_what_the_runner_ran(#[future] pod: Pod) {
	// Arrange
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let _worker = CapabilityWorker::start(&p);
	let input = shell_input("echo hello pod");

	// Act
	let (status, admitted) = p.shell(run.id, input.clone()).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	let done = p.poll_until(run.id, &operation, &["completed"]).await;

	// Assert: the tool result is the Runner's report.
	assert_eq!(done["kind"], "shell");
	assert_eq!(done["exit_code"], 0);
	assert!(
		done["output"].as_str().unwrap().contains("hello pod"),
		"{done}"
	);
	assert_eq!(done["termination_confirmed"], true);
	assert_eq!(done["effects_may_have_occurred"], true);
	// The Runner was asked to start this Scratch Space's Pod, with its limits.
	let ensure = p.runner.bodies("/v2/pods/ensure");
	assert!(!ensure.is_empty());
	assert_eq!(ensure[0]["scratch_space_id"], space.to_string());
	assert_eq!(ensure[0]["image"], "stub");
	assert_eq!(ensure[0]["tenant_id"], "acme");
	assert_eq!(ensure[0]["placement"]["task_id"], run.task_id.to_string());
	assert!(ensure[0]["cpu"].as_u64().unwrap() >= 1, "{}", ensure[0]);
	// One submit, naming the operation, its Run and a Run-bound credential.
	let submits = p.runner.bodies("/v2/commands/submit");
	assert_eq!(submits.len(), 1, "{submits:?}");
	let submit = &submits[0];
	assert_eq!(submit["operation_id"], operation);
	assert_eq!(submit["run_id"], run.id.to_string());
	assert_eq!(submit["scratch_space_id"], space.to_string());
	assert_eq!(submit["code"], "echo hello pod");
	assert_eq!(submit["timeout_seconds"], 30);
	assert_eq!(submit["background"], false);
	let credential = submit["proxy_credential"].as_str().unwrap();
	assert!(!credential.is_empty());
	let call = p
		.runner
		.worker
		.calls_to(format!("/v3/tasks/{}/commands/submit", run.task_id))
		.first()
		.unwrap();
	assert!(!call.headers.contains_key("authorization"));
	assert!(!p.runner_fixture.peers().is_empty());
	// The persisted row holds the Runner's acknowledgement, not the credential.
	let (state, result) = p.operation(&operation).await;
	assert_eq!(state, "completed");
	assert_eq!(result["runner_acknowledged"], true);
	assert_eq!(result["pod_uid"], "pod-uid-1");
	assert!(result.get("dispatch_pending").is_none(), "{result}");
	assert!(!result.to_string().contains(credential));
	// A repeated call replays the operation; a changed one is refused.
	let (status, repeated) = p.shell(run.id, input.clone()).await;
	assert_eq!(status, 200, "{repeated}");
	assert_eq!(repeated["operation_id"], operation);
	let mut changed = input;
	changed["command"] = json!("echo other");
	let (status, conflict) = p.shell(run.id, changed).await;
	assert_eq!(status, 400, "{conflict}");
	assert_eq!(conflict["error"]["code"], "idempotency_conflict");
	// A command's download endpoint only exposes artifacts listed in its receipt.
	let unlisted_file = Uuid::new_v4();
	let (status, denied) = request(
		&p.app,
		&p.token,
		"GET",
		&format!(
			"/api/executions/{}/core-operations/{}/files/{unlisted_file}/download",
			run.id,
			operation.as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 404, "{denied}");
	assert_eq!(denied["error"]["message"], "command output unavailable");
	assert_eq!(p.runner.calls("/v2/commands/submit"), 1);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_sized_task_pod_fits_an_eight_gib_scratch_space(#[future] pod: Pod) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let p = pod.await;
	let admin = common::BrowserMapping::new(&p.f, "acme", "alice").await;
	let path = "/api/tenants/acme/execution-settings";
	let (status, configured) = admin
		.send(
			"PUT",
			path,
			json!({
				"expected_revision": 0,
				"lease_recovery_limit": 5,
				"task_pod": {"storage_bytes": 8_u64 << 30, "cpu_millis": 750},
			}),
		)
		.await;
	assert_eq!(status, 200, "{configured}");
	assert_eq!(configured["task_pod"]["memory_source"], "built_in");

	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let (status, scratch) = request(
		&p.app,
		&p.token,
		"GET",
		&format!("/api/scratch-spaces/{space}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{scratch}");
	let mut settings = scratch["settings"].clone();
	settings["capacity_bytes"] = json!(8_u64 << 30);
	settings["cpu_millis"] = json!(1000);
	settings["memory_bytes"] = json!(2_u64 << 30);
	let (status, saved) = request(
		&p.app,
		&p.token,
		"PUT",
		&format!("/api/scratch-spaces/{space}/settings"),
		json!({"revision":scratch["revision"],"settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");

	let _worker = CapabilityWorker::start(&p);
	let (status, started) = p.shell(run.id, shell_input("echo sized pod")).await;
	assert_eq!(status, 200, "{started}");
	let done = p
		.poll_until(run.id, &started["operation_id"], &["completed"])
		.await;
	assert_eq!(done["exit_code"], 0);
	let ensured = p.runner.bodies("/v2/pods/ensure");
	assert_eq!(ensured[0]["cpu_millis"], 750);
	assert_eq!(ensured[0]["capacity_bytes"], 8_u64 << 30);
	assert_eq!(ensured[0]["memory_bytes"], 2_u64 << 30);

	let (status, changed) = admin
		.send(
			"PUT",
			path,
			json!({
				"expected_revision": configured["revision"],
				"lease_recovery_limit": 5,
				"task_pod": {"storage_bytes": 4_u64 << 30, "cpu_millis": 500},
			}),
		)
		.await;
	assert_eq!(status, 200, "{changed}");
	assert_eq!(
		changed["task_pod"]["capacity"]["storage_bytes"],
		4_u64 << 30
	);

	let (status, started) = p.shell(run.id, shell_input("echo retained pod")).await;
	assert_eq!(status, 200, "{started}");
	let done = p
		.poll_until(run.id, &started["operation_id"], &["completed"])
		.await;
	assert_eq!(done["exit_code"], 0);
	let (cpu, memory, storage): (i32, i64, i64) = aidash_server::database::native::query_as(
		&Query::select()
			.columns(["cpu_millis", "memory_bytes", "storage_bytes"].map(Alias::new))
			.from(Alias::new("execution_task_pods"))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["cpu_millis", "memory_bytes", "storage_bytes"])
	.fetch_one(p.f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!((cpu, memory, storage), (750, 2_i64 << 30, 8_i64 << 30));
	p.close().await;
}

#[derive(Debug, Clone, Copy)]
enum Limit {
	AboveMaximum,
	BackgroundUnbounded,
	NoticeWithoutBackground,
}

/// A time limit is checked at admission: nothing reaches the Runner (#756).
#[rstest::rstest]
#[case::above_the_maximum(Limit::AboveMaximum, "invalid_shell_limit")]
#[case::background_without_a_limit(Limit::BackgroundUnbounded, "background_time_limit_required")]
#[case::notice_without_background(Limit::NoticeWithoutBackground, "invalid_background_options")]
#[tokio::test]
async fn an_invalid_time_limit_is_refused_before_the_runner(
	#[case] limit: Limit,
	#[case] code: &str,
	#[future] pod: Pod,
) {
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);
	let mut input = shell_input("echo never");
	match limit {
		Limit::AboveMaximum => input["timeout_seconds"] = json!(10_000_000),
		Limit::BackgroundUnbounded => {
			input["background"] = json!(true);
			input.as_object_mut().unwrap().remove("timeout_seconds");
		}
		Limit::NoticeWithoutBackground => input["notify_on_exit"] = json!(true),
	}

	let (status, refused) = p.shell(run.id, input).await;

	assert_eq!(status, 400, "{refused}");
	assert!(
		refused["error"]["code"].as_str().unwrap().starts_with(code)
			|| refused["error"]["message"].as_str().unwrap().contains(code),
		"{limit:?}: {refused}"
	);
	let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM core_operations WHERE run_id = $1")
		.bind(run.id)
		.fetch_one(p.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(count, 0, "no operation is admitted");
	tokio::time::sleep(Duration::from_millis(500)).await;
	assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
	p.close().await;
}

/// The Runner stops a command at its time limit; the result says so and
/// keeps what it printed (#756).
#[rstest::rstest]
#[tokio::test]
async fn a_command_stopped_at_its_time_limit_fails_with_the_limit(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);

	let (status, admitted) = p.shell(run.id, shell_input("exceed the limit")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	let failed = p.poll_until(run.id, &operation, &["failed"]).await;

	assert_eq!(failed["error"]["code"], "COMMAND_TIMED_OUT", "{failed}");
	assert_eq!(failed["error"]["details"]["limit_seconds"], 30);
	assert_eq!(failed["deadline_expired"], true);
	assert_eq!(failed["exit_code"], -9);
	assert!(failed["output"].as_str().unwrap().contains("partial"));
	let (state, result) = p.operation(&operation).await;
	assert_eq!(state, "failed");
	assert_eq!(result["stop_reason"], "deadline");
	assert!(
		result.get("started_at").is_none(),
		"no deadline after the end"
	);
	p.close().await;
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
	PodAdmission,
	RefusedId,
	NotStarted,
}

/// An Agent-owned Runner refusal is final: the operation ends with the Runner's code and
/// no effects, and the command is not sent again.
#[rstest::rstest]
#[case::pod_admission_refused(Refusal::PodAdmission, "failed", "ADMISSION_FAILED", 0)]
#[case::id_already_refused(Refusal::RefusedId, "cancelled", "CANCELLED", 1)]
#[case::helper_never_started(Refusal::NotStarted, "failed", "COMMAND_FAILED", 1)]
#[tokio::test]
async fn a_runner_refusal_ends_the_command_without_effects(
	#[case] refusal_kind: Refusal,
	#[case] state: &str,
	#[case] code: &str,
	#[case] submits: usize,
	#[future] pod: Pod,
) {
	let p = pod.await;
	let run = p.admit().await;
	let mut command = "echo refused";
	{
		let mut runner = p.runner.lock();
		match refusal_kind {
			Refusal::PodAdmission => runner.ensure_error = Some(refusal(409, "admission_failed")),
			Refusal::RefusedId => runner.submit_error = Some(refusal(409, "command_refused")),
			Refusal::NotStarted => command = "unknown-binary",
		}
	}
	let _worker = CapabilityWorker::start(&p);

	let (status, admitted) = p.shell(run.id, shell_input(command)).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	let ended = p.poll_until(run.id, &operation, &[state]).await;

	assert_eq!(ended["error"]["code"], code, "{refusal_kind:?}: {ended}");
	assert_eq!(ended["effects_may_have_occurred"], false, "{ended}");
	assert_eq!(ended["termination_confirmed"], true);
	let (persisted, result) = p.operation(&operation).await;
	assert_eq!(persisted, state);
	assert_eq!(result["runner_acknowledged"], true);
	tokio::time::sleep(Duration::from_millis(900)).await;
	assert_eq!(
		p.runner.calls("/v2/commands/submit"),
		submits,
		"a refused command is never sent again"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_full_queue_retains_the_first_refusal_until_the_same_operation_runs(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	p.runner.lock().submit_error = Some(refusal(429, "queue_full"));
	let _worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, shell_input("echo queued")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = &admitted["operation_id"];

	let (first, fence) = tokio::time::timeout(Duration::from_secs(10), async {
		loop {
			let (state, result) = p.operation(operation).await;
			if let Some(since) = result["admission_wait_since"].as_f64() {
				assert_eq!(state, "submitted");
				assert_eq!(result["dispatch_pending"], true);
				break (since, result["execution_fence"].clone());
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("expected a persisted admission wait");

	p.runner.lock().submit_error = None;
	p.poll_until(run.id, operation, &["completed"]).await;
	let (_, result) = p.operation(operation).await;
	assert_eq!(result["admission_wait_since"], json!(first));
	assert_eq!(result["execution_fence"], fence);
	assert!(result.get("dispatch_pending").is_none());
	let submits = p.runner.bodies("/v2/commands/submit");
	assert!(submits.len() >= 2, "{submits:?}");
	assert!(
		submits
			.iter()
			.all(|request| &request["operation_id"] == operation)
	);
	p.close().await;
}

/// ADR 0181: a released placement cannot settle a pending dispatch by retrying it.
#[rstest::rstest]
#[case::submitted(false)]
#[case::cancelling(true)]
#[tokio::test]
async fn losing_a_pod_settles_the_pending_dispatch_without_resubmission(
	#[case] cancel: bool,
	#[future] pod: Pod,
) {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	let p = pod.await;
	let run = p.admit().await;
	p.runner.lock().submit_error = Some(refusal(429, "queue_full"));
	let worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, shell_input("echo queued")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = &admitted["operation_id"];
	tokio::time::timeout(Duration::from_secs(20), async {
		while p.operation(operation).await.1["admission_wait_since"].is_null() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the Runner refused the queued dispatch");
	worker.stop().await;
	if cancel {
		let (status, body) = p
			.post(
				&format!("/api/executions/{}/shell/cancel", run.id),
				json!({"operation_id": operation}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}
	let (state, pending) = p.operation(operation).await;
	assert_eq!(state, if cancel { "cancelling" } else { "submitted" });
	assert_eq!(pending["runner_acknowledged"], true);
	assert_eq!(pending["dispatch_pending"], true);
	let submits = p.runner.calls("/v2/commands/submit");

	// Simulate a released placement between two complete worker passes.
	let deletion = Query::delete()
		.from_table("execution_task_pods")
		.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
		.to_string(PostgresQueryBuilder);
	let deleted = sqlx::query(&deletion)
		.execute(p.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(deleted.rows_affected(), 1);
	let worker = CapabilityWorker::start(&p);
	let result = p.operation_until(operation, "uncertain").await;
	assert_eq!(result["error"]["code"], "EXECUTION_UNVERIFIED");
	assert_eq!(result["execution_fence"], pending["execution_fence"]);
	assert_eq!(result["termination_confirmed"], false);
	assert_eq!(result["effects_may_have_occurred"], true);
	assert!(result.get("dispatch_pending").is_none());
	assert!(result.get("pod_admission_pending").is_none());
	let polled = p.poll(run.id, operation).await;
	assert_eq!(polled["status"], "uncertain");
	worker.stop().await;
	assert_eq!(p.runner.calls("/v2/commands/submit"), submits);
	p.close().await;
}

/// #766: a cancel that arrives while the submit's reply is lost. The Runner
/// does not hold the command, so the server asks it to refuse the id. Once
/// refused the command never ran; without an answer nothing is proven.
#[rstest::rstest]
#[case::the_runner_refuses_the_id(Some(true), "cancelled")]
#[case::the_refusal_is_unanswered(None, "uncertain")]
#[tokio::test]
async fn a_cancel_before_the_runner_holds_the_command(
	#[case] refuse: Option<bool>,
	#[case] state: &str,
	#[future] pod: Pod,
) {
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	{
		let mut runner = p.runner.lock();
		runner.submit_lost = true;
		runner.refuse = refuse;
	}
	let _worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, shell_input("echo maybe")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	// The intent to send is recorded before the lost reply.
	let pending = p.operation_until(&operation, "submitted").await;
	assert_eq!(pending["dispatch_pending"], true, "{pending}");
	let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
	while p.runner.calls("/v2/commands/submit") < 2 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"the lost submit is retried"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}

	let (status, cancelling) = p
		.post(
			&format!("/api/executions/{}/shell/cancel", run.id),
			json!({"operation_id":operation}),
		)
		.await;
	assert_eq!(status, 200, "{cancelling}");
	let result = p.operation_until(&operation, state).await;

	let refusals = p.runner.bodies("/v2/commands/refuse");
	assert!(!refusals.is_empty());
	assert_eq!(refusals[0]["operation_id"], operation);
	assert_eq!(refusals[0]["scratch_space_id"], space.to_string());
	assert_eq!(refusals[0]["run_id"], run.id.to_string());
	if refuse == Some(true) {
		assert_eq!(result["error"]["code"], "CANCELLED", "{result}");
		assert_eq!(result["effects_may_have_occurred"], false);
		assert_eq!(result["termination_confirmed"], true);
	} else {
		assert_eq!(result["error"]["code"], "EXECUTION_UNVERIFIED", "{result}");
		assert_eq!(result["effects_may_have_occurred"], true);
		assert_eq!(result["termination_confirmed"], false);
		assert!(result.get("dispatch_pending").is_none(), "{result}");
	}
	// An ended operation is never sent again.
	let sent = p.runner.calls("/v2/commands/submit");
	tokio::time::sleep(Duration::from_millis(900)).await;
	assert_eq!(p.runner.calls("/v2/commands/submit"), sent);
	p.close().await;
}

#[derive(Clone, Copy, Debug)]
enum Journaled {
	/// The Runner holds the request the server sent.
	AsSent,
	/// The Runner holds the id under another request.
	Differently,
	/// Another request holds the id, and its record cannot be read.
	Unreadable,
}

/// #1822: the Runner journaled a command, but its reply was lost. The resend
/// carries the same Run credential, so the Runner answers it as the same
/// command. When the Runner holds the id under another request, its record
/// decides; without a record the command never claims to have had no effects.
#[rstest::rstest]
#[case::as_sent(Journaled::AsSent, "completed")]
#[case::differently(Journaled::Differently, "completed")]
#[case::unreadable(Journaled::Unreadable, "uncertain")]
#[tokio::test]
async fn a_resend_after_a_lost_reply_follows_the_runners_record(
	#[case] journaled: Journaled,
	#[case] state: &str,
	#[future] pod: Pod,
) {
	// Arrange
	let p = pod.await;
	let run = p.admit().await;
	p.scratch_space(&run).await;
	{
		let mut runner = p.runner.lock();
		runner.submit_reply_lost = true;
		if !matches!(journaled, Journaled::AsSent) {
			runner.journaled_credential = Some("earlier-credential".into());
		}
		runner.forgot = matches!(journaled, Journaled::Unreadable);
	}
	let _worker = CapabilityWorker::start(&p);

	// Act
	let (status, admitted) = p.shell(run.id, shell_input("echo once")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	let (ended, result) = loop {
		let (current, result) = p.operation(&operation).await;
		if ["completed", "failed", "uncertain", "cancelled"].contains(&current.as_str()) {
			break (current, result);
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"operation stayed {current}: {result}"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	};

	// Assert
	assert_eq!(ended, state, "{result}");
	let submits = p.runner.bodies("/v2/commands/submit");
	assert_eq!(
		submits.len(),
		2,
		"the lost reply is resent once: {submits:?}"
	);
	assert_eq!(
		submits[0]["proxy_credential"], submits[1]["proxy_credential"],
		"a Run keeps one Run credential"
	);
	if matches!(journaled, Journaled::Unreadable) {
		assert_eq!(result["error"]["code"], "EXECUTION_UNVERIFIED", "{result}");
		assert_eq!(result["effects_may_have_occurred"], true);
		assert_eq!(result["termination_confirmed"], false);
	} else {
		assert_eq!(result["runner_acknowledged"], true, "{result}");
		assert_eq!(result["termination_confirmed"], true, "{result}");
	}
	assert!(result.get("dispatch_pending").is_none(), "{result}");
	// An ended operation is never sent again.
	tokio::time::sleep(Duration::from_millis(900)).await;
	assert_eq!(p.runner.calls("/v2/commands/submit"), 2);
	p.close().await;
}

/// An explicit cancel stops only that command and waits for the Runner to
/// show it ended.
#[rstest::rstest]
#[tokio::test]
async fn a_cancelled_running_command_is_stopped_in_the_pod(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, shell_input("sleep 600")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	let running = p.poll_until(run.id, &operation, &["running"]).await;
	assert!(
		running["output"].as_str().unwrap().contains("started"),
		"{running}"
	);
	assert!(running["operation_deadline"].is_string(), "{running}");

	let (status, _) = p
		.post(
			&format!("/api/executions/{}/shell/cancel", run.id),
			json!({"operation_id":operation}),
		)
		.await;
	assert_eq!(status, 200);
	let cancelled = p.poll_until(run.id, &operation, &["cancelled"]).await;

	assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");
	assert_eq!(cancelled["effects_may_have_occurred"], true);
	let stops = p.runner.bodies("/v2/commands/stop");
	assert!(!stops.is_empty());
	assert_eq!(stops[0]["operation_id"], operation);
	assert_eq!(p.runner.calls("/v2/runs/stop"), 0, "only the command stops");
	p.close().await;
}

#[derive(Debug, Clone, Copy)]
enum Lost {
	RunnerRestarted,
	PodInterrupted,
}

/// After a Runner restart lost its journal, or a Pod lost a command, the
/// outcome is unknown: the operation ends uncertain and is not resubmitted
/// (#713, #722).
#[rstest::rstest]
#[case::runner_restarted(Lost::RunnerRestarted)]
#[case::pod_interrupted(Lost::PodInterrupted)]
#[tokio::test]
async fn a_command_the_runner_lost_ends_uncertain(#[case] lost: Lost, #[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);
	let command = match lost {
		Lost::RunnerRestarted => "sleep 600",
		Lost::PodInterrupted => "lost in the pod",
	};
	let (status, admitted) = p.shell(run.id, shell_input(command)).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	if matches!(lost, Lost::RunnerRestarted) {
		p.poll_until(run.id, &operation, &["running"]).await;
		p.runner.lock().forgot = true;
	}

	let result = p.operation_until(&operation, "uncertain").await;

	assert_eq!(result["error"]["code"], "EXECUTION_UNVERIFIED", "{result}");
	assert_eq!(result["termination_confirmed"], false);
	let polled = p.poll(run.id, &operation).await;
	assert_eq!(polled["status"], "uncertain");
	assert_eq!(polled["error"]["code"], "EXECUTION_UNVERIFIED");
	assert_eq!(
		p.runner.calls("/v2/commands/submit"),
		1,
		"an unknown outcome is never replayed"
	);
	p.close().await;
}

/// Cancelling the Run stops all its work in the Pod with the Run's reason.
#[rstest::rstest]
#[tokio::test]
async fn cancelling_the_run_stops_its_commands_in_the_pod(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let _worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, shell_input("sleep 600")).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	p.poll_until(run.id, &operation, &["running"]).await;

	let (status, body) = p
		.post(
			&format!("/api/executions/{}/control", run.id),
			json!({"action":"cancel"}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let result = p.operation_until(&operation, "cancelled").await;

	let stops = p.runner.bodies("/v2/runs/stop");
	assert!(!stops.is_empty(), "the Run's Pod work is stopped");
	assert_eq!(stops[0]["run_id"], run.id.to_string());
	assert_eq!(stops[0]["scratch_space_id"], space.to_string());
	assert_eq!(stops[0]["reason"], "run_cancelled");
	assert_eq!(result["stop_reason"], "run_cancelled", "{result}");
	assert_eq!(result["termination_confirmed"], true);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_conducted_skill_author_can_load_and_read_the_bound_package_with_a_narrow_allowance(
	#[future] pod: Pod,
) {
	use aidash_domain::{context::ContextEvent, registry::EntityRef};
	use aidash_server::authorization::{
		Authorization, identity::Actor, services::execution::testing::start_conducted_handoff,
	};

	let p = pod.await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = EntityRef {
		id: "research".into(),
		version: "1.2.0".into(),
	};
	let mut author = aidash_server::database::test_root(async |outside| {
		p.f.registry.get(outside, &tenant, &agent.id, "1.1.0").await
	})
	.await
	.unwrap();
	author.version.clone_from(&agent.version);
	author.binding_normalization = None;
	author.config["bindings"] = json!([{
		"kind":"tool",
		"target":{"registry_deployment":p.f.config.deployment,"id":"aidash.shell","version":"1.1.0"},
		"alias":"shell","narrow":{}
	}]);
	let (status, registered) = p.post("/api/registry", json!(author)).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = p
		.post(
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":agent,
				"expected_revision":0,"enabled":true,"carry_over":false,"scope":"node"}),
		)
		.await;
	assert_eq!(status, 200, "{approved}");
	let topology = common::fixture_topology(&p.f, &agent).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: p.f.store.pool.clone(),
		})
		.authenticate(outside, &p.token)
		.await
	})
	.await
	.unwrap() else {
		panic!("fixture subject credential");
	};
	let handoff = start_conducted_handoff(
		&p.f,
		&identity,
		"Author a Skill",
		"Check the authoring workflow.",
		"Load the authoring Skill and read its validator.",
		&topology,
		Some(aidash_domain::TaskModel {
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
	.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};

	async fn tool_result(
		p: &Pod,
		worker: &aidash_server::harness::Harness,
		run: Uuid,
		name: &str,
		args: Value,
	) -> Value {
		let id = Uuid::new_v4().to_string();
		p.runner.state.lock().unwrap().script.push_back(json!({
			"role":"assistant", "content":null, "tool_calls":[{
				"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
			}]
		}));
		for _ in 0..80 {
			let run = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, run).await
			})
			.await
			.unwrap();
			if let Some(result) = run
				.context
				.history
				.iter()
				.find_map(|entry| match &entry.event {
					ContextEvent::Tool { call, result, .. } if call.name == name => {
						Some(common::tool_receipt(result))
					}
					_ => None,
				}) {
				return result;
			}
			assert!(!run.phase().is_terminal(), "{:?}", run.causes);
			if !worker.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		}
		panic!("Participant did not record the {name} result");
	}

	let run = handoff.agent_run.id;
	let listed = tool_result(&p, &worker, run, "skill_list", json!({})).await;
	assert_eq!(listed["status"], "completed", "{listed}");
	let skill = listed["skills"]
		.as_array()
		.unwrap_or_else(|| panic!("{listed}"))
		.iter()
		.find(|skill| skill["name"] == "Skill authoring")
		.expect("the default authoring Skill is discoverable");
	let loaded = tool_result(
		&p,
		&worker,
		run,
		"skill_load",
		json!({
			"skill_id":skill["skill_id"]
		}),
	)
	.await;
	assert_eq!(loaded["status"], "completed", "{loaded}");
	assert_eq!(loaded["loaded"], true, "{loaded}");
	let script = tool_result(
		&p,
		&worker,
		run,
		"skill_read",
		json!({
			"skill":{"id":"aidash.skill-creator","version":"1.0.0"},
			"path":"scripts/quick_validate.py"
		}),
	)
	.await;
	assert!(
		script["text"]
			.as_str()
			.is_some_and(|text| text.contains("def validate_skill")),
		"{script}"
	);

	let requests = std::mem::take(&mut p.runner.state.lock().unwrap().model_requests);
	let tools = requests[0]["tools"].as_array().unwrap();
	for name in [
		"shell",
		"file_read",
		"skill_list",
		"skill_load",
		"skill_read",
	] {
		assert!(
			tools.iter().any(|tool| tool["function"]["name"] == name),
			"missing {name}"
		);
	}
	assert!(
		!tools
			.iter()
			.any(|tool| tool["function"]["name"] == "code_interpreter")
	);
	assert!(
		!requests[0]["messages"]
			.to_string()
			.contains("# Skill Creator")
	);
	assert!(
		requests.last().unwrap()["messages"]
			.to_string()
			.contains("# Skill Creator")
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn document_create_and_document_read_complete_through_async_pod_operation_poll(
	#[future] pod: Pod,
) {
	use aidash_domain::{RunState, WaitingState, context::ContextEvent, registry::EntityRef};
	use aidash_server::authorization::{
		Authorization, identity::Actor, services::execution::testing::start_conducted_handoff,
	};

	let p = pod.await;
	p.runner.lock().async_documents = true;
	let agent = EntityRef {
		id: "research".into(),
		version: "1.1.0".into(),
	};
	let topology = common::fixture_topology(&p.f, &agent).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: p.f.store.pool.clone(),
		})
		.authenticate(outside, &p.token)
		.await
	})
	.await
	.unwrap() else {
		panic!("fixture subject credential");
	};
	let handoff = start_conducted_handoff(
		&p.f,
		&identity,
		"Create and read documents",
		"Verify async document Pod operations.",
		"Create a DOCX and read it back.",
		&topology,
		Some(aidash_domain::TaskModel {
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
	.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let _cap_worker = CapabilityWorker::start(&p);
	let run = handoff.agent_run.id;

	async fn run_async_document(
		p: &Pod,
		worker: &aidash_server::harness::Harness,
		run: Uuid,
		name: &str,
		args: Value,
		runner_stdout: &str,
	) -> Value {
		let id = Uuid::new_v4().to_string();
		p.runner.state.lock().unwrap().script.push_back(json!({
			"role":"assistant", "content":null, "tool_calls":[{
				"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
			}]
		}));
		let operation_id = 'wait_op: {
			for _ in 0..80 {
				let current = aidash_server::database::test_root(async |outside| {
					p.f.store.run(outside, &TEST_FIXTURE, run).await
				})
				.await
				.unwrap();
				if let RunState::Waiting(wait) = &current.state
					&& let WaitingState::Operation { operation_id, .. } = wait.as_ref()
				{
					break 'wait_op *operation_id;
				}
				assert!(!current.phase().is_terminal(), "{:?}", current.causes);
				if !worker.worker_once().await.unwrap() {
					tokio::time::sleep(Duration::from_millis(50)).await;
				}
			}
			panic!("{name} did not enter WaitingState::Operation");
		};
		let op_key = operation_id.to_string();
		// The capability worker submits the operation after the Run starts
		// waiting, so a loaded runner can see it a little later.
		let mut accepted = false;
		for _ in 0..300 {
			if p.runner.lock().commands.contains_key(&op_key) {
				accepted = true;
				break;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		assert!(accepted, "runner should have accepted {name}");
		p.runner.complete_command(&op_key, runner_stdout);
		// The capability worker records the finished operation, and that wakes
		// the Run's Operation wait; a loaded runner can take a while to get there.
		let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
		while tokio::time::Instant::now() < deadline {
			let current = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, run).await
			})
			.await
			.unwrap();
			if let Some(result) =
				current
					.context
					.history
					.iter()
					.find_map(|entry| match &entry.event {
						ContextEvent::Tool { call, result, .. } if call.name == name => {
							Some(common::tool_receipt(result))
						}
						_ => None,
					}) {
				return result;
			}
			assert!(!current.phase().is_terminal(), "{:?}", current.causes);
			if !worker.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		}
		panic!("{name} did not complete after its operation finished");
	}

	let created = run_async_document(
		&p,
		&worker,
		run,
		"document_create",
		json!({
			"source":"source.txt",
			"output":"report.docx",
			"idempotency_key":Uuid::new_v4(),
			"expected_revision":1
		}),
		"{\"state\":\"ready\",\"path\":\"report.docx\",\"bytes\":128}\n",
	)
	.await;
	assert_eq!(created["status"], "completed", "{created}");

	let read = run_async_document(
		&p,
		&worker,
		run,
		"document_read",
		json!({
			"source":"report.docx",
			"output":"extracted.txt",
			"idempotency_key":Uuid::new_v4(),
			"expected_revision":1
		}),
		"{\"state\":\"ready\",\"path\":\"extracted.txt\",\"bytes\":42}\n",
	)
	.await;
	assert_eq!(read["status"], "completed", "{read}");
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_bound_working_agent_executes_quick_validate_via_shell_and_preserves_skill_creator_version(
	#[future] pod: Pod,
) {
	use aidash_domain::{context::ContextEvent, registry::EntityRef};
	use aidash_server::authorization::{
		Authorization, identity::Actor, services::execution::testing::start_conducted_handoff,
	};

	let p = pod.await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut bound = aidash_server::database::test_root(async |outside| {
		p.f.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	bound.version = "1.2.0".into();
	bound.binding_normalization = None;
	let mut bindings = bound.config["bindings"]
		.as_array()
		.cloned()
		.unwrap_or_default();
	bindings.push(json!({
		"kind":"skill",
		"target":{
			"registry_deployment":p.f.config.deployment,
			"id":"aidash.skill-creator",
			"version":"1.0.0"
		},
		"narrow":{}
	}));
	bound.config["bindings"] = json!(bindings);
	let (status, registered) =
		request(&p.app, &p.token, "POST", "/api/registry", json!(bound)).await;
	assert_eq!(status, 200, "{registered}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, approved) = request(
		&p.app,
		&p.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":node,"entry":{"id":"research","version":"1.2.0"},"expected_revision":0,"enabled":true,"carry_over":false,"scope":"node"}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	// Verify explicit binding preserves `aidash.skill-creator@1.0.0`.
	let saved = aidash_server::database::test_root(async |outside| {
		p.f.registry
			.get(outside, &tenant, "research", "1.2.0")
			.await
	})
	.await
	.unwrap();
	assert!(
		saved.config["bindings"]
			.as_array()
			.unwrap()
			.iter()
			.any(|binding| binding["target"]["id"] == "aidash.skill-creator"
				&& binding["target"]["version"] == "1.0.0"),
		"{}",
		saved.config
	);

	let agent = EntityRef {
		id: "research".into(),
		version: "1.2.0".into(),
	};
	let topology = common::fixture_topology(&p.f, &agent).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: p.f.store.pool.clone(),
		})
		.authenticate(outside, &p.token)
		.await
	})
	.await
	.unwrap() else {
		panic!("fixture subject credential");
	};
	let handoff = start_conducted_handoff(
		&p.f,
		&identity,
		"Validate Skill package",
		"Run quick_validate.py from bound skill-creator.",
		"Read quick_validate.py and execute it via shell.",
		&topology,
		Some(aidash_domain::TaskModel {
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
	.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let _cap_worker = CapabilityWorker::start(&p);
	let run = handoff.agent_run.id;

	async fn run_tool(
		p: &Pod,
		worker: &aidash_server::harness::Harness,
		run: Uuid,
		name: &str,
		args: Value,
	) -> Value {
		let id = Uuid::new_v4().to_string();
		p.runner.state.lock().unwrap().script.push_back(json!({
			"role":"assistant", "content":null, "tool_calls":[{
				"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
			}]
		}));
		for _ in 0..80 {
			let current = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, run).await
			})
			.await
			.unwrap();
			if let Some(result) =
				current
					.context
					.history
					.iter()
					.find_map(|entry| match &entry.event {
						ContextEvent::Tool { call, result, .. } if call.name == name => {
							Some(common::tool_receipt(result))
						}
						_ => None,
					}) {
				return result;
			}
			assert!(!current.phase().is_terminal(), "{:?}", current.causes);
			if !worker.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		}
		panic!("tool {name} did not record a result");
	}

	let shell_result = run_tool(
		&p,
		&worker,
		run,
		"shell",
		json!({
			"idempotency_key":Uuid::new_v4(),
			"command":"python3 scripts/quick_validate.py .",
			"expected_revision":1,
			"timeout_seconds":30
		}),
	)
	.await;
	assert_eq!(shell_result["status"], "completed", "{shell_result}");
	assert_eq!(shell_result["exit_code"], 0, "{shell_result}");
	assert!(
		shell_result["output"]
			.as_str()
			.is_some_and(|out| out.contains("Skill is valid!")),
		"{shell_result}"
	);
	p.close().await;
}

/// A Runner refusal only a person can fix, or one nobody has classified, pauses
/// the Run after the short retries instead of waiting 24 h (#2188).
#[rstest::rstest]
#[case::image_missing("image_missing")]
#[case::unclassified("brand_new_refusal")]
#[tokio::test]
async fn a_refusal_only_a_person_can_fix_pauses_the_run(#[case] code: &str, #[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	p.runner.lock().ensure_error = Some(refusal(409, code));
	let ensured = p.runner.calls("/v2/pods/ensure");
	p.runner.script([json!({
		"role":"assistant", "content":null, "tool_calls":[{
			"id":"patch","type":"function",
			"function":{"name":"apply_patch","arguments":json!({
				"idempotency_key":Uuid::new_v4(),
				"patch":"*** Begin Patch\n*** Add File: notes.md\n+note\n*** End Patch",
			}).to_string()}
		}]
	})]);
	let worker = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let started = tokio::time::Instant::now();
	// A worker that waits for the refusal to pass never returns from its step,
	// so the deadline bounds the steps and not only the loop.
	let driven = tokio::time::timeout(Duration::from_secs(150), async {
		loop {
			let worked = worker.worker_once().await.unwrap();
			let current = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, run.id).await
			})
			.await
			.unwrap();
			if current.control == aidash_domain::RunControl::Paused || current.phase().is_terminal()
			{
				break current;
			}
			if !worked {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		}
	})
	.await;
	let Ok(current) = driven else {
		let stuck = aidash_server::database::test_root(async |outside| {
			p.f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		panic!(
			"the Run did not pause: {:?} {:?}",
			stuck.phase(),
			stuck.causes
		);
	};
	assert!(
		!current.phase().is_terminal(),
		"{:?} {:?}",
		current.causes,
		current.context.events().collect::<Vec<_>>()
	);
	assert!(started.elapsed() >= Duration::from_secs(62));
	// The first attempt and the five short retries each reached the Runner.
	assert_eq!(p.runner.calls("/v2/pods/ensure") - ensured, 6);
	// A resume starts a new set of short retries.
	assert!(current.recovery.retry.is_none(), "{:?}", current.recovery);
	let detail = format!("{:?}", current.causes);
	assert!(
		detail.contains(code) && detail.contains("An operator is needed."),
		"{detail}"
	);
	p.close().await;
}
