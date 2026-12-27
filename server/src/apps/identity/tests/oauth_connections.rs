//! PostgreSQL proof for Connection owner scopes and resource-bound human answers.
#![allow(clippy::disallowed_methods)] // Disposable fixture access only.
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_application::{
	oauth_connections::{Owner, Repository},
	tenancy::TEST_FIXTURE,
};
use aidash_server::apps::identity::repositories::oauth_connections::{
	NativeRepository, answer_pending,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, IntoValue, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
async fn oauth_connections_answer_only_unanswered_requests_of_the_resource_and_chain_root(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, handoff) =
		common::bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let run = handoff.agent_run;
	let ids: [Uuid; 6] = std::array::from_fn(|_| Uuid::now_v7());
	let resource = "https://mcp.example/mcp";
	let prompts = [
		resource,
		resource,
		"https://other.example/mcp",
		resource,
		resource,
		resource,
	];
	let mut tx = f
		.store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	for (index, id) in ids.iter().enumerate() {
		let response = if index == 3 {
			Some(json!({"connected":false}))
		} else {
			None
		};
		let (sql, values) = Query::insert()
			.into_table(Alias::new("human_requests"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"run_id",
					"kind",
					"prompt",
					"request_key",
					"created_at",
					"response",
				]
				.map(Alias::new),
			)
			.values_panic([
				(*id).into_value(),
				"acme".into_value(),
				run.thread_id.into_value(),
				run.id.into_value(),
				(if index == 4 {
					"QUESTION"
				} else {
					aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
				})
				.into_value(),
				json!({"resource":prompts[index]}).to_string().into_value(),
				format!("oauth-{id}").into_value(),
				chrono::Utc::now().into_value(),
				response.into_value(),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
	}
	// One live wait has elapsed; even a successful OAuth callback must close it false.
	let mut waiting_run = run.clone();
	waiting_run.state =
		aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
			request_id: ids[5],
			answer_by: Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		}));
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "WAITING")
				.value(Alias::new("pending"), waiting_run.stored_pending().unwrap())
				.and_where(reinhardt::query::ExprTrait::eq(
					Expr::col("id"),
					Expr::value(run.id),
				));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, _) = common::post(
		&app,
		&token,
		&format!("/api/human-requests/{}/answer", ids[0]),
		json!({"connected":true}),
	)
	.await;
	assert_eq!(
		status, 400,
		"ordinary answers cannot impersonate an OAuth callback"
	);
	let owner = Owner {
		tenant: "acme".into(),
		subject: "alice".into(),
	};
	answer_pending(
		&f.store.control_pool,
		&f.store.pool,
		&Owner {
			tenant: "acme".into(),
			subject: "bob".into(),
		},
		resource,
	)
	.await
	.unwrap();
	let before: Option<Value> = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("response"))
			.from(Alias::new("human_requests"))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("id"),
				Expr::value(ids[0]),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert!(before.is_none());
	// Exercise complete through the real repository and encrypted Store: its
	// committed consent, rather than a normal human answer, releases these waits.
	let repository = std::sync::Arc::new(NativeRepository {
		pool: f.store.control_pool.clone(),
		execution: f.store.pool.clone(),
	});
	let store = std::sync::Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				"11".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let service=aidash_application::oauth_connections::Service {repository,store:store.clone(),reader:Some(store),calls:None,discovery:std::sync::Arc::new(FixtureOAuth),tokens:std::sync::Arc::new(FixtureOAuth),policy:std::sync::Arc::new(aidash_server::apps::identity::repositories::connection_policy::NativeConnectionPolicy {pool:f.store.control_pool.clone()})};
	let began = test_root(async |outside| {
		service
			.begin(
				outside,
				&owner,
				resource,
				&["read".into()],
				None,
				&mut NoTool,
				&"https://aidash.example/auth/connections/callback"
					.parse()
					.unwrap(),
				"/dashboard",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		test_root(async |outside| service
			.complete(outside, began.pending, Some("accepted"), None)
			.await)
		.await
		.unwrap(),
		aidash_application::oauth_connections::Outcome::Connected
	);
	let mut tx = f
		.store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	for (index, id) in ids.iter().enumerate() {
		let value: Option<Value> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("response"))
				.from(Alias::new("human_requests"))
				.and_where(reinhardt::query::ExprTrait::eq(
					Expr::col("id"),
					Expr::value(*id),
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(tx.as_mut())
		.await
		.unwrap();
		assert_eq!(
			value,
			match index {
				0 | 1 => Some(json!({"connected":true})),
				2 | 4 => None,
				_ => Some(json!({"connected":false})),
			}
		);
	}
	tx.commit().await.unwrap();
	// The real owner scope also preserves resource uniqueness and does not expose another subject's rows.
	let repository = NativeRepository {
		pool: f.store.control_pool.clone(),
		execution: f.store.pool.clone(),
	};
	let now = chrono::Utc::now();
	let id = Uuid::now_v7();
	let row = aidash_domain::oauth_connections::OAuthConnection {
		id,
		tenant: "acme".into(),
		subject: "alice".into(),
		resource: "https://unique.example/mcp".into(),
		issuer: "https://auth.example".into(),
		client: aidash_domain::oauth_connections::ClientRef::Dynamic {
			client_id: "client".into(),
		},
		scopes: vec!["read".into()],
		secret_resource: format!("aidash-store/oauth-connections/{id}"),
		pinned_version: String::new(),
		state: aidash_domain::oauth_connections::ConnectionState::Pending,
		access_expires_at: None,
		refresh_expires_at: None,
		created_at: now,
		updated_at: now,
		revision: 1,
	};
	let (_, inserted) = repository
		.find_or_insert_pending(&owner, &row.resource, &row)
		.await
		.unwrap();
	assert!(inserted);
	let bob = Owner {
		tenant: "acme".into(),
		subject: "bob".into(),
	};
	assert!(repository.list(&bob).await.unwrap().is_empty());
	assert!(
		repository
			.delete_if_revision(&bob, id, row.revision)
			.await
			.is_err()
	);
	let mut duplicate = row.clone();
	duplicate.id = Uuid::now_v7();
	let (winner, inserted) = repository
		.find_or_insert_pending(&owner, &row.resource, &duplicate)
		.await
		.unwrap();
	assert!(!inserted);
	assert_eq!(winner.id, row.id);
	refresh_invalidation_and_disconnection_exclude_each_other(&repository, &owner, row).await;
	common::cleanup(f, &url, &schema).await;
}

/// The durable claim keeps an invalidation from fencing out a refresh that was
/// sent, and a grant from joining a connection that is being disconnected.
async fn refresh_invalidation_and_disconnection_exclude_each_other(
	repository: &NativeRepository,
	owner: &Owner,
	mut row: aidash_domain::oauth_connections::OAuthConnection,
) {
	use aidash_application::oauth_connections::ClaimOutcome;
	let id = row.id;
	// The person has another connection, and the list has no order.
	let revision = async || {
		let rows = repository.list(owner).await.unwrap();
		rows.iter().find(|row| row.id == id).unwrap().revision
	};
	row.state = aidash_domain::oauth_connections::ConnectionState::Active;
	row.pinned_version = format!("{}/versions/1", row.secret_resource);
	row.revision = 2;
	repository.save_if_revision(owner, 1, &row).await.unwrap();
	let claim = async |revision| match repository
		.acquire_refresh_claim(owner, id, revision, 60)
		.await
		.unwrap()
	{
		ClaimOutcome::Acquired(claim) => claim,
		other => panic!("no refresh is in flight: {other:?}"),
	};
	// A claim that was not sent yet notices the invalidation before it is sent.
	let unsent = claim(2).await;
	repository.expire_access(owner, id, 2).await.unwrap();
	assert_eq!(revision().await, 3);
	assert!(
		repository
			.mark_refresh_dispatched(owner, unsent, "intent")
			.await
			.is_err()
	);
	repository
		.release_refresh_claim(owner, unsent, None)
		.await
		.unwrap();
	// One that was sent keeps its revision, so its answer can be saved.
	let sent = claim(3).await;
	repository
		.mark_refresh_dispatched(owner, sent, "intent")
		.await
		.unwrap();
	repository.expire_access(owner, id, 3).await.unwrap();
	assert_eq!(revision().await, 3);
	row.revision = 4;
	repository
		.commit_refresh_fenced(owner, sent, "intent", &row)
		.await
		.unwrap();
	// Disconnecting is durable, repeatable and admits no further grant.
	assert!(!repository.is_disconnecting(owner, id).await.unwrap());
	let closed = repository
		.mark_disconnected_and_cancel(owner, id)
		.await
		.unwrap();
	let repeated = repository
		.mark_disconnected_and_cancel(owner, id)
		.await
		.unwrap();
	assert_eq!((closed.revision, repeated.revision), (5, 5));
	assert!(repository.is_disconnecting(owner, id).await.unwrap());
	row.revision = 6;
	assert!(repository.save_if_revision(owner, 5, &row).await.is_err());
	assert!(
		repository
			.acquire_refresh_claim(owner, id, 5, 60)
			.await
			.is_err()
	);
	repository.delete_if_revision(owner, id, 5).await.unwrap();
	let left = repository.list(owner).await.unwrap();
	assert!(left.iter().all(|row| row.id != id));
	assert!(!repository.is_disconnecting(owner, id).await.unwrap());
}

/// The OAuth side is scripted; persistence and human-request delivery are real.
/// Subject Credential routes must still refuse before starting authorization.
struct FixtureOAuth;
struct NoTool;
#[async_trait::async_trait]
impl aidash_application::ports::registry::DefinitionLookup for NoTool {
	async fn definition(
		&mut self,
		_id: &str,
		_version: &str,
	) -> aidash_application::Result<aidash_domain::registry::Entry> {
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
	}
}
#[async_trait::async_trait]
impl aidash_application::ports::oauth::OAuthDiscovery for FixtureOAuth {
	async fn protected_resource(
		&self,
		resource: &str,
	) -> aidash_application::Result<Option<aidash_application::ports::oauth::ProtectedResource>> {
		Ok(Some(aidash_application::ports::oauth::ProtectedResource {
			resource: resource.into(),
			authorization_servers: vec!["https://auth.example".into()],
			scopes_supported: Some(vec!["read".into(), "write".into()]),
		}))
	}
	async fn authorization_server(
		&self,
		_: &str,
	) -> aidash_application::Result<aidash_application::ports::oauth::AuthorizationServer> {
		Ok(aidash_application::ports::oauth::AuthorizationServer {
			configured: false,
			issuer: "https://auth.example".into(),
			authorization_endpoint: "https://auth.example/authorize".parse().unwrap(),
			token_endpoint: "https://auth.example/token".parse().unwrap(),
			registration_endpoint: Some("https://auth.example/register".parse().unwrap()),
			revocation_endpoint: None,
			scopes_supported: Some(vec!["read".into(), "write".into()]),
			code_challenge_methods_supported: vec!["S256".into()],
		})
	}
	async fn register(
		&self,
		_: &aidash_application::ports::oauth::AuthorizationServer,
		_: &reqwest::Url,
		_: &str,
	) -> aidash_application::Result<aidash_application::ports::oauth::ClientCredentials> {
		Ok(aidash_application::ports::oauth::ClientCredentials {
			client_id: "fixture-client".into(),
			client_secret: None,
		})
	}
}
#[async_trait::async_trait]
impl aidash_application::ports::oauth::OAuthTokens for FixtureOAuth {
	async fn exchange(
		&self,
		_: &aidash_application::ports::oauth::AuthorizationServer,
		_: &aidash_application::ports::oauth::ClientCredentials,
		_: &str,
		_: &secrecy::SecretString,
		_: &reqwest::Url,
		_: &str,
	) -> aidash_application::Result<aidash_application::ports::oauth::Tokens> {
		Ok(aidash_application::ports::oauth::Tokens {
			access_token: "fixture-access".into(),
			refresh_token: None,
			expires_in: Some(3600),
			scope: Some("read".into()),
		})
	}
	async fn refresh(
		&self,
		_: &aidash_application::ports::oauth::AuthorizationServer,
		_: &aidash_application::ports::oauth::ClientCredentials,
		_: &secrecy::SecretString,
		_: &str,
	) -> Result<
		aidash_application::ports::oauth::Tokens,
		aidash_application::plan_connections::RefreshFailure,
	> {
		Err(
			aidash_application::plan_connections::RefreshFailure::Unavailable(
				aidash_application::Error::upstream(
					aidash_application::upstream::Service::OAuth,
					"refresh token",
					"offline",
				),
			),
		)
	}
	async fn revoke(
		&self,
		_: &aidash_application::ports::oauth::AuthorizationServer,
		_: &aidash_application::ports::oauth::ClientCredentials,
		_: &secrecy::SecretString,
	) -> aidash_application::Result<()> {
		Err(aidash_application::Error::upstream(
			aidash_application::upstream::Service::OAuth,
			"revoke token",
			"offline",
		))
	}
}
#[rstest::rstest]
#[tokio::test]
async fn oauth_connections_subject_credentials_manage_only_their_persons_connections(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_application::provider_credentials::Store as _;
	use std::sync::Arc;
	let (mut f, url, schema) = fixture.runtime.parts();
	let (mut policy, alice, _) =
		common::bootstrap(&f, &fixture.application, "http://127.0.0.1:9").await;
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["subjects"]["bot"] =
		json!({"kind":"service", "node": aidash_domain::nodes::NodeName::derived("acme")});
	policy["subjects"]["charlie"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"bob-cannot-update-ceilings", "effect":"deny", "subjects":{"ids":["bob"]},
		"actions":["connection.scopes.update"], "resources":{"kinds":["connection_scopes"]}
	}));
	policy["policies"].as_array_mut().unwrap().extend([
        json!({"id":"alice-registry-only", "effect":"deny", "subjects":{"ids":["alice"]}, "actions":["secret.use"], "resources":{"kinds":["secret"]}}),
        json!({"id":"bob-secret-only", "effect":"deny", "subjects":{"ids":["bob"]}, "actions":["registry.create"], "resources":{"kinds":["registry"]}}),
        json!({"id":"charlie-cannot-administer", "effect":"deny", "subjects":{"ids":["charlie"]}, "actions":["connection.administer"], "resources":{"kinds":["connection"]}}),
        json!({"id":"charlie-cannot-probe", "effect":"deny", "subjects":{"ids":["charlie"]}, "actions":["registry.create", "secret.use"], "resources":{"kinds":["registry", "secret"]}}),
    ]);
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.control_pool.clone(),
	};
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(policy).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	let bob = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "bob", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let charlie = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "charlie", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let bot = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "bot", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let store = Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				"11".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let repository = Arc::new(NativeRepository {
		pool: f.store.control_pool.clone(),
		execution: f.store.pool.clone(),
	});
	f.store.oauth_connections = Some(Arc::new(aidash_application::oauth_connections::Service {
		repository: repository.clone(),
		store: store.clone(),
		reader: Some(store.clone()),
		calls: None,
		discovery: Arc::new(FixtureOAuth),
		tokens: Arc::new(FixtureOAuth),
		policy: Arc::new(
			aidash_server::apps::identity::repositories::connection_policy::NativeConnectionPolicy {
                pool: f.store.control_pool.clone(),
            },
		),
	}));
	let now = chrono::Utc::now();
	let ids: [Uuid; 2] = std::array::from_fn(|_| Uuid::now_v7());
	for (id, subject) in ids.iter().zip(["alice", "bob"]) {
		test_root(async |outside| store.create_connection(outside, "acme", *id).await)
			.await
			.unwrap();
		let row = aidash_domain::oauth_connections::OAuthConnection {
			id: *id,
			tenant: "acme".into(),
			subject: subject.into(),
			resource: "https://mcp.example/mcp".into(),
			issuer: "https://auth.example".into(),
			client: aidash_domain::oauth_connections::ClientRef::Dynamic {
				client_id: "client".into(),
			},
			scopes: vec!["read".into()],
			secret_resource: store.connection_resource(*id),
			pinned_version: String::new(),
			state: aidash_domain::oauth_connections::ConnectionState::Pending,
			access_expires_at: None,
			refresh_expires_at: None,
			created_at: now,
			updated_at: now,
			revision: 1,
		};
		let owner = Owner {
			tenant: "acme".into(),
			subject: subject.into(),
		};
		let (_, inserted) = repository
			.find_or_insert_pending(&owner, &row.resource, &row)
			.await
			.unwrap();
		assert!(inserted);
	}
	let ceilings = aidash_application::oauth_clients::Service {
		repository: Arc::new(
			aidash_server::apps::identity::repositories::oauth_clients::NativeRepository {
				pool: f.store.control_pool.clone(),
			},
		),
		store: None,
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		ceilings
			.put_ceiling(
				outside,
				"acme",
				"https://mcp.example/mcp",
				vec!["read".into()],
				0,
			)
			.await
	}))
	.await
	.unwrap();
	let app = common::application(f.clone()).await;
	let base = "/api/tenants/acme/connections";
	let (status, _) = common::get(
		&app,
		&charlie,
		&format!("{base}/probe?resource=https%3A%2F%2Fmcp.example%2Fmcp"),
	)
	.await;
	assert_eq!(
		status, 403,
		"a member without registry.create or secret.use cannot probe"
	);
	let (status, probe) = common::get(
		&app,
		&alice,
		&format!("{base}/probe?resource=https%3A%2F%2Fmcp.example%2Fmcp"),
	)
	.await;
	assert_eq!(
		status, 200,
		"registry.create alone permits probing: {probe}"
	);
	// The picker needs Tenant bounds even when its person cannot edit them.
	let (status, probe) = common::get(
		&app,
		&bob,
		&format!("{base}/probe?resource=https%3A%2F%2FMCP.example%2Fmcp%2F"),
	)
	.await;
	assert_eq!(status, 200, "{probe}");
	assert_eq!(
		probe,
		json!({"oauth":true, "issuer":"https://auth.example", "scopes_supported":["read","write"], "scope_ceiling":["read"]})
	);
	use base64::Engine as _;
	let encoded =
		base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("https://mcp.example/mcp");
	let (status, _) = common::get(
		&app,
		&bob,
		&format!("/api/tenants/acme/connection-scope-ceilings/{encoded}"),
	)
	.await;
	assert_eq!(status, 403);
	let (status, probe) = common::get(
		&app,
		&bob,
		&format!("{base}/probe?resource=https%3A%2F%2Fother.example%2Fmcp"),
	)
	.await;
	assert_eq!(status, 200, "{probe}");
	assert!(probe.get("scope_ceiling").is_none());
	let (status, listed) = common::get(&app, &alice, base).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed.as_array().unwrap().len(), 1);
	assert_eq!(listed[0]["id"], json!(ids[0]));
	let (status, _) = common::request(
		&app,
		&alice,
		"DELETE",
		&format!("{base}/{}", ids[1]),
		Value::Null,
	)
	.await;
	assert_eq!(status, 404);
	let (status, _) = common::post(
		&app,
		&alice,
		&format!("{base}/authorizations"),
		json!({"resource":"https://mcp.example/mcp"}),
	)
	.await;
	assert_eq!(status, 403);
	let (status, deleted) = common::request(
		&app,
		&alice,
		"DELETE",
		&format!("{base}/{}", ids[0]),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{deleted}");
	let (status, remaining) = common::get(&app, &alice, base).await;
	assert_eq!(status, 200);
	assert_eq!(remaining, json!([]));
	let (status, listed) = common::get(&app, &bob, base).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed[0]["id"], json!(ids[1]));
	let (status, _) = common::get(&app, &bot, base).await;
	assert_eq!(status, 403);
	let members = "/api/tenants/acme/members/bob/connections";
	assert_eq!(common::get(&app, &charlie, members).await.0, 403);
	assert_eq!(common::get(&app, &alice, members).await, (200, listed));
	let member_connection = format!("{members}/{}", ids[1]);
	assert_eq!(
		common::request(&app, &charlie, "DELETE", &member_connection, Value::Null)
			.await
			.0,
		403
	);
	let (status, removed) =
		common::request(&app, &alice, "DELETE", &member_connection, Value::Null).await;
	assert_eq!(status, 200, "{removed}");
	assert_eq!(removed, json!({"revoked":true}));
	assert_eq!(common::get(&app, &bob, base).await, (200, json!([])));

	let browser = common::BrowserMapping::new(&f, "acme", "alice").await;
	let (status, started) = browser
		.send(
			"POST",
			&format!("{base}/authorizations"),
			json!({"resource":"https://mcp.example/mcp","scopes":["read"]}),
		)
		.await;
	assert_eq!(status, 200, "{started}");
	let authorization_url =
		reqwest::Url::parse(started["authorization_url"].as_str().unwrap()).unwrap();
	assert_eq!(
		authorization_url.origin().ascii_serialization(),
		"https://auth.example"
	);
	let params: std::collections::HashMap<_, _> = authorization_url.query_pairs().collect();
	assert_eq!(params["code_challenge_method"], "S256");
	assert_eq!(params["scope"], "read");
	assert_eq!(params["resource"], "https://mcp.example/mcp");
	common::cleanup(f, &url, &schema).await;
}

