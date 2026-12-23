//! Empty native-memory recall in a conversation with a coordinator dependency.
use super::*;
use aidash_server::{authorization::Authorization, config::Config, federation::Federation};
use std::sync::atomic::Ordering;

#[derive(Default)]
struct ModelState {
	stage: AtomicUsize,
	child: Mutex<Option<Uuid>>,
	member_calls: AtomicUsize,
	member_requests: Mutex<Vec<serde_json::Value>>,
	/// Holds the member's recall embedding, whose input is its query
	/// "evidence", until the test releases it: (entered, release).
	recall_hold: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

#[fixture]
fn authority_state() -> Arc<ModelState> {
	Arc::new(ModelState::default())
}

#[fixture]
fn authority_router(#[from(authority_state)] state: Arc<ModelState>) -> Arc<Router> {
	let embeddings = state.clone();
	Arc::new(reinhardt::test::stub::StubRouter::new()
        .route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {
            let body = request.json::<serde_json::Value>().unwrap();
            let state = state.clone();
            async move {
                if state.stage.load(Ordering::SeqCst) >= 2 {
                    state.member_requests.lock().unwrap().push(body);
                }
                let calls = match state.stage.load(Ordering::SeqCst) {
                    0 => vec![("create", "task_create", json!({"title":"Research","description":"Find the answer","requirements":{}}))],
                    1 => vec![("delegate", "task_delegate", json!({"task_id":state.child.lock().unwrap().unwrap(),"node_id":aidash_domain::nodes::NodeAddress::derived("aidash://native-memory", "acme").to_string(),"agent":{"id":"a","version":"1.0.0"}}))],
                    _ if state.member_calls.fetch_add(1, Ordering::SeqCst) == 0 => vec![
                        ("recall", "memory_recall", json!({"text":"evidence","time":null,"kinds":[],"max_tokens":8192})),
                        ("observe", "thread_observe", json!({})),
                    ],
                    _ => vec![],
                };
                let message = if calls.is_empty() { json!({"role":"assistant","content":"Complete"}) } else {
                    json!({"role":"assistant","content":null,"tool_calls":calls.into_iter().map(|(id,name,args)| json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})).collect::<Vec<_>>()})
                };
                let finish = if message.get("tool_calls").is_some() { "tool_calls" } else { "stop" };
                reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
            }
        }))
        .route("/v1/embeddings", http::Method::POST, reply(move |request: reinhardt::Request| {
            let text = request.json::<serde_json::Value>().unwrap()["input"].to_string();
            let held = if text.contains("evidence") {
                embeddings.recall_hold.lock().unwrap().take()
            } else {
                None
            };
            async move {
                if let Some((entered, release)) = held {
                    entered.notify_one();
                    release.notified().await;
                }
                reinhardt::Response::ok().with_json(&json!({"model":"fixture","data":[{"index":0,"embedding":[1.,0.1,0.]}],"usage":{"prompt_tokens":1}})).unwrap()
            }
        })).into_server_router())
}

