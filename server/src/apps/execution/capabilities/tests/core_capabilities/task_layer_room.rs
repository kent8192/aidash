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
/// After the first Task ends, its final checkpoint must be saved and its
/// PVC deleted before the second Task can run (#1423).
#[rstest::rstest]
#[tokio::test]
async fn a_layer_the_cluster_cannot_hold_waits_or_is_refused_with_the_reason(
	#[future]
	#[from(running_runtime)]
	runtime_fixture: (CoreFixture, aidash_server::domain::Run, CapabilityWorker),
) {
	let (c, first, worker) = Box::pin(runtime_fixture).await;
	room(c, first, worker).await;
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

fn assert_preflight_refusal(submitted: &Value, holder: Uuid) {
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
	assert!(
		reason.contains(&holder.to_string()[..8]) && reason.contains("30.0 GiB"),
		"{reason}"
	);
}

/// TopoLVM publishes available space asynchronously. Wait for its next
/// reading after a PVC change, unless the driver publishes no capacity.
async fn reported_room(c: &CoreFixture, fits: bool) -> bool {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	loop {
		let (status, limits) = request(
			&c.app,
			&c.token,
			"GET",
			&format!("/api/scratch-spaces/limits?node={node}"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{limits}");
		let Some(bytes) = limits["cluster_free_bytes"].as_u64() else {
			return false;
		};
		if (bytes >= LAYER_BYTES) == fits {
			return true;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"stale cluster capacity: {limits}"
		);
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
}

async fn room(c: CoreFixture, first: aidash_server::domain::Run, worker: CapabilityWorker) {
	let stop = worker.stop.clone();
	// The Space's own budget holds both Layers; only the cluster cannot.
	// ADR 0210 makes storage_bytes a ceiling. Disable adaptive starts so
	// both Tasks request the full allocation even on an expandable class.
	space_capacity(&c, 80 << 30).await;
	let admin = common::BrowserMapping::new(&c.f, "acme", "alice").await;
	let (status, configured) = admin
		.send(
			"PUT",
			"/api/tenants/acme/execution-settings",
			json!({"expected_revision":0,"lease_recovery_limit":5,"task_pod":{"storage_bytes":LAYER_BYTES,"adaptive_storage":false}}),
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
	let path = format!("/api/executions/{}/shell", second.id);
	let command =
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"printf second"});
	let started = tokio::time::Instant::now();
	let (status, submitted) = request(&c.app, &c.token, "POST", &path, command.clone()).await;
	let retry_revision = if status == 503 {
		assert_preflight_refusal(&submitted, first.task_id);

		// A pre-placement refusal has no operation to poll. Retry the same
		// call until the one-minute Deployment limit, while the holder lives.
		let mut delay = 1;
		loop {
			tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
			let (status, reply) = request(&c.app, &c.token, "POST", &path, command.clone()).await;
			if status == 503 {
				assert!(
					started.elapsed().as_secs() < 60,
					"wait exceeded one minute: {reply}"
				);
				delay = (delay * 2).min(30);
				assert_eq!(
					reply["error"]["code"], "TASK_POD_CAPACITY_PENDING",
					"{reply}"
				);
			} else {
				assert!(
					started.elapsed().as_secs() >= 60,
					"wait ended too early: {reply}"
				);
				assert_eq!(status, 409, "{reply}");
				assert_eq!(reply["error"]["code"], "TASK_CAPACITY_EXHAUSTED", "{reply}");
				assert_eq!(reply["error"]["retryable"], false, "{reply}");
				eprintln!("capacity wait end after {:?}: {reply}", started.elapsed());
				break;
			}
		}

		// Check the Layer itself. A missing Pod alone cannot prove that
		// preflight kept the Task from creating a Layer.
		super::task_layer_lifecycle_tests::verify_no_layer(&c, second.task_id).await;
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
		assert!(
			reason.contains(&first.task_id.to_string()[..8]) && reason.contains("30.0 GiB"),
			"{reason}"
		);
		eprintln!("capacity wait reason (Pending volume path): {reason}");
		eprintln!("capacity wait end: {exhausted}");
		assert!(
			exhausted.to_string().contains("TASK_CAPACITY_EXHAUSTED"),
			"{exhausted}"
		);
		// An unschedulable placement drains asynchronously (ADR 0217).
		super::task_layer_lifecycle_tests::verify_stowed(&c, second.task_id).await;
		// A Pending volume can race the driver's first capacity update. A
		// fresh Task must then be refused before it creates another Layer.
		if reported_room(&c, false).await {
			let probe = second_run(&c).await;
			let (status, refusal) = request(
				&c.app,
				&c.token,
				"POST",
				&format!("/api/executions/{}/shell", probe.id),
				json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"printf probe"}),
			)
			.await;
			assert_eq!(status, 503, "{refusal}");
			assert_preflight_refusal(&refusal, first.task_id);
			super::task_layer_lifecycle_tests::verify_no_layer(&c, probe.task_id).await;
			end_task(&c, &probe).await;
		}
		exhausted["revision"].clone()
	};

	end_task(&c, &first).await;
	let saved = super::task_layer_lifecycle_tests::verify_volume_release(&c, first.task_id).await;
	let path = format!("work/threads/{}/kept.txt", first.thread_id);
	assert_eq!(
		saved.get(&path).map(Vec::as_slice),
		Some(b"kept".as_slice()),
		"missing {path} in saved copy: {:?}",
		saved.keys()
	);
	reported_room(&c, true).await;
	let op = shell(&c, second.id, &retry_revision, "printf second").await;
	let fitted = operation_until(&c, second.id, "shell", &op["operation_id"], &["completed"]).await;
	assert_eq!(fitted["output"], "second");
	end_task(&c, &second).await;
	super::task_layer_lifecycle_tests::verify_volume_release(&c, second.task_id).await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	c.close().await;
}
