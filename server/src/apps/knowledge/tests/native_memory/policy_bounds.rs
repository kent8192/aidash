//! Replacement policies and maintenance keep bank and provider bounds consistent.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::native;

#[rstest]
#[tokio::test]
async fn deleting_an_unprojected_unit_does_not_consume_full_search_capacity(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, indexed) = setup(&database, bounds).await;
	let thread = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			"deployment_administrator",
			"Late index",
		)
		.await
		.unwrap()
		.id;
	let configured =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::get_index(
				outside,
				&store,
				&administrator(&store).await,
				indexed,
			)
			.await
		}))
		.await
		.unwrap();
	let mut spec = configured.configuration().unwrap();
	spec.max_sources = 1;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&store,
			&administrator(&store).await,
			thread,
			aidash_server::semantic::ConfigureIndex {
				expected_revision: 0,
				acknowledge_memory_embeddings: false,
				spec,
			},
		)
		.await
	}))
	.await
	.unwrap();
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let old = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: old,
				content: content("Admitted before its projection was lost"),
			},
		),
	)
	.await
	.unwrap();
	// Simulate a missing projection after valid bank admission. Deletion must
	// still repair the gap.
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::delete()
			.from_table(Alias::new("semantic_points"))
			.and_where(Expr::col("entry_id").eq(Expr::value(old)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::delete()
			.from_table(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(old)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let current = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: current,
				content: content("The only visible search source"),
			},
		),
	)
	.await
	.unwrap();
	let deleted = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Delete {
				id: old,
				expected_revision: 1,
			},
		),
	)
	.await
	.unwrap();
	assert!(deleted[0].deleted);
	let entries =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::entries(
				outside,
				&store,
				&administrator(&store).await,
				thread,
			)
			.await
		}))
		.await
		.unwrap();
	assert_eq!(entries.iter().filter(|entry| !entry.deleted).count(), 1);
	let tombstone = aidash_server::apps::knowledge::models::SemanticEntry::objects()
		.get(old)
		.get_with_db(&mut database.lease.handle())
		.await
		.unwrap();
	assert!(tombstone.deleted);
	assert_eq!(
		tombstone.state,
		aidash_server::apps::knowledge::models::states::SemanticEntryState::Deleted
	);
	let jobs: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(reinhardt::query::ColumnRef::Asterisk).into(),
			))
			.from(Alias::new("memory_purge_jobs"))
			.and_where(Expr::col("unit_id").eq(Expr::value(old)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(jobs, 1);
	// The tombstone freed no search capacity. Built-in Memory admits a Unit the
	// full index cannot take and leaves it reachable by keyword only, rather
	// than refusing it as an explicit embedding provider did.
	let unindexed = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: unindexed,
				content: content("Still over the visible source quota"),
			},
		),
	)
	.await
	.unwrap();
	let entries =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::entries(
				outside,
				&store,
				&administrator(&store).await,
				thread,
			)
			.await
		}))
		.await
		.unwrap();
	let visible: Vec<_> = entries
		.iter()
		.filter(|entry| !entry.deleted)
		.map(|entry| entry.id)
		.collect();
	assert_eq!(
		visible,
		vec![current],
		"the full index keeps its one visible source"
	);
}

pub(super) async fn recorded_run(
	store: &Store,
	bank: &Bank,
	units: &[Uuid],
) -> (aidash_server::authorization::thread::Threads, Uuid) {
	// Thread inspection now resolves built-in capabilities through Registry.
	aidash_server::registry::Registry::new(store.pool.clone(), &store.deployment)
		.unwrap()
		.seed_system()
		.await
		.unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let owner = aidash_domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		"a",
		"1.0.0",
	);
	authorization.replace("acme", 1, serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"read","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(), "deployment_administrator").await.unwrap();
	for id in ["m", "e", "a"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let credential = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	let Actor::Subject(identity) = authorization.authenticate(&credential.token).await.unwrap()
	else {
		panic!("subject");
	};
	let task = store
		.create_task(
			&TEST_FIXTURE,
			bank.thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Large provenance Run".into(),
				description: "Read the admitted graph".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"deployment_administrator",
			None,
		)
		.await
		.unwrap();
	let run = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	for (table, columns, values) in [
		(
			"task_executions",
			vec![
				"id",
				"task_id",
				"thread_id",
				"home_node",
				"node",
				"agent_id",
				"agent_version",
				"phase",
				"pending",
				"revision",
				"tenant",
			],
			vec![
				Expr::value(run),
				Expr::value(task.id),
				Expr::value(bank.thread),
				Expr::value(
					aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
						.to_string(),
				),
				Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
				Expr::value("a"),
				Expr::value("1.0.0"),
				Expr::value("COMPLETED"),
				Expr::value(pending),
				Expr::value(1_i64),
				Expr::value("acme"),
			],
		),
		(
			"memory_run_bindings",
			vec![
				"run_id",
				"participant_id",
				"participant_revision",
				"provider_id",
				"provider_version",
				"tenant",
			],
			vec![
				Expr::value(run),
				Expr::value(bank.participant.unwrap()),
				Expr::value(1_i64),
				Expr::value(builtin_memory().id),
				Expr::value(builtin_memory().version),
				Expr::value("acme"),
			],
		),
	] {
		let mut row = Query::select();
		for value in values {
			row.expr(value);
		}
		native::query(
			&Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.into_iter().map(Alias::new))
				.from_subquery(row)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	for unit in units {
		native::query(
			&Query::insert()
				.into_table(Alias::new("memory_run_reads"))
				.columns(["run_id", "unit_id", "revision", "tenant"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(*unit))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("acme"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}

	tx.commit().await.unwrap();
	let scope = aidash_server::authorization::thread::Threads {
		store: store.clone(),
		identity,
	};
	(scope, run)
}

pub(super) async fn run_visible(
	scope: &aidash_server::authorization::thread::Threads,
	store: &Store,
	run: Uuid,
) -> bool {
	// The state projection needs a Federation for pending Human Requests. This
	// fixture has only local Runs, so reuse its Store and construct the remaining
	// handles without starting any services.
	let federation = aidash_server::federation::Federation {
		sandbox: Default::default(),
		store: store.clone(),
		registry: aidash_server::registry::Registry::new(store.pool.clone(), &store.deployment)
			.unwrap(),
		config: aidash_server::config::Config {
			smtp: None,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:9".into(),
			database_url: String::new(),
			nats_url: "nats://127.0.0.1:9".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			demo_data: false,
			oidc: None,
			federation: false,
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
		client: reqwest::Client::new(),
		notify: Arc::new(tokio::sync::Notify::new()),
	};
	let state =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			scope
				.state(
					outside,
					aidash_server::config::DeploymentIdentity {
						id: store.deployment.to_string(),
						endpoint: "http://127.0.0.1:9".into(),
						protocol_version: "0.1".into(),
						key_rollover: None,
						key: None,
					},
					&federation,
					None,
					None,
				)
				.await
		}))
		.await
		.unwrap();
	state.runs.iter().any(|inspection| inspection.id == run)
}