/// The cases that hold the recall's query embedding (#1823, ADR 0224) put a
/// fact in the Thread's published bank first, so the member's recall must
/// embed its query. While the provider answers, the Run and Thread rows the
/// 12-17 OCR run saw refused (#1845) are free, and a policy change does not
/// wait. The recall then comes back through the Run's own authority check.
#[rstest]
#[case::fresh_thread((None, false))]
#[case::empty_dependency((Some(false), false))]
#[case::lost_run_authority((Some(true), false))]
#[case::recall_embedding_held((None, true))]
#[case::run_authority_lost_during_the_recall_embedding((Some(true), true))]
#[tokio::test]
async fn conversation_member_recalls_empty_bank_after_reading_coordinator(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[from(authority_state)] state: Arc<ModelState>,
	#[from(authority_router)]
	#[with(state.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	provider: reinhardt::test::fixtures::server::TestServerGuard,
	runtime_controls: RuntimeControls,
	// Which authority the member loses, and whether its recall embedding is
	// held while that happens.
	#[case] authority: (Option<bool>, bool),
) {
	let (revoke_run, during_recall) = authority;
	let database = database.await;
	let endpoint = format!("{}/v1", provider.url);
	let (store, registry, _) = setup_endpoint_window(&database, bounds, &endpoint, 65_536).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let coordinator = entry(
		"agent",
		"coordinator",
		json!({"model":reference("m"),"instructions":"Delegate research","memory":null}),
	);
	registry.register(&tenant, coordinator).await.unwrap();
	let node = aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme");
	let coordinator_subject = aidash_domain::qualified_agent(&node, "coordinator", "1.0.0");
	let member_subject = aidash_domain::qualified_agent(&node, "a", "1.0.0");
	let mut policy = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},(coordinator_subject.clone()):{"kind":"agent", "node":node.node.as_str()},(member_subject.clone()):{"kind":"agent", "node":node.node.as_str()}},"policies":[
		{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}
	]});
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(policy.clone()).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	let actor = administrator(&store).await;
	let Actor::Subject(identity) = &actor else {
		panic!("subject fixture")
	};
	let f = Federation {
		sandbox: Default::default(),
		registry,
		config: Config {
			smtp: None,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:1".into(),
			database_url: database.url.clone(),
			nats_url: "nats://127.0.0.1:1".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			demo_data: false,
			oidc: None,
			federation: true,
			deployment_key: None,
			sign_in: None,
			marketplace: aidash_server::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			tier_limits: Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
		},
		store,
		client: runtime_controls.client,
		notify: runtime_controls.notify,
	};
	let target = aidash_domain::registry::EntityRef {
		id: node.node.to_string(),
		version: "1".into(),
	};
	let conversation =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::authorization::interaction::conversation(
				outside,
				&f,
				identity,
				aidash_application::threads::ConversationRequest {
					task_model: None,
					title: "Conversation",
					request: "Delegate research",
					goal: None,
					target: &target,
					target_kind: "node",
					node: None,
					scratch_space_id: None,
					share_intended: false,
				},
			)
			.await
		}))
		.await
		.unwrap();
	aidash_server::authorization::execution::delegate(
		&f,
		identity,
		conversation.task.id,
		&node.to_string(),
		&reference("coordinator"),
	)
	.await
	.unwrap();
	// The Node conversation leaves the index unconfigured. Give Built-in Memory
	// the fixture's embedding endpoint before the Agent recalls from the Thread.
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside, &f.store, &actor, conversation.thread.id, aidash_server::semantic::ConfigureIndex {
        expected_revision: 0,
        acknowledge_memory_embeddings: false,
        spec: aidash_server::semantic::IndexSpec {
            embedding: serde_json::from_value(json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3})).unwrap(),
            vector: aidash_domain::semantic::VectorConfig { provider:"postgres".into(), endpoint:"local".into(), credential_env:None },
            enabled:true, auto_context:false, max_sources:64, max_results:4, max_result_tokens:8192, max_input_bytes:16384, max_image_bytes: 8 * 1024 * 1024, max_images: 256,
        },
    }).await)).await.unwrap();
	let coordinator_run = f
		.store
		.runs(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.agent_id == "coordinator")
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	let child = tokio::time::timeout(std::time::Duration::from_secs(90), async {
		loop {
			worker.worker_once().await.unwrap();
			let current = f
				.store
				.run(&TEST_FIXTURE, coordinator_run.id)
				.await
				.unwrap();
			assert_eq!(
				current.control,
				aidash_domain::RunControl::Active,
				"coordinator paused before creating child: {:?}",
				current.causes
			);
			let tasks = f
				.store
				.tasks(&TEST_FIXTURE, Some(conversation.thread.id))
				.await
				.unwrap();
			if let Some(task) = tasks
				.into_iter()
				.find(|task| task.parent_id == Some(conversation.task.id))
			{
				break task;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("coordinator creates a child task");
	*state.child.lock().unwrap() = Some(child.id);
	state.stage.store(1, Ordering::SeqCst);
	let member = tokio::time::timeout(std::time::Duration::from_secs(90), async {
		loop {
			worker.worker_once().await.unwrap();
			let current = f
				.store
				.run(&TEST_FIXTURE, coordinator_run.id)
				.await
				.unwrap();
			assert_eq!(
				current.control,
				aidash_domain::RunControl::Active,
				"coordinator paused before delegating: {:?}",
				current.causes
			);
			if let Some(run) = f
				.store
				.runs(&TEST_FIXTURE)
				.await
				.unwrap()
				.into_iter()
				.find(|run| run.agent_id == "a")
			{
				break run;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("coordinator delegates to the member");

	f.store
		.control(
			&TEST_FIXTURE,
			coordinator_run.id,
			aidash_domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	state.stage.store(2, Ordering::SeqCst);
	// Let inference record the coordinator event before the two tool calls.
	// The authority cases then change policy; the fresh-thread case does not.
	tokio::time::timeout(std::time::Duration::from_secs(90), async {
		loop {
			worker.worker_once().await.unwrap();
			let current = f.store.run(&TEST_FIXTURE, member.id).await.unwrap();
			assert_eq!(
				current.control,
				aidash_domain::RunControl::Active,
				"member paused before tool calls: {:?}",
				current.causes
			);
			if current.phase().as_str() == "TOOL_CALL" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("member reaches its first tool calls");
	// Built-in Memory admits its participant lazily at the first recall.
	let principal: String = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(("memory_participants", "principal"))
			.from(Alias::new("memory_run_bindings"))
			.inner_join(
				Alias::new("memory_participants"),
				Expr::col(("memory_run_bindings", "participant_id"))
					.equals(("memory_participants", "id")),
			)
			.and_where(Expr::col(("memory_run_bindings", "run_id")).eq(Expr::value(member.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(principal, "alice");
	if let Some(revoke_run) = revoke_run {
		let denial = if revoke_run {
			json!({"id":"revoke-run","effect":"deny","subjects":{"ids":[member_subject]},"actions":["run.read"],"resources":{"kinds":["run"],"ids":[member.id.to_string()]}})
		} else {
			json!({"id":"private-coordinator","effect":"deny","subjects":{"ids":[member_subject]},"actions":["memory.read"],"resources":{"kinds":["memory"]},"condition":{"op":"eq","left":{"source":"resource","path":"/created_by"},"right":{"source":"literal","value":coordinator_subject}}})
		};
		policy["policies"].as_array_mut().unwrap().push(denial);
	}
	if revoke_run.is_some() && !during_recall {
		tokio::time::timeout(
			std::time::Duration::from_secs(60),
			authorization.replace(
				"acme",
				2,
				serde_json::from_value(policy.clone()).unwrap(),
				"deployment_administrator",
			),
		)
		.await
		.expect("policy update must pass the suspended authority boundary")
		.unwrap();
	}
	let fact_text = "Releases are frozen on Fridays.";
	let hold = if during_recall {
		// The Thread's published bank, which every Run on the Node recalls
		// (ADR 0196), gets one fact the Thread index has embedded.
		let bank = Bank {
			home: node.to_string(),
			tenant: "acme".into(),
			thread: conversation.thread.id,
			participant: None,
		};
		let configured: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM memory_banks WHERE thread_id = $1 AND participant_id IS NULL",
		)
		.bind(conversation.thread.id)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		if configured == 0 {
			memory::operate(
				&f.store,
				&actor,
				memory::Operation {
					operation_id: Uuid::now_v7(),
					provider: reference("aidash.memory"),
					bank: bank.clone(),
					action: memory::Action::ConfigureBank {
						expected_revision: 0,
					},
				},
			)
			.await
			.unwrap();
		}
		let fact = Uuid::now_v7();
		memory::mutate(
			&f.store,
			&actor,
			Mutation {
				provider: reference("aidash.memory"),
				..mutation(
					&bank,
					Change::Add {
						id: fact,
						content: content(fact_text),
					},
				)
			},
		)
		.await
		.unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(30), async {
			while super::builtin_semantic::projection_state(&f.store, fact)
				.await
				.as_deref() != Some("READY")
			{
				aidash_server::semantic::worker::sweep(&f.store)
					.await
					.unwrap();
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("the Thread index embeds the fact");
		let gate = (
			Arc::new(tokio::sync::Notify::new()),
			Arc::new(tokio::sync::Notify::new()),
		);
		*state.recall_hold.lock().unwrap() = Some(gate.clone());
		Some(gate)
	} else {
		None
	};

	let settle = tokio::time::timeout(std::time::Duration::from_secs(90), async {
		loop {
			worker.worker_once().await.unwrap();
			let current = f.store.run(&TEST_FIXTURE, member.id).await.unwrap();
			if current.control == aidash_domain::RunControl::Paused
				|| current.phase().as_str() == "COMPLETED"
			{
				break current;
			}
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	});
	let held = async {
		let Some((entered, release)) = hold else {
			return;
		};
		tokio::time::timeout(std::time::Duration::from_secs(60), entered.notified())
			.await
			.expect("the member's recall embeds its query");
		// While the provider answers, the Run's and the Thread's writers take
		// their rows at once, and no transaction waits on the provider.
		let pool = f.store.pool.fixture_driver().clone();
		let mut writer = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let mut thread_query = reinhardt::query::Query::select();
		thread_query
			.expr(reinhardt::query::Expr::value(1_i32))
			.from(reinhardt::query::Alias::new("threads"))
			.and_where(
				reinhardt::query::Expr::col("id")
					.eq(reinhardt::query::Expr::value(conversation.thread.id)),
			);
		aidash_server::database::lock_order::query_optional(
			writer.as_mut(),
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				conversation.thread.id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			thread_query,
			None,
		)
		.await
		.expect("the Thread row is free during the recall embedding");
		let mut run_query = reinhardt::query::Query::select();
		run_query
			.expr(reinhardt::query::Expr::value(1_i32))
			.from(reinhardt::query::Alias::new("task_executions"))
			.and_where(
				reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(member.id)),
			);
		aidash_server::database::lock_order::query_optional(
			writer.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				member.id,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			Some(aidash_server::database::lock_order::NonBlocking::Nowait),
			run_query,
			None,
		)
		.await
		.expect("the Run row is free during the recall embedding");
		writer.rollback().await.unwrap();
		// A transaction held across the call would be idle for longer than
		// 500 ms by now.
		tokio::time::sleep(std::time::Duration::from_millis(700)).await;
		let idle: Vec<Option<String>> = sqlx::query_scalar(
			"SELECT application_name FROM pg_stat_activity WHERE datname = current_database() \
			 AND state = 'idle in transaction' AND state_change < now() - interval '500 milliseconds'",
		)
		.fetch_all(&pool)
		.await
		.unwrap();
		assert!(
			idle.is_empty(),
			"no transaction waits on the recall embedding: {idle:?}"
		);
		if revoke_run.is_some() {
			tokio::time::timeout(
				std::time::Duration::from_secs(10),
				authorization.replace(
					"acme",
					2,
					serde_json::from_value(policy.clone()).unwrap(),
					"deployment_administrator",
				),
			)
			.await
			.expect("a policy change does not wait for the recall embedding")
			.unwrap();
		}
		release.notify_one();
	};
	let (settled, ()) = tokio::join!(settle, held);
	let settled = settled.expect("member settles");
	let reads: i64 = aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(member.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	// Only a held recall that kept its authority delivers the fact; the bank
	// is otherwise empty.
	let delivered = during_recall && revoke_run.is_none();
	assert_eq!(
		reads > 0,
		delivered,
		"the member's recall delivered {reads} reads"
	);
	let coordinator_reads: i64 = aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("authorization_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(member.id)))
			.and_where(Expr::col("resource_kind").eq("run"))
			.and_where(Expr::col("resource_id").eq(Expr::value(coordinator_run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(
		coordinator_reads, 1,
		"the coordinator must be an actual dependency"
	);
	if revoke_run == Some(true) {
		assert_eq!(
			settled.control,
			aidash_domain::RunControl::Paused,
			"{:?}",
			settled.causes
		);
		if during_recall {
			// Revoked during the embedding: the Run's authority check when the
			// recall comes back refuses it, and the fact reaches neither the
			// Run nor the model.
			assert!(
				!format!("{:?}", settled.context).contains(fact_text),
				"the revoked recall delivered its fact: {:?}",
				settled.causes
			);
			assert!(
				!serde_json::to_string(&*state.member_requests.lock().unwrap())
					.unwrap()
					.contains(fact_text)
			);
			return;
		}
		assert_eq!(
			settled.causes.wait_detail(),
			Some("step admission: run.read was denied")
		);
		assert!(
			!settled.context.events().any(|event| matches!(
				event,
				aidash_domain::context::ContextEvent::Tool { call, .. } if call.id == "recall"
			)),
			"revoked Run authority stops the recall before dispatch"
		);
		return;
	}
	assert_eq!(
		settled.control,
		aidash_domain::RunControl::Active,
		"member paused: {:?}",
		settled.causes
	);
	assert_eq!(
		settled.phase().as_str(),
		"COMPLETED",
		"{:?}",
		settled.causes
	);
	assert!(
		state.member_calls.load(Ordering::SeqCst) >= 2,
		"both calls must reach the model continuation"
	);
	let requests = state.member_requests.lock().unwrap();
	let context = native_request::captured_context(requests.last().unwrap());
	let history = context["history"].as_array().unwrap();
	let result = |id: &str| {
		&history
			.iter()
			.find(|event| event["call"]["id"] == id)
			.unwrap()["result"]
	};
	assert_eq!(
		result("recall")["value"]["status"],
		if during_recall { "ready" } else { "empty" }
	);
	assert_eq!(
		result("recall").to_string().contains(fact_text),
		during_recall
	);
	assert_eq!(result("observe")["view"], "workspace_observation_v1");
}
