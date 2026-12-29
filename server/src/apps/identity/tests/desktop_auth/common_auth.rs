use super::*;
use aidash_integrations::authentication::{
	Client, Settings,
	proto::{
		self,
		authentication_validity_server::{AuthenticationValidity, AuthenticationValidityServer},
		session_revocation_server::{SessionRevocation, SessionRevocationServer},
		source_lifecycle_server::{SourceLifecycle, SourceLifecycleServer},
	},
};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use reinhardt::grpc::{
	GrpcServerTlsConfig,
	tonic::{self, Request, Response, Status},
};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio_stream::wrappers::TcpListenerStream;

/// Signals that an interactive call started, and what lets it answer.
type InteractiveBarrier = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
#[derive(Clone)]
struct AuthenticationPeer {
	source: Uuid,
	account: Uuid,
	browser: Uuid,
	desktop: Uuid,
	browser_expired: Arc<AtomicBool>,
	global_logout: Arc<AtomicBool>,
	method_count_reads: Arc<AtomicUsize>,
	interactive_calls: Arc<AtomicUsize>,
	interactive_barrier: Arc<std::sync::Mutex<Option<InteractiveBarrier>>>,
	lifecycle: Arc<std::sync::Mutex<Lifecycle>>,
}
#[derive(Default)]
struct Lifecycle {
	/// Ends every Deployment Administrator grant while a restoration is made.
	revoke: Option<sqlx::PgPool>,
	unavailable_withdrawals: usize,
	restored: Vec<(String, String)>,
	withdrawn: Vec<(String, String)>,
}
impl AuthenticationPeer {
	fn new(source: Uuid) -> Self {
		Self {
			source,
			account: Uuid::new_v4(),
			browser: Uuid::new_v4(),
			desktop: Uuid::new_v4(),
			browser_expired: Arc::new(false.into()),
			global_logout: Arc::new(false.into()),
			method_count_reads: Arc::new(AtomicUsize::new(0)),
			interactive_calls: Arc::new(AtomicUsize::new(0)),
			interactive_barrier: Default::default(),
			lifecycle: Default::default(),
		}
	}
	fn validity(&self, active: bool) -> proto::ValidityResponse {
		proto::ValidityResponse {
			active,
			reason: if active { "" } else { "session_invalid" }.into(),
			source_identity_id: self.source.to_string(),
			account_id: self.account.to_string(),
			source_issuer: "https://accounts.google.com".into(),
			source_subject: "desktop-fixture".into(),
			suspension_epoch: Some(0),
			source_disable_epoch: 0,
			resumable_suspension_epochs: Vec::new(),
			usable_sign_in_method_count: None,
		}
	}
}
#[tonic::async_trait]
impl AuthenticationValidity for AuthenticationPeer {
	async fn validate_interactive(
		&self,
		request: Request<proto::ValidateInteractiveRequest>,
	) -> Result<Response<proto::ValidityResponse>, Status> {
		let request = request.into_inner();
		let session = Uuid::parse_str(&request.product_session_id).unwrap();
		assert_eq!(request.external_identity_id, self.source.to_string());
		assert_eq!(request.product_client_id, "fixture");
		self.interactive_calls.fetch_add(1, Ordering::SeqCst);
		let barrier = self.interactive_barrier.lock().unwrap().take();
		if let Some((started, release)) = barrier {
			started.notify_one();
			release.notified().await;
		}
		let active = !self.global_logout.load(Ordering::SeqCst)
			&& (session == self.desktop
				|| (session == self.browser && !self.browser_expired.load(Ordering::SeqCst)));
		let mut validity = self.validity(active);
		if request.include_sign_in_method_count && active {
			if self.method_count_reads.fetch_add(1, Ordering::SeqCst) == 0 {
				return Err(Status::unavailable("private fixture failure"));
			}
			validity.usable_sign_in_method_count = Some(1);
		}
		Ok(Response::new(validity))
	}
	async fn validate_origin(
		&self,
		_: Request<proto::ValidateOriginRequest>,
	) -> Result<Response<proto::ValidityResponse>, Status> {
		Ok(Response::new(self.validity(true)))
	}
}
#[tonic::async_trait]
impl SessionRevocation for AuthenticationPeer {
	async fn revoke_product_session(
		&self,
		_: Request<proto::RevokeProductSessionRequest>,
	) -> Result<Response<proto::RevocationResponse>, Status> {
		panic!("ordinary browser logout must stay local and keep the independent Desktop session");
	}
	async fn revoke_all_sessions(
		&self,
		request: Request<proto::RevokeAllSessionsRequest>,
	) -> Result<Response<proto::RevocationResponse>, Status> {
		assert_eq!(
			request.into_inner().product_session_id,
			self.desktop.to_string()
		);
		self.global_logout.store(true, Ordering::SeqCst);
		Ok(Response::new(proto::RevocationResponse { completed: true }))
	}
	async fn create_desktop_session(
		&self,
		request: Request<proto::CreateDesktopSessionRequest>,
	) -> Result<Response<proto::DesktopSessionResponse>, Status> {
		let request = request.into_inner();
		assert_eq!(request.browser_session_id, self.browser.to_string());
		assert_eq!(request.product_client_id, "fixture");
		assert!(Uuid::parse_str(&request.device_id).is_ok());
		assert_eq!(request.absolute_seconds, 7_776_000);
		assert_eq!(request.idle_seconds, 2_592_000);
		Ok(Response::new(proto::DesktopSessionResponse {
			product_session_id: self.desktop.to_string(),
			source_identity_id: self.source.to_string(),
			account_id: self.account.to_string(),
		}))
	}
}
#[tonic::async_trait]
impl SourceLifecycle for AuthenticationPeer {
	async fn restore_identity(
		&self,
		request: Request<proto::RestoreIdentityRequest>,
	) -> Result<Response<proto::RevocationResponse>, Status> {
		let request = request.into_inner();
		let revoke = self.lifecycle.lock().unwrap().revoke.clone();
		if let Some(pool) = revoke {
			sqlx::query("UPDATE dashboard_deployment_administrator_grants SET enabled = false")
				.execute(&pool)
				.await
				.unwrap();
		}
		self.lifecycle
			.lock()
			.unwrap()
			.restored
			.push((request.external_identity_id, request.restoration_id));
		Ok(Response::new(proto::RevocationResponse { completed: true }))
	}
	async fn withdraw_restoration(
		&self,
		request: Request<proto::WithdrawRestorationRequest>,
	) -> Result<Response<proto::RevocationResponse>, Status> {
		let request = request.into_inner();
		let mut lifecycle = self.lifecycle.lock().unwrap();
		if lifecycle.unavailable_withdrawals > 0 {
			lifecycle.unavailable_withdrawals -= 1;
			return Err(Status::unavailable("private fixture failure"));
		}
		lifecycle
			.withdrawn
			.push((request.external_identity_id, request.restoration_id));
		Ok(Response::new(proto::RevocationResponse { completed: true }))
	}
}
struct RpcServer(tokio::task::JoinHandle<Result<(), tonic::transport::Error>>);
impl Drop for RpcServer {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// Serves `peer` over mTLS as the common authentication service of `f`, and
/// makes the fixture's browser session one of its sessions.
async fn attach(
	f: &mut aidash_server::federation::Federation,
	peer: &AuthenticationPeer,
) -> RpcServer {
	let update = Query::update()
		.table(Alias::new("dashboard_sessions"))
		.value(Alias::new("provider_sid"), peer.browser.to_string())
		.to_string(PostgresQueryBuilder);
	sqlx::query(&update)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	let mut params = CertificateParams::default();
	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	let key = KeyPair::generate().unwrap();
	let ca = params.self_signed(&key).unwrap().pem();
	let issuer = Issuer::new(params, key);
	let leaf = |server| {
		let mut params = CertificateParams::new(vec!["authentication.internal".into()]).unwrap();
		params.extended_key_usages = vec![if server {
			ExtendedKeyUsagePurpose::ServerAuth
		} else {
			ExtendedKeyUsagePurpose::ClientAuth
		}];
		let key = KeyPair::generate().unwrap();
		(
			params.signed_by(&key, &issuer).unwrap().pem(),
			key.serialize_pem(),
		)
	};
	let (cert, key) = leaf(true);
	let mut server = GrpcServerTlsConfig::new(cert, key, ca.clone())
		.configure(tonic::transport::Server::builder())
		.unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("https://{}", listener.local_addr().unwrap());
	let rpc = RpcServer(tokio::spawn(
		server
			.add_service(AuthenticationValidityServer::new(peer.clone()))
			.add_service(SessionRevocationServer::new(peer.clone()))
			.add_service(SourceLifecycleServer::new(peer.clone()))
			.serve_with_incoming(TcpListenerStream::new(listener)),
	));
	let (cert, key) = leaf(false);
	f.config.common_auth = Some(Arc::new(
		Client::new(Settings {
			endpoint,
			server_domain: "authentication.internal".into(),
			ca_certificate: ca.into_bytes(),
			client_certificate: cert.into_bytes(),
			client_private_key: key.into_bytes(),
			product_client_id: "fixture".into(),
		})
		.unwrap(),
	));
	f.config.common_issuers = Some(
		aidash_server::apps::identity::serializers::settings::CommonAuthSettings {
			grpc_endpoint: "https://authentication.internal".into(),
			server_domain: "authentication.internal".into(),
			ca_certificate_file: "fixture-ca".into(),
			client_certificate_file: "fixture-client".into(),
			client_private_key_file: "fixture-key".into(),
			validity_cache_seconds: 30,
			source_issuers: [("https://accounts.google.com".into(), String::new())].into(),
		},
	);
	f.store = f
		.store
		.clone()
		.with_dashboard_policy(f.config.dashboard_policy());
	rpc
}

// The Cloud broker must save the newly issued common-auth Desktop session,
// rather than silently coupling its 90-day lifetime to the browser's 12 hours.
#[rstest::rstest]
#[tokio::test]
async fn common_auth_desktop_keeps_its_own_session_after_browser_logout_and_expiry(
	#[from(desktop_runtime)] runtime: common::RuntimeFuture,
) {
	let owner = runtime.await;
	let (mut f, url, schema) = owner.parts();
	let source: Uuid =
		sqlx::query_scalar("SELECT identity_id FROM dashboard_sessions WHERE NOT desktop")
			.fetch_one(f.store.pool.driver())
			.await
			.unwrap();
	let peer = AuthenticationPeer::new(source);
	let _server = attach(&mut f, &peer).await;
	let mut app = common::application(f.clone()).await;
	// The broker assertions observe each redirect, as desktop_fixture does.
	// A network client follows the anonymous redirect into the upstream login.
	let client = reinhardt::test::APIClient::from_handler(app.native_router());
	client.cleanup().await;
	app.api_http = Arc::new(client);
	let tokens = login(&app).await;
	let (saved, absolute): (String, i64) = sqlx::query_as("SELECT provider_sid, extract(epoch FROM expires_at-created_at)::bigint FROM dashboard_sessions WHERE desktop")
		.fetch_one(f.store.pool.driver()).await.unwrap();
	assert_eq!(saved, peer.desktop.to_string());
	assert_eq!(absolute, 7_776_000);
	assert_eq!(
		request(
			&app,
			"POST",
			"/auth/logout",
			&[
				("cookie", COOKIE),
				("origin", ORIGIN),
				("x-aidash-csrf", "desktop-csrf")
			],
			String::new()
		)
		.await
		.status(),
		StatusCode::NO_CONTENT
	);
	peer.browser_expired.store(true, Ordering::SeqCst);
	let session = async || {
		json_response(
			bearer(&app, "GET", "/auth/session", &tokens["access_token"]).await,
			200,
		)
		.await
	};
	let outage = session().await;
	assert!(outage.get("sign_in_method_prompt").is_none(), "{outage}");
	let prompt = &session().await["sign_in_method_prompt"];
	assert_eq!(prompt["identity_id"], json!(source));
	assert_eq!(
		prompt["account_url"],
		"https://accounts.google.com/settings/account"
	);
	assert_eq!(session().await["sign_in_method_prompt"], *prompt);
	assert_eq!(peer.method_count_reads.load(Ordering::SeqCst), 2);
	assert_eq!(
		bearer(&app, "POST", "/auth/logout-all", &tokens["access_token"])
			.await
			.status(),
		StatusCode::NO_CONTENT
	);
	assert!(peer.global_logout.load(Ordering::SeqCst));
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &tokens["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::kept(false)]
#[case::revoked(true)]
#[tokio::test]
async fn a_restoration_is_withdrawn_when_its_administrator_is_revoked_meanwhile(
	#[from(desktop_runtime)] runtime: common::RuntimeFuture,
	#[case] revoked: bool,
) {
	let owner = runtime.await;
	let (mut f, url, schema) = owner.parts();
	let source: Uuid = sqlx::query_scalar("SELECT identity_id FROM dashboard_sessions")
		.fetch_one(f.store.pool.driver())
		.await
		.unwrap();
	let target = Uuid::new_v4();
	sqlx::query("INSERT INTO dashboard_identities (id, issuer, subject, disabled_at) VALUES ($1, 'https://accounts.google.com', 'stopped-fixture', clock_timestamp())")
		.bind(target)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	let peer = AuthenticationPeer::new(source);
	{
		let mut lifecycle = peer.lifecycle.lock().unwrap();
		lifecycle.revoke = revoked.then(|| f.store.pool.driver().clone());
		lifecycle.unavailable_withdrawals = 1;
	}
	let _server = attach(&mut f, &peer).await;
	let app = common::application(f.clone()).await;
	let restored = request(
		&app,
		"POST",
		&format!("/api/dashboard/identities/{target}/restore"),
		&[
			("cookie", COOKIE),
			("origin", ORIGIN),
			("x-aidash-csrf", "desktop-csrf"),
			("x-aidash-context", "deployment_administrator"),
		],
		String::new(),
	)
	.await;
	let expected = if revoked {
		StatusCode::FORBIDDEN
	} else {
		StatusCode::NO_CONTENT
	};
	assert_eq!(restored.status(), expected);
	let unsettled = async || -> i64 {
		sqlx::query_scalar("SELECT count(*) FROM identity_restorations")
			.fetch_one(f.store.pool.driver())
			.await
			.unwrap()
	};
	assert_eq!(unsettled().await, i64::from(revoked));

	// The first withdrawal failed; a later pass makes it from the record.
	sqlx::query("UPDATE identity_restorations SET settle_at = clock_timestamp()")
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			aidash_server::dashboard_auth::settle_restorations(outside, &f).await
		})
		.await
		.unwrap(),
		0
	);