#[path = "oauth_connections/lifecycle.rs"]
mod lifecycle;
mod mcp_connection_owner;

#[rstest::rstest]
#[tokio::test]
async fn oauth_connections_refusal_checkpoint_is_lease_fenced_and_preserves_other_attempts(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, _, handoff) =
		common::bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let worker = Uuid::now_v7();
	let mut run = f.store.lease_run(worker, 600).await.unwrap().unwrap();
	assert_eq!(run.id, handoff.agent_run.id);
	let included_input_seq =
		test_root(async |outside| f.store.run_inputs(outside, &scope, run.id).await)
			.await
			.unwrap()
			.into_iter()
			.map(|input| input.seq)
			.max()
			.expect("the handoff delivered the first Run input");
	run.state =
		aidash_domain::RunState::ToolCall(Box::new(aidash_domain::run_state::ToolCallState {
			included_input_seq,
			..Default::default()
		}));
	for key in ["refused", "other-started", "already-completed"] {
		f.store
			.invocation_start(&scope, &run, worker, key, "crm", &json!({}), false)
			.await
			.unwrap();
	}
	f.store
		.invocation_finish(
			&scope,
			&run,
			worker,
			"already-completed",
			&json!({"ok":true}),
		)
		.await
		.unwrap();
	let cause = aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
		resource: "https://mcp.example".into(),
	};
	run.state.tool_mut().unwrap().connection =
		Some(aidash_domain::run_state::ConnectionCallState {
			cause: Some(cause.clone()),
			refused: Some(json!({"error":"connection_required","resource":"https://mcp.example"})),
			..Default::default()
		});
	aidash_application::connection_wait::record_refusal(&mut run, "crm", cause.clone(), vec![]);
	assert!(
		f.store
			.connection_refused(&scope, &run, Uuid::now_v7(), "refused")
			.await
			.is_err()
	);
	let unchanged = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &scope, run.id).await
	})
	.await
	.unwrap();
	assert!(
		unchanged.state.tool().unwrap().connection.is_none(),
		"a stale worker cannot persist the typed fact"
	);
	f.store
		.connection_refused(&scope, &run, worker, "refused")
		.await
		.unwrap();
	f.store
		.connection_refused(&scope, &run, worker, "already-completed")
		.await
		.unwrap();
	let recovered = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &scope, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		recovered
			.state
			.tool()
			.unwrap()
			.connection
			.as_ref()
			.unwrap()
			.cause
			.as_ref(),
		Some(&cause)
	);
	assert_eq!(recovered.recovery.connection_refusals[0].cause, cause);
	for (key, expected) in [
		("refused", None),
		("other-started", Some("STARTED")),
		("already-completed", Some("COMPLETED")),
	] {
		let query = Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("invocations"))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("run_id"),
				Expr::value(run.id),
			))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("idempotency_key"),
				Expr::value(key),
			))
			.to_string(PostgresQueryBuilder);
		let status: Option<String> = aidash_server::database::native::query_scalar(&query)
			.scalar_optional(f.store.pool.in_scope(&scope))
			.await
			.unwrap();
		assert_eq!(status.as_deref(), expected, "{key}");
	}
	common::cleanup(f, &url, &schema).await;
}

