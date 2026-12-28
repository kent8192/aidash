//! The Execution Pod's Egress gateway against PostgreSQL, the production
//! Scratch Space API and loopback stand-ins for the hosts it reaches (ADR 0054,
//! ADR 0111, ADR 0112, ADR 0136; Tenant Secrets through the gateway: ADR 0051,
//! ADR 0095).
//!
//! The gateway dials only public addresses on port 443 or 80. These tests start
//! it through `serve_with_test_upstreams`, a `test-support` entry point that
//! sends named hosts to loopback servers and trusts a test CA, so forwarding,
//! debits, records and stops run as in production. One test starts it through
//! the production `serve_with_scopes`, where nothing is routed.
#![allow(clippy::disallowed_methods)] // Fixtures and assertions read egress rows outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::endpoint as endpoint_fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[allow(unused_imports)]
use aidash_server_test_support::secret_attachment;

use aidash_application::egress::{EgressScopes, ExternalAdmission};
use aidash_application::tenant_secrets::{
	Put, SecretCallGrant, SecretCalls, SecretRoute, Service as SecretService,
};
use aidash_domain::scratch::{HostAllowlist, ScratchSettings};
use aidash_integrations::egress::{
	GatewaySettings, TestUpstreams, serve_with_scopes, serve_with_test_upstreams,
};
use aidash_server::apps::execution::repositories::scope_egress::{DurableScopes, ScratchAuthority};
use aidash_server::apps::identity::repositories::{
	secret_store::PostgresStore, tenant_secrets::NativeRepository,
};
use aidash_server::authorization::Authorization;
use aidash_server::database::test_root;
use aidash_server::registry::EntityRef;
use aidash_server::store::Store;
use endpoint_fixtures::{EndpointFixture, endpoint, subject_credential, tenant_root};
use native_database::{DatabaseFixture, database};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls;
use uuid::Uuid;

const TEST_BOUND: Duration = Duration::from_secs(600);
const TENANT: &str = "acme";
/// Reached through CONNECT tunnels; the gateway never sees inside them.
const TLS_HOST: &str = "tls.egress.test";
/// Reached with absolute-form plain HTTP requests.
const PLAIN_HOST: &str = "plain.egress.test";
/// The External service's own host, behind its Tenant Secret.
const SERVICE_HOST: &str = "maps.egress.test";
/// A host no Scratch Space allows.
const FORBIDDEN_HOST: &str = "other.egress.test";
const SERVICE: &str = "maps";
const SECRET_NAME: &str = "maps-key";
/// Values a record must never hold.
const SECRET: &str = "maps-secret-canary-7f3a90";
const QUERY: &str = "query-canary-91c2e4";
const HEADER: &str = "header-canary-0b77d1";
const POD_AUTHORIZATION: &str = "pod-authorization-canary-c5e1";
const BODY: &str = "body-canary-55d1ab";
const BROKER_TOKEN: &str = "broker-route-token-canary-3e8f";
const MIB: usize = 1024 * 1024;

// ---------------------------------------------------------------------------
// Loopback upstreams
// ---------------------------------------------------------------------------

/// A CA, and a server configuration for every test host signed by it.
struct Pki {
	ca: Vec<u8>,
	server: Arc<rustls::ServerConfig>,
}

fn pki() -> Pki {
	use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
	let mut params = CertificateParams::default();
	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	let ca_key = KeyPair::generate().unwrap();
	let ca = params.self_signed(&ca_key).unwrap();
	let issuer = Issuer::new(params, ca_key);
	let leaf_key = KeyPair::generate().unwrap();
	let leaf = CertificateParams::new(vec![TLS_HOST.to_owned(), SERVICE_HOST.to_owned()])
		.unwrap()
		.signed_by(&leaf_key, &issuer)
		.unwrap();
	let provider = Arc::new(rustls::crypto::ring::default_provider());
	let server = rustls::ServerConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![leaf.der().clone()],
			rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
		)
		.unwrap();
	Pki {
		ca: ca.der().to_vec(),
		server: Arc::new(server),
	}
}

/// An HTTPS server on loopback that keeps every request it receives, head and
/// body, as text. `/big` answers 3 MiB, `/slow` trickles a body that never
/// ends, and anything else answers `hello`.
struct TlsUpstream {
	address: SocketAddr,
	requests: Arc<Mutex<Vec<String>>>,
	task: tokio::task::JoinHandle<()>,
}

impl Drop for TlsUpstream {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl TlsUpstream {
	async fn start(config: Arc<rustls::ServerConfig>) -> Self {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let requests = Arc::new(Mutex::new(Vec::new()));
		let kept = requests.clone();
		let acceptor = tokio_rustls::TlsAcceptor::from(config);
		let task = tokio::spawn(async move {
			loop {
				let Ok((socket, _)) = listener.accept().await else {
					return;
				};
				let acceptor = acceptor.clone();
				let kept = kept.clone();
				tokio::spawn(async move {
					if let Ok(mut stream) = acceptor.accept(socket).await {
						answer(&mut stream, &kept).await;
					}
				});
			}
		});
		Self {
			address,
			requests,
			task,
		}
	}

