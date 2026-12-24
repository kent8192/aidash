//! Durable cross-worker OIDC refresh serialization tests against real
//! PostgreSQL, the self-hosted PostgreSQL Secret Store, and local fixture OIDC
//! HTTP providers (ADR 0007, ADR 0170, ADR 0234). No live credentials are used.
use super::*;
use aidash_application::plan_connections::{
	ClaimOutcome, CommitRefreshOutcome, Owner, Pending, REFRESH_LEASE_SECONDS, RefreshClaim,
};
use aidash_domain::plan_connections::{PlanConnection, State};
use aidash_integrations::chatgpt::{ChatgptAuthorization, ISSUER};
use aidash_server::apps::identity::repositories::secret_store::PostgresStore;
use aidash_server::database::test_root;
use chrono::Duration;
use openidconnect::{
	JsonWebKeyId, PrivateSigningKey,
	core::{CoreJsonWebKeySet, CoreRsaPrivateSigningKey},
};
use reinhardt::test::fixtures::server::TestServerGuard;
use std::sync::atomic::{AtomicUsize, Ordering};

const MASTER_KEY: &str = "43";
const CLIENT_ID: &str = "oaiapp_serialization_fixture";
const ACCOUNT_SUB: &str = "chatgpt-serialization-user";
const OWNER_LOCK: i64 = 159_001;

fn owner() -> Owner {
	Owner {
		tenant: "alpha".into(),
		subject: "alice".into(),
	}
}

fn form_pairs(body: &str) -> BTreeMap<String, String> {
	reqwest::Url::parse(&format!("http://localhost/?{body}"))
		.unwrap()
		.query_pairs()
		.into_owned()
		.collect()
}

struct OidcFixture {
	upstream: TestServerGuard,
	expected_nonce: Arc<Mutex<Option<String>>>,
	refresh_calls: Arc<AtomicUsize>,
}

