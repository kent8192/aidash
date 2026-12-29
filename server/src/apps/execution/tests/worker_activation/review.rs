use super::upstream_fixtures;
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
use reinhardt::ServerRouter as Router;
use reinhardt::test::fixtures::server::TestServerGuard;
use upstream_fixtures::{reply, upstream};

#[rstest::rstest]
#[tokio::test]
async fn transformed_subject_requires_manual_repair(
	#[future(awt)]
	#[from(test_environment)]
	environment: Arc<TestEnvironment>,
) {
	let node = format!("aidash://transform-{}", Uuid::new_v4());
	let settings = Settings::default();
	let broker = Broker::provision(&environment.nats_url, &node, &settings)
		.await
		.unwrap();
	let stream = broker
		.context
		.get_stream(&broker.stream_name)
		.await
		.unwrap();
	let mut config = stream.cached_info().config.clone();
	config.subject_transform = Some(async_nats::jetstream::stream::SubjectTransform {
		source: broker.subject.clone(),
		destination: "unconsumed.activation".into(),
	});
	broker.context.update_stream(config).await.unwrap();
	let provision = Broker::provision(&environment.nats_url, &node, &settings).await;
	let connect = Broker::connect(&environment.nats_url, &node, &settings, true).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	assert!(matches!(provision, Err(aidash_server::Error::Invalid(_))));
	assert!(matches!(connect, Err(aidash_server::Error::Invalid(_))));
}