	assert_eq!(unsettled().await, 0);
	let disabled: bool = sqlx::query_scalar(
		"SELECT disabled_at IS NOT NULL FROM dashboard_identities WHERE id = $1",
	)
	.bind(target)
	.fetch_one(f.store.pool.driver())
	.await
	.unwrap();
	assert_eq!(disabled, revoked);
	{
		let lifecycle = peer.lifecycle.lock().unwrap();
		assert_eq!(lifecycle.restored.len(), 1);
		assert_eq!(lifecycle.restored[0].0, target.to_string());
		let withdrawn = if revoked {
			&lifecycle.restored[..]
		} else {
			&[]
		};
		assert_eq!(lifecycle.withdrawn, withdrawn);
	}
	common::cleanup(f, &url, &schema).await;
}

async fn post_admin_invitation(
	app: &common::TestApplication,
	tenant: &str,
	desktop_access_token: Option<&str>,
) -> reinhardt::test::TestResponse {
	let path = format!("/api/tenants/{tenant}/invitations");
	match desktop_access_token {
		Some(token) => {
			let authorization = format!("Bearer {token}");
			request(
				app,
				"POST",
				&path,
				&[
					("authorization", authorization.as_str()),
					("x-aidash-context", "deployment_administrator"),
					("content-type", "application/json"),
				],
				"{}".to_owned(),
			)
			.await
		}
		None => {
			request(
				app,
				"POST",
				&path,
				&[
					("cookie", COOKIE),
					("origin", ORIGIN),
					("x-aidash-csrf", "desktop-csrf"),
					("x-aidash-context", "deployment_administrator"),
					("content-type", "application/json"),
				],
				"{}".to_owned(),
			)
			.await
		}
	}
}