#[path = "oauth_connections/external.rs"]
mod external;
#[allow(dead_code)] // The fixture also supports credential retirement tests.
#[path = "support/personal_credentials.rs"]
mod personal_credentials;

/// A person may decline a connection request, which resolves it the way its
/// deadline would; only a completed OAuth authorization connects (#1417).
#[rstest::rstest]
#[tokio::test]
async fn oauth_connections_a_person_can_decline_but_not_connect(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange
	let (f, _, _) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, handoff) =
		common::bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let run = handoff.agent_run;
	let request = Uuid::now_v7();
	let mut tx = f
		.store
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let (sql, values) = Query::insert()
		.into_table(Alias::new("human_requests"))
		.columns(
			[
				"id",
				"tenant",
				"thread_id",
				"run_id",
				"kind",
				"prompt",
				"request_key",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			request.into_value(),
			"acme".into_value(),
			run.thread_id.into_value(),
			run.id.into_value(),
			aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND.into_value(),
			json!({"resource":"https://mcp.example/mcp"})
				.to_string()
				.into_value(),
			format!("oauth-{request}").into_value(),
			chrono::Utc::now().into_value(),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	let mut waiting_run = run.clone();
	waiting_run.state =
		aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
			request_id: request,
			answer_by: Some(chrono::Utc::now() + chrono::Duration::hours(24)),
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		}));
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "WAITING")
				.value(Alias::new("pending"), waiting_run.stored_pending().unwrap())
				.and_where(reinhardt::query::ExprTrait::eq(
					Expr::col("id"),
					Expr::value(run.id),
				));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let path = format!("/api/human-requests/{request}/answer");

	// Act / Assert: an ordinary answer cannot claim a connection.
	let (status, _) = common::post(&app, &token, &path, json!({"connected":true})).await;
	assert_eq!(status, 400);
	// Act / Assert: declining is accepted and recorded.
	let (status, body) = common::post(&app, &token, &path, json!({"connected":false})).await;
	assert!(status < 300, "{status} {body}");
	let saved: Option<Value> = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("response"))
			.from(Alias::new("human_requests"))
			.and_where(reinhardt::query::ExprTrait::eq(
				Expr::col("id"),
				Expr::value(request),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(saved, Some(json!({"connected":false})));
}