#[rstest::rstest]
#[tokio::test]
async fn provisioning_needs_only_node_and_broker_inputs(
	#[future(awt)]
	#[from(test_environment)]
	environment: Arc<TestEnvironment>,
) {
	let node = format!("aidash://provision-{}", Uuid::new_v4());
	let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_aidash"))
		.arg("activation-provision")
		.env_clear()
		.env("AIDASH_DEPLOYMENT_ID", &node)
		.env("AIDASH_ACTIVATION_NATS_URL", &environment.nats_url)
		// Unrelated application settings must not be loaded by provisioning.
		.env("AIDASH_OIDC_ISSUER", "invalid")
		.output()
		.await
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let result: Value = serde_json::from_slice(&output.stdout).unwrap();
	let broker = Broker::connect(&environment.nats_url, &node, &Settings::default(), true)
		.await
		.unwrap();
	assert_eq!(result["stream"], broker.stream_name);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn stream_limit_covers_maximum_envelope_and_publication_headers(
	#[future(awt)]
	#[from(test_environment)]
	environment: Arc<TestEnvironment>,
) {
	let node = format!("aidash://{}{}", Uuid::new_v4().simple(), "x".repeat(68));
	let settings = Settings::default();
	let broker = Broker::provision(&environment.nats_url, &node, &settings)
		.await
		.unwrap();
	let stream = broker
		.context
		.get_stream(&broker.stream_name)
		.await
		.unwrap();
	let mut config = stream.cached_info().config.clone();
	let envelope = aidash_server::activation::Envelope {
		version: 1,
		node_id: node.clone(),
		run_id: Uuid::new_v4(),
		activation_id: Uuid::new_v4(),
		generation: i64::MAX,
	};
	let payload = serde_json::to_vec(&envelope).unwrap();
	let message_id = format!("{}:{}", envelope.activation_id, i64::MAX);
	let maximum = payload.len() + format!("NATS/1.0\r\nNats-Msg-Id: {message_id}\r\n\r\n").len();
	for limit in [1, maximum as i32 - 1] {
		config.max_message_size = limit;
		broker.context.update_stream(config.clone()).await.unwrap();
		assert!(
			Broker::provision(&environment.nats_url, &node, &settings)
				.await
				.is_err()
		);
		assert!(
			Broker::connect(&environment.nats_url, &node, &settings, false)
				.await
				.is_err()
		);
	}
	config.max_message_size = maximum as i32;
	broker.context.update_stream(config).await.unwrap();
	let compatible = Broker::provision(&environment.nats_url, &node, &settings)
		.await
		.unwrap();
	let mut headers = async_nats::HeaderMap::new();
	headers.insert("Nats-Msg-Id", message_id);
	compatible
		.context
		.publish_with_headers(compatible.subject, headers, payload.into())
		.await
		.unwrap()
		.await
		.unwrap();
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn slow_publication_ack_does_not_hold_the_visibility_gate(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[with(runtime.clone())] ack_proxy: AckProxyFuture,
) {
	let _ = tracing_subscriber::fmt()
		.with_test_writer()
		.with_env_filter("aidash=debug")
		.try_init();
	let runtime = runtime.await;
	let (mut f, url, schema) = runtime.parts();
	let environment = runtime.environment();
	let settings = Settings {
		namespace: schema.clone(),
		..Default::default()
	};
	let broker = Broker::provision(
		&environment.nats_url,
		f.config.deployment.as_str(),
		&settings,
	)
	.await
	.unwrap();
	let proxy = ack_proxy.await;
	let release = proxy.signals.release.clone();
	let held = proxy.signals.held.lock().unwrap().take().unwrap();
	f.config.nats_url = proxy.endpoint.clone();

	common::tenant_root_in(f.store.pool.fixture_driver(), "acme").await;
	let mut insert = Query::insert();
	insert.into_table(a("task_executions")).columns([
		a("id"),
		a("task_id"),
		a("thread_id"),
		a("home_node"),
		a("node"),
		a("agent_id"),
		a("agent_version"),
		a("control"),
		a("tenant"),
	]);
	insert.values_panic::<_, reinhardt::query::Value>([
		Uuid::new_v4().into(),
		Uuid::new_v4().into(),
		Uuid::new_v4().into(),
		aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme")
			.to_string()
			.into(),
		aidash_domain::nodes::NodeName::derived("acme")
			.to_string()
			.into(),
		"fixture".into(),
		"1.0.0".into(),
		"PAUSED".into(),
		"acme".into(),
	]);
	sqlx::query(&insert.to_string(PostgresQueryBuilder))
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(
		count(&f, "TRUE").await > 0,
		"a Run insertion must record its scheduling obligation"
	);
	let runtime = aidash_server::activation::Runtime::new(f.clone(), settings, false);
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let slot = f.store.run_drains.service_slot("activation");
	let task = tokio::spawn(aidash_server::database::run_owner(
		aidash_server::database::run_root(async move |outside| {
			aidash_application::task_group::run_under_drain_slot(outside, &slot, move |child| {
				Box::pin(runtime.run(child, stopping))
			})
			.await
			.unwrap_or(Ok(()))
		}),
	));
	let reached = tokio::time::timeout(Duration::from_secs(5), held).await;
	if reached.is_err() {
		let obligations: Vec<Value> = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("to_jsonb(run_activations)"))
				.from(a("run_activations"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
		panic!("publication did not reach the broker: {obligations:?}");
	}
	reached.unwrap().unwrap();
	// A participant could take the gate's exclusive lock now (ADR 0153).
	let mut probe = f.store.control_pool.begin(&TEST_FIXTURE).await.unwrap();
	let lock: Result<bool, _> = aidash_server::database::lock_order::try_advisory_xact(
		&mut *probe,
		aidash_server::database::lock_order::LockResource::AdvisoryVisibility,
		aidash_server::database::lock_order::LockKey::Int(71_153_001),
		vec![reinhardt::query::Expr::value(71_153_001_i64).into()],
	)
	.await;
	probe.rollback().await.unwrap();
	release.notify_one();
	stop.send_replace(true);
	task.await.unwrap().unwrap();
	drop(proxy);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
	assert!(
		matches!(lock, Ok(true)),
		"publication retained the visibility lock: {lock:?}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn header_only_consumer_requires_manual_repair(
	#[future(awt)]
	#[from(test_environment)]
	environment: Arc<TestEnvironment>,
) {
	let node = format!("aidash://headers-{}", Uuid::new_v4());
	let settings = Settings::default();
	let broker = Broker::provision(&environment.nats_url, &node, &settings)
		.await
		.unwrap();
	let stream = broker
		.context
		.get_stream(&broker.stream_name)
		.await
		.unwrap();
	let mut config = broker
		.consumer
		.as_ref()
		.unwrap()
		.cached_info()
		.config
		.clone();
	stream.delete_consumer("workers-v1").await.unwrap();
	config.headers_only = true;
	stream.create_consumer(config).await.unwrap();
	let result = Broker::connect(&environment.nats_url, &node, &settings, true).await;
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	assert!(
		matches!(result, Err(aidash_server::Error::Invalid(_))),
		"header-only deliveries lose activation envelopes"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn completed_dependencies_release_wait_without_expiring_timer(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();
	let app = fixture.application.clone();
	let (_, token, root) = bootstrap(&f, &app, "http://localhost:1").await;
	let parent = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, root).await
	})
	.await
	.unwrap();
	// A dependency on the parent would close a cycle through its child.
	let (status, dependency) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/tasks", parent.thread_id),
		json!({"title":"Prerequisite","description":"Work","parent_id":root}),
	)
	.await;
	assert_eq!(status, 200, "{dependency}");
	let dependency: Uuid = serde_json::from_value(dependency["id"].clone()).unwrap();
	let (status, task) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{}/tasks", parent.thread_id),
		json!({"title":"Dependent","description":"Wait","parent_id":root}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	let task: aidash_server::domain::Task = serde_json::from_value(task).unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{}/claim", task.id),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task.id)
	.expect("claim admitted the dependent Task");
	{
		let query_bind_1 = [dependency];
		sqlx::query(
			&Query::update()
				.table(a("tasks"))
				.value_expr(
					a("dependencies"),
					Expr::cust_with_values(
						"CAST(? AS uuid[])",
						[SqlValue::Array(
							ArrayType::Uuid,
							Some(Box::new(
								query_bind_1.iter().copied().map(SqlValue::from).collect(),
							)),
						)],
					),
				)
				.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();

	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	// A worker step can settle other work before it leases this Run.
	let run_id = run.id;
	let mut waiting = run;
	for _ in 0..20 {
		if !matches!(waiting.state, aidash_domain::RunState::Ready(_)) {
			break;
		}
		assert!(harness.worker_once().await.unwrap(), "{waiting:?}");
		waiting = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run_id).await
		})
		.await
		.unwrap();
	}
	assert!(
		matches!(
			&waiting.state,
			aidash_domain::RunState::Waiting(reason)
				if matches!(reason.as_ref(), aidash_domain::WaitingState::Dependencies { .. })
		),
		"{waiting:?}"
	);
	// Widen the ordinary two-second timer so elapsed test time cannot mask the bug.
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(
				a("pending"),
				common::pending(aidash_server::domain::RunState::Waiting(Box::new(
					aidash_server::domain::WaitingState::Dependencies {
						wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
						resume: Default::default(),
					},
				))),
			)
			.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		f.store
			.lease_run(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none()
	);
	sqlx::query(
		&Query::update()
			.table(a("tasks"))
			.value(a("status"), "COMPLETED")
			.and_where(Expr::col(a("id")).eq(reinhardt::query::Expr::value(dependency)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		count(
			&f,
			&format!("run_id = '{run_id}' AND reason = 'dependency_release'")
		)
		.await > 0
	);
	let leased = f.store.lease_run(Uuid::new_v4(), 30).await.unwrap();
	cleanup(f, &url, &schema).await;
	assert_eq!(
		leased.map(|r| r.id),
		Some(run_id),
		"dependency completion must bypass its fallback timer"
	);
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::Expr;

use reinhardt::query::{ArrayType, Value as SqlValue};

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_claim_disposes_invalid_context_without_poisoning_healthy_work(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,

	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(notification_claim_disposes_invalid_context_without_poisoning_healthy_work_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,

	#[from(prepared_activation)]
	#[with("invalid-state", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, true)]
	server: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 1, true, true)]
	worker: Process,
) {
	let mut server = server;
	let mut worker = worker;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();

	let pause = directory.join("pause-consumers");
	std::fs::write(&pause, "pause").unwrap();
	tokio::time::sleep(Duration::from_millis(300)).await;
	let invalid = admit(&f, &token, task).await;
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("context"), json!([]))
			.and_where(Expr::col(a("id")).eq(Expr::value(invalid)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let healthy = admit(&f, &token, fresh_task(&f, &token).await).await;
	std::fs::remove_file(pause).unwrap();
	complete(&f, healthy).await;
	tokio::time::timeout(Duration::from_secs(10), async {
		while test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, invalid).await)
			.await
			.unwrap()
			.phase != aidash_server::domain::RunPhase::Failed
		{
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	let inspected =
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, invalid).await)
			.await
			.unwrap();
	assert!(inspected.state_error.is_some());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, task)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Failed
	);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	assert_eq!(count(&f, "claim_source = 'recovery'").await, 0);
	assert!(
		count(
			&f,
			&format!("run_id='{healthy}' AND claim_source='notification'")
		)
		.await > 0
	);
	let events =
		test_root(async |outside| f.store.events(outside, &TEST_FIXTURE, 0, None, 500).await)
			.await
			.unwrap();
	assert!(
		events
			.iter()
			.any(|e| e.kind == "execution.invalid_state" && e.data["run_id"] == invalid.to_string())
	);
	worker.stop();
	server.stop();
	drop(provider);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn notification_deferral_waits_for_its_authoritative_unblock(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,

	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(notification_deferral_waits_for_its_authoritative_unblock_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[from(activation_binary)] binary: Arc<ActivationBinary>,
	#[from(prepared_activation)]
	#[with("remote_dependencies", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, true)]
	server: Process,
) {
	let mut server = server;

	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let directory = prepared.directory.path.clone();
	let token = prepared.token.clone();
	let task = prepared.task;
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();

	let run = admit(&f, &token, task).await;
	let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("home_node"), "aidash://remote-home")
			.value(a("phase"), "WAITING")
			.value(
				a("pending"),
				common::pending(aidash_server::domain::RunState::Waiting(Box::new(
					aidash_server::domain::WaitingState::Dependencies {
						wake_at: deadline,
						resume: Default::default(),
					},
				))),
			)
			.and_where(Expr::col(a("id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let mut worker = /* Act: launch/relaunch tests worker lifecycle and negative controls. */ Process::start(&f, &url, &schema, "worker", &directory, (1, true), binary.clone());
	worker.ready().await;
	let predicate = format!("run_id='{run}' AND state='deferred' AND due_at > CURRENT_TIMESTAMP");
	tokio::time::timeout(Duration::from_secs(10), async {
		while count(&f, &predicate).await == 0 {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("notification must defer to a deadline or release event");
	// A worker that starts after the publication lease expires sees each obligation once
	// per publication. Measure only after every obligation of the Run has been judged.
	tokio::time::timeout(Duration::from_secs(10), async {
		while count(&f, &format!("run_id='{run}' AND state='pending'")).await > 0 {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("every obligation of the blocked Run must be deferred or settled");
	// Republishing any obligation advances its epoch, so the sum covers every row.
	let epoch_query = Query::select()
		.expr(Expr::cust("SUM(publication_epoch)::BIGINT"))
		.from(a("run_activations"))
		.and_where(Expr::col(a("run_id")).eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder);
	let epoch: i64 = sqlx::query_scalar(&epoch_query)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	tokio::time::sleep(Duration::from_secs(1)).await;
	assert_eq!(
		sqlx::query_scalar::<_, i64>(&epoch_query)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap(),
		epoch,
		"blocked work must not be republished immediately: {}",
		activations(&f, run).await
	);
	assert_eq!(calls.load(Ordering::SeqCst), 0);
	assert!(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap()
			.lease_owner
			.is_none()
	);
	let due: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
		&Query::select()
			.column(a("due_at"))
			.from(a("run_activations"))
			.and_where(Expr::col(a("run_id")).eq(Expr::value(run)))
			.and_where(Expr::col(a("state")).eq(Expr::value("deferred")))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(due.timestamp_micros(), deadline.timestamp_micros());
	worker.stop();
	server.stop();
	drop(provider);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_saved_declaration_ends_the_task_as_failed_after_cancel(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFixture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(failure_delivery_resumes_after_authority_is_restored_without_replaying_effects_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	effects: TestServerGuard,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();

	let endpoint = effects.url.clone();
	let app = fixture.application.clone();
	let (_, token, task) = bootstrap(&f, &app, &endpoint).await;
	let (status, claimed) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == task)
	.unwrap()
	.id;
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::FailureDelivery {
			target: aidash_domain::FailureTarget::Failed,
			wake_at: chrono::Utc::now() - chrono::Duration::seconds(1),
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	let reason = "page is unreadable";
	sqlx::query(&Query::update()
		.table(a("task_executions"))
		.value(a("control"), "CANCELLED")
		.value_expr(
			a("control_source"),
			Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
		)
		.value_expr(
			a("control_revision"),
			Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
		)
		.value(a("phase"), "WAITING")
		.value(a("pending"), pending)
		.value(a("causes"), json!({"terminal_cause":{"kind":"could_not","detail":reason},"current_wait":{"kind":"delivery","detail":"delivering"}}))
		.and_where(Expr::col(a("id")).eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder))
		.execute(f.store.pool.fixture_driver()).await.unwrap();
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	harness.worker_once().await.unwrap();
	let ended = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap();
	assert_eq!(ended.status, aidash_domain::TaskStatus::Failed);
	assert_eq!(
		ended.outcome,
		Some(aidash_domain::goal::TaskOutcome::CouldNot)
	);
	assert_eq!(ended.outcome_reason.as_deref(), Some(reason));
	assert_eq!(calls.load(Ordering::SeqCst), 0);
	drop(effects);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn failure_delivery_resumes_after_authority_is_restored_without_replaying_effects(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFixture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(failure_delivery_resumes_after_authority_is_restored_without_replaying_effects_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	effects: TestServerGuard,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();

	let endpoint = effects.url.clone();
	let app = fixture.application.clone();
	let (_, token, task) = bootstrap(&f, &app, &endpoint).await;
	let (status, claimed) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == task)
	.unwrap()
	.id;
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("context"), json!([]))
			.and_where(Expr::col(a("id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		f.store
			.lease_run(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap()
			.state
			.as_ref()
			.unwrap()
			.failure_delivery()
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&aidash_domain::nodes::NodeName::derived("acme"),
			&aidash_server::registry::EntityRef {
				id: "research".into(),
				version: "1.0.0".into(),
			},
			1,
			false,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	harness.worker_once().await.unwrap();
	assert_eq!(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap()
			.control,
		aidash_server::domain::RunControl::Paused
	);
	assert!(
		!aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, task)
			.await)
		.await
		.unwrap()
		.status
		.is_terminal()
	);
	// Its context is damaged, so only its Agent is checked, and that is withdrawn: resume says
	// so and does not wake it (#769).
	let (status, refused) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/executions/{run}/control"),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 409, "{refused}");
	assert_eq!(
		refused["run_reads"]["kind"], "definition_not_approved",
		"{refused}"
	);
	assert_eq!(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap()
			.control,
		aidash_server::domain::RunControl::Paused
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&aidash_domain::nodes::NodeName::derived("acme"),
			&aidash_server::registry::EntityRef {
				id: "research".into(),
				version: "1.0.0".into(),
			},
			2,
			true,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
	let (status, resumed) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/executions/{run}/control"),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");
	let inspected = serde_json::to_value(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap(),
	)
	.unwrap();
	assert_eq!(inspected["state"]["data"]["reason"], "failure_delivery");
	assert!(inspected["context"].is_null());
	assert!(inspected["state_error"].is_string());
	harness.worker_once().await.unwrap();
	assert_eq!(
		test_root(async |outside| f.store.inspect_run(outside, &TEST_FIXTURE, run).await)
			.await
			.unwrap()
			.phase,
		aidash_server::domain::RunPhase::Failed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, task)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Failed
	);
	assert_eq!(calls.load(Ordering::SeqCst), 0);
	let invocations: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("invocations"))
			.and_where(Expr::col(a("run_id")).eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(invocations, 0);
	drop(effects);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn stopped_saved_failure_refusal_backs_off_without_starving_ordinary_work_and_retries_when_due(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFixture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(notification_claim_disposes_invalid_context_without_poisoning_healthy_work_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	effects: TestServerGuard,
) {
	let runtime = runtime.await;
	let (f, url, schema) = runtime.parts();

	let endpoint = effects.url.clone();
	let app = fixture.application.clone();
	let (_, token, failed_task) = bootstrap(&f, &app, &endpoint).await;

	// Register and approve a separate ordinary Agent so revoking `research`
	// refuses Home authority only for the stopped failure-delivery Run.
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let ordinary_entry = json!({
		"id": "ordinary",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "ordinary"},
		"description": {"en": "ordinary fixture"},
		"capabilities": [],
		"languages": ["en"],
		"schema": {"type": "object"},
		"config": {
			"model": {"id": "model", "version": "1.0.0"},
			"instructions": "Complete ordinary work",
			"bindings": [],
			"remove_default": ["file_search", "file_read"]
		}
	});
	let ordinary = crate::common::register_entry(
		&f.registry,
		&tenant,
		serde_json::from_value(ordinary_entry).unwrap(),
	)
	.await;
	common::approve_agent(&f, "acme", &ordinary).await;
	let set_catalog_approval = async |agent_id: &str, rev: i64, approved: bool| {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: f.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"acme",
				&node,
				&aidash_server::registry::EntityRef {
					id: agent_id.into(),
					version: "1.0.0".into(),
				},
				rev,
				approved,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.unwrap();
	};
	// 1. Seed a stopped Run with a saved Failed target (and future initial wake_at).
	let (status, claimed) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{failed_task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let failed_run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == failed_task)
	.unwrap()
	.id;
	let reason = "saved failure awaiting Home";
	let initial_pending = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::FailureDelivery {
			target: aidash_domain::FailureTarget::Failed,
			wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("control"), "CANCELLED")
			.value_expr(
				a("control_source"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
			)
			.value_expr(
				a("control_revision"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
			)
			.value(a("phase"), "WAITING")
			.value(a("pending"), initial_pending)
			.value(
				a("causes"),
				json!({
					"terminal_cause": {"kind": "could_not", "detail": reason},
					"current_wait": {"kind": "delivery", "detail": "delivering"}
				}),
			)
			.and_where(Expr::col(a("id")).eq(Expr::value(failed_run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();

	// Refuse Home authority for `research@1.0.0`.
	set_catalog_approval("research", 1, false).await;

	// Create and claim an ordinary Ready Task on `ordinary@1.0.0`.
	let (status, opened) = common::request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({
			"title": "Ordinary work",
			"request": "Finish normally",
			"target_kind": "node",
			"target": {"id": node, "version": "1"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let ordinary_task: Uuid = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
	let (status, ordinary_claim) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{ordinary_task}/claim"),
		json!({"revision": opened["task"]["revision"], "agent": {"id": "ordinary", "version": "1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{ordinary_claim}");

	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};

	// 2. First worker pass attempts the stopped saved-failure delivery, hits authority refusal,
	//    persists Failed target + delivery error + future wake_at, and releases its lease.
	let before_first = chrono::Utc::now();
	assert!(harness.worker_once().await.unwrap());
	let after_refusal = aidash_server::database::test_root(async |outside| {
		f.store
			.inspect_run(outside, &TEST_FIXTURE, failed_run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		after_refusal.phase,
		aidash_server::domain::RunPhase::Waiting
	);
	assert_eq!(
		after_refusal.control,
		aidash_server::domain::RunControl::Cancelled
	);
	assert_eq!(after_refusal.lease_owner, None);
	let (wake_kind, next_wake_at): (String, Option<chrono::DateTime<chrono::Utc>>) =
		sqlx::query_as(
			&Query::select()
				.column(a("wake_kind"))
				.column(a("next_wake_at"))
				.from(a("task_executions"))
				.and_where(Expr::col(a("id")).eq(Expr::value(failed_run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let Some(aidash_domain::RunState::Waiting(wait)) = after_refusal.state.as_ref() else {
		panic!("expected Waiting FailureDelivery state after refusal");
	};
	let aidash_domain::WaitingState::FailureDelivery {
		target,
		wake_at,
		last_delivery_error,
	} = wait.as_ref()
	else {
		panic!("expected FailureDelivery wait after refusal");
	};
	assert_eq!(*target, aidash_domain::FailureTarget::Failed);
	assert!(last_delivery_error.is_some());
	assert!(*wake_at > before_first);
	assert_eq!(wake_kind, "timed");
	assert!(
		(next_wake_at.expect("persisted next_wake_at") - *wake_at)
			.num_milliseconds()
			.abs() < 5
	);
	assert!(
		!aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, failed_task)
			.await)
		.await
		.unwrap()
		.status
		.is_terminal()
	);
	let refusal_revision = after_refusal.revision;
	// The backoff is two seconds, which a slow host spends on the ordinary work
	// below. Move the wake away, so that only a worker that ignores it retries.
	let backed_off = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::FailureDelivery {
			target: aidash_domain::FailureTarget::Failed,
			wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
			last_delivery_error: last_delivery_error.clone(),
		})),
		&Default::default(),
	)
	.unwrap();
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("pending"), backed_off)
			.and_where(Expr::col(a("id")).eq(Expr::value(failed_run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();

	// 3. Immediately driving the worker again must NOT re-claim the backed-off stopped Run;
	//    it claims and executes the ordinary Ready Run instead.
	for _ in 0..4 {
		harness.worker_once().await.unwrap();
		if aidash_server::database::test_root(async |outside| {
			f.store.task(outside, &TEST_FIXTURE, ordinary_task).await
		})
		.await
		.unwrap()
		.status == aidash_domain::TaskStatus::Completed
		{
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, ordinary_task)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Completed
	);
	assert!(calls.load(Ordering::SeqCst) >= 1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.inspect_run(outside, &TEST_FIXTURE, failed_run)
			.await)
		.await
		.unwrap()
		.revision,
		refusal_revision,
		"backed-off stopped delivery must not spin while ordinary work runs"
	);

	// 4. Restore Home authority and advance wake_at to due: retry finishes as Failed.
	set_catalog_approval("research", 2, true).await;
	let due_pending = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::FailureDelivery {
			target: aidash_domain::FailureTarget::Failed,
			wake_at: chrono::Utc::now() - chrono::Duration::seconds(1),
			last_delivery_error: last_delivery_error.clone(),
		})),
		&Default::default(),
	)
	.unwrap();
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("pending"), due_pending)
			.and_where(Expr::col(a("id")).eq(Expr::value(failed_run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(harness.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.inspect_run(outside, &TEST_FIXTURE, failed_run)
			.await)
		.await
		.unwrap()
		.phase,
		aidash_server::domain::RunPhase::Failed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, failed_task)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Failed
	);

	// 5. Actual Cancelled target on a stopped Run still cancels immediately when authority is refused.
	let (status, opened_cancel) = common::request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({
			"title": "Cancel target",
			"request": "Cancel me",
			"target_kind": "node",
			"target": {"id": node, "version": "1"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened_cancel}");
	let cancel_task: Uuid = serde_json::from_value(opened_cancel["task"]["id"].clone()).unwrap();
	let (status, cancel_claim) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{cancel_task}/claim"),
		json!({"revision": opened_cancel["task"]["revision"], "agent": {"id": "research", "version": "1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{cancel_claim}");
	let cancel_run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == cancel_task)
	.unwrap()
	.id;
	let cancel_pending = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::FailureDelivery {
			target: aidash_domain::FailureTarget::Cancelled,
			wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(a("control"), "CANCELLED")
			.value_expr(
				a("control_source"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
			)
			.value_expr(
				a("control_revision"),
				Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
			)
			.value(a("phase"), "WAITING")
			.value(a("pending"), cancel_pending)
			.and_where(Expr::col(a("id")).eq(Expr::value(cancel_run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	set_catalog_approval("research", 3, false).await;
	assert!(harness.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.inspect_run(outside, &TEST_FIXTURE, cancel_run)
			.await)
		.await
		.unwrap()
		.phase,
		aidash_server::domain::RunPhase::Cancelled
	);

	drop(effects);
	cleanup(f, &url, &schema).await;
}

#[rstest::fixture]
fn notification_claim_disposes_invalid_context_without_poisoning_healthy_work_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {let calls=calls.clone();async move {
		calls.fetch_add(1,Ordering::SeqCst);reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
	}})).into_server_router())
}
#[rstest::fixture]
fn notification_deferral_waits_for_its_authoritative_unblock_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {
			let calls = calls.clone(); async move {
				calls.fetch_add(1, Ordering::SeqCst);
				reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Done"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
			}
		})).into_server_router())
}
#[rstest::fixture]
fn failure_delivery_resumes_after_authority_is_restored_without_replaying_effects_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
) -> Arc<Router> {
	let reply = Arc::new(upstream_fixtures::any_handler(
		move |_request: reinhardt::Request| {
			let calls = calls.clone();
			async move {
				calls.fetch_add(1, Ordering::SeqCst);
				reinhardt::Response::new(http::StatusCode::INTERNAL_SERVER_ERROR)
					.with_body("unexpected provider/tool replay")
					.with_header("Content-Type", "text/plain; charset=utf-8")
			}
		},
	));
	Arc::new(
		Router::new()
			.handler_arc("/", reply.clone())
			.handler_arc("/{*rest}", reply),
	)
}

type AckProxyFuture =
	futures_util::future::Shared<futures_util::future::BoxFuture<'static, Arc<AckProxy>>>;
struct AckSignals {
	blocked: tokio::sync::watch::Sender<bool>,
	ack_held: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
	held: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
	release: Arc<tokio::sync::Notify>,
}
#[rstest::fixture]
fn ack_signals() -> Arc<AckSignals> {
	let (ack_held, held) = tokio::sync::oneshot::channel();
	Arc::new(AckSignals {
		blocked: tokio::sync::watch::channel(false).0,
		ack_held: std::sync::Mutex::new(Some(ack_held)),
		held: std::sync::Mutex::new(Some(held)),
		release: Arc::new(tokio::sync::Notify::new()),
	})
}
struct AckProxy {
	_environment: Arc<TestEnvironment>,
	endpoint: String,
	signals: Arc<AckSignals>,
	task: tokio::task::JoinHandle<()>,
}
impl Drop for AckProxy {
	fn drop(&mut self) {
		self.task.abort();
	}
}
// NATS sends INFO before upgrading the connection. Terminate both mTLS
// legs with the fixture identities so the proxy can recognize the exact
// activation subject before holding the broker's reply.
async fn proxy_nats_tls(
	mut client: tokio::net::TcpStream,
	mut server: tokio::net::TcpStream,
	address: &reqwest::Url,
) -> (
	tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
	tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
) {
	use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
	use tokio_rustls::{
		TlsAcceptor, TlsConnector,
		rustls::{
			ClientConfig, RootCertStore, ServerConfig,
			pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
			server::WebPkiClientVerifier,
		},
	};
	let dir = address
		.query_pairs()
		.find(|(k, _)| k == "workload_dir")
		.unwrap()
		.1;
	let workload = std::path::Path::new(dir.as_ref());
	let broker = workload.parent().unwrap().join("nats");
	let chain = |dir: &std::path::Path| {
		CertificateDer::pem_file_iter(dir.join("tls.crt"))
			.unwrap()
			.collect::<std::result::Result<Vec<_>, _>>()
			.unwrap()
	};
	let key = |dir: &std::path::Path| PrivateKeyDer::from_pem_file(dir.join("tls.key")).unwrap();
	let mut roots = RootCertStore::empty();
	roots
		.add(CertificateDer::from_pem_file(workload.join("ca.pem")).unwrap())
		.unwrap();
	let verifier = WebPkiClientVerifier::builder(Arc::new(roots.clone()))
		.build()
		.unwrap();
	let inbound = ServerConfig::builder()
		.with_client_cert_verifier(verifier)
		.with_single_cert(chain(&broker), key(&broker))
		.unwrap();
	let outbound = ClientConfig::builder()
		.with_root_certificates(roots)
		.with_client_auth_cert(chain(workload), key(workload))
		.unwrap();
	let acceptor = TlsAcceptor::from(Arc::new(inbound));
	let connector = TlsConnector::from(Arc::new(outbound));
	let name = ServerName::try_from(address.host_str().unwrap().to_owned()).unwrap();
	let mut info = Vec::new();
	BufReader::new(&mut server)
		.read_until(b'\n', &mut info)
		.await
		.unwrap();
	assert!(info.starts_with(b"INFO "));
	client.write_all(&info).await.unwrap();
	tokio::try_join!(acceptor.accept(client), connector.connect(name, server)).unwrap()
}

#[rstest::fixture]
fn ack_proxy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[from(nats_proxy_listener)] listener: NatsListenerFuture,
	ack_signals: Arc<AckSignals>,
) -> AckProxyFuture {
	use futures_util::FutureExt;
	async move {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		let runtime = runtime.await;
		let environment = runtime.environment();
		let settings = Settings {
			namespace: runtime.schema.clone(),
			..Default::default()
		};
		let (_, subject) = Broker::names(runtime.federation.config.deployment.as_str(), &settings);
		let marker = format!("HPUB {subject} ").into_bytes();
		let address = reqwest::Url::parse(&environment.nats_url).unwrap();
		let upstream = format!(
			"{}:{}",
			address.host_str().unwrap(),
			address.port().unwrap()
		);
		let listener = listener.await;
		let mut endpoint = address.clone();
		endpoint
			.set_port(Some(listener.local_addr().unwrap().port()))
			.unwrap();
		let endpoint = endpoint.to_string();
		let blocked = ack_signals.blocked.clone();
		let ack_held = ack_signals.ack_held.lock().unwrap().take().unwrap();
		let resume = ack_signals.release.clone();
		let proxy = tokio::spawn(async move {
			let (client, _) = listener.accept().await.unwrap();
			let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
			let (client, server) = proxy_nats_tls(client, server, &address).await;
			let (mut client_read, mut client_write) = tokio::io::split(client);
			let (mut server_read, mut server_write) = tokio::io::split(server);
			let blocked_read = blocked.subscribe();
			let upstream = async move {
				let mut carry = Vec::new();
				let mut buffer = [0; 8192];
				loop {
					let count = client_read.read(&mut buffer).await?;
					if count == 0 {
						return std::io::Result::Ok(());
					}
					carry.extend_from_slice(&buffer[..count]);
					if carry.windows(marker.len()).any(|part| part == marker) {
						blocked.send_replace(true);
					}
					if carry.len() > marker.len() {
						carry.drain(..carry.len() - marker.len());
					}
					server_write.write_all(&buffer[..count]).await?;
				}
			};
			let downstream = async move {
				let mut signal = Some(ack_held);
				let mut buffer = [0; 8192];
				loop {
					let count = server_read.read(&mut buffer).await?;
					if count == 0 {
						return std::io::Result::Ok(());
					}
					if *blocked_read.borrow()
						&& let Some(signal) = signal.take()
					{
						let _ = signal.send(());
						resume.notified().await;
					}
					client_write.write_all(&buffer[..count]).await?;
				}
			};
			let _ = tokio::try_join!(upstream, downstream);
		});
		Arc::new(AckProxy {
			_environment: environment,
			endpoint,
			signals: ack_signals,
			task: proxy,
		})
	}
	.boxed()
	.shared()
}
