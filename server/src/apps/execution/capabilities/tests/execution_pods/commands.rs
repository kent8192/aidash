//! Shell commands in the Execution Pod (#745, #756, #766): the capability
//! worker ensures the Pod, submits with the Run credential (ADR 0136) and
//! records what the Runner reports. A refusal or lost reply is never replayed
//! as a new command, and a command the Runner never held ends without effects.
use super::runner::refusal;
use super::*;

fn shell_input(command: &str) -> Value {
	json!({"idempotency_key":Uuid::new_v4(),"command":command,"expected_revision":1,"timeout_seconds":30})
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
	assert_eq!(
		call.headers.get("authorization").map(String::as_str),
		Some("Bearer aidash-command-cleanup-fixture")
	);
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
	assert_eq!(status, 409, "{conflict}");
	assert_eq!(conflict["error"]["code"], "IDEMPOTENCY_CONFLICT");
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

#[derive(Debug, Clone, Copy)]
enum Limit {
	AboveMaximum,
	BackgroundUnbounded,
	NoticeWithoutBackground,
}

/// A time limit is checked at admission: nothing reaches the Runner (#756).
#[rstest::rstest]
#[case::above_the_maximum(Limit::AboveMaximum, "INVALID_SHELL_LIMIT")]
#[case::background_without_a_limit(Limit::BackgroundUnbounded, "BACKGROUND_TIME_LIMIT_REQUIRED")]
#[case::notice_without_background(Limit::NoticeWithoutBackground, "INVALID_BACKGROUND_OPTIONS")]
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

/// A Runner refusal is final: the operation ends with the Runner's code and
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
	let agent = EntityRef {
		id: "research".into(),
		version: "1.1.0".into(),
	};
	let topology =
		common::fixture_topology_with_tools(&p.f, &agent, &["shell", "file_read", "file_search"])
			.await;
	let Actor::Subject(identity) = (Authorization {
		pool: p.f.store.pool.clone(),
	})
	.authenticate(&p.token)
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
			let run = p.f.store.run(&TEST_FIXTURE, run).await.unwrap();
			if let Some(result) = run
				.context
				.history
				.iter()
				.find_map(|entry| match &entry.event {
					ContextEvent::Tool { call, result } if call.name == name => {
						Some(result.clone())
					}
					_ => None,
				}) {
				return result;
			}
			assert!(!run.phase().is_terminal(), "{:?}", run.error);
			if !worker.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		}
		panic!("Participant did not record the {name} result");
	}

	let run = handoff.agent_run.id;
	let listed = tool_result(&p, &worker, run, "skill_list", json!({})).await;
	let skill = listed["result"]["skills"]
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
			"skill_id":skill["skill_id"], "expected_digest":skill["digest"]
		}),
	)
	.await;
	assert_eq!(loaded["result"]["loaded"], true, "{loaded}");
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
