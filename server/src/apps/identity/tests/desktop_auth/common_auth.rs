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

#[derive(Clone)]
struct AuthenticationPeer {
	source: Uuid,
	account: Uuid,
	browser: Uuid,
	desktop: Uuid,
	browser_expired: Arc<AtomicBool>,
	global_logout: Arc<AtomicBool>,
	method_count_reads: Arc<AtomicUsize>,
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

// The administrator's grant ends while the authentication service restores the
// source. The restoration must be undone there, also when that fails at first.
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