async fn setup_admin_http_route(
	runtime: common::RuntimeFuture,
	desktop: bool,
) -> (
	aidash_server::federation::Federation,
	String,
	String,
	Uuid,
	Uuid,
	String,
	Option<String>,
	AuthenticationPeer,
	RpcServer,
	common::TestApplication,
) {
	let owner = runtime.await;
	let (mut f, url, schema) = owner.parts();
	f.config.tenancy.invitations = true;
	let source: Uuid =
		sqlx::query_scalar("SELECT identity_id FROM dashboard_sessions WHERE NOT desktop")
			.fetch_one(f.store.pool.driver())
			.await
			.unwrap();
	let peer = AuthenticationPeer::new(source);
	let server = attach(&mut f, &peer).await;
	let mut app = common::application(f.clone()).await;
	let desktop_access_token = if desktop {
		let client = reinhardt::test::APIClient::from_handler(app.native_router());
		client.cleanup().await;
		app.api_http = Arc::new(client);
		let tokens = login(&app).await;
		Some(tokens["access_token"].as_str().unwrap().to_owned())
	} else {
		None
	};
	let session_id: Uuid = sqlx::query_scalar(
		"SELECT id FROM dashboard_sessions WHERE desktop = $1 ORDER BY created_at DESC LIMIT 1",
	)
	.bind(desktop)
	.fetch_one(f.store.pool.driver())
	.await
	.unwrap();
	let created = json_response(
		request(
			&app,
			"POST",
			"/api/tenants",
			&[
				("cookie", COOKIE),
				("origin", ORIGIN),
				("x-aidash-csrf", "desktop-csrf"),
				("x-aidash-context", "deployment_administrator"),
				("content-type", "application/json"),
			],
			json!({"label": "Admin Barrier Tenant"}).to_string(),
		)
		.await,
		201,
	)
	.await;
	let tenant = created["name"].as_str().unwrap().to_owned();
	(
		f,
		url,
		schema,
		source,
		session_id,
		tenant,
		desktop_access_token,
		peer,
		server,
		app,
	)
}

