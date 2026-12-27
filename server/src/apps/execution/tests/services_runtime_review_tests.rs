use crate::Error;
use crate::apps::execution::test_database::{DatabaseFixture, database};

#[rstest::rstest]
#[tokio::test]
async fn cancellation_only_poll_skips_the_input_lookup(#[future] database: DatabaseFixture) {
	use crate::apps::workspaces::repositories::topology::test_fixtures::FixtureEnv;
	use crate::egress_tests::statements::recorded;

	let database = database.await;
	let env = FixtureEnv::new(&database, "acme").await;
	let mut tx = env.begin().await;
	let (_, run) = env.seed_conducted_card(&mut tx, "Polling").await;
	tx.commit().await.unwrap();

	let poll = |seq| super::inference_interruption(&env.store, &env.tenancy, run.id, seq);
	for (seq, input_reads) in [(i64::MAX, 0), (i64::MAX - 1, 1)] {
		let (result, sql) = recorded(poll(seq)).await;
		assert_eq!(result.unwrap(), None);
		let reads = |table: &str| sql.iter().filter(|s| s.contains(table)).count();
		assert_eq!(reads("task_executions"), 1);
		assert_eq!(reads("run_inputs"), input_reads);
	}

	env.store
		.control(
			&env.tenancy,
			run.id,
			aidash_domain::RunControlAction::Cancel,
		)
		.await
		.unwrap();
	assert_eq!(
		poll(i64::MAX).await.unwrap(),
		Some(super::InferenceInterruption::Cancelled)
	);
}

#[rstest::rstest]

fn transient_provider_statuses_keep_the_worker_retry_path() {
	for status in [408, 429, 500, 503] {
		assert!(super::retryable_inference_error(&Error::ProviderRejected {
			status,
			reason: "upstream rejected the request".into(),
		}));
	}
	for status in [400, 401, 403, 413] {
		assert!(!super::retryable_inference_error(
			&Error::ProviderRejected {
				status,
				reason: "upstream rejected the request".into(),
			}
		));
	}
	assert!(!super::retryable_inference_error(&Error::Invalid(
		"Credential Broker rejected Capability Token (capability_expired)".into(),
	)));
}

#[rstest::rstest]
#[tokio::test(start_paused = true)]

async fn inference_interruption_poll_errors_do_not_signal_interruption(
	// Arrange: every control and input observation fails.
	#[future(awt)] interruption_store: crate::store::Store,
) {
	// Act
	let interruption = super::wait_for_inference_interruption(
		&interruption_store,
		&aidash_application::tenancy::TEST_FIXTURE,
		uuid::Uuid::new_v4(),
		0,
	);
	tokio::pin!(interruption);
	// Assert
	for _ in 0..3 {
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(250), &mut interruption)
				.await
				.is_err(),
			"a failed control or input read must not interrupt the in-flight inference"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_store_hands_the_deployment_capacity_to_its_object_runtime(
	#[future(awt)] interruption_store: crate::store::Store,
) {
	// Without `[deployment]` the object store volume is not measured; startup
	// passes the Deployment's values to both (#1168 decision 3).
	assert_eq!(interruption_store.capabilities.2, None);
	let capacity = aidash_domain::capacity::DeploymentCapacity {
		search_seconds: 7,
		object_storage_full_percent: 80,
		scratch_capacity_bytes: Some(1 << 40),
		..Default::default()
	};
	let store = interruption_store.with_capacity(capacity);
	assert_eq!(store.capacity, capacity);
	assert_eq!(store.capabilities.2, Some(capacity));
}

#[rstest::fixture]
async fn interruption_store(
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) -> crate::store::Store {
	// An intentionally closed pool preserves the control and input read failures under test.
	// A live test_database fixture would change that failure contract.
	let pool = sqlx::postgres::PgPoolOptions::new()
		.connect_lazy("postgres://localhost/unused")
		.unwrap();
	pool.close().await;
	let tool_clients = aidash_integrations::tools::ToolClients::new().unwrap();
	let keyless = aidash_application::provider_access::KeylessAccess::default();
	crate::store::Store {
		cells: Default::default(),
		image_hold_recovery: Default::default(),
		journal_outer_edges: Default::default(),
		capabilities: crate::capabilities::Runtime::new(Default::default()).unwrap(),
		pool: pool.clone().into(),
		restoration_pool: pool.clone().into(),
		scratch_upload_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
		control_pool: pool.into(),
		process_recovery_pool: None,
		deployment: aidash_domain::nodes::DeploymentId::parse("aidash://interruption-poll-test")
			.unwrap(),
		offering: Default::default(),
		standalone_gateway: false,
		semantic_client: http_client.clone(),
		provider_clients: crate::semantic::backend::clients().unwrap(),
		tool_clients: tool_clients.clone(),
		plugin_sessions: crate::store::plugin_sessions(&keyless, &tool_clients),
		stdio_sessions: Default::default(),
		browser_sessions: Default::default(),
		run_credentials: Default::default(),
		keyless,
		egress: Default::default(),
		egress_prices: Default::default(),
		data_protection_floor: aidash_domain::data_protection::Floor::default(),
		test_limit_ceilings: Default::default(),
		duty_poll: std::time::Duration::from_secs(15),
		schedule_tier: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
		preview_limits: Default::default(),
		capacity: Default::default(),
		preview_domain: None,
		preview_pod_port: None,
		recovery_cursors: Default::default(),
		run_drains: Default::default(),
		tenancies: Default::default(),
		tool_slots: aidash_application::ports::execution::ToolSlots::new(1),
		step_admission: std::sync::Arc::new(crate::database::admission::StepAdmission::new(8, 1)),
		cache_salt: None,
		usage: std::sync::Arc::new(aidash_application::usage::NoUsage),
		admission: std::sync::Arc::new(aidash_application::usage::AlwaysAdmit),
		provider_credentials: None,
		tenant_secrets: None,
		duty_webhook_secrets: None,
		managed_webhook_secrets: None,
		oauth_connections: None,
		site_signins: None,
		plan_connections: None,
		provider_key_material_reader: None,
		capability_issuer: None,
		http_services: Default::default(),
		in_process: Default::default(),
		grant_peer_cache: Default::default(),
		silent_nodes: Default::default(),
		role_prompts: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		conductor_requests: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		image_hold_recovery: Default::default(),
		journal_outer_edges: Default::default(),
		journal_cache: Default::default(),
	}
}
