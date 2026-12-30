//! The provider's complete allocation interval reaches the existing Pod-time
//! sink after Run completion and Live preview stop (ADR 0085).
use super::*;
use aidash_application::usage::{PodTime, StorageSample, UsageEvents};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

#[derive(Default)]
struct Usage(Mutex<Vec<PodTime>>);

#[async_trait::async_trait]
impl UsageEvents for Usage {
	async fn pod_time(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		event: PodTime,
	) -> aidash_application::Result<()> {
		self.0.lock().unwrap().push(event);
		Ok(())
	}

	async fn storage_sampled(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: Vec<StorageSample>,
	) -> aidash_application::Result<()> {
		Ok(())
	}
}

#[rstest::rstest]
#[tokio::test]
async fn pod_time_includes_serving_a_preview_after_the_run_completes(
	#[future] preview_fixture: CoreFixture,
) {
	if std::env::var_os("AIDASH_SCRATCH_PATCH_TEST_CHILD").is_none() {
		super::scratch_patch::with_runner_profile().await;
		return;
	}
	let c = preview_fixture.await;
	let run = admit(&c).await;
	let pod = pod_web_server().await;
	let port = port_of(&pod);
	let runner = preview_runner(format!("127.0.0.1:{port}")).await;
	let (mut store, _runner_tls) = runner_store(&c, &runner).await;
	let mut federation = offer_previews(&c);
	federation.store = store.clone();
	c.app.context.set_singleton(federation);
	let gateway = PreviewGateway::start(&c, None).await;
	let database_now = async || {
		sqlx::query_scalar::<_, chrono::DateTime<Utc>>("SELECT clock_timestamp()")
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let started_at = database_now().await;
	let started = start_live(&c, &store, &run, port).await.unwrap();
	let preview: Uuid = serde_json::from_value(started["status"]["id"].clone()).unwrap();
	let (host, cookie) = open_live(&c, &gateway, preview).await;

	let worker = Uuid::new_v4();
	let mut leased = store.lease_run(worker, 60).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.state =
		aidash_server::domain::RunState::Completed(aidash_server::domain::TerminalState {});
	let completed = store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::Completed,
		)
		.await
		.unwrap();
	assert!(matches!(
		completed.state,
		aidash_server::domain::RunState::Completed(_)
	));
	assert_eq!(gateway.get(&host, "/", Some(&cookie)).await.status(), 200);
	assert_eq!(stops_of(&runner, preview), 0);
	let (status, stopped) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/live-preview/stop", run.id),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{stopped}");
	assert_eq!(stopped["live_preview"]["state"], "stopped");
	assert_eq!(stops_of(&runner, preview), 1);
	let ended_at = database_now().await;
	assert!(started_at < completed.updated_at && completed.updated_at < ended_at);
	let start: Value = runner
		.calls_to("/v3/tasks/:task/previews/start")
		.first()
		.unwrap()
		.body_json()
		.unwrap();

	// Supply the provider's final receipt for this allocation. The backend
	// must deliver its full interval to the ordinary meter before acknowledging it.
	let allocation = Uuid::new_v4();
	let instance = Uuid::new_v4();
	let mut receipt = json!({
		"protocol":"aidash-allocation/1","allocation_id":allocation,"runner_instance":instance,
		"tenant":"acme","area_id":start["scratch_space_id"],"epoch":1,"operation_id":preview,
		"started_at":started_at,"ended_at":ended_at,
		"evidence":{"pod_uid":allocation,"start_time":started_at,
			"containers":[{"name":"execution","finished_at":ended_at}]}
	});
	receipt.sort_all_objects();
	let digest = format!(
		"{:x}",
		Sha256::digest(serde_json::to_vec(&receipt).unwrap())
	);
	receipt["digest"] = json!(digest);
	let acknowledged = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let flag = acknowledged.clone();
	runner
		.handle(rest::get("/v1/health").respond(MockResponse::json(json!({"instance":instance}))));
	runner.handle(
		rest::get("/v1/allocations/receipts").respond_with(move |_| {
			let receipts = if flag.load(std::sync::atomic::Ordering::SeqCst) {
				vec![]
			} else {
				vec![&receipt]
			};
			MockResponse::json(
				json!({"instance":instance,"receipts":receipts,"next_after":"","pending_evidence":0}),
			)
		}),
	);
	let ack = format!("/v1/allocations/{allocation}/ack");
	let flag = acknowledged.clone();
	let reply =
		json!({"allocation_id":allocation,"instance":instance,"digest":digest,"acknowledged":true});
	runner.handle(rest::post(ack.as_str()).respond_with(move |_| {
		flag.store(true, std::sync::atomic::Ordering::SeqCst);
		MockResponse::json(reply.clone())
	}));
	let usage = Arc::new(Usage::default());
	store.usage = usage.clone();
	let control = worker_control();
	let processing = tokio::spawn(aidash_server::capabilities::operations::run(
		store,
		control.receiver,
	));
	tokio::time::timeout(std::time::Duration::from_secs(30), async {
		while !acknowledged.load(std::sync::atomic::Ordering::SeqCst) {
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the meter delivered and acknowledged the allocation");
	control.stop.send_replace(true);
	processing.await.unwrap().unwrap();
	assert_eq!(
		*usage.0.lock().unwrap(),
		vec![PodTime {
			allocation,
			receipt_digest: digest,
			tenant: "acme".into(),
			started_at,
			ended_at
		}]
	);
	gateway.stop().await;
	c.close().await;
}