// #2215 + ADR 0234: an authenticated browser or desktop administrator HTTP
// write runs the upstream session validation RPC outside local DB locks.
// Revoking the real Deployment Administrator grant on a separate physical DB
// task while the first RPC is held commits without blocking, and releasing the
// RPC denies the write with zero persisted side effects and exactly one RPC.
#[rstest::rstest]
#[case::browser(false)]
#[case::desktop(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn administrator_http_write_holds_no_grant_lock_during_upstream_rpc(
	#[from(desktop_runtime)] runtime: common::RuntimeFuture,
	#[case] desktop: bool,
) {
	use aidash_application::tenancy::TenancyScope;
	use aidash_server::apps::identity::models::DashboardDeploymentAdministratorGrant as Grant;
	use reinhardt::db::orm::Model as _;

	let (f, url, schema, source, _session_id, tenant, desktop_token, peer, _server, app) =
		setup_admin_http_route(runtime, desktop).await;

	// Positive control: the exact same route succeeds and invokes exactly one
	// interactive upstream RPC (the write transaction does not repeat the RPC).
	peer.interactive_calls.store(0, Ordering::SeqCst);
	let baseline = post_admin_invitation(&app, &tenant, desktop_token.as_deref()).await;
	assert_eq!(baseline.status(), StatusCode::CREATED);
	assert_eq!(peer.interactive_calls.load(Ordering::SeqCst), 1);
	let invitations_count = || async {
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tenant_invitations WHERE tenant = $1")
			.bind(&tenant)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	assert_eq!(invitations_count().await, 1);

	// Hold the first upstream validate_interactive RPC and revoke the real
	// grant on a separate physical DB task before releasing.
	peer.interactive_calls.store(0, Ordering::SeqCst);
	let started = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*peer.interactive_barrier.lock().unwrap() = Some((Arc::clone(&started), Arc::clone(&release)));

	let req_app = app.clone();
	let req_tenant = tenant.clone();
	let req_token = desktop_token.clone();
	let http_task = tokio::spawn(async move {
		post_admin_invitation(&req_app, &req_tenant, req_token.as_deref()).await
	});

	let revoke_pool = f.store.pool.clone();
	let revoke_task = tokio::spawn(async move {
		started.notified().await;
		revoke_pool
			.atomic(&TenancyScope::NoTenant, async |tx| {
				Grant::objects()
					.filter(Grant::field_identity_id().eq(source))
					.update_fields_with_conn(tx, [(Grant::field_enabled(), false)])
					.await?;
				Grant::objects()
					.filter(Grant::field_identity_id().eq(source))
					.update_fields_with_conn(tx, [(Grant::field_revision(), 2_i64)])
					.await?;
				Ok(())
			})
			.await
			.unwrap();
		release.notify_one();
	});

	let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		revoke_task.await.unwrap();
		http_task.await.unwrap()
	})
	.await
	.expect("held upstream RPC and separate grant revocation must not deadlock");

	assert_eq!(response.status(), StatusCode::FORBIDDEN);
	assert_eq!(invitations_count().await, 1);
	assert_eq!(peer.interactive_calls.load(Ordering::SeqCst), 1);

	common::cleanup(f, &url, &schema).await;
}