	fn requests(&self) -> Vec<String> {
		self.requests.lock().unwrap().clone()
	}
}

/// Reads one request and answers it as [`TlsUpstream`] describes.
async fn answer<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, kept: &Mutex<Vec<String>>) {
	let mut received = Vec::new();
	let mut buffer = [0u8; 8192];
	let head_end = loop {
		if let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
			break end + 4;
		}
		match stream.read(&mut buffer).await {
			Ok(0) | Err(_) => return,
			Ok(read) => received.extend_from_slice(&buffer[..read]),
		}
	};
	let head = String::from_utf8_lossy(&received[..head_end]).into_owned();
	let length = head
		.lines()
		.find_map(|line| {
			let (name, value) = line.split_once(':')?;
			name.eq_ignore_ascii_case("content-length")
				.then(|| value.trim().parse::<usize>().ok())
				.flatten()
		})
		.unwrap_or(0);
	while received.len() < head_end + length {
		match stream.read(&mut buffer).await {
			Ok(0) | Err(_) => break,
			Ok(read) => received.extend_from_slice(&buffer[..read]),
		}
	}
	kept.lock()
		.unwrap()
		.push(String::from_utf8_lossy(&received).into_owned());
	let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
	if path.contains("/slow") {
		let _ = stream
			.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 104857600\r\nConnection: close\r\n\r\n")
			.await;
		let chunk = vec![b's'; 1024];
		loop {
			if stream.write_all(&chunk).await.is_err() || stream.flush().await.is_err() {
				return;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}
	let body = if path.contains("/big") {
		vec![b'x'; 3 * MIB]
	} else {
		b"hello".to_vec()
	};
	let _ = stream
		.write_all(
			format!(
				"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n",
				body.len()
			)
			.as_bytes(),
		)
		.await;
	let _ = stream.write_all(&body).await;
	let _ = stream.shutdown().await;
}

// ---------------------------------------------------------------------------
// The Tenant, its Scratch Space and the gateway
// ---------------------------------------------------------------------------

/// Answers every grant with a route to `base`, as the Tenant Secret broker does.
struct Broker {
	base: String,
	grants: Mutex<Vec<SecretCallGrant>>,
}

#[async_trait::async_trait]
impl SecretCalls for Broker {
	async fn route(&self, grant: SecretCallGrant) -> aidash_application::Result<SecretRoute> {
		self.grants.lock().unwrap().push(grant);
		Ok(SecretRoute {
			base: self.base.parse().unwrap(),
			token: BROKER_TOKEN.into(),
		})
	}
}

struct Rig {
	/// Keep the endpoint and its database alive for the gateway's lifetime.
	_fixture: EndpointFixture,
	/// Every gateway database handle uses its own certificate and role.
	store: Store,
	policy: aidash_server::config::ScratchOperatorPolicy,
	secrets: Arc<SecretService>,
	space: Uuid,
	run: Uuid,
	credential: String,
}

fn space_settings(daily_received_bytes: Option<u64>) -> ScratchSettings {
	ScratchSettings {
		allowed_hosts: HostAllowlist::Hosts(
			[TLS_HOST, PLAIN_HOST, "localhost"]
				.into_iter()
				.map(str::to_owned)
				.collect(),
		),
		external_services: [SERVICE.to_owned()].into_iter().collect(),
		daily_received_bytes,
		..Default::default()
	}
}

async fn secret_service(store: &Store) -> Arc<SecretService> {
	let encrypted = Arc::new(
		test_root(async |outside| {
			PostgresStore::new(
				outside,
				store.control_pool.clone(),
				"44".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	Arc::new(SecretService {
		repository: Arc::new(NativeRepository {
			pool: store.control_pool.clone(),
		}),
		store: encrypted.clone(),
		reader: Some(encrypted),
		calls: None,
		fingerprint_key: Some("egress-gateway-fixture-fingerprint-32-bytes".into()),
		max_per_tenant: 64,
	})
}

/// A Tenant whose Scratch Space allows the test hosts and the `maps` External
/// service, created through the production Scratch Space API, and a Run
/// credential for it.
async fn rig(f: EndpointFixture, settings: ScratchSettings) -> Rig {
	let mut f = f;
	tenant_root(&f.runtime, TENANT).await;
	Authorization {
		pool: f.runtime.store.pool.clone(),
	}
	.replace(
		TENANT,
		0,
		serde_json::from_value(json!({"tenant":TENANT,"subjects":{"alice":{"kind":"user"}},
			"policies":[{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(),
		"deployment_administrator",
	)
	.await
	.expect("the Tenant's initial policy is written");
	// The operator lets this Tenant's Spaces name the test hosts.
	f.runtime.config.scratch_policy.tenant_hosts.insert(
		TENANT.to_owned(),
		vec![
			TLS_HOST.to_owned(),
			PLAIN_HOST.to_owned(),
			"localhost".to_owned(),
		],
	);
	let secrets = secret_service(&f.runtime.store).await;
	aidash_server::database::test_root(async |outside| {
		secrets
			.put(
				outside,
				TENANT,
				SECRET_NAME,
				Put {
					expected_revision: 0,
					value: Some(SECRET.into()),
					hosts: Some(vec![SERVICE_HOST.into()]),
				},
				"alice",
			)
			.await
	})
	.await
	.unwrap();
	f.runtime.store.tenant_secrets = Some(secrets.clone());
	f.runtime.registry = f.runtime.registry.clone().with_tenant_secrets(true);
	f.context.set_singleton(f.runtime.clone());
	let tenant = aidash_domain::tenancy::TenantName::new(TENANT).unwrap();
	let node = aidash_domain::nodes::NodeName::derived(TENANT);
	for service in &settings.external_services {
		let secret = (service == SERVICE).then_some(SECRET_NAME);
		test_root(async |outside| f.runtime.registry.register(outside, &tenant, serde_json::from_value(json!({
            "id":service, "version":"1.0.0","kind":"external_service",
            "name":{"en":"Maps"},"description":{"en":"Egress fixture service"},
            "config":{"base_url":format!("https://{SERVICE_HOST}/v1/"),"methods":["GET","POST"],
                "secret":secret,"authentication":{"type":"bearer"},"limits":aidash_domain::egress::Limits::default()}
        })).unwrap()).await).await.unwrap();
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Authorization {
				pool: f.runtime.store.pool.clone(),
			}
			.set_catalog(
				outside,
				TENANT,
				&node,
				&EntityRef {
					id: service.clone(),
					version: "1.0.0".into(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.unwrap();
	}
	let token = subject_credential(&f.runtime.store, TENANT, "alice").await;
	let response = reqwest::Client::new()
		.post(format!("{}/api/scratch-spaces", f.server.url))
		.bearer_auth(&token)
		.json(&json!({"node":node,"name":"egress","settings":settings}))
		.send()
		.await
		.unwrap();
	let status = response.status();
	let created: Value = response.json().await.unwrap();
	assert_eq!(status, 200, "{created}");
	let space = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();

	let policy = f.runtime.config.scratch_policy.clone();
	let run = endpoint_fixtures::egress_run(&f.runtime.store, TENANT).await;
	let credential = test_root(async |outside| {
		ScratchAuthority::new(f.runtime.store.clone(), policy.clone())
			.credential(outside, TENANT, space, run)
			.await
	})
	.await
	.unwrap();
	let pool = sqlx::PgPool::connect(&native_database::with_login(
		&f.database.url,
		"aidash_egress",
	))
	.await
	.unwrap();
	let store = Store::from_gateway_pool(pool.into(), f.runtime.store.deployment.clone())
		.await
		.unwrap();
	Rig {
		_fixture: f,
		store,
		policy,
		secrets,
		space,
		run,
		credential,
	}
}

struct Gateway {
	attacher: Option<tokio::task::JoinHandle<()>>,
	address: SocketAddr,
	stop: tokio::sync::watch::Sender<bool>,
	task: tokio::task::JoinHandle<aidash_integrations::Result<()>>,
}

impl Gateway {
	fn origin(&self) -> String {
		format!("http://{}", self.address)
	}

	/// Stops the gateway, which writes its pending refusal tallies.
	async fn stop(self) {
		self.stop.send(true).unwrap();
		self.task.await.unwrap().unwrap();
		if let Some(task) = self.attacher {
			task.abort();
		}
	}
}

impl Rig {
	fn scopes(&self) -> Arc<DurableScopes> {
		Arc::new(DurableScopes::new(
			self.store.clone(),
			Arc::new(ScratchAuthority::new(
				self.store.clone(),
				self.policy.clone(),
			)),
		))
	}

	/// The production gateway, with nothing routed.
	async fn production_gateway(&self) -> Gateway {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(serve_with_scopes(
			listener,
			self.scopes(),
			GatewaySettings::default(),
			stopping,
		));
		Gateway {
			attacher: None,
			address,
			stop,
			task,
		}
	}

	async fn gateway(&self, hosts: &[(&str, SocketAddr)], ca: &[u8]) -> Gateway {
		self.gateway_as(hosts, ca, "egress-gateway").await
	}
	async fn gateway_as(
		&self,
		hosts: &[(&str, SocketAddr)],
		ca: &[u8],
		presenter: &str,
	) -> Gateway {
		self.gateway_via(hosts, ca, presenter, None).await
	}

	async fn gateway_via(
		&self,
		hosts: &[(&str, SocketAddr)],
		ca: &[u8],
		presenter: &str,
		barrier: Option<(u16, tokio::sync::oneshot::Sender<u16>)>,
	) -> Gateway {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let upstreams = TestUpstreams {
			hosts: hosts
				.iter()
				.map(|(host, address)| ((*host).to_owned(), *address))
				.collect::<HashMap<_, _>>(),
			roots: vec![ca.to_vec()],
		};
		let (mut settings, attacher) = secret_attachment::listen(
			&self._fixture.database.url,
			self._fixture.runtime.clone(),
			&upstreams,
		)
		.await;
		settings.attacher.directory = settings.attacher.directory.with_file_name(presenter);
		if let Some((port, original)) = barrier {
			original.send(settings.attacher.port).unwrap();
			settings.attacher.port = port;
		}
		let task = tokio::spawn(serve_with_test_upstreams(
			listener,
			self.scopes(),
			settings,
			stopping,
			upstreams,
		));
		Gateway {
			attacher: Some(attacher),
			address,
			stop,
			task,
		}
	}

	/// What a process in the Execution Pod uses: the gateway as its proxy, with
	/// its Run credential.
	fn client(&self, gateway: &Gateway, ca: &[u8]) -> reqwest::Client {
		reqwest::Client::builder()
			.proxy(
				reqwest::Proxy::all(gateway.origin())
					.unwrap()
					.basic_auth("aidash", &self.credential),
			)
			.tls_certs_merge([reqwest::Certificate::from_der(ca).unwrap()])
			.timeout(Duration::from_secs(60))
			.build()
			.unwrap()
	}

	fn pool(&self) -> &sqlx::PgPool {
		self._fixture.runtime.store.pool.fixture_driver()
	}

	async fn revoke(&self) {
		sqlx::query(
			"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) VALUES ($1, $2, now(), 'fixture')",
		)
		.bind(self.run)
		.bind(TENANT)
		.execute(self.pool())
		.await
		.unwrap();
	}

	/// The Space's Host connection rows once none is still unsettled.
	async fn settled_connections(&self, count: usize) -> Vec<Value> {
		let deadline = Instant::now() + Duration::from_secs(90);
		loop {
			let rows: Vec<String> = sqlx::query_scalar(
				"SELECT row_to_json(c)::text FROM egress_scope_connections c WHERE scope_id = $1 ORDER BY created_at",
			)
			.bind(self.space)
			.fetch_all(self.pool())
			.await
			.unwrap();
			let rows: Vec<Value> = rows
				.iter()
				.map(|row| serde_json::from_str(row).unwrap())
				.collect();
			if rows.len() >= count && rows.iter().all(|row| row["outcome"] != "unsettled") {
				return rows;
			}
			assert!(
				Instant::now() < deadline,
				"connections did not settle: {rows:?}"
			);
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}

	/// The Run's External service request records once each has its status.
	async fn settled_requests(&self, count: usize) -> Vec<Value> {
		let deadline = Instant::now() + Duration::from_secs(90);
		loop {
			let rows: Vec<String> = sqlx::query_scalar(
				"SELECT row_to_json(r)::text FROM egress_requests r WHERE run_id = $1 ORDER BY created_at",
			)
			.bind(self.run)
			.fetch_all(self.pool())
			.await
			.unwrap();
			let rows: Vec<Value> = rows
				.iter()
				.map(|row| serde_json::from_str(row).unwrap())
				.collect();
			if rows.len() >= count && rows.iter().all(|row| row["status"] != 0) {
				return rows;
			}
			assert!(
				Instant::now() < deadline,
				"requests did not settle: {rows:?}"
			);
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}

	async fn daily(&self) -> Vec<(String, i64, i64)> {
		sqlx::query_as(
			"SELECT service, sent_bytes, received_bytes FROM egress_scope_daily WHERE scope_id = $1 ORDER BY service",
		)
		.bind(self.space)
		.fetch_all(self.pool())
		.await
		.unwrap()
	}

	/// No egress record anywhere holds any of `values`.
	async fn assert_no_record_holds(&self, values: &[&str]) {
		for table in [
			"egress_requests",
			"egress_scope_connections",
			"egress_scope_refusals",
			"egress_scope_events",
			"egress_scope_daily",
			"egress_scope_state",
			"egress_usage_daily",
		] {
			let rows: Vec<String> =
				sqlx::query_scalar(&format!("SELECT row_to_json(t)::text FROM {table} t"))
					.fetch_all(self.pool())
					.await
					.unwrap();
			for row in rows {
				for value in values {
					assert!(!row.contains(value), "{table} holds {value}: {row}");
				}
			}
		}
	}
}

/// Sends `request` to the gateway as written and returns everything it answers.
async fn raw(gateway: &Gateway, request: String) -> String {
	let mut socket = tokio::net::TcpStream::connect(gateway.address)
		.await
		.unwrap();
	socket.write_all(request.as_bytes()).await.unwrap();
	let mut response = Vec::new();
	let _ = tokio::time::timeout(Duration::from_secs(30), socket.read_to_end(&mut response))
		.await
		.expect("the gateway answers and closes");
	String::from_utf8_lossy(&response).into_owned()
}

fn connect(target: &str, credential: Option<&str>) -> String {
	let authorization = credential
		.map(|credential| format!("Proxy-Authorization: Bearer {credential}\r\n"))
		.unwrap_or_default();
	format!(
		"CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{authorization}Connection: close\r\n\r\n"
	)
}

fn status_of(response: &str) -> u16 {
	response
		.split_whitespace()
		.nth(1)
		.and_then(|status| status.parse().ok())
		.unwrap_or_else(|| panic!("no status in {response:?}"))
}

fn digest(value: &str) -> String {
	format!("{:x}", Sha256::digest(value.as_bytes()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// ADR 0054 and #845: a refused request is answered with a named reason. One
/// that ends before it holds a Host connection limit leaves no row, only a
/// per-minute tally, while a refusal after it holds one is recorded.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_are_named_and_only_held_connections_leave_rows(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let gateway = rig.production_gateway().await;
	let credential = Some(rig.credential.as_str());

	let missing = raw(&gateway, connect(&format!("{TLS_HOST}:443"), None)).await;
	assert_eq!(status_of(&missing), 407, "{missing}");
	assert!(missing.contains("proxy_auth_required"), "{missing}");
	assert!(
		missing
			.to_ascii_lowercase()
			.contains("proxy-authenticate: basic realm=\"aidash-egress\""),
		"{missing}"
	);
	let wrong = raw(
		&gateway,
		connect(&format!("{TLS_HOST}:443"), Some("not-a-credential")),
	)
	.await;
	assert_eq!(status_of(&wrong), 407, "{wrong}");

	let forbidden = raw(
		&gateway,
		connect(&format!("{FORBIDDEN_HOST}:443"), credential),
	)
	.await;
	assert_eq!(status_of(&forbidden), 403, "{forbidden}");
	assert!(forbidden.contains("egress_host_forbidden"), "{forbidden}");

	// A tunnel goes only to port 443, and plain HTTP only to port 80.
	for target in [format!("{TLS_HOST}:22"), format!("{TLS_HOST}:0")] {
		let invalid = raw(&gateway, connect(&target, credential)).await;
		assert_eq!(status_of(&invalid), 400, "{invalid}");
		assert!(invalid.contains("invalid_proxy_target"), "{invalid}");
	}
	let not_http = raw(
		&gateway,
		format!(
			"GET http://{PLAIN_HOST}:8080/ HTTP/1.1\r\nHost: {PLAIN_HOST}:8080\r\nProxy-Authorization: Bearer {}\r\nConnection: close\r\n\r\n",
			rig.credential
		),
	)
	.await;
	assert_eq!(status_of(&not_http), 400, "{not_http}");
	assert!(not_http.contains("invalid_proxy_target"), "{not_http}");

	// The gateway is only a proxy, and an External service is plain HTTP to it.
	let origin_form = raw(
		&gateway,
		"GET / HTTP/1.1\r\nHost: gateway\r\nConnection: close\r\n\r\n".into(),
	)
	.await;
	assert_eq!(status_of(&origin_form), 404, "{origin_form}");
	assert!(
		origin_form.contains("egress_route_not_found"),
		"{origin_form}"
	);
	let service_tunnel = raw(
		&gateway,
		connect(
			&format!("{}:443", aidash_domain::egress::SERVICES_HOST),
			credential,
		),
	)
	.await;
	assert_eq!(status_of(&service_tunnel), 400, "{service_tunnel}");
	assert!(
		service_tunnel.contains("external_service_requires_http"),
		"{service_tunnel}"
	);

	// An allowed name that resolves to a non-public address is refused after it
	// holds its limits, so it is recorded.
	let loopback = raw(&gateway, connect("localhost:443", credential)).await;
	assert_eq!(status_of(&loopback), 403, "{loopback}");
	assert!(
		loopback.contains("egress_destination_forbidden"),
		"{loopback}"
	);

	// A revoked Run's credential opens nothing (ADR 0136).
	rig.revoke().await;
	let revoked = raw(&gateway, connect(&format!("{TLS_HOST}:443"), credential)).await;
	assert_eq!(status_of(&revoked), 403, "{revoked}");
	assert!(revoked.contains("egress_forbidden"), "{revoked}");
	gateway.stop().await;

	let rows = rig.settled_connections(1).await;
	assert_eq!(rows.len(), 1, "{rows:?}");
	assert_eq!(rows[0]["host"], "localhost");
	assert_eq!(rows[0]["port"], 443);
	assert_eq!(rows[0]["run_id"], json!(rig.run));
	assert_eq!(rows[0]["error"], "egress_destination_forbidden");
	assert_eq!(rows[0]["sent_bytes"], 0);
	assert_eq!(rows[0]["received_bytes"], 0);
	let tallies: Vec<(String, String, i64)> = sqlx::query_as(
		"SELECT host, reason, sum(count)::bigint FROM egress_scope_refusals WHERE scope_id = $1 GROUP BY 1, 2 ORDER BY 1, 2",
	)
	.bind(rig.space)
	.fetch_all(rig.pool())
	.await
	.unwrap();
	assert_eq!(
		tallies,
		vec![
			(
				FORBIDDEN_HOST.to_owned(),
				"egress_host_forbidden".to_owned(),
				1
			),
			(PLAIN_HOST.to_owned(), "invalid_proxy_target".to_owned(), 1),
			(TLS_HOST.to_owned(), "invalid_proxy_target".to_owned(), 2),
		]
	);
}

/// ADR 0054 and ADR 0111: an allowed CONNECT reaches its host, the gateway
/// never sees inside the TLS stream, and the record names the Run, host, port
/// and bytes but nothing the request carried.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_allowed_tunnel_reaches_its_host_and_records_only_host_and_bytes(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let gateway = rig.gateway(&[(TLS_HOST, upstream.address)], &pki.ca).await;
	let client = rig.client(&gateway, &pki.ca);

	let response = client
		.post(format!("https://{TLS_HOST}/v1/items?q={QUERY}"))
		.header("x-canary", HEADER)
		.body(BODY)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.text().await.unwrap(), "hello");
	let requests = upstream.requests();
	assert_eq!(requests.len(), 1, "{requests:?}");
	assert!(
		requests[0].starts_with(&format!("POST /v1/items?q={QUERY} HTTP/1.1")),
		"{}",
		requests[0]
	);
	assert!(requests[0].contains(HEADER), "{}", requests[0]);
	assert!(requests[0].ends_with(BODY), "{}", requests[0]);
	// The proxy credential stays at the gateway.
	assert!(
		!requests[0]
			.to_ascii_lowercase()
			.contains("proxy-authorization"),
		"{}",
		requests[0]
	);

	let rows = rig.settled_connections(1).await;
	gateway.stop().await;
	assert_eq!(rows.len(), 1, "{rows:?}");
	let row = &rows[0];
	assert_eq!(row["host"], TLS_HOST);
	assert_eq!(row["port"], 443);
	assert_eq!(row["run_id"], json!(rig.run));
	assert_eq!(row["outcome"], "completed");
	assert!(row["error"].is_null(), "{row}");
	let sent = row["sent_bytes"].as_i64().unwrap();
	let received = row["received_bytes"].as_i64().unwrap();
	// The TLS handshake and the request cross in each direction.
	assert!(sent > BODY.len() as i64, "{row}");
	assert!(received > "hello".len() as i64, "{row}");
	assert!(row["admission_ms"].is_i64(), "{row}");
	// The Space's daily totals are charged what crossed.
	let daily = rig.daily().await;
	assert_eq!(daily.len(), 1, "{daily:?}");
	assert_eq!(daily[0].1, sent);
	assert_eq!(daily[0].2, received);
	rig.assert_no_record_holds(&[QUERY, HEADER, BODY, "/v1/items", &rig.credential])
		.await;
}

/// ADR 0054: an absolute-form plain HTTP request is forwarded to port 80 of its
/// host without the proxy credential, and its record holds no path or query.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_absolute_form_request_is_forwarded_without_the_proxy_credential(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let worker = MockServiceWorker::new();
	worker.handle(
		rest::get("/v1/plain")
			.once()
			.respond(MockResponse::text("plain answer")),
	);
	worker.start().await;
	let upstream: SocketAddr = worker
		.url()
		.trim_start_matches("http://")
		.trim_end_matches('/')
		.parse()
		.unwrap();
	let gateway = rig.gateway(&[(PLAIN_HOST, upstream)], &pki.ca).await;
	let client = rig.client(&gateway, &pki.ca);

	let response = client
		.get(format!("http://{PLAIN_HOST}/v1/plain?q={QUERY}"))
		.header("x-canary", HEADER)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.text().await.unwrap(), "plain answer");
	let calls = worker.calls_to("/v1/plain").all();
	assert_eq!(calls.len(), 1, "{calls:?}");
	assert!(!calls[0].headers.contains_key("proxy-authorization"));
	assert_eq!(
		calls[0].headers.get("host").map(String::as_str),
		Some(PLAIN_HOST)
	);
	assert_eq!(
		calls[0].headers.get("x-canary").map(String::as_str),
		Some(HEADER)
	);
	assert!(calls[0].url.contains(QUERY), "{}", calls[0].url);

	let rows = rig.settled_connections(1).await;
	gateway.stop().await;
	assert_eq!(rows.len(), 1, "{rows:?}");
	assert_eq!(rows[0]["host"], PLAIN_HOST);
	assert_eq!(rows[0]["port"], 80);
	assert_eq!(rows[0]["outcome"], "completed");
	assert!(rows[0]["received_bytes"].as_i64().unwrap() > 0);
	rig.assert_no_record_holds(&[QUERY, HEADER, "/v1/plain", &rig.credential])
		.await;
	worker.verify();
}

/// ADR 0054: a Scratch Space's daily budget stops a tunnel once a debit
/// reaches it, and refuses the next Host connection and External service
/// request before either is recorded.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_daily_budget_stops_the_tunnel_and_refuses_what_follows(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(Some(MIB as u64))).await;
	let pki = pki();
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
	let upstream = tokio::spawn(async move {
		let (mut socket, _) = listener.accept().await.unwrap();
		// CONNECT is an opaque byte tunnel. Spend exactly the allowance before
		// offering another batch, independent of TLS records and read boundaries.
		socket.write_all(&vec![b'x'; MIB]).await.unwrap();
		continue_rx.await.unwrap();
		let _ = socket.write_all(&vec![b'x'; 2 * MIB]).await;
	});
	let gateway = rig.gateway(&[(TLS_HOST, address)], &pki.ca).await;
	let client = rig.client(&gateway, &pki.ca);
	let mut tunnel = tokio::net::TcpStream::connect(gateway.address)
		.await
		.unwrap();
	tunnel
		.write_all(connect(&format!("{TLS_HOST}:443"), Some(&rig.credential)).as_bytes())
		.await
		.unwrap();
	let mut response = Vec::new();
	while !response.ends_with(b"\r\n\r\n") {
		response.push(tunnel.read_u8().await.unwrap());
		assert!(response.len() < 8192, "the CONNECT response is bounded");
	}
	assert_eq!(status_of(&String::from_utf8(response).unwrap()), 200);
	let mut body = vec![0; MIB];
	tunnel.read_exact(&mut body).await.unwrap();
	assert_eq!(body, vec![b'x'; MIB]);
	continue_tx.send(()).unwrap();
	let _ = tokio::time::timeout(Duration::from_secs(30), tunnel.read_to_end(&mut body))
		.await
		.expect("the exhausted tunnel closes");
	assert!(
		body.len() < 3 * MIB,
		"the 3 MiB body crossed a 1 MiB budget"
	);
	assert_eq!(
		body.len(),
		MIB,
		"no bytes cross beyond the prepaid allowance"
	);
	let rows = rig.settled_connections(1).await;
	assert_eq!(rows[0]["outcome"], "egress_budget_exhausted", "{rows:?}");
	let received = rows[0]["received_bytes"].as_i64().unwrap();
	// The debit is prepaid; the synchronized first batch spends it exactly.
	assert!(received >= MIB as i64, "{rows:?}");
	assert!(received <= (2 * MIB + 64 * 1024) as i64, "{rows:?}");
	assert_eq!(received, MIB as i64, "{rows:?}");
	assert_eq!(rows[0]["charged_received"], MIB, "{rows:?}");

	let refused = raw(
		&gateway,
		connect(&format!("{TLS_HOST}:443"), Some(&rig.credential)),
	)
	.await;
	assert_eq!(status_of(&refused), 429, "{refused}");
	assert!(refused.contains("egress_budget_exhausted"), "{refused}");
	let service = client
		.get(format!(
			"http://{}/{SERVICE}/tiles/1",
			aidash_domain::egress::SERVICES_HOST
		))
		.send()
		.await
		.unwrap();
	assert_eq!(service.status(), 429);
	assert!(
		service
			.text()
			.await
			.unwrap()
			.contains("egress_budget_exhausted")
	);
	gateway.stop().await;
	// Neither refusal wrote a record, and the service never heard of it.
	assert_eq!(rig.settled_connections(1).await.len(), 1);
	let requests: i64 =
		sqlx::query_scalar("SELECT count(*) FROM egress_requests WHERE run_id = $1")
			.bind(rig.run)
			.fetch_one(rig.pool())
			.await
			.unwrap();
	assert_eq!(requests, 0);
	upstream.await.unwrap();
}

/// ADR 0112 and ADR 0136: an open tunnel rechecks its authority every 5 s and
/// is cut once its Run is revoked; the record says why.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_run_cuts_its_open_tunnel_within_the_check_interval(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let gateway = rig.gateway(&[(TLS_HOST, upstream.address)], &pki.ca).await;
	let client = rig.client(&gateway, &pki.ca);

	let mut response = client
		.get(format!("https://{TLS_HOST}/slow"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert!(response.chunk().await.unwrap().is_some());
	rig.revoke().await;
	let revoked = Instant::now();
	let ended = tokio::time::timeout(Duration::from_secs(20), async {
		while let Ok(Some(_)) = response.chunk().await {}
	})
	.await;
	assert!(ended.is_ok(), "the tunnel outlived its revoked Run");
	// Two check intervals at most: the next check, and one that was running.
	assert!(
		revoked.elapsed() < Duration::from_secs(12),
		"{:?}",
		revoked.elapsed()
	);
	let rows = rig.settled_connections(1).await;
	assert_eq!(rows[0]["outcome"], "egress_credential_revoked", "{rows:?}");
	assert!(rows[0]["received_bytes"].as_i64().unwrap() > 0);
	gateway.stop().await;
}

/// ADR 0054, ADR 0051 and #738: an External service request goes out with its
/// Tenant Secret attached by the gateway, never with the Pod's own
/// authorization, and its record holds the path and a query digest but no
/// query, header, body or secret.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_service_request_carries_its_secret_only_upstream(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let gateway = rig
		.gateway(&[(SERVICE_HOST, upstream.address)], &pki.ca)
		.await;
	let client = rig.client(&gateway, &pki.ca);
	let services = aidash_domain::egress::SERVICES_HOST;

	let response = client
		.post(format!("http://{services}/{SERVICE}/tiles/1?key={QUERY}"))
		.header("authorization", format!("Bearer {POD_AUTHORIZATION}"))
		.header("x-canary", HEADER)
		.body(BODY)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	let answer = response.text().await.unwrap();
	assert_eq!(answer, "hello");
	let requests = upstream.requests();
	assert_eq!(requests.len(), 1, "{requests:?}");
	let sent = &requests[0];
	assert!(
		sent.starts_with(&format!("POST /v1/tiles/1?key={QUERY} HTTP/1.1")),
		"{sent}"
	);
	assert!(
		sent.to_ascii_lowercase().contains(&format!(
			"authorization: bearer {}",
			SECRET.to_ascii_lowercase()
		)),
		"{sent}"
	);
	assert!(!sent.contains(POD_AUTHORIZATION), "{sent}");
	assert!(
		!sent.to_ascii_lowercase().contains("proxy-authorization"),
		"{sent}"
	);
	assert!(sent.contains(HEADER), "{sent}");
	assert!(sent.ends_with(BODY), "{sent}");

	// A service the Space does not name, and a method the service does not
	// declare, are refused with the services the Space can use.
	let missing = client
		.get(format!("http://{services}/elsewhere/tiles"))
		.send()
		.await
		.unwrap();
	assert_eq!(missing.status(), 403);
	let missing: Value = missing.json().await.unwrap();
	assert_eq!(
		missing["error"],
		aidash_domain::egress::SERVICE_NOT_AVAILABLE
	);
	assert_eq!(missing["available_services"], json!([SERVICE]));
	let method = client
		.delete(format!("http://{services}/{SERVICE}/tiles/1"))
		.send()
		.await
		.unwrap();
	assert_eq!(method.status(), 403);
	let method: Value = method.json().await.unwrap();
	assert_eq!(
		method["error"],
		aidash_domain::egress::SERVICE_METHOD_FORBIDDEN
	);
	// A path that climbs out of the service's base is refused after admission.
	let climbing = raw(
		&gateway,
		format!(
			"GET http://{services}/{SERVICE}/%2e%2e/admin HTTP/1.1\r\nHost: {services}\r\nProxy-Authorization: Bearer {}\r\nConnection: close\r\n\r\n",
			rig.credential
		),
	)
	.await;
	assert_eq!(status_of(&climbing), 400, "{climbing}");
	assert!(climbing.contains("invalid_egress_path"), "{climbing}");
	let unauthenticated = client_without_credential(&gateway)
		.get(format!("http://{services}/{SERVICE}/tiles/1"))
		.send()
		.await
		.unwrap();
	assert_eq!(unauthenticated.status(), 407);
	assert_eq!(upstream.requests().len(), 1);

	let rows = rig.settled_requests(2).await;
	gateway.stop().await;
	let forwarded = rows
		.iter()
		.find(|row| row["status"] == 200)
		.unwrap_or_else(|| panic!("{rows:?}"));
	assert_eq!(forwarded["service"], SERVICE);
	assert_eq!(forwarded["method"], "POST");
	assert_eq!(forwarded["path"], "tiles/1");
	assert_eq!(forwarded["query_digest"], digest(&format!("key={QUERY}")));
	assert_eq!(forwarded["via"], "pod");
	assert_eq!(forwarded["sent_bytes"], BODY.len());
	assert_eq!(forwarded["received_bytes"], "hello".len());
	assert_eq!(forwarded["secret_host"], SERVICE_HOST);
	assert!(forwarded["secret_id"].is_string(), "{forwarded}");
	assert!(forwarded["admission_ms"].is_i64(), "{forwarded}");
	let daily = rig.daily().await;
	assert!(
		daily
			.iter()
			.any(|(service, sent, _)| service == SERVICE && *sent == BODY.len() as i64),
		"{daily:?}"
	);
	rig.assert_no_record_holds(&[
		SECRET,
		QUERY,
		HEADER,
		BODY,
		POD_AUTHORIZATION,
		&rig.credential,
	])
	.await;
}

#[rstest]
#[case::newer_approval(false)]
#[case::withdrawn_pin(true)]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_keeps_the_admitted_service_or_refuses(
	#[case] withdraw: bool,
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let barrier = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let (send, port) = tokio::sync::oneshot::channel();
	let gateway = rig
		.gateway_via(
			&[(SERVICE_HOST, upstream.address)],
			&pki.ca,
			"egress-gateway",
			Some((barrier.local_addr().unwrap().port(), send)),
		)
		.await;
	let request = rig
		.client(&gateway, &pki.ca)
		.post(format!(
			"http://{}/{SERVICE}/tiles",
			aidash_domain::egress::SERVICES_HOST
		))
		.body(BODY);
	let response = tokio::spawn(async move { request.send().await.unwrap() });
	// The gateway can connect to the attachment listener only after admission commits.
	let (mut incoming, _) = tokio::time::timeout(Duration::from_secs(60), barrier.accept())
		.await
		.expect("admission did not reach the attachment hop")
		.unwrap();
	let runtime = &rig._fixture.runtime;
	let tenant = aidash_domain::tenancy::TenantName::new(TENANT).unwrap();
	test_root(async |outside| {
		runtime
			.registry
			.register(
				outside,
				&tenant,
				serde_json::from_value(json!({
					"id":SERVICE, "version":"2.0.0", "kind":"external_service",
					"name":{"en":"Maps"}, "description":{"en":"Different target and allowance"},
					"config":{"base_url":format!("https://{SERVICE_HOST}/v2/"),"methods":["GET","POST"],
						"secret":SECRET_NAME,"authentication":{"type":"bearer"},"limits":{"sent_bytes":1}}
				}))
				.unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	let auth = Authorization {
		pool: runtime.store.pool.clone(),
	};
	let node = aidash_domain::nodes::NodeName::derived(TENANT);
	for (version, revision, enabled) in [("2.0.0", 0, true), ("1.0.0", 1, false)] {
		if enabled || withdraw {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					auth.set_catalog(
						outside,
						TENANT,
						&node,
						&EntityRef {
							id: SERVICE.into(),
							version: version.into(),
						},
						revision,
						enabled,
						"deployment_administrator",
					)
					.await
				},
			))
			.await
			.unwrap();
		}
	}
	let mut server = tokio::net::TcpStream::connect(("127.0.0.1", port.await.unwrap()))
		.await
		.unwrap();
	let forwarding =
		tokio::spawn(
			async move { tokio::io::copy_bidirectional(&mut incoming, &mut server).await },
		);
	let response = response.await.unwrap();
	if withdraw {
		assert!(!response.status().is_success());
		assert!(upstream.requests().is_empty());
	} else {
		assert_eq!(response.status(), 200);
		assert_eq!(response.text().await.unwrap(), "hello");
		let requests = upstream.requests();
		assert_eq!(requests.len(), 1);
		assert!(requests[0].starts_with("POST /v1/tiles HTTP/1.1"));
		let settled = rig.settled_requests(1).await;
		assert_eq!(settled[0]["service_version"], "1.0.0");
		assert!(
			rig.daily()
				.await
				.iter()
				.any(|(service, sent, received)| service == SERVICE
					&& *sent == BODY.len() as i64
					&& *received == 5)
		);
	}
	forwarding.abort();
	gateway.stop().await;
}

/// Deliver an admitted hop with the same mTLS identity as the gateway. Keeping the
/// admission open lets the test replay the exact request before meter settlement.
async fn attachment_post(rig: &Rig, port: u16, path: &str) -> (Uuid, reqwest::RequestBuilder) {
	use aidash_integrations::egress::attachment::{PREFIX, SERVER_NAME};
	let ExternalAdmission::Admitted(call) = rig
		.scopes()
		.admit_external(&rig.credential, SERVICE, "POST", path, &digest(""))
		.await
		.unwrap()
	else {
		panic!("expected service admission")
	};
	let directory = rig
		._fixture
		.database
		.workload_directory()
		.with_file_name("egress-gateway");
	let mut identity = std::fs::read(directory.join("tls.crt")).unwrap();
	identity.extend(std::fs::read(directory.join("tls.key")).unwrap());
	let trust = std::fs::read(directory.join("ca.pem")).unwrap();
	let client = reqwest::Client::builder()
		.no_proxy()
		.resolve(SERVER_NAME, ([127, 0, 0, 1], port).into())
		.identity(reqwest::Identity::from_pem(&identity).unwrap())
		.tls_certs_only(reqwest::Certificate::from_pem_bundle(&trust).unwrap())
		.timeout(Duration::from_secs(60))
		.build()
		.unwrap();
	let request = client
		.post(format!(
			"https://{SERVER_NAME}:{port}{PREFIX}services/{}/{SERVICE}/{path}",
			call.request
		))
		.header("x-aidash-secret-call", rig.credential.as_str())
		.body(BODY);
	(call.request, request)
}

#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_consumes_an_admission_before_forwarding_and_rejects_expiry(
	#[future] endpoint: EndpointFixture,
) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let (settings, listener) = secret_attachment::listen(
		&rig._fixture.database.url,
		rig._fixture.runtime.clone(),
		&TestUpstreams {
			hosts: HashMap::from([(SERVICE_HOST.to_owned(), upstream.address)]),
			roots: vec![pki.ca],
		},
	)
	.await;
	let port = settings.attacher.port;
	let (_, first) = attachment_post(&rig, port, "slow").await;
	let replay = first.try_clone().unwrap();
	let response = first.send().await.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(replay.send().await.unwrap().status(), 403);
	drop(response);
	let (id, expired) = attachment_post(&rig, port, "tiles").await;
	let lapse = Query::update()
		.table(Alias::new("egress_requests"))
		.value(
			"attachment_deadline",
			chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
		)
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query(&lapse)
			.execute(rig.pool())
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	assert_eq!(expired.send().await.unwrap().status(), 403);
	let requests = upstream.requests();
	assert_eq!(requests.len(), 1);
	assert!(requests[0].starts_with("POST /v1/slow HTTP/1.1"));
	listener.abort();
}

#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn destination_attachment_observes_home_revocation_even_with_a_fresh_lease(
	#[future] endpoint: EndpointFixture,
	#[future] database: DatabaseFixture,
) {
	use aidash_integrations::egress::attachment::Forwarder;
	use aidash_server::bootstrap;
	use endpoint_fixtures::settings_for;
	let rig = rig(endpoint.await, space_settings(None)).await;
	let destination = &rig._fixture.database;
	let home = database.await;
	let store = Store::from_pool(
		home.connection.clone().into_postgres().unwrap(),
		rig.store.deployment.clone(),
	)
	.await
	.unwrap();
	endpoint_fixtures::tenant_scope(&store, TENANT).await;
	let secrets = secret_service(&store).await;
	let metadata = aidash_server::database::test_root(async |outside| {
		secrets
			.put(
				outside,
				TENANT,
				SECRET_NAME,
				Put {
					expected_revision: 0,
					value: Some("home-only-secret".into()),
					hosts: Some(vec![SERVICE_HOST.into()]),
				},
				"alice",
			)
			.await
	})
	.await
	.unwrap();

	let tenant = aidash_domain::tenancy::TenantName::new(TENANT).unwrap();
	let node = aidash_domain::nodes::NodeName::derived(TENANT);
	let entry = aidash_server::database::test_root(async |outside| {
		rig._fixture
			.runtime
			.registry
			.get(outside, &tenant, SERVICE, "1.0.0")
			.await
	})
	.await
	.unwrap();
	let pin = EntityRef::from(&entry);
	test_root(async |outside| {
		aidash_server::registry::Registry::new(store.pool.clone(), &store.deployment)
			.unwrap()
			.with_tenant_secrets(true)
			.register(outside, &tenant, entry)
			.await
	})
	.await
	.unwrap();
	let home_auth = Authorization {
		pool: store.pool.clone(),
	};
	let set_approval = async |expected, enabled| {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			home_auth
				.set_catalog(
					outside,
					TENANT,
					&node,
					&pin,
					expected,
					enabled,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap()
	};
	let approved = set_approval(0, true).await;

	// The certified gateway's Cell is default. Its independently provisioned
	// copy of maps-key remains valid locally, even after revocation at home.
	let mut settings = settings_for(&destination.url);
	settings.core.databases.insert(
		"cell_home".into(),
		settings_for(&home.url).core.databases["default"].clone(),
	);
	let mut server = bootstrap::initialize(
		&rig._fixture.context,
		&settings,
		destination.connection.clone(),
	)
	.await
	.unwrap();
	server.store.tenant_secrets = Some(rig.secrets.clone());
	server.config.scratch_policy = rig.policy.clone();
	let keys = tempfile::tempdir().unwrap();
	let master = keys.path().join("master");
	let fingerprint = keys.path().join("fingerprint");
	std::fs::write(&master, "44".repeat(32)).unwrap();
	std::fs::write(&fingerprint, "egress-gateway-fixture-fingerprint-32-bytes").unwrap();
	let credentials = serde_json::from_value(json!({
		"store":{"kind":"postgres", "master_key":{"file":master}},
		"fingerprint_key":{"file":fingerprint}
	}))
	.unwrap();
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = socket.local_addr().unwrap().port();
	let listener = tokio::spawn(bootstrap::serve_secret_attachment(
		socket,
		destination.workload_directory(),
		server,
		credentials,
		vec!["home".into()],
		Forwarder::with_test_upstreams(&TestUpstreams {
			hosts: HashMap::from([(SERVICE_HOST.to_owned(), upstream.address)]),
			roots: vec![pki.ca],
		})
		.unwrap(),
	));

	let register = Query::insert()
		.into_table(Alias::new("cell_directory_cells"))
		.columns([Alias::new("name")])
		.values_panic(["home".to_owned()])
		.to_string(PostgresQueryBuilder);
	let place = Query::update()
		.table(Alias::new("tenants"))
		.value("home_cell", "home")
		.and_where(Expr::col("name").eq(TENANT))
		.to_string(PostgresQueryBuilder);
	let receipt = Query::insert()
		.into_table(Alias::new("cell_node_copies"))
		.columns(["node", "tenant", "move_key", "phase", "home_seen_at"].map(Alias::new))
		.values_expr(
			[
				Expr::value(node.as_str()),
				Expr::value(TENANT),
				Expr::value("moved"),
				Expr::value("active"),
				Expr::cust("clock_timestamp()"),
			]
			.map(Into::into)
			.to_vec(),
		)
		.unwrap()
		.to_string(PostgresQueryBuilder);
	for sql in [register, place, receipt] {
		assert_eq!(
			sqlx::query(&sql)
				.execute(rig.pool())
				.await
				.unwrap()
				.rows_affected(),
			1
		);
	}
	let (_, first) = attachment_post(&rig, port, "tiles").await;
	assert_eq!(first.send().await.unwrap().status(), 200);
	let requests = upstream.requests();
	assert_eq!(requests.len(), 1);
	assert!(
		requests[0]
			.to_ascii_lowercase()
			.contains("authorization: bearer home-only-secret")
	);
	let renew = async || {
		let renew = Query::update()
			.table(Alias::new("cell_node_copies"))
			.value_expr("home_seen_at", Expr::cust("clock_timestamp()"))
			.and_where(Expr::col("node").eq(node.as_str()))
			.to_string(PostgresQueryBuilder);
		assert_eq!(
			sqlx::query(&renew)
				.execute(rig.pool())
				.await
				.unwrap()
				.rows_affected(),
			1
		);
	};
	// Leave the secret valid and the destination catalog unchanged. A fresh
	// lease cannot stand in for the current approval on the home Cell.
	renew().await;
	let (_, withdrawn) = attachment_post(&rig, port, "tiles").await;
	let denied = set_approval(approved.revision, false).await;
	renew().await;
	assert_eq!(withdrawn.send().await.unwrap().status(), 403);
	assert_eq!(upstream.requests().len(), 1);

	set_approval(denied.revision, true).await;
	renew().await;
	let (_, second) = attachment_post(&rig, port, "tiles").await;
	test_root(async |outside| {
		secrets
			.delete(outside, TENANT, SECRET_NAME, metadata.revision, "alice")
			.await
	})
	.await
	.unwrap();
	renew().await;
	assert_eq!(second.send().await.unwrap().status(), 424);
	assert_eq!(upstream.requests().len(), 1);
	listener.abort();
}

fn client_without_credential(gateway: &Gateway) -> reqwest::Client {
	reqwest::Client::builder()
		.proxy(reqwest::Proxy::all(gateway.origin()).unwrap())
		.build()
		.unwrap()
}

/// ADR 0112: an External service response in progress is cut within the
/// gateway's check interval once the Run is revoked, and a request after the
/// revocation is refused.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_run_cuts_its_external_service_response(#[future] endpoint: EndpointFixture) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let gateway = rig
		.gateway(&[(SERVICE_HOST, upstream.address)], &pki.ca)
		.await;
	let client = rig.client(&gateway, &pki.ca);
	let services = aidash_domain::egress::SERVICES_HOST;

	let mut response = client
		.get(format!("http://{services}/{SERVICE}/slow"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert!(response.chunk().await.unwrap().is_some());
	rig.revoke().await;
	let revoked = Instant::now();
	let ended = tokio::time::timeout(Duration::from_secs(20), async {
		while let Ok(Some(_)) = response.chunk().await {}
	})
	.await;
	assert!(ended.is_ok(), "the response outlived its revoked Run");
	// The monitor checks every 4 s; a check in progress may take one more.
	assert!(
		revoked.elapsed() < Duration::from_secs(12),
		"{:?}",
		revoked.elapsed()
	);
	let after = client
		.get(format!("http://{services}/{SERVICE}/tiles/2"))
		.send()
		.await
		.unwrap();
	assert_eq!(after.status(), 403);
	let rows = rig.settled_requests(1).await;
	gateway.stop().await;
	assert_eq!(rows.len(), 1, "{rows:?}");
	assert!(rows[0]["error"].is_string(), "{rows:?}");
	assert!(rows[0]["received_bytes"].as_i64().unwrap() > 0, "{rows:?}");
	assert_eq!(upstream.requests().len(), 1);
}

/// ADR 0095: where the Store seals a Tenant Secret, the gateway sends the
/// request to the broker's route with the route token it minted, and never the
/// Pod's own authorization or a route header the Pod sent.
#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sealed_secret_is_attached_by_the_broker_route(#[future] endpoint: EndpointFixture) {
	let mut rig = rig(endpoint.await, space_settings(None)).await;
	rig.store = rig
		.store
		.with_offering(aidash_domain::offering::Offering::Cloud);
	let pki = pki();
	let worker = MockServiceWorker::new();
	worker.handle(
		rest::get(reinhardt_test::msw::UrlMatcher::regex(
			r"^/v1/forward/tiles/1",
		))
		.once()
		.respond(MockResponse::text("brokered")),
	);
	worker.start().await;
	let broker = Arc::new(Broker {
		base: format!("{}/v1/forward", worker.url().trim_end_matches('/')),
		grants: Mutex::new(Vec::new()),
	});
	rig.store.tenant_secrets = Some(Arc::new(SecretService {
		repository: Arc::new(NativeRepository {
			pool: rig.store.control_pool.clone(),
		}),
		store: rig.secrets.store.clone(),
		reader: None,
		calls: Some(broker.clone()),
		fingerprint_key: None,
		max_per_tenant: 64,
	}));
	let gateway = rig.gateway(&[], &pki.ca).await;
	let client = rig.client(&gateway, &pki.ca);
	let services = aidash_domain::egress::SERVICES_HOST;

	let response = client
		.get(format!("http://{services}/{SERVICE}/tiles/1?key={QUERY}"))
		.header("authorization", format!("Bearer {POD_AUTHORIZATION}"))
		.header("x-aidash-secret-call", "pod-forged-route-token")
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.text().await.unwrap(), "brokered");
	let calls = worker.all_calls();
	assert_eq!(calls.len(), 1, "{calls:?}");
	assert_eq!(
		calls[0]
			.headers
			.get("x-aidash-secret-call")
			.map(String::as_str),
		Some(BROKER_TOKEN)
	);
	assert!(!calls[0].headers.contains_key("authorization"), "{calls:?}");
	assert!(calls[0].url.contains(QUERY), "{}", calls[0].url);
	{
		let grants = broker.grants.lock().unwrap();
		assert_eq!(grants.len(), 1);
		assert_eq!(
			grants[0].destination.origin,
			format!("https://{SERVICE_HOST}")
		);
	}
	let rows = rig.settled_requests(1).await;
	gateway.stop().await;
	assert_eq!(rows[0]["status"], 200, "{rows:?}");
	assert_eq!(rows[0]["secret_host"], SERVICE_HOST, "{rows:?}");
	rig.assert_no_record_holds(&[BROKER_TOKEN, QUERY, POD_AUTHORIZATION, SECRET])
		.await;
	worker.verify();
}

#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_has_no_store_access_and_requires_the_server_for_secret_calls(
	#[future] endpoint: EndpointFixture,
) {
	let mut settings = space_settings(None);
	settings.external_services.insert("public-maps".to_owned());
	let rig = rig(endpoint.await, settings).await;
	assert!(rig.store.tenant_secrets.is_none() && rig.store.oauth_connections.is_none());
	for table in [
		"credential_store_resources",
		"credential_store_versions",
		"credential_store_keys",
		"retired_secret_names",
	] {
		for privilege in [
			"SELECT",
			"INSERT",
			"UPDATE",
			"DELETE",
			"TRUNCATE",
			"REFERENCES",
			"TRIGGER",
		] {
			let granted: bool =
				sqlx::query_scalar("SELECT has_table_privilege(current_user, $1, $2)")
					.bind(table)
					.bind(privilege)
					.fetch_one(rig.store.pool.driver())
					.await
					.unwrap();
			assert!(!granted, "Egress has {privilege} on {table}");
		}
	}
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	let mut gateway = rig
		.gateway(&[(SERVICE_HOST, upstream.address)], &pki.ca)
		.await;
	let client = rig.client(&gateway, &pki.ca);
	let url = format!(
		"http://{}/{SERVICE}/tiles/1",
		aidash_domain::egress::SERVICES_HOST
	);
	let metadata = rig.secrets.get(TENANT, SECRET_NAME).await.unwrap();
	aidash_server::database::test_root(async |outside| {
		rig.secrets
			.put(
				outside,
				TENANT,
				SECRET_NAME,
				Put {
					expected_revision: metadata.revision,
					value: None,
					hosts: Some(vec![FORBIDDEN_HOST.into()]),
				},
				"alice",
			)
			.await
	})
	.await
	.unwrap();
	let refused = client.get(&url).send().await.unwrap();
	assert_eq!(refused.status(), 424);
	assert_eq!(
		refused.json::<Value>().await.unwrap()["error"],
		"secret_unavailable"
	);
	let server = gateway.attacher.take().unwrap();
	server.abort();
	assert!(server.await.unwrap_err().is_cancelled());
	let unavailable = client.get(&url).send().await.unwrap();
	assert_eq!(unavailable.status(), 503);
	assert_eq!(
		unavailable.json::<Value>().await.unwrap()["error"],
		"broker_unavailable"
	);
	assert!(upstream.requests().is_empty());
	let plain = client
		.get(format!(
			"http://{}/public-maps/tiles/1",
			aidash_domain::egress::SERVICES_HOST
		))
		.send()
		.await
		.unwrap();
	assert_eq!(plain.status(), 200);
	assert_eq!(plain.text().await.unwrap(), "hello");
	let sent = upstream.requests();
	assert_eq!(sent.len(), 1);
	assert!(!sent[0].to_lowercase().contains("authorization:"));
	gateway.stop().await;
}

#[rstest]
#[timeout(TEST_BOUND)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_attachment_requires_a_certified_egress_caller(#[future] endpoint: EndpointFixture) {
	let rig = rig(endpoint.await, space_settings(None)).await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server.clone()).await;
	for presenter in ["memory-recovery", "activity", "worker"] {
		let gateway = rig
			.gateway_as(&[(SERVICE_HOST, upstream.address)], &pki.ca, presenter)
			.await;
		let response = rig
			.client(&gateway, &pki.ca)
			.get(format!(
				"http://{}/{SERVICE}/tiles/1",
				aidash_domain::egress::SERVICES_HOST
			))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 403, "{presenter}");
		assert_eq!(
			response.json::<Value>().await.unwrap()["error"],
			"secret_destination_refused"
		);
		gateway.stop().await;
	}
	assert!(upstream.requests().is_empty());
}