async fn start_oidc_fixture<F, Fut>(on_refresh: F) -> OidcFixture
where
	F: Fn(usize, BTreeMap<String, String>) -> Fut + Send + Sync + 'static,
	Fut: std::future::Future<Output = ()> + Send + 'static,
{
	let pem = include_str!("../../../execution/tests/fixtures/oidc/signing-test-only.pem");
	let signing =
		CoreRsaPrivateSigningKey::from_pem(pem, Some(JsonWebKeyId::new("plan-ser".into())))
			.unwrap();
	let jwks = json!(CoreJsonWebKeySet::new(vec![signing.as_verification_key()]));
	let refresh_calls = Arc::new(AtomicUsize::new(0));
	let seen_refreshes = refresh_calls.clone();
	let expected_nonce: Arc<Mutex<Option<String>>> = Arc::default();
	let token_nonce = expected_nonce.clone();
	let on_refresh = Arc::new(on_refresh);
	let base_slot: Arc<Mutex<Option<String>>> = Arc::default();
	let discovery_base = base_slot.clone();

	let router = reinhardt::test::stub::StubRouter::new()
		.route(
			"/discovery",
			http::Method::GET,
			common::upstream_fixtures::reply(move |_req: reinhardt::Request| {
				let base = discovery_base.lock().unwrap().clone().unwrap();
				async move {
					reinhardt::Response::ok()
						.with_json(&json!({
							"issuer": ISSUER,
							"token_endpoint": format!("{base}/token"),
							"jwks_uri": format!("{base}/keys"),
							"revocation_endpoint": format!("{base}/revoke")
						}))
						.unwrap()
				}
			}),
		)
		.route(
			"/keys",
			http::Method::GET,
			common::upstream_fixtures::reply(move |_req: reinhardt::Request| {
				let jwks = jwks.clone();
				async move { reinhardt::Response::ok().with_json(&jwks).unwrap() }
			}),
		)
		.route(
			"/token",
			http::Method::POST,
			common::upstream_fixtures::reply(move |req: reinhardt::Request| {
				let body = String::from_utf8_lossy(req.body()).into_owned();
				let form = form_pairs(&body);
				let grant = form.get("grant_type").cloned().unwrap_or_default();
				let seen_refreshes = seen_refreshes.clone();
				let token_nonce = token_nonce.clone();
				let on_refresh = on_refresh.clone();
				async move {
					if grant == "authorization_code" {
						let nonce = token_nonce.lock().unwrap().clone().unwrap();
						let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
						header.kid = Some("plan-ser".into());
						let now = chrono::Utc::now().timestamp();
						let id_token = jsonwebtoken::encode(
							&header,
							&json!({
								"iss": ISSUER,
								"aud": CLIENT_ID,
								"sub": ACCOUNT_SUB,
								"nonce": nonce,
								"exp": now + 300,
							}),
							&jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
						)
						.unwrap();
						reinhardt::Response::ok()
							.with_json(&json!({
								"access_token": "fixture-access-initial",
								"refresh_token": "fixture-refresh-initial",
								"id_token": id_token,
								"expires_in": 3600,
								"scope": SCOPES,
							}))
							.unwrap()
					} else {
						let n = seen_refreshes.fetch_add(1, Ordering::SeqCst) + 1;
						on_refresh(n, form).await;
						reinhardt::Response::ok()
							.with_json(&json!({
								"access_token": format!("fixture-access-rotated-{n}"),
								"refresh_token": format!("fixture-refresh-rotated-{n}"),
								"expires_in": 3600,
								"scope": SCOPES,
							}))
							.unwrap()
					}
				}
			}),
		)
		.route(
			"/revoke",
			http::Method::POST,
			common::upstream_fixtures::reply(|_req: reinhardt::Request| async move {
				reinhardt::Response::ok().with_body("")
			}),
		)
		.into_server_router();

	let upstream = common::upstream_fixtures::upstream(Arc::new(router)).await;
	*base_slot.lock().unwrap() = Some(upstream.url.clone());
	OidcFixture {
		upstream,
		expected_nonce,
		refresh_calls,
	}
}

