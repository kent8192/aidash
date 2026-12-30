use super::*;
use aidash_server::database::test_root;
#[rstest::rstest]
#[tokio::test]
async fn sandbox_cpu_and_memory_limits_are_enforced_under_load(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let path = format!("/api/executions/{}/shell", run.id);
	let command = "python - <<'PY'\nimport os,time,resource,json\nstart=time.monotonic()\npids=[]\nfor i in range(4):\n pid=os.fork()\n if pid==0:\n  while time.monotonic()-start<4: pass\n  os._exit(0)\n pids.append(pid)\nfor pid in pids: os.waitpid(pid,0)\nu=resource.getrusage(resource.RUSAGE_CHILDREN)\ncpu=u.ru_utime+u.ru_stime\nwall=time.monotonic()-start\nassert cpu>0.2 and cpu<=2*wall+1,(cpu,wall)\nprint(json.dumps({'cpu_seconds':cpu,'wall_seconds':wall,'ceiling_cpus':2}))\nPY";
	let (status,op)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"timeout_seconds":30,"command":command})).await;
	assert_eq!(status, 200, "{op}");
	let cpu = operation_until(&c, run.id, "shell", &op["operation_id"], &["completed"]).await;
	assert!(cpu["output"].as_str().unwrap().contains("cpu_seconds"));
	eprintln!("measured CPU limit: {}", cpu["output"]);
	let command = "python - <<'PY'\nfrom pathlib import Path\nPath('before-memory-limit.txt').write_text('saved')\nchunks=[]\ntry:\n for i in range(80):\n  block=bytearray(64*1024*1024)\n  block[::4096]=bytes([1])*(len(block)//4096)\n  chunks.append(block)\nexcept MemoryError:\n raise SystemExit(17)\nraise RuntimeError('memory ceiling failed')\nPY";
	let (status,op)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":cpu["revision"],"timeout_seconds":30,"command":command})).await;
	assert_eq!(status, 200, "{op}");
	// Python's MemoryError (17) or a killed process (137) completes the command;
	// when the memory cgroup kills the whole gVisor sandbox, the Runner records
	// the OOM-killed Task Pod's command as failed with 137 (#2834).
	let memory = operation_until(
		&c,
		run.id,
		"shell",
		&op["operation_id"],
		&["completed", "failed"],
	)
	.await;
	assert_eq!(memory["termination_confirmed"], true, "{memory}");
	assert!(
		matches!(memory["exit_code"].as_i64(), Some(17 | 137)),
		"expected MemoryError or a killed process: {memory}"
	);
	// An answer leaves out an output that is empty, as here when the sandbox was killed.
	assert!(
		!memory["output"]
			.as_str()
			.unwrap_or_default()
			.contains("memory ceiling failed"),
		"memory overcommit must fail before the sentinel"
	);
	// Writes after the last saved checkpoint go with the Pod that ran out of
	// memory (ADR 0278). A Pod that outlived the command still has them.
	let check = if memory["status"] == "completed" {
		"test \"$(cat before-memory-limit.txt)\" = saved && printf recovered"
	} else {
		"test ! -e before-memory-limit.txt && printf recovered"
	};
	let (status, op) = common::post(
		&c.app,
		&c.token,
		&path,
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":memory["revision"],"command":check}),
	)
	.await;
	assert_eq!(status, 200, "{op}");
	let recovered = operation_until(&c, run.id, "shell", &op["operation_id"], &["completed"]).await;
	assert_eq!(recovered["output"], "recovered");
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn idle_heap_is_physically_stopped_without_deleting_saved_files(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let path = format!("/api/executions/{}/python", run.id);
	let (status,op)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"code":"private_value=91\nfrom pathlib import Path\nPath('kept.txt').write_text('kept')"})).await;
	assert_eq!(status, 200, "{op}");
	let first = operation_until(&c, run.id, "python", &op["operation_id"], &["completed"]).await;
	// Age only this Run's Task Pod journal so the real idle monitor stops the
	// Pod. The next Python call observes the stopped heap as a session reset.
	use aidash_application::scratch::space_base::TaskPodDirectory;
	let runner =
		c.f.store
			.capabilities
			.0
			.runner
			.as_ref()
			.expect("runner profile");
	let journal = runner.journal.as_ref().expect("runner journal");
	let space = c.runtime_space.expect("runtime space");
	let placements = test_root(async |outside| {
		c.f.store
			.placements(outside, Some(space), Some(run.id), None)
			.await
	})
	.await
	.unwrap();
	let [placement] = placements.as_slice() else {
		panic!("the Run must have exactly one assigned Task Pod");
	};
	let pod_id = placement.fence.pod_id.to_string();
	let allocation = format!("task-{pod_id}-{}", placement.fence.pod_generation);
	let spaces = journal
		.join("task-pods")
		.join(&pod_id)
		.join(&allocation)
		.join("execution-v2-spaces");
	let mut found = None;
	for entry in std::fs::read_dir(&spaces).expect("space journal directory") {
		let entry = entry.expect("space journal entry");
		if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
			continue;
		}
		let value: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
		if value["scratch_space_id"] == json!(allocation) {
			found = Some(entry.path());
			break;
		}
	}
	let path_on_disk = found.expect("Task Pod journal for the assigned generation");
	let command_path = spaces
		.parent()
		.unwrap()
		.join("execution-v2")
		.join(format!("{}.json", op["operation_id"].as_str().unwrap()));
	let command: Value = serde_json::from_slice(&std::fs::read(command_path).unwrap()).unwrap();
	let terminal_at = command["terminal_at"].as_f64().expect("terminal command");
	// The terminal receipt precedes the command future's final activity write.
	// Age the journal only after that write, so it cannot undo the forced idle.
	let mut value = tokio::time::timeout(std::time::Duration::from_secs(15), async {
		loop {
			let value: Value =
				serde_json::from_slice(&std::fs::read(&path_on_disk).unwrap()).unwrap();
			if value["last_command_at"]
				.as_f64()
				.is_some_and(|last| last >= terminal_at)
			{
				break value;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("completed command must finish its idle activity update");
	value["last_command_at"] = json!(chrono::Utc::now().timestamp() - 600);
	let pod_uid = value["admitted_pod_uid"]
		.as_str()
		.expect("admitted Pod UID");
	let temporary = path_on_disk.with_extension("idle-test");
	std::fs::write(&temporary, serde_json::to_vec(&value).unwrap()).unwrap();
	std::fs::rename(&temporary, &path_on_disk).unwrap();
	// The idle monitor and the lease reconcile share the cluster with the
	// remaining cases, so allow the same budget the operation waits use.
	tokio::time::timeout(std::time::Duration::from_secs(600), async {
		loop {
			let journal: Value =
				serde_json::from_slice(&std::fs::read(&path_on_disk).unwrap()).unwrap();
			if journal["terminated_pods"]
				.as_array()
				.is_some_and(|pods| pods.iter().any(|pod| pod.as_str() == Some(pod_uid)))
			{
				let current =
					test_root(async |outside| c.f.store
						.placements(outside, Some(space), Some(run.id), None)
						.await).await
						.unwrap();
				if current.iter().any(|pod| {
					pod.fence.pod_id == placement.fence.pod_id
						&& pod.fence.pod_generation > placement.fence.pod_generation
				}) {
					break;
				}
			}
			tokio::time::sleep(std::time::Duration::from_millis(250)).await;
		}
	})
	.await
	.unwrap_or_else(|error| {
		panic!(
			"idle monitor and lease reconciliation must retire the admitted Pod generation: {error}; journal: {}",
			std::fs::read_to_string(&path_on_disk).unwrap()
		)
	});
	let (status,reset)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":first["revision"],"expected_session_id":first["session_id"],"code":"raise RuntimeError('stale code executed')"})).await;
	assert_eq!(status, 200, "{reset}");
	let reset = operation_until(&c, run.id, "python", &reset["operation_id"], &["failed"]).await;
	assert_eq!(reset["error"]["code"], "SESSION_RESET");
	assert_eq!(reset["effects_may_have_occurred"], false);
	let (status,next)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":first["revision"],"code":"from pathlib import Path\nassert 'private_value' not in globals()\nprint(Path('kept.txt').read_text())"})).await;
	assert_eq!(status, 200, "{next}");
	let done = operation_until(&c, run.id, "python", &next["operation_id"], &["completed"]).await;
	assert!(done["output"].as_str().unwrap().contains("kept"));
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
#[rstest::rstest]
#[tokio::test]
async fn python_timeout_preserves_scratch_files_and_requires_new_memory_ack(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let input = json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"timeout_seconds":5,"code":"from pathlib import Path\nimport time\nsecret_counter=53\nPath('before-timeout.txt').write_text('saved before timeout 東京')\ntime.sleep(40)"});
	let path = format!("/api/executions/{}/python", run.id);
	let (status, operation) = common::post(&c.app, &c.token, &path, input).await;
	assert_eq!(status, 200, "{operation}");
	let result = operation_until(
		&c,
		run.id,
		"python",
		&operation["operation_id"],
		&["failed"],
	)
	.await;
	assert_eq!(result["termination_confirmed"], true, "{result}");
	assert_eq!(result["writer_frozen"], false);
	assert_eq!(result["effects_may_have_occurred"], true);
	let (_, area) = common::get(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/execution-scope", run.id),
	)
	.await;
	let (status, content) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/files/read", run.id),
		json!({"path":format!("threads/{}/before-timeout.txt",run.thread_id),"representation":"text"}),
	)
	.await;
	assert_eq!(status, 200, "{content}");
	assert_eq!(content["content"], "saved before timeout 東京");
	let (status,reset)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":area["revision"],"expected_session_id":result["session_id"],"code":"Path('MUST_NOT_RUN').write_text('bad')"})).await;
	assert_eq!(status, 200, "{reset}");
	let reset = operation_until(&c, run.id, "python", &reset["operation_id"], &["failed"]).await;
	assert_eq!(reset["error"]["code"], "SESSION_RESET");
	assert_eq!(reset["effects_may_have_occurred"], false);
	let (status,fresh)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":area["revision"],"code":"from pathlib import Path\nassert not Path('MUST_NOT_RUN').exists()\nassert 'secret_counter' not in globals()\nprint(Path('before-timeout.txt').read_text())"})).await;
	assert_eq!(status, 200, "{fresh}");
	let result =
		operation_until(&c, run.id, "python", &fresh["operation_id"], &["completed"]).await;
	assert!(
		result["output"]
			.as_str()
			.unwrap()
			.contains("saved before timeout 東京")
	);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
#[rstest::rstest]
#[tokio::test]
async fn shell_output_saturation_is_bounded_and_control_stays_usable(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let (status,operation)=common::post(&c.app, &c.token, &format!("/api/executions/{}/shell",run.id), json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"timeout_seconds":180,"command":"python -c 'import sys,time; sys.stdout.write(\"x\"*(10*1024*1024)); sys.stdout.flush(); time.sleep(120)'"})).await;
	assert_eq!(status, 200, "{operation}");
	operation_until(
		&c,
		run.id,
		"shell",
		&operation["operation_id"],
		&["running"],
	)
	.await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
	loop {
		let (status, result) = common::post(
			&c.app,
			&c.token,
			&format!("/api/executions/{}/shell/poll", run.id),
			json!({"operation_id":operation["operation_id"]}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		// A poll that saw no new output reports `output_unchanged` and no text.
		let output = if result["output_unchanged"] == true {
			assert!(result.get("output").is_none(), "{result}");
			""
		} else {
			result["output"].as_str().expect("changed output")
		};
		assert!(output.len() <= 16384, "{result}");
		// The Task Pod supervisor bounds the capture and reports truncation
		// when the command ends; while it runs, a full poll window shows the
		// output is saturating.
		if result["truncated"] == true || output.len() == 16384 {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"output never reached the bounded capture: {result}"
		);
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
	let (status, result) = common::post(
		&c.app,
		&c.token,
		&format!("/api/executions/{}/shell/cancel", run.id),
		json!({"operation_id":operation["operation_id"]}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	let result = operation_until(
		&c,
		run.id,
		"shell",
		&operation["operation_id"],
		&["cancelled"],
	)
	.await;
	assert_eq!(result["termination_confirmed"], true);
	assert_eq!(result["truncated"], true);
	assert!(result["output"].as_str().unwrap().len() <= 16384);
	// The in-Pod supervisor bounds the capture to the profile's output_bytes
	// and the Runner's
	// terminal output is persisted in the operation result as `preview_bytes`.
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let operation_id: Uuid = serde_json::from_value(operation["operation_id"].clone()).unwrap();
	let persisted: Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("result"))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(operation_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let captured = base64::Engine::decode(
		&base64::engine::general_purpose::STANDARD,
		persisted["preview_bytes"]
			.as_str()
			.expect("retained Pod output"),
	)
	.unwrap();
	assert_eq!(captured.len(), 8 << 20);
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn disabled_admission_refuses_new_work_and_draining_preserves_saved_files(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
	#[from(worker_control)] control_1: WorkerControl,
	#[from(worker_control)] control_2: WorkerControl,
) {
	let (mut c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let path = format!("/api/executions/{}/python", run.id);
	let (status, op) = common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"code":"from pathlib import Path\nprivate_heap=43\nPath('saved.txt').write_text('preserved 東京')"})).await;
	assert_eq!(status, 200, "{op}");
	let first = operation_until(&c, run.id, "python", &op["operation_id"], &["completed"]).await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	// Apply the supported rollback contract: restart services with admission off,
	// preserving the same database, object store and isolated runner identity.
	let enabled = (*c.f.store.capabilities.0).clone();
	let mut disabled = enabled.clone();
	disabled.admission = false;
	c.f.store.capabilities = Runtime::new(disabled).unwrap();
	c.app.context.set_singleton(c.f.clone());
	let WorkerControl { stop, receiver: rx } = control_1;
	// Act: restart reconciliation after changing the admission profile.
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		rx,
	));
	let (status, denied) = common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":first["revision"],"code":"raise RuntimeError('disabled work ran')"})).await;
	assert_eq!(status, 400, "{denied}");
	assert_eq!(denied["error"]["code"], "capabilities_disabled", "{denied}");
	assert_eq!(denied["error"]["retryable"], false, "{denied}");
	// Reconciliation keeps running with admission off: it saves the Task's files
	// before it stops the Pod, whose volume goes with it (ADR 0278).
	let space = c.runtime_space.expect("runtime space");
	test_root(async |outside| {
		c.f.store
			.stow_task_layer(outside, "acme", space, run.task_id)
			.await
	})
	.await
	.unwrap();
	super::task_layer_lifecycle_tests::verify_stowed(&c, run.task_id).await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.f.store.capabilities = Runtime::new(enabled).unwrap();
	c.app.context.set_singleton(c.f.clone());
	let WorkerControl { stop, receiver: rx } = control_2;
	// Act: restart reconciliation after changing the admission profile.
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		rx,
	));
	// The new volume starts from the tree of the saved copy, which the worker
	// builds once this asks for it (ADR 0255 §2c).
	let reset = super::task_layer_lifecycle_tests::submit_once_placed(
		&c,
		run.id,
		"python",
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":first["revision"],"expected_session_id":first["session_id"],"code":"raise RuntimeError('stale code ran')"}),
	)
	.await;
	let reset = operation_until(&c, run.id, "python", &reset["operation_id"], &["failed"]).await;
	assert_eq!(reset["error"]["code"], "SESSION_RESET");
	assert_eq!(reset["effects_may_have_occurred"], false);
	let (status,next)=common::post(&c.app, &c.token, &path, json!({"idempotency_key":Uuid::new_v4(),"expected_revision":first["revision"],"code":"from pathlib import Path\nassert 'private_heap' not in globals()\nprint(Path('saved.txt').read_text())"})).await;
	assert_eq!(status, 200, "{next}");
	let done = operation_until(&c, run.id, "python", &next["operation_id"], &["completed"]).await;
	assert!(done["output"].as_str().unwrap().contains("preserved 東京"));
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn profile_drift_still_cancels_an_active_operation(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
	#[from(worker_control)] control_1: WorkerControl,
) {
	let (mut c, run, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	let (status, operation) = common::post(&c.app, &c.token, &format!("/api/executions/{}/shell", run.id), json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"timeout_seconds":180,"command":"printf started; sleep 120"}))
	.await;
	assert_eq!(status, 200, "{operation}");
	operation_until(
		&c,
		run.id,
		"shell",
		&operation["operation_id"],
		&["running"],
	)
	.await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();

	let mut disabled = (*c.f.store.capabilities.0).clone();
	disabled.admission = false;
	disabled.working_bytes -= 1;
	c.f.store.capabilities = Runtime::new(disabled).unwrap();
	c.app.context.set_singleton(c.f.clone());
	let WorkerControl { stop, receiver: rx } = control_1;
	// Act: restart reconciliation after publishing the changed capability profile.
	let worker = tokio::spawn(aidash_server::capabilities::operations::run(
		c.f.store.clone(),
		rx,
	));
	let cancelled = operation_until(
		&c,
		run.id,
		"shell",
		&operation["operation_id"],
		&["cancelled"],
	)
	.await;
	assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