// #2215 + ADR 0234: after upstream admission and HTTP middleware succeed,
// BrowserOrigin::require_deployment_administrator still rechecks the local
// persisted session under lock without repeating the upstream RPC. Holding a
// FOR UPDATE lock on dashboard_deployment_administrator_grants pauses the
// write transaction strictly after upstream admission (which only runs plain
// SELECTs on the grant table) and right before session.current_local(tx, true).
#[rstest::rstest]
#[case::browser(false)]
#[case::desktop(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn administrator_http_write_rechecks_local_session_at_write_gate_without_repeating_rpc(
	#[from(desktop_runtime)] runtime: common::RuntimeFuture,
	#[case] desktop: bool,
) {
	use aidash_application::tenancy::{TEST_FIXTURE, TenancyScope};
	use aidash_server::apps::identity::models::DashboardSession;
	use reinhardt::db::orm::Model as _;

	let (f, url, schema, source, session_id, tenant, desktop_token, peer, _server, app) =
		setup_admin_http_route(runtime, desktop).await;

	// Positive control: prove the authenticated write succeeds with 1 RPC.
	peer.interactive_calls.store(0, Ordering::SeqCst);
	let baseline = post_admin_invitation(&app, &tenant, desktop_token.as_deref()).await;
	assert_eq!(baseline.status(), StatusCode::CREATED);
	assert_eq!(peer.interactive_calls.load(Ordering::SeqCst), 1);
	let invitations_count = || async {
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tenant_invitations WHERE tenant = $1")
			.bind(&tenant)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	assert_eq!(invitations_count().await, 1);

	// Hold FOR UPDATE on the administrator grant row so upstream admission and
	// HTTP middleware complete (MVCC SELECTs), then the write transaction
	// blocks inside BrowserOrigin::require_deployment_administrator right
	// before session.current_local(tx, true).
	peer.interactive_calls.store(0, Ordering::SeqCst);
	let mut barrier_tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let barrier_pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(&mut *barrier_tx)
		.await
		.unwrap();
	let locked: Uuid = aidash_server::database::lock_order::scalar_one(
		&mut *barrier_tx,
		aidash_server::database::lock_order::LockResource::DashboardDeploymentAdministratorGrants,
		vec![aidash_server::database::lock_order::LockKey::Uuid(source)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("identity_id"))
			.from(Alias::new("dashboard_deployment_administrator_grants"))
			.and_where(Expr::col("identity_id").eq(Expr::value(source)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(locked, source);

	let req_app = app.clone();
	let req_tenant = tenant.clone();
	let req_token = desktop_token.clone();
	let http_task = tokio::spawn(async move {
		post_admin_invitation(&req_app, &req_tenant, req_token.as_deref()).await
	});

	let driver = f.store.pool.driver().clone();
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			let blocked: i64 = sqlx::query_scalar(
				"SELECT count(*) FROM pg_stat_activity \
				 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))",
			)
			.bind(barrier_pid)
			.fetch_one(&driver)
			.await
			.unwrap();
			if blocked > 0 {
				return;
			}
			tokio::time::sleep(std::time::Duration::from_millis(15)).await;
		}
	})
	.await
	.expect("write transaction must block at local grant gate after upstream admission");

	// Upstream admission already completed exactly one interactive RPC; now
	// revoke the persisted local session on a separate DB transaction before
	// releasing the write-gate barrier.
	assert_eq!(peer.interactive_calls.load(Ordering::SeqCst), 1);
	f.store
		.pool
		.atomic(&TenancyScope::NoTenant, async |tx| {
			DashboardSession::objects()
				.filter(DashboardSession::field_id().eq(session_id))
				.update_fields_with_conn(
					tx,
					[(
						DashboardSession::field_revoked_at(),
						Some(chrono::Utc::now()),
					)],
				)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
	barrier_tx.rollback().await.unwrap();

	let response = tokio::time::timeout(std::time::Duration::from_secs(10), http_task)
		.await
		.expect("administrator write must finish once barrier releases")
		.unwrap();

	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
	assert_eq!(invitations_count().await, 1);
	assert_eq!(peer.interactive_calls.load(Ordering::SeqCst), 1);

	common::cleanup(f, &url, &schema).await;
}