async fn postgres_service(
	f: &Federation,
	oidc: &OidcFixture,
) -> (Service, Arc<NativeRepository>, Arc<PostgresStore>) {
	let store = Arc::new(
		test_root(async |outside| {
			PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				MASTER_KEY.repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let repo = Arc::new(NativeRepository {
		pool: f.store.control_pool.clone(),
		node: f.store.deployment.to_string(),
	});
	let auth = Arc::new(ChatgptAuthorization::at(
		reqwest::Client::new(),
		format!("{}/discovery", oidc.upstream.url),
		oidc.upstream.url.clone(),
	));
	(
		Service {
			repository: repo.clone(),
			store: store.clone(),
			reader: store.clone(),
			authorization: auth,
		},
		repo,
		store,
	)
}

async fn connect_and_expire(
	fixture: &Fixture,
	oidc: &OidcFixture,
	service: &Service,
) -> PlanConnection {
	let request = aidash_application::plan_connections::begin(
		"urn:uuid:0d5c0e5e-5d5a-4c4b-9a8e-1b2c3d4e5f60",
		1457,
		None,
	)
	.unwrap();
	*oidc.expected_nonce.lock().unwrap() = Some(request.nonce.expose_secret().to_owned());
	let callback = aidash_domain::plan_connections::parse_callback(
		&format!(
			"{}?code=fixture-code&state={}&client_id={CLIENT_ID}",
			request.redirect_uri,
			request.state.expose_secret()
		),
		&request.redirect_uri,
	)
	.unwrap();
	let before = identity_of(&fixture.f, "plan-connection-alice").await;
	test_root(async |outside| {
		service
			.complete(
				outside,
				&owner(),
				before,
				Pending {
					state: request.state.expose_secret(),
					verifier: &request.verifier,
					nonce: request.nonce.expose_secret(),
					redirect_uri: &request.redirect_uri,
					saved_client: None,
				},
				&callback,
				"fixture",
			)
			.await
	})
	.await
	.unwrap();
	let mut row = aidash_server::database::test_root(async |outside| {
		service.repository.read_snapshot(outside, &owner()).await
	})
	.await
	.unwrap()
	.row
	.unwrap();
	let expected_revision = row.revision;
	row.access_expires_at = chrono::Utc::now() - Duration::seconds(1);
	assert!(
		aidash_server::database::test_root(async |outside| service
			.repository
			.save_state(
				outside,
				&owner(),
				expected_revision,
				&row,
				"fixture.expired",
				"fixture",
			)
			.await)
		.await
		.unwrap()
	);
	row
}

async fn claim_row(
	pool: &sqlx::PgPool,
	connection: Uuid,
) -> (String, i64, Option<Uuid>, Option<String>) {
	sqlx::query_as(
		"SELECT state, generation, owner_token, intent_version \
		 FROM plan_connection_refresh_claims WHERE plan_connection_id = $1",
	)
	.bind(connection)
	.fetch_one(pool)
	.await
	.unwrap()
}

/// 1. Two competing instances attempting to refresh simultaneously elect
///    strictly one owner; the loser fails with a retryable conflict without
///    sending a duplicate OIDC refresh request.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn competing_instances_elect_exactly_one_refresh_owner_without_duplicate_refresh(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let gate = Arc::new(ExchangeGate::default());
	let hook_gate = gate.clone();
	let oidc = start_oidc_fixture(move |_, _| {
		let hook_gate = hook_gate.clone();
		async move {
			hook_gate.entered.notify_one();
			hook_gate.resume.notified().await;
		}
	})
	.await;
	let (service_a, _, _) = postgres_service(&fixture.f, &oidc).await;
	let (service_b, _, _) = postgres_service(&fixture.f, &oidc).await;
	let row = connect_and_expire(&fixture, &oidc, &service_a).await;
	let pin = row.pin();

	let first = tokio::spawn(async move {
		test_root(async |outside| service_a.bearer(outside, pin).await).await
	});
	tokio::time::timeout(std::time::Duration::from_secs(15), gate.entered.notified())
		.await
		.unwrap();

	let second = test_root(async |outside| service_b.bearer(outside, pin).await).await;
	assert!(
		matches!(second, Err(Error::Upstream(_))),
		"competing refresh must be refused as busy: {second:?}"
	);
	assert_eq!(oidc.refresh_calls.load(Ordering::SeqCst), 1);

	gate.resume.notify_one();
	let token = first.await.unwrap().unwrap();
	assert_eq!(token.expose_secret(), "fixture-access-rotated-1");
	assert_eq!(oidc.refresh_calls.load(Ordering::SeqCst), 1);

	let (state, generation, owner_token, intent_version) =
		claim_row(fixture.f.store.pool.fixture_driver(), row.id).await;
	assert_eq!(state, "idle");
	assert!(
		generation >= 3,
		"generation must advance monotonically: {generation}"
	);
	assert!(owner_token.is_none());
	assert!(intent_version.is_none());
	fixture.cleanup().await;
}

/// A Secret Store wrapper that aborts after the OIDC provider succeeded and
/// before the rotated token pair is persisted.
struct CrashBeforeRotatedStore {
	inner: Arc<PostgresStore>,
	reached: tokio::sync::Notify,
}

#[async_trait]
impl Store for CrashBeforeRotatedStore {
	fn resource(&self, id: Uuid) -> String {
		self.inner.resource(id)
	}
	async fn create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.inner.create(outside, tenant, id).await
	}
	async fn create_plan(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.inner.create_plan(outside, tenant, id).await
	}
	async fn add_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		value: &SecretString,
	) -> Result<String> {
		if value.expose_secret().contains("fixture-refresh-rotated-1") {
			self.reached.notify_one();
			std::future::pending::<()>().await;
		}
		self.inner
			.add_version(outside, tenant, resource, value)
			.await
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		self.inner.versions(outside, tenant, resource).await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.disable(outside, tenant, version).await
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.destroy(outside, tenant, version).await
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		self.inner.delete(outside, tenant, resource).await
	}
}

