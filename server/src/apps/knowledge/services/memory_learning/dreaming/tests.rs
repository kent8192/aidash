use super::*;
use crate::apps::execution::test_database as native_database;
use crate::authorization::{Authorization, identity::SubjectIdentity};
use crate::database::fixture::{AccessFixture as _, PoolFixture as _};
use crate::database::test_root;
use aidash_application::{
	plan_connections::{self as plans, ExchangeRequest, Issued, RefreshFailure},
	provider_access::KeyMaterialReader,
	provider_credentials,
};
use async_trait::async_trait;
use chrono::Duration;
use secrecy::SecretString;
use serde_json::json;
use std::sync::Arc;

struct UnusedPlanBackend;

fn unused_plan_error() -> aidash_application::Error {
	aidash_application::Error::Invalid("unused in dreaming catalog regression test".into())
}

#[async_trait]
impl provider_credentials::Store for UnusedPlanBackend {
	fn resource(&self, id: Uuid) -> String {
		format!("aidash-store/unused/{id}")
	}
	async fn create(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_id: Uuid,
	) -> aidash_application::Result<()> {
		Err(unused_plan_error())
	}
	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_resource: &str,
		_key: &SecretString,
	) -> aidash_application::Result<String> {
		Err(unused_plan_error())
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_resource: &str,
	) -> aidash_application::Result<Vec<String>> {
		Err(unused_plan_error())
	}
	async fn disable(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_version: &str,
	) -> aidash_application::Result<()> {
		Err(unused_plan_error())
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_version: &str,
	) -> aidash_application::Result<()> {
		Err(unused_plan_error())
	}
	async fn delete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_resource: &str,
	) -> aidash_application::Result<()> {
		Err(unused_plan_error())
	}
}

