//! Background processes in the Execution Pod (F32, #745, #1152): a Run sees
//! and stops only its own, an exit with `notify_on_exit` reaches the Run as an
//! input, and a finished Run stops its foreground commands but leaves its
//! Background processes running.
use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::query::ExprTrait as _;

fn background(command: &str, notify: bool) -> Value {
	json!({"idempotency_key":Uuid::new_v4(),"command":command,"expected_revision":1,
		"background":true,"timeout_seconds":900,"notify_on_exit":notify})
}

#[rstest::rstest]
#[tokio::test]
async fn a_background_exit_reaches_the_waiting_run_as_an_input(#[future] pod: Pod) {
	use aidash_domain::run_state::{ReadyState, ResumeState, encode};
	use aidash_server::domain::{RunState, WaitingState};
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, background("serve --port 8000", true)).await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	p.poll_until(run.id, &operation, &["running"]).await;
	let submit = &p.runner.bodies("/v2/commands/submit")[0];
	assert_eq!(submit["background"], true);
	assert_eq!(submit["notify_on_exit"], true);
	assert_eq!(submit["timeout_seconds"], 900);
	// The Run waits for its Task while the process runs.
	let waiting = encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: chrono::Utc::now() + chrono::Duration::minutes(30),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut tx =
		p.f.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("phase"), "WAITING")
				.value(reinhardt::query::Alias::new("pending"), waiting)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Act: the process exits in the Pod.
	{
		let mut runner = p.runner.lock();
		let command = runner
			.commands
			.get_mut(operation.as_str().unwrap())
			.unwrap();
		command.result["status"] = json!("completed");
		command.result["exit_code"] = json!(3);
		command.result["output_tail"] = json!(base64::Engine::encode(
			&base64::engine::general_purpose::STANDARD,
			"bye\n"
		));
	}
	let result = p.operation_until(&operation, "completed").await;

	// Assert: the notice is committed with the operation and wakes the Run.
	assert_eq!(result["background_exit"]["exit_code"], 3, "{result}");
	assert_eq!(result["background_exit"]["output_tail"], "bye\n");
	let inputs = aidash_server::database::test_root(async |outside| {
		p.f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(inputs.len(), 1, "{inputs:?}");
	assert!(inputs[0].is_data);
	// Aidash's notice comes first, then the record, then what the command printed.
	let (told, rest) = inputs[0]
		.content
		.split_once("\n\nQuoted from the Node's records:\n> ")
		.unwrap();
	let (report, output) = rest.split_once("\n\nQuoted from a command ").unwrap();
	assert!(output.contains("\n> bye"), "{output}");
	assert!(told.contains("Aidash notice [background_exit]"), "{told}");
	let notice: Value = serde_json::from_str(report).unwrap();
	assert_eq!(notice["operation_id"], operation);
	assert_eq!(notice["status"], "completed");
	assert_eq!(notice["exit_code"], 3);
	let activated: bool = sqlx::query_scalar(
		"SELECT EXISTS (SELECT 1 FROM run_activations WHERE run_id = $1 AND reason = 'input')",
	)
	.bind(run.id)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(activated);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_lists_reads_and_stops_only_its_own_background_processes(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let worker = CapabilityWorker::start(&p);
	let (status, admitted) = p.shell(run.id, background("serve", false)).await;
	assert_eq!(status, 200, "{admitted}");
	let mine = admitted["operation_id"].clone();
	p.poll_until(run.id, &mine, &["running"]).await;
	// Another Run's process in the same Pod.
	let other = Uuid::new_v4().to_string();
	p.runner.lock().commands.insert(
		other.clone(),
		super::runner::Command {
			request: json!({"operation_id":other,"run_id":Uuid::new_v4().to_string(),"background":true}),
			result: json!({"operation_id":other,"status":"running","background":true,
				"run_id":Uuid::new_v4().to_string()}),
		},
	);
	p.runner.script([
		call("process_list", json!({})),
		call(
			"process_log",
			json!({"operation_id":mine,"stream":"stdout"}),
		),
		call("process_log", json!({"operation_id":other})),
		call("process_stop", json!({"operation_id":other})),
		call("process_stop", json!({"operation_id":mine})),
	]);

	// Keep the worker renewing the lease while the model drives the calls.
	// The stop must carry a valid deadline for the running Pod.
	let driven_at = chrono::Utc::now().timestamp();
	let current = p.drive(run.id).await;

	let results = tool_results(&current);
	let listed = result_of(&results, "process_list");
	assert_eq!(
		listed["processes"],
		json!([{"operation_id":mine,"status":"running","exit_code":null,"stop_reason":null}]),
		"{listed}"
	);
	let logs: Vec<&Value> = results
		.iter()
		.filter(|(name, _)| name == "process_log")
		.map(|(_, result)| result)
		.collect();
	assert_eq!(logs[0]["content"], "line one\nline two\n", "{}", logs[0]);
	assert_eq!(logs[0]["eof"], true);
	assert!(
		logs[1]
			.to_string()
			.contains("No Background process of this Run has that ID."),
		"{}",
		logs[1]
	);
	let stops: Vec<&Value> = results
		.iter()
		.filter(|(name, _)| name == "process_stop")
		.map(|(_, result)| result)
		.collect();
	assert!(
		stops[0]
			.to_string()
			.contains("No Background process of this Run has that ID."),
		"{}",
		stops[0]
	);
	assert_eq!(stops[1]["status"], "stopped", "{}", stops[1]);
	// Only this Run's process was stopped, and every list named the Pod.
	let stopped = p.runner.bodies("/v2/background/stop");
	assert_eq!(stopped.len(), 1, "{stopped:?}");
	assert_eq!(stopped[0]["operation_id"], mine);
	let submitted = p.runner.bodies("/v2/commands/submit");
	// The stop reaches the Pod the process runs in. A loaded runner can let the
	// 30-second lease lapse in between; the Pod is then adopted again under a
	// new generation, which is lease bookkeeping, not another Pod.
	let pod = |placement: &Value| {
		let mut placement = placement.clone();
		let fields = placement.as_object_mut().unwrap();
		fields.remove("pod_generation");
		fields.remove("task_generation");
		placement
	};
	assert_eq!(
		pod(&stopped[0]["placement"]),
		pod(&submitted[0]["placement"])
	);
	assert_eq!(
		stopped[0]["placement"]["scratch_space_id"],
		space.to_string()
	);
	assert!(
		stopped[0]["lease_expires_at"]
			.as_i64()
			.is_some_and(|expires| expires > driven_at),
		"{stopped:?}"
	);
	assert!(
		p.runner
			.bodies("/v2/background/list")
			.iter()
			.all(|body| body["scratch_space_id"] == space.to_string())
	);
	assert_eq!(p.runner.lock().commands[&other].result["status"], "running");
	// The worker records the process's end.
	let result = p.operation_until(&mine, "cancelled").await;
	assert_eq!(result["termination_confirmed"], true, "{result}");
	worker.stop().await;
	p.close().await;
}

/// When the Run ends, its foreground commands are stopped through the
/// Runner's Run cancel, while a Background process keeps running.
#[rstest::rstest]
#[tokio::test]
async fn a_finished_run_stops_foreground_commands_and_keeps_background_ones(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let _worker = CapabilityWorker::start(&p);
	let (_, foreground) = p
		.shell(
			run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"sleep 900","expected_revision":1,"timeout_seconds":60}),
		)
		.await;
	let (_, kept) = p.shell(run.id, background("serve", false)).await;
	let foreground = foreground["operation_id"].clone();
	let kept = kept["operation_id"].clone();
	p.poll_until(run.id, &foreground, &["running"]).await;
	p.poll_until(run.id, &kept, &["running"]).await;

	// Act: the model answers, so the Run completes.
	let current = p.drive(run.id).await;
	assert!(current.phase().is_terminal(), "{:?}", current.state);
	let result = p.operation_until(&foreground, "cancelled").await;

	// Assert
	assert_eq!(result["stop_reason"], "run_ended", "{result}");
	let cancels = p.runner.bodies("/v2/runs/cancel");
	assert!(!cancels.is_empty());
	assert_eq!(cancels[0]["run_id"], run.id.to_string());
	tokio::time::sleep(Duration::from_millis(900)).await;
	let (state, _) = p.operation(&kept).await;
	assert_eq!(state, "running", "a Background process outlives its Run");
	assert_eq!(
		p.runner.lock().commands[kept.as_str().unwrap()].result["status"],
		"running"
	);
	assert_eq!(p.runner.calls("/v2/runs/stop"), 0);
	p.close().await;
}
