//! Live checks of #1384 on a TopoLVM cluster: a second Task Layer that the
//! cluster cannot hold waits with a reason and ends its tool call at the
//! Deployment's limit, and an ended Task's volume is released so the next
//! Task fits.
use super::*;

/// Larger than half of the test cluster's 48 GiB volume group, so one Layer
/// fits and a second does not.
const LAYER_BYTES: u64 = 30 << 30;

async fn space_capacity(c: &CoreFixture, bytes: u64) {
	let id = c.runtime_space.unwrap();
	let (status, space) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/scratch-spaces/{id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{space}");
	let mut settings = space["settings"].clone();
	settings["capacity_bytes"] = json!(bytes);
	let (status, result) = request(
		&c.app,
		&c.token,
		"PUT",
		&format!("/api/scratch-spaces/{id}/settings"),
		json!({"revision":space["revision"], "settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
}

/// A Run of a new Task in a separate Thread of the same Node, so it works in
/// the same default Scratch Space.
async fn second_run(c: &CoreFixture) -> aidash_server::domain::Run {
	let (status, thread) = common::post(
		&c.app,
		&c.token,
		"/api/threads",
		json!({"title":"Second","request":"Needs its own Task Layer","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	let task: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let (status, result) = common::post(
		&c.app,
		&c.token,
		&format!("/api/tasks/{task}/delegate"),
		json!({"node_id":c.f.config.deployment,"agent":{"id":"research","version":"1.1.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	c.f.store
		.runs(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task)
		.unwrap()
}

async fn shell(c: &CoreFixture, run: Uuid, revision: &Value, command: &str) -> Value {
	let (status, op) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{run}/shell"),
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":revision,"command":command}),
	)
	.await;
	assert_eq!(status, 200, "{op}");
	op
}

#[rstest::rstest]
#[tokio::test]
async fn a_layer_the_cluster_cannot_hold_waits_with_a_reason_until_an_ended_layer_is_released(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, first, worker) = Box::pin(runtime_fixture).await;
	let stop = worker.stop.clone();
	// The Space's own budget holds both Layers; only the cluster cannot.
	space_capacity(&c, 80 << 30).await;
	let admin = common::BrowserMapping::new(&c.f, "acme", "alice").await;
	let (status, configured) = admin
		.send(
			"PUT",
			"/api/tenants/acme/execution-settings",
			json!({"expected_revision":0,"lease_recovery_limit":5,"task_pod":{"storage_bytes":LAYER_BYTES}}),
		)
		.await;
	assert_eq!(status, 200, "{configured}");

	let op = shell(&c, first.id, &json!(1), "printf kept > kept.txt").await;
	let held = operation_until(&c, first.id, "shell", &op["operation_id"], &["completed"]).await;
	eprintln!("first Layer placed: {held}");

	let second = second_run(&c).await;
	let op = shell(&c, second.id, &json!(1), "printf second").await;
	// The Deployment limit is one minute in the runtime fixture.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
	let mut reason = None;
	let exhausted = loop {
		let (status, result) = request(
			&c.app,
			&c.token,
			"POST",
			&format!("/api/executions/{}/shell/poll", second.id),
			json!({"operation_id":op["operation_id"]}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		if let Some(text) = result["waiting_reason"].as_str() {
			reason = Some(text.to_owned());
		}
		if result["status"] == "failed" {
			break result;
		}
		assert_ne!(result["status"], "completed", "{result}");
		assert!(
			tokio::time::Instant::now() < deadline,
			"the wait did not end: {result}"
		);
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	};
	let reason = reason.expect("the wait never said why");
	eprintln!("capacity wait reason: {reason}");
	eprintln!("capacity wait end: {exhausted}");
	assert!(
		reason.contains("The cluster can provision at most"),
		"CSIStorageCapacity did not decide the wait: {reason}"
	);
	assert!(
		exhausted.to_string().contains("TASK_CAPACITY_EXHAUSTED"),
		"{exhausted}"
	);
	// No volume was created for a Layer the cluster could not hold.
	let pending = sqlx::query_scalar::<_, i64>(
		"SELECT count(*) FROM execution_task_pods WHERE task_id = $1 AND layer_id IS NOT NULL",
	)
	.bind(second.task_id)
	.fetch_one(&c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(pending, 0);

	// Ending the first Task releases its volume once its prune checkpoint is
	// saved; the second Task then fits.
	let (status, cancelled) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/control", first.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{cancelled}");
	let task = c.f.store.task(&TEST_FIXTURE, first.task_id).await.unwrap();
	if !task.status.is_terminal() {
		let (status, abandoned) = request(
			&c.app,
			&c.token,
			"POST",
			&format!("/api/tasks/{}/abandon", first.task_id),
			json!({"revision":task.revision,"reason":"free its Task Layer"}),
		)
		.await;
		assert_eq!(status, 200, "{abandoned}");
	}
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
	loop {
		let released = sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
			"SELECT released_at FROM execution_task_layers WHERE task_id = $1",
		)
		.bind(first.task_id)
		.fetch_one(&c.f.store.pool.fixture_driver())
		.await
		.unwrap();
		if let Some(at) = released {
			eprintln!("first Layer volume released at {at}");
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the ended Task's volume was never released"
		);
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
	let op = shell(&c, second.id, &exhausted["revision"], "printf second").await;
	let fitted = operation_until(&c, second.id, "shell", &op["operation_id"], &["completed"]).await;
	assert_eq!(fitted["output"], "second");
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