/// 2. If the worker crashes after OIDC provider success and before rotated
///    credential storage completes, the expired dispatched claim moves to
///    `uncertain` and never silently authorizes a second refresh.
#[rstest::rstest]
#[tokio::test]
async fn expired_dispatched_claim_after_provider_success_never_silently_refreshes_twice(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let oidc = start_oidc_fixture(|_, _| async {}).await;
	let (mut crashing, _, store) = postgres_service(&fixture.f, &oidc).await;
	let row = connect_and_expire(&fixture, &oidc, &crashing).await;
	let pin = row.pin();

	let crash = Arc::new(CrashBeforeRotatedStore {
		inner: store.clone(),
		reached: Default::default(),
	});
	crashing.store = crash.clone();
	let task = tokio::spawn(async move {
		test_root(async |outside| crashing.bearer(outside, pin).await).await
	});
	tokio::time::timeout(std::time::Duration::from_secs(15), crash.reached.notified())
		.await
		.unwrap();
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	assert_eq!(oidc.refresh_calls.load(Ordering::SeqCst), 1);

	let (state_before, gen_before, owner_before, intent_before) =
		claim_row(fixture.f.store.pool.fixture_driver(), row.id).await;
	assert_eq!(state_before, "dispatched");
	assert!(owner_before.is_some());
	assert!(intent_before.is_some());

	expire_refresh_claim(&fixture.f.store.control_pool, row.id).await;
	let (restarted, _, _) = postgres_service(&fixture.f, &oidc).await;
	for _ in 0..2 {
		let outcome = test_root(async |outside| restarted.bearer(outside, pin).await).await;
		assert!(
			matches!(outcome, Err(Error::Plan(Failure::NeedsReconnection))),
			"expired dispatched claim must require explicit reconnection: {outcome:?}"
		);
	}
	assert_eq!(
		oidc.refresh_calls.load(Ordering::SeqCst),
		1,
		"expired uncertain claim must never send a second refresh"
	);
	let (state_after, gen_after, owner_after, intent_after) =
		claim_row(fixture.f.store.pool.fixture_driver(), row.id).await;
	assert_eq!(state_after, "uncertain");
	assert!(gen_after > gen_before);
	assert!(owner_after.is_none());
	assert_eq!(intent_after, intent_before);
	assert_eq!(
		aidash_server::database::test_root(async |outside| restarted
			.status(outside, &owner())
			.await)
		.await
		.unwrap()
		.unwrap()
		.state,
		State::NeedsReconnection
	);
	fixture.cleanup().await;
}

