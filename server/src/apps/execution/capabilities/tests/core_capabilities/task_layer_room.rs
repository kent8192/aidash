//! Live checks of #1384 on a TopoLVM cluster: a second Task Layer that the
//! cluster cannot hold waits with a reason and ends its tool call at the
//! Deployment's limit, and an ended Task's volume is released so the next
//! Task fits.
use super::*;

/// Larger than half of the test cluster's 48 GiB volume group, so one Layer
/// fits and a second does not.
const LAYER_BYTES: u64 = 30 << 30;

pub(super) async fn space_capacity(c: &CoreFixture, bytes: u64) {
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
	aidash_server::database::test_root(async |outside| c.f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task)
		.unwrap()
}

pub(super) async fn shell(c: &CoreFixture, run: Uuid, revision: &Value, command: &str) -> Value {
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

/// The second Layer is refused with the CSIStorageCapacity reason, or waits
/// on a Pending volume where the cluster publishes none (#1384 decision 9).
#[rstest::rstest]
#[tokio::test]
async fn a_layer_the_cluster_cannot_hold_waits_or_is_refused_with_the_reason(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, first, worker) = Box::pin(runtime_fixture).await;
	room(c, first, worker, false).await;
}

/// After the refusal, ending the first Task releases its volume, and the
/// second Layer then fits (#1384 decision 6).
#[rstest::rstest]
#[tokio::test]
#[ignore = "#1423: an ended Layer that ran a Stint has no checkpoint row and is never released"]
async fn an_ended_layers_released_volume_lets_the_refused_layer_fit(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, first, worker) = Box::pin(runtime_fixture).await;
	room(c, first, worker, true).await;
}

/// Cancel `run`'s execution and drive its Task to a terminal status so its
/// Task Layer begins saving and releasing.
pub(super) async fn end_task(c: &CoreFixture, run: &aidash_server::domain::Run) {
	let (status, cancelled) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/control", run.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{cancelled}");
	// The cancel settles the Task asynchronously; abandon it once it is
	// cancelled or blocked, at its revision then.
	// A harness step ends the cancelled Run, which settles its Task.
	let harness = aidash_server::harness::Harness {
		federation: c.f.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		harness.worker_once().await.unwrap();
		let task = aidash_server::database::test_root(async |outside| {
			c.f.store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.status.is_terminal() {
			break;
		}
		let (status, abandoned) = request(
			&c.app,
			&c.token,
			"POST",
			&format!("/api/tasks/{}/abandon", run.task_id),
			json!({"revision":task.revision,"reason":"free its Task Layer"}),
		)
		.await;
		if status == 200 {
			break;
		}
		assert!(
			status == 409 && tokio::time::Instant::now() < deadline,
			"{status} {abandoned} {:?}",
			task.status
		);
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
}

async fn room(
	c: CoreFixture,
	first: aidash_server::domain::Run,
	worker: CapabilityWorker,
	release: bool,
) {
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
	// Where the cluster publishes CSIStorageCapacity, the Layer is refused
	// before any volume is requested (#1384 decision 9): the call answers 503
	// with the reason at once. Without it, the call waits on a Pending volume
	// and ends with TASK_CAPACITY_EXHAUSTED after the Deployment limit.
	let (status, submitted) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/shell", second.id),
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"printf second"}),
	)
	.await;
	let retry_revision = if status == 503 {
		let reason = submitted["error"]["message"].as_str().unwrap_or_default();
		eprintln!("capacity refusal (CSIStorageCapacity path): {submitted}");
		assert_eq!(
			submitted["error"]["code"], "TASK_POD_CAPACITY_PENDING",
			"{submitted}"
		);
		assert_eq!(submitted["error"]["retryable"], true, "{submitted}");
		assert!(
			reason.contains("The cluster can provision at most"),
			"CSIStorageCapacity did not decide the refusal: {submitted}"
		);
		json!(1)
	} else {
		assert_eq!(status, 200, "{submitted}");
		// The Deployment limit is one minute in the runtime fixture.
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
		let mut reason = None;
		let exhausted = loop {
			let (status, result) = request(
				&c.app,
				&c.token,
				"POST",
				&format!("/api/executions/{}/shell/poll", second.id),
				json!({"operation_id":submitted["operation_id"]}),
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
		eprintln!("capacity wait reason (Pending volume path): {reason}");
		eprintln!("capacity wait end: {exhausted}");
		assert!(
			exhausted.to_string().contains("TASK_CAPACITY_EXHAUSTED"),
			"{exhausted}"
		);
		exhausted["revision"].clone()
	};
	// No volume was created for a Layer the cluster could not hold.
	let pending = sqlx::query_scalar::<_, i64>(
		"SELECT count(*) FROM execution_task_pods WHERE task_id = $1 AND layer_id IS NOT NULL",
	)
	.bind(second.task_id)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(pending, 0);
	if !release {
		stop.send(true).unwrap();
		worker.await.unwrap().unwrap();
		c.close().await;
		return;
	}

	// Ending the first Task releases its volume once its prune checkpoint is
	// saved; the second Task then fits.
	end_task(&c, &first).await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
	loop {
		let released = sqlx::query_scalar::<_, bool>(
			"SELECT state = 'released' FROM execution_task_layers WHERE task_id = $1",
		)
		.bind(first.task_id)
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap();
		if released {
			eprintln!("first Layer volume released");
			break;
		}
		if tokio::time::Instant::now() >= deadline {
			let rows: Vec<(String,)> = sqlx::query_as(
				"SELECT row_to_json(x)::text FROM (
					SELECT 'layer' AS kind, l.task_generation, l.purpose, l.state AS retry, t.status::text AS task
					FROM execution_task_layers l JOIN tasks t ON t.id = l.task_id WHERE l.task_id = $1
					UNION ALL SELECT 'pod', p.generation, NULL, p.state, NULL FROM execution_task_pods p WHERE p.task_id = $1
					UNION ALL SELECT 'checkpoint', NULL, c.kind, c.state, NULL FROM execution_layer_checkpoints c
						JOIN execution_task_layers l ON l.id = c.layer_id WHERE l.task_id = $1
				) x",
			)
			.bind(first.task_id)
			.fetch_all(c.f.store.pool.fixture_driver())
			.await
			.unwrap();
			panic!("the ended Task's volume was never released: {rows:?}");
		}
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
	let op = shell(&c, second.id, &retry_revision, "printf second").await;
	let fitted = operation_until(&c, second.id, "shell", &op["operation_id"], &["completed"]).await;
	assert_eq!(fitted["output"], "second");
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