#[async_trait]
impl KeyMaterialReader for UnusedPlanBackend {
	async fn read(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> aidash_application::Result<SecretString> {
		self.read_isolated(tenant, resource, version).await
	}
	async fn read_isolated(
		&self,
		_tenant: &str,
		_resource: &str,
		_version: &str,
	) -> aidash_application::Result<SecretString> {
		Err(unused_plan_error())
	}
}

#[async_trait]
impl plans::Authorization for UnusedPlanBackend {
	async fn exchange(&self, _request: ExchangeRequest<'_>) -> aidash_application::Result<Issued> {
		Err(unused_plan_error())
	}
	async fn verify_id_token(
		&self,
		_id_token: &SecretString,
		_client_id: &str,
		_nonce: &str,
	) -> aidash_application::Result<String> {
		Err(unused_plan_error())
	}
	async fn refresh(
		&self,
		_client_id: &str,
		_refresh_token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		Err(RefreshFailure::Unavailable(unused_plan_error()))
	}
	async fn revoke(&self, _: &str, _: &SecretString) -> aidash_application::Result<()> {
		Err(unused_plan_error())
	}
	async fn models(
		&self,
		_: &SecretString,
	) -> aidash_application::Result<Vec<aidash_domain::plan_connections::PlanModel>> {
		Err(unused_plan_error())
	}
}

#[rstest::rstest]
#[tokio::test]
async fn initial_selects_approved_chatgpt_agent_using_entry_id(
	#[from(native_database::database)] database: native_database::DatabaseFuture,
) {
	// Arrange: real schema with an active ChatGPT Plan Connection, a model
	// sorting before every agent, and two approved versions of an agent.
	let database = database.await;
	let _tenancy = database.tenant("acme").await;
	let pool = database.pool().await;
	let deployment =
		aidash_domain::nodes::DeploymentId::parse("aidash://dreaming-catalog").unwrap();
	let mut store = Store::from_pool(pool.fixture_driver().clone(), deployment.clone())
		.await
		.unwrap();
	let backend = Arc::new(UnusedPlanBackend);
	store.plan_connections = Some(Arc::new(plans::Service {
		repository: Arc::new(identity::plan_connections::NativeRepository {
			pool: store.control_pool.clone(),
			node: store.deployment.to_string(),
		}),
		store: backend.clone(),
		reader: backend.clone(),
		authorization: backend,
	}));
	let authorization = Authorization { pool: pool.clone() };
	let node = NodeName::derived("acme");
	let address = aidash_domain::nodes::NodeAddress {
		deployment: deployment.clone(),
		node: node.clone(),
	};
	// The Agent reads its own Model, so the policy has to know both.
	let mut subjects = serde_json::Map::from_iter([("alice".into(), json!({ "kind": "user" }))]);
	for (id, version) in [
		("alpha-agent", "1.0.0"),
		("alpha-agent", "2.0.0"),
		("beta-agent", "1.0.0"),
	] {
		subjects.insert(
			aidash_domain::qualified_agent(&address, id, version),
			json!({ "kind": "agent", "node": node }),
		);
	}
	let bundle = serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": subjects,
		"policies": [{
			"id": "work",
			"effect": "allow",
			"subjects": { "any": true },
			"actions": ["*"],
			"resources": { "kinds": ["*"] }
		}]
	}))
	.unwrap();
	authorization
		.replace("acme", 0, bundle, "fixture")
		.await
		.unwrap();
	let issued = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let identity_id = Uuid::new_v4();
	let mapping_id = Uuid::new_v4();
	let plan_id = Uuid::now_v7();
	let credential_id = issued.credential.id;
	database
		.fixture(async move |tx| {
			let now = Utc::now();
			native::query(
				&Query::insert()
					.into_table("dashboard_identities")
					.columns([
						"id",
						"issuer",
						"subject",
						"last_valid_at",
						"approval_request_mail",
					])
					.values_panic([
						Expr::value(identity_id),
						Expr::value("https://issuer.example"),
						Expr::value("alice-external"),
						Expr::value(now),
						Expr::value(true),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			native::query(
				&Query::insert()
					.into_table("dashboard_mappings")
					.columns([
						"id",
						"identity_id",
						"tenant",
						"subject",
						"credential_id",
						"enabled",
						"revision",
					])
					.values_panic([
						Expr::value(mapping_id),
						Expr::value(identity_id),
						Expr::value("acme"),
						Expr::value("alice"),
						Expr::value(credential_id),
						Expr::value(true),
						Expr::value(1_i64),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			native::query(
				&Query::insert()
					.into_table("plan_connections")
					.columns([
						"id",
						"tenant",
						"subject",
						"identity_id",
						"provider",
						"client_id",
						"account",
						"secret_resource",
						"pinned_version",
						"state",
						"access_expires_at",
						"refresh_expires_at",
						"connected_at",
						"revision",
					])
					.values_panic([
						Expr::value(plan_id),
						Expr::value("acme"),
						Expr::value("alice"),
						Expr::value(identity_id),
						Expr::value("chatgpt"),
						Expr::value("client-1"),
						Expr::value("acct-1"),
						Expr::value(format!("aidash-store/plan-connections/{plan_id}")),
						Expr::value(format!(
							"aidash-store/plan-connections/{plan_id}/versions/1"
						)),
						Expr::value("active"),
						Expr::value(now + Duration::hours(1)),
						Expr::value(now + Duration::days(30)),
						Expr::value(now),
						Expr::value(1_i64),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			Ok(())
		})
		.await;

	let registry = crate::registry::Registry::new(pool.clone(), &deployment)
		.unwrap()
		.with_plan_connections(true);
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let model: crate::registry::Entry = serde_json::from_value(json!({
		"id": "aaa-plan-model",
		"version": "1.0.0",
		"kind": "model",
		"name": { "en": "Plan model" },
		"description": { "en": "Plan model" },
		"config": {
			"provider": "chatgpt",
			"model_id": "gpt-5.5",
			"endpoint": "https://api.openai.com/v1",
			"plan_connection": "chatgpt",
			"context_window": 128000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {}
		}
	}))
	.unwrap();
	let agent = |id: &str, version: &str| -> crate::registry::Entry {
		serde_json::from_value(json!({
			"id": id,
			"version": version,
			"kind": "agent",
			"name": { "en": "Dreaming agent" },
			"description": { "en": "Dreaming agent" },
			"config": {
				"bindings": [],
				"model": { "id": "aaa-plan-model", "version": "1.0.0" },
				"instructions": "Extract memories"
			}
		}))
		.unwrap()
	};
	let entries = [
		model,
		agent("alpha-agent", "1.0.0"),
		agent("alpha-agent", "2.0.0"),
		agent("beta-agent", "1.0.0"),
	];
	for entry in &entries {
		test_root(async |outside| registry.register(outside, &tenant, entry.clone()).await)
			.await
			.unwrap();
		crate::database::run_owner(crate::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&node,
					&EntityRef {
						id: entry.id.clone(),
						version: entry.version.clone(),
					},
					0,
					true,
					"fixture",
				)
				.await
		}))
		.await
		.unwrap();
	}
	let subject = SubjectIdentity {
		http_session: None,
		tenant: "acme".into(),
		subject: "alice".into(),
		credential_id,
	};
	let mut access = Access::begin(&store, &subject).await.unwrap();
	access.set_node(node.clone());

	// Act
	let chosen = initial(&mut access, &store, &node, &Enrollment::default()).await;
	let _ = access.finish(Ok(())).await;

	// Assert
	let expected_agent = EntityRef {
		id: "alpha-agent".into(),
		version: "2.0.0".into(),
	};
	let (selection, payer, daily_calls) = chosen
		.expect("initial enrollment must succeed against authorization_catalog.entry_id")
		.expect("approved ChatGPT agent must be selected");
	assert_eq!(selection.extraction_agent, expected_agent);
	assert_eq!(selection.consolidation_agent, expected_agent);
	assert_eq!(selection.route, Route::ChatGptPlan);
	assert_eq!(
		payer,
		Payer::ChatGptPlan {
			connection: plan_id,
			identity: identity_id,
		}
	);
	assert_eq!(daily_calls, DEFAULT_DAILY_CALLS);
}

/// #2747: a refused job sleeps until the allowance renews. A limit that a person
/// raised while the job was being settled lets it ask again soon.
#[rstest::rstest]
#[case::used_up(1, 0, true)]
#[case::raised_since(2, 0, false)]
#[case::used_up_yesterday(1, 1, false)]
#[tokio::test]
async fn a_used_up_allowance_renews_at_the_next_day(
	#[from(native_database::database)] database: native_database::DatabaseFuture,
	#[case] daily_calls: i64,
	#[case] days_ago: i64,
	#[case] waits: bool,
) {
	use crate::apps::knowledge::models::memory_documents::{
		MemoryDreamingRoutes, MemoryDreamingUsage,
	};
	use reinhardt::db::orm::Model;
	// Arrange
	let database = database.await;
	let tenancy = database.tenant("acme").await;
	let pool = database.pool().await;
	let owner = "subject:alice";
	let mut tx = pool.begin(&tenancy).await.unwrap();
	MemoryDreamingRoutes::objects()
		.insert_with_executor(
			&mut *tx,
			&MemoryDreamingRoutes {
				id: Uuid::new_v4(),
				tenant: "acme".into(),
				owner: owner.into(),
				revision: 1,
				enabled: true,
				selection: None,
				payer: None,
				daily_calls,
				deferral: None,
				configured_by: None,
				configured_node: None,
				reconciliation_mode: "enforce".into(),
				next_reconciliation: None,
			},
		)
		.await
		.unwrap();
	MemoryDreamingUsage::objects()
		.insert_with_executor(
			&mut *tx,
			&MemoryDreamingUsage {
				id: Uuid::new_v4(),
				tenant: "acme".into(),
				owner: owner.into(),
				day_number: day() - days_ago,
				calls: 1,
			},
		)
		.await
		.unwrap();

	// Act
	let renews = renewal(tx.as_mut(), "acme", owner).await.unwrap();
	tx.rollback().await.unwrap();

	// Assert
	let next_day = DateTime::from_timestamp((day() + 1) * 86400, 0);
	assert_eq!(renews, next_day.filter(|_| waits));
}