/// 3. Late writes from a stale owner or stale fencing generation are rejected,
///    and an expired dispatched claim rejects its own late commit while
///    advancing to `uncertain`.
#[rstest::rstest]
#[tokio::test]
async fn stale_owner_and_generation_cannot_overwrite_rotated_credentials(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let oidc = start_oidc_fixture(|_, _| async {}).await;
	let (service, repo, store) = postgres_service(&fixture.f, &oidc).await;
	let row = connect_and_expire(&fixture, &oidc, &service).await;
	let lease = Duration::seconds(REFRESH_LEASE_SECONDS);

	// Acquire claim 1, persist intent, mark dispatched, then let lease expire.
	let ClaimOutcome::Acquired(claim_1) = aidash_server::database::test_root(async |outside| {
		repo.acquire_refresh_claim(outside, &owner(), row.pin(), row.revision, lease)
			.await
	})
	.await
	.unwrap() else {
		panic!("expected to acquire initial claim");
	};
	let intent_1 = aidash_server::database::test_root(async |outside| {
		store
			.add_version(
				outside,
				&row.tenant,
				&row.secret_resource,
				&SecretString::from(r#"{"refresh_intent":{"fixture":1}}"#),
			)
			.await
	})
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| repo
			.mark_refresh_dispatched(outside, &owner(), claim_1, &intent_1, lease)
			.await)
		.await
		.unwrap()
	);
	expire_refresh_claim(&fixture.f.store.control_pool, row.id).await;

	// A late commit from the expired claim itself is rejected and moves to uncertain.
	let mut late_row = row.clone();
	late_row.revision += 1;
	late_row.pinned_version = Some(format!("{}/versions/99", row.secret_resource));
	assert_eq!(
		aidash_server::database::test_root(async |outside| repo
			.commit_refreshed(
				outside,
				&owner(),
				claim_1,
				&intent_1,
				&late_row,
				"plan_connection.refreshed",
				"stale-worker",
			)
			.await)
		.await
		.unwrap(),
		CommitRefreshOutcome::Expired
	);
	let (state, gen_after_expiry, owner_after_expiry, _) =
		claim_row(fixture.f.store.pool.fixture_driver(), row.id).await;
	assert_eq!(state, "uncertain");
	assert!(gen_after_expiry > claim_1.generation);
	assert!(owner_after_expiry.is_none());

	// Even with a different owner token or stale generation, writes are rejected.
	let wrong_owner = RefreshClaim {
		owner: Uuid::new_v4(),
		..claim_1
	};
	assert_eq!(
		aidash_server::database::test_root(async |outside| repo
			.commit_refreshed(
				outside,
				&owner(),
				wrong_owner,
				&intent_1,
				&late_row,
				"plan_connection.refreshed",
				"stale-worker",
			)
			.await)
		.await
		.unwrap(),
		CommitRefreshOutcome::Stale
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| repo
			.commit_refreshed(
				outside,
				&owner(),
				claim_1,
				&intent_1,
				&late_row,
				"plan_connection.refreshed",
				"stale-worker",
			)
			.await)
		.await
		.unwrap(),
		CommitRefreshOutcome::Stale
	);
	assert!(
		!aidash_server::database::test_root(async |outside| repo
			.mark_refresh_dispatched(outside, &owner(), claim_1, &intent_1, lease)
			.await)
		.await
		.unwrap()
	);
	assert!(
		!aidash_server::database::test_root(async |outside| repo
			.release_refresh_claim(outside, &owner(), claim_1, Some(intent_1))
			.await)
		.await
		.unwrap()
	);

	let current = aidash_server::database::test_root(async |outside| {
		repo.read_snapshot(outside, &owner()).await
	})
	.await
	.unwrap()
	.row
	.unwrap();
	assert_eq!(current.revision, row.revision);
	assert_eq!(current.pinned_version, row.pinned_version);
	let (_, gen_final, _, _) = claim_row(fixture.f.store.pool.fixture_driver(), row.id).await;
	assert_eq!(gen_final, gen_after_expiry);
	fixture.cleanup().await;
}

