//! Real PostgreSQL tests for Built-in Memory (`memory_amend`).
use crate::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::memory::Bounds;
use aidash_server::authorization::identity::Actor;
use aidash_server::database::test_root;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::{fixture, rstest};
use serde_json::json;
use uuid::Uuid;

#[path = "native_memory/fixture.rs"]
mod fixture;
use aidash_server::apps::knowledge::services::native_memory as memory;
use fixture::{bounds, reference, setup_endpoint_flags_with_window};

struct RuntimeControls {
	client: reqwest::Client,
	notify: std::sync::Arc<tokio::sync::Notify>,
}
#[fixture]
fn runtime_notification() -> std::sync::Arc<tokio::sync::Notify> {
	std::sync::Arc::new(tokio::sync::Notify::new())
}
#[fixture]
fn runtime_controls(
	#[from(reinhardt::test::fixtures::http_client)] client: reqwest::Client,
	runtime_notification: std::sync::Arc<tokio::sync::Notify>,
) -> RuntimeControls {
	RuntimeControls {
		client,
		notify: runtime_notification,
	}
}

async fn memory_run(
	database: &DatabaseFixture,
	bounds: Bounds,
	runtime_controls: RuntimeControls,
) -> (
	aidash_server::federation::Federation,
	aidash_domain::Run,
	aidash_server::authorization::identity::SubjectIdentity,
) {
	use aidash_domain::{NewTask, qualified_agent};
	use aidash_server::{authorization::Authorization, config::Config, federation::Federation};

	let (store, registry, thread) = setup_endpoint_flags_with_window(
		database,
		bounds,
		"http://127.0.0.1:1/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let agent_ref = reference("a");
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent_ref.id,
		&agent_ref.version,
	);
	let policy = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]});
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(policy).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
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
	let issued = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap();
	let actor = aidash_server::database::test_root(async |outside| {
		authorization.authenticate(outside, &issued.token).await
	})
	.await
	.unwrap();
	let Actor::Subject(identity) = &actor else {
		panic!("subject fixture");
	};
	let participant = test_root(async |outside| {
		memory::create_participant(
			outside,
			&store,
			&actor,
			thread,
			memory::CreateParticipant {
				agent: agent_ref.clone(),
			},
		)
		.await
	})
	.await
	.unwrap();
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&NewTask {
				task_model: None,
				title: "Remember".into(),
				description: "Remember something".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	test_root(async |outside| {
		memory::assign_participant(
			outside,
			&store,
			&actor,
			thread,
			task.id,
			memory::AssignmentChange {
				task_revision: task.revision,
				expected: None,
				target: Some(memory::AssignedParticipant {
					participant_id: participant.id,
					participant_revision: participant.revision,
				}),
			},
		)
		.await
	})
	.await
	.unwrap();
	let f = Federation {
		sandbox: Default::default(),
		registry,
		config: Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:1".into(),
			database_url: database.url.clone(),
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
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
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		},
		store,
		client: runtime_controls.client,
		notify: runtime_controls.notify,
	};
	aidash_server::authorization::execution::claim(
		&f,
		identity,
		task.id,
		task.revision,
		&agent_ref,
	)
	.await
	.unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);

	(f, run, identity.clone())
}

#[path = "native_memory/memory_edit.rs"]
mod memory_edit;
