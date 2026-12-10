//! ADR 0116/0136: the Read Recheck of a running command. When the Run loses
//! the authority its reads came from, the denial is recorded first, then the
//! Runner stops the Run's work in the Pod; a stop that fails is retried until
//! the Runner confirms it, the running command is withdrawn, and the Run
//! starts nothing new in the Pod.
use super::runner::refusal;
use super::*;

async fn revocation(p: &Pod, run: Uuid) -> Option<(String, Option<chrono::DateTime<chrono::Utc>>)> {
	sqlx::query_as("SELECT reason, stopped_at FROM egress_run_revocations WHERE run_id = $1")
		.bind(run)
		.fetch_optional(p.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn stopped_at(p: &Pod, run: Uuid) -> chrono::DateTime<chrono::Utc> {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	loop {
		if let Some((_, Some(stopped))) = revocation(p, run).await {
			return stopped;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Run stop was never confirmed: {:?}",
			revocation(p, run).await
		);
		tokio::time::sleep(Duration::from_millis(200)).await;
	}
}

#[rstest::rstest]
#[case::the_runner_stops_at_once(false)]
#[case::the_first_stop_fails(true)]
#[tokio::test]
async fn a_revoked_run_is_stopped_in_the_pod_and_starts_nothing_new(
	#[case] first_stop_fails: bool,
	#[future] pod: Pod,
) {
	// Arrange: a running command.
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let worker = CapabilityWorker::start(&p);
	let (status, admitted) = p
		.shell(
			run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"sleep 600","expected_revision":1,"timeout_seconds":60}),
		)
		.await;
	assert_eq!(status, 200, "{admitted}");
	let operation = admitted["operation_id"].clone();
	p.poll_until(run.id, &operation, &["running"]).await;
	worker.stop().await;

	// Act: the Tenant withdraws reading the Run's Task.
	let mut policy = p.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-task-read","effect":"deny","subjects":{"any":true},
		"actions":["task.read"],"resources":{"kinds":["task"]},
	}));
	let (status, body) = request(
		&p.app,
		&common::administrator_token(&p.f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	if first_stop_fails {
		p.runner.lock().run_stop_error = Some(refusal(503, "runner_unavailable"));
	}
	let _worker = CapabilityWorker::start(&p);

	// Assert: the denial is durable before the Runner answers.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	while p.runner.calls("/v2/runs/stop") == 0 {
		assert!(
			tokio::time::Instant::now() < deadline,
			"no Run stop was sent"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	let (reason, _) = revocation(&p, run.id).await.expect("a recorded revocation");
	assert_eq!(reason, "read_refused");
	if first_stop_fails {
		assert_eq!(revocation(&p, run.id).await.unwrap().1, None, "unconfirmed");
		p.runner.lock().run_stop_error = None;
	}
	stopped_at(&p, run.id).await;
	let stops = p.runner.bodies("/v2/runs/stop");
	assert!(
		stops
			.iter()
			.all(|stop| stop["reason"] == "run_authority_revoked"
				&& stop["run_id"] == run.id.to_string()
				&& stop["scratch_space_id"] == space.to_string())
	);
	if first_stop_fails {
		assert!(stops.len() >= 2, "a failed stop is retried: {stops:?}");
	}
	// The command is withdrawn: its authority ended, and the Runner's report
	// for it confirms it stopped.
	let result = p.operation_until(&operation, "withdrawn").await;
	assert_eq!(result["error"], "AUTHORITY_WITHDRAWN", "{result}");
	assert_eq!(result["termination_confirmed"], true);
	assert_eq!(result["effects_may_have_occurred"], true);
	// The Pod no longer runs it.
	let stopped = p.runner.lock().commands[operation.as_str().unwrap()]
		.result
		.clone();
	// Either the Run stop or the withdrawal's own Run cancel ended it first.
	assert_ne!(stopped["status"], "running", "{stopped}");
	assert!(
		matches!(
			stopped["stop_reason"].as_str(),
			Some("run_authority_revoked" | "run_ended")
		),
		"{stopped}"
	);
	// A later call reaches nothing in the Pod.
	let submits = p.runner.calls("/v2/commands/submit");
	let (status, next) = p
		.shell(
			run.id,
			json!({"idempotency_key":Uuid::new_v4(),"command":"echo after","expected_revision":1,"timeout_seconds":60}),
		)
		.await;
	if status == 200 {
		let failed = p.operation_until(&next["operation_id"], "failed").await;
		assert_eq!(
			failed["error"]["code"], "SCRATCH_SPACE_UNAVAILABLE",
			"{failed}"
		);
	} else {
		assert!(matches!(status, 403 | 404 | 409), "{status} {next}");
	}
	assert_eq!(p.runner.calls("/v2/commands/submit"), submits);
	p.close().await;
}