/// A disconnect holds the same durable claim: while its lease lasts no refresh
/// starts and no reconnection commits, a retried disconnect joins it, and it
/// deletes nothing once the connection moved on.
#[rstest::rstest]
#[tokio::test]
async fn a_disconnect_keeps_refreshes_and_reconnections_from_committing(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let oidc = start_oidc_fixture(|_, _| async {}).await;
	let (service, repo, _) = postgres_service(&fixture.f, &oidc).await;
	let row = connect_and_expire(&fixture, &oidc, &service).await;
	let identity = identity_of(&fixture.f, "plan-connection-alice").await;
	let generation = |snapshot: aidash_application::plan_connections::Snapshot| {
		snapshot.claim.map_or(1, |claim| claim.generation())
	};
	let before = generation(
		aidash_server::database::test_root(async |outside| {
			repo.read_snapshot(outside, &owner()).await
		})
		.await
		.unwrap(),
	);
	let mut renewed = row.clone();
	renewed.revision += 1;

	let ending = aidash_server::database::test_root(async |outside| {
		repo.begin_disconnect(outside, &owner(), row.revision).await
	})
	.await
	.unwrap()
	.unwrap();
	let retried = aidash_server::database::test_root(async |outside| {
		repo.begin_disconnect(outside, &owner(), row.revision).await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(retried.claim, ending.claim);
	assert_eq!(
		aidash_server::database::test_root(async |outside| repo
			.acquire_refresh_claim(
				outside,
				&owner(),
				row.pin(),
				row.revision,
				Duration::seconds(REFRESH_LEASE_SECONDS),
			)
			.await)
		.await
		.unwrap(),
		ClaimOutcome::Busy
	);
	// Neither a reconnection that saw the disconnect nor one that did not.
	for seen in [before, ending.claim.generation] {
		assert!(matches!(
			aidash_server::database::test_root(async |outside| repo
				.save_reconnected(
					outside,
					&owner(),
					identity,
					row.revision,
					seen,
					&renewed,
					"plan_connection.reconnected",
					"fixture",
				)
				.await)
			.await,
			Err(Error::Conflict(_))
		));
	}
	aidash_server::database::test_root(async |outside| {
		repo.extend_ending(outside, &owner(), ending.claim).await
	})
	.await
	.unwrap();

	// An expired lease is not renewed, and a retried disconnect does not
	// revive its generation: a reconnection may have seen it expire.
	expire_refresh_claim(&fixture.f.store.control_pool, row.id).await;
	assert!(matches!(
		aidash_server::database::test_root(async |outside| repo
			.extend_ending(outside, &owner(), ending.claim)
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	let expired = ending;
	let ending = aidash_server::database::test_root(async |outside| {
		repo.begin_disconnect(outside, &owner(), row.revision).await
	})
	.await
	.unwrap()
	.unwrap();
	assert!(ending.claim.generation > expired.claim.generation);

	// The disconnect failed and gave up. A reconnection that began before it
	// may pin a version it deleted; one that begins now need not wait.
	aidash_server::database::test_root(async |outside| {
		repo.release_ending(outside, &owner(), ending.claim).await
	})
	.await
	.unwrap();
	assert_eq!(
		claim_row(fixture.f.store.pool.fixture_driver(), row.id)
			.await
			.0,
		"uncertain"
	);
	assert!(matches!(
		aidash_server::database::test_root(async |outside| repo
			.save_reconnected(
				outside,
				&owner(),
				identity,
				row.revision,
				before,
				&renewed,
				"plan_connection.reconnected",
				"fixture",
			)
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	let after = generation(
		aidash_server::database::test_root(async |outside| {
			repo.read_snapshot(outside, &owner()).await
		})
		.await
		.unwrap(),
	);
	aidash_server::database::test_root(async |outside| {
		repo.save_reconnected(
			outside,
			&owner(),
			identity,
			row.revision,
			after,
			&renewed,
			"plan_connection.reconnected",
			"fixture",
		)
		.await
	})
	.await
	.unwrap();
	assert!(matches!(
		aidash_server::database::test_root(async |outside| repo
			.extend_ending(outside, &owner(), ending.claim)
			.await)
		.await,
		Err(Error::Conflict(_))
	));
	fixture.cleanup().await;
}

/// 4. During the OIDC HTTP refresh call, no database transaction is open,
///    row locks and advisory locks are released, and the `dispatched` claim is
///    already durably committed and visible from another PostgreSQL session.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oidc_http_refresh_runs_with_no_open_database_transaction(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let pool = fixture.f.store.pool.fixture_driver().clone();
	let schema = fixture.schema.clone();
	let conn_id_slot: Arc<Mutex<Option<Uuid>>> = Arc::default();
	let hook_conn = conn_id_slot.clone();
	let hook_pool = pool.clone();
	let hook_schema = schema.clone();
	let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let hook_observed = observed.clone();

	let oidc = start_oidc_fixture(move |_, _| {
		let hook_conn = hook_conn.clone();
		let hook_pool = hook_pool.clone();
		let hook_schema = hook_schema.clone();
		let hook_observed = hook_observed.clone();
		async move {
			let conn_id = hook_conn.lock().unwrap().unwrap();
			// Dispatched claim must already be committed and visible externally.
			let (state, _, owner_token, intent_version) = claim_row(&hook_pool, conn_id).await;
			assert_eq!(state, "dispatched");
			assert!(owner_token.is_some());
			assert!(intent_version.is_some());

			// No session may sit idle in a transaction while OIDC HTTP is in flight.
			let idle: Vec<Option<String>> = sqlx::query_scalar(
				"SELECT application_name FROM pg_stat_activity \
				 WHERE datname = $1 AND state = 'idle in transaction'",
			)
			.bind(&hook_schema)
			.fetch_all(&hook_pool)
			.await
			.unwrap();
			assert!(
				idle.is_empty(),
				"open transaction during OIDC HTTP: {idle:?}"
			);

			// Both row locks must be immediately acquirable without blocking.
			let mut probe = hook_pool.begin().await.unwrap();
			sqlx::query("SELECT 1 FROM plan_connections WHERE id = $1 FOR UPDATE NOWAIT")
				.bind(conn_id)
				.execute(&mut *probe)
				.await
				.expect("plan_connections row must not be locked during OIDC HTTP");
			sqlx::query(
				"SELECT 1 FROM plan_connection_refresh_claims \
				 WHERE plan_connection_id = $1 FOR UPDATE NOWAIT",
			)
			.bind(conn_id)
			.execute(&mut *probe)
			.await
			.expect("refresh claim row must not be locked during OIDC HTTP");
			probe.rollback().await.unwrap();

			// Owner advisory lock must not be held during OIDC HTTP.
			let key = serde_json::json!(["alpha", "alice"]).to_string();
			let advisory_held: bool = sqlx::query_scalar(
				"SELECT EXISTS ( \
				   SELECT 1 FROM pg_locks \
				   WHERE locktype = 'advisory' AND granted \
				     AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
				     AND classid = ((hashtextextended($1, $2) >> 32) & 4294967295)::oid \
				     AND objid = (hashtextextended($1, $2) & 4294967295)::oid \
				 )",
			)
			.bind(key)
			.bind(OWNER_LOCK)
			.fetch_one(&hook_pool)
			.await
			.unwrap();
			assert!(
				!advisory_held,
				"owner advisory lock must not be held during OIDC HTTP"
			);

			tokio::time::sleep(std::time::Duration::from_millis(600)).await;
			let still_idle: Vec<Option<String>> = sqlx::query_scalar(
				"SELECT application_name FROM pg_stat_activity \
				 WHERE datname = $1 AND state = 'idle in transaction' \
				   AND state_change < now() - interval '500 milliseconds'",
			)
			.bind(&hook_schema)
			.fetch_all(&hook_pool)
			.await
			.unwrap();
			assert!(
				still_idle.is_empty(),
				"transaction stayed open during OIDC HTTP wait: {still_idle:?}"
			);
			hook_observed.store(true, Ordering::SeqCst);
		}
	})
	.await;

	let (service, _, _) = postgres_service(&fixture.f, &oidc).await;
	let row = connect_and_expire(&fixture, &oidc, &service).await;
	*conn_id_slot.lock().unwrap() = Some(row.id);
	let pin = row.pin();

	let token = aidash_server::database::run_owner(aidash_server::database::run_root(
		async move |outside| service.bearer(outside, pin).await,
	))
	.await
	.unwrap();
	assert_eq!(token.expose_secret(), "fixture-access-rotated-1");
	assert!(observed.load(Ordering::SeqCst));
	assert_eq!(oidc.refresh_calls.load(Ordering::SeqCst), 1);
	fixture.cleanup().await;
}
