//! End-to-end and unit tests for the gateway package download path, Tenant cache
//! integrity verification, PyPI `/simple/` rewriting, Debian gzip `Packages` parsing,
//! inspection-mode enforcement, and harness vs sandbox `vendor_hosts` isolation
//! (ADR 0295 Slice S5, EG.md §9).
use super::*;
use crate::{
	blob_store::ObjectPackageObjects,
	egress::{GatewaySettings, Upstreams, proxy, serve_with_manager},
};
use aidash_application::{
	Result,
	egress::{ConnectionRecord, Direction, ExternalAdmission, RefusalTally, ScopeSettings},
	packages::{OpenDownload, Opened, PackageAuthority, PackageObjects, SettledDownload, Verdict},
};
use aidash_domain::{
	ExecutionGeneration, RunId, TenantId, WorkspaceId,
	egress::{AllowedHosts, ScopeId},
	external_operations::DispatchPermit,
	package_download::Ecosystem,
};
use async_trait::async_trait;
use axum::{
	Router,
	body::Body as AxumBody,
	extract::State,
	http::{HeaderMap as AxumHeaderMap, StatusCode as AxumStatus, Uri},
	routing::any,
};
use flate2::{Compression, write::GzEncoder};
use hyper_util::{
	rt::{TokioExecutor, TokioIo},
	server::conn::auto::Builder as AutoBuilder,
	service::TowerToHyperService,
};
use object_store::ObjectStore;
use std::{
	collections::HashMap,
	io::Write,
	net::SocketAddr,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	sync::{Notify, watch},
};
use tokio_rustls::{
	TlsAcceptor,
	rustls::{
		ServerConfig,
		pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
	},
};

const RUN_CRED: &str = "aidash-run-v1-test-cred";
const HARNESS_CRED: &str = "aidash-harness-v1-test-cred";

fn basic_auth(credential: &str) -> String {
	format!(
		"Basic {}",
		base64::engine::general_purpose::STANDARD.encode(format!("aidash:{credential}"))
	)
}

fn scope_for(
	tenant_id: TenantId,
	allowed_hosts: AllowedHosts,
	inspect_downloads: bool,
	vendor_hosts: Vec<String>,
) -> ScopeSettings {
	ScopeSettings {
		tenant_id,
		execution_generation: ExecutionGeneration::FIRST.next().unwrap(),
		services: None,
		id: ScopeId {
			workspace_id: WorkspaceId::from(Uuid::from_u128(10)),
			run_id: RunId::from(Uuid::from_u128(20)),
		},
		allowed_hosts,
		budget: Default::default(),
		anomaly: Default::default(),
		operator_allows_all: true,
		tunnel_limits: Default::default(),
		inspect_downloads,
		vendor_hosts,
		denied_hosts: Default::default(),
	}
}

struct TestScopes {
	scopes: Mutex<HashMap<String, ScopeSettings>>,
	revoked: AtomicBool,
	debited_received: AtomicU64,
	forwarded_received: AtomicU64,
	records: Mutex<Vec<ConnectionRecord>>,
}

impl TestScopes {
	fn new(entries: impl IntoIterator<Item = (String, ScopeSettings)>) -> Self {
		Self {
			scopes: Mutex::new(entries.into_iter().collect()),
			revoked: AtomicBool::new(false),
			debited_received: AtomicU64::new(0),
			forwarded_received: AtomicU64::new(0),
			records: Mutex::new(Vec::new()),
		}
	}
}

#[async_trait]
impl EgressScopes for TestScopes {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings> {
		if self.revoked.load(Ordering::Acquire) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		self.scopes
			.lock()
			.unwrap()
			.get(credential)
			.cloned()
			.ok_or(aidash_application::Error::Unauthorized)
	}
	async fn admit_external(
		&self,
		_: &str,
		_: &str,
		_: DispatchPermit,
	) -> Result<ExternalAdmission> {
		unreachable!()
	}
	async fn admit_connection(&self, _: &ScopeSettings) -> Result<()> {
		if self.revoked.load(Ordering::Acquire) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		Ok(())
	}
	async fn check_active(&self, _: &ScopeSettings, credential: &str) -> Result<ScopeSettings> {
		self.resolve(credential).await
	}
	async fn debit(
		&self,
		_: &ScopeSettings,
		direction: Direction,
		cumulative: u64,
		_: chrono::NaiveDate,
		_: Uuid,
	) -> Result<()> {
		if self.revoked.load(Ordering::Acquire) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if direction == Direction::Received {
			self.debited_received
				.fetch_max(cumulative, Ordering::AcqRel);
		}
		Ok(())
	}
	async fn report_forwarded(
		&self,
		_: &ScopeSettings,
		_: Uuid,
		direction: Direction,
		cumulative: u64,
		_: chrono::NaiveDate,
	) -> Result<()> {
		if direction == Direction::Received {
			self.forwarded_received
				.fetch_max(cumulative, Ordering::AcqRel);
		}
		Ok(())
	}
	async fn refund(
		&self,
		_: &ScopeSettings,
		_: Direction,
		_: u64,
		_: chrono::NaiveDate,
	) -> Result<()> {
		Ok(())
	}
	async fn record(&self, record: ConnectionRecord) -> Result<()> {
		self.records.lock().unwrap().push(record);
		Ok(())
	}
	async fn record_refusals(&self, _: Vec<RefusalTally>) -> Result<()> {
		Ok(())
	}
	async fn notify_many_hosts(&self, _: &ScopeId, _: usize) -> Result<()> {
		Ok(())
	}
}

#[derive(Clone)]
struct CachedRow {
	entry: Uuid,
	sha256: String,
	size: u64,
	hosts: Vec<String>,
	verified_by: String,
}

#[derive(Clone)]
enum SettlePolicy {
	PublishVerified,
	HoldThen(
		Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
		Arc<Notify>,
		Verdict,
	),
	Always(Verdict),
}

struct FakePackages {
	cache: Mutex<HashMap<String, CachedRow>>,
	opened: Mutex<Vec<OpenDownload>>,
	settled: Mutex<Vec<SettledDownload>>,
	broken: Mutex<Vec<Uuid>>,
	policy: Mutex<SettlePolicy>,
}

impl FakePackages {
	fn new(policy: SettlePolicy) -> Self {
		Self {
			cache: Mutex::new(HashMap::new()),
			opened: Mutex::new(Vec::new()),
			settled: Mutex::new(Vec::new()),
			broken: Mutex::new(Vec::new()),
			policy: Mutex::new(policy),
		}
	}
}

#[async_trait]
impl PackageAuthority for FakePackages {
	async fn open(&self, _: &str, ask: OpenDownload) -> Result<Opened> {
		self.opened.lock().unwrap().push(ask.clone());
		if !ask.cacheable {
			return Ok(Opened::Miss);
		}
		if let Some(row) = self.cache.lock().unwrap().get(&ask.url).cloned() {
			return Ok(Opened::Hit {
				entry: row.entry,
				sha256: row.sha256,
				size: row.size,
				hosts: row.hosts,
				verified_by: row.verified_by,
			});
		}
		Ok(Opened::Miss)
	}

	async fn settle(&self, _: &str, done: SettledDownload) -> Result<Verdict> {
		self.settled.lock().unwrap().push(done.clone());
		let policy = self.policy.lock().unwrap().clone();
		match policy {
			SettlePolicy::PublishVerified => {
				if done.outcome == "cache_hit" {
					return Ok(Verdict::Deliver { publish: false });
				}
				if let (Some(entry), Verification::Verified { by, .. }) =
					(done.staged, &done.verification)
				{
					self.cache.lock().unwrap().insert(
						done.url.clone(),
						CachedRow {
							entry,
							sha256: done.sha256.clone(),
							size: done.size,
							hosts: done.hosts.clone(),
							verified_by: by.clone(),
						},
					);
					return Ok(Verdict::Deliver { publish: true });
				}
				Ok(Verdict::Deliver { publish: false })
			}
			SettlePolicy::HoldThen(entered, release, verdict) => {
				if let Some(tx) = entered.lock().unwrap().take() {
					let _ = tx.send(());
				}
				release.notified().await;
				Ok(verdict)
			}
			SettlePolicy::Always(verdict) => Ok(verdict),
		}
	}

	async fn broken(&self, _: &str, entry: Uuid) -> Result<()> {
		self.broken.lock().unwrap().push(entry);
		self.cache
			.lock()
			.unwrap()
			.retain(|_, row| row.entry != entry);
		Ok(())
	}
}

struct TlsUpstream {
	addr: SocketAddr,
	cert_der: Vec<u8>,
	stop: watch::Sender<bool>,
}

impl Drop for TlsUpstream {
	fn drop(&mut self) {
		let _ = self.stop.send(true);
	}
}

async fn start_tls_upstream(sans: Vec<String>, router: Router) -> TlsUpstream {
	let certified = rcgen::generate_simple_self_signed(sans).unwrap();
	let cert_der = certified.cert.der().to_vec();
	let key_der = certified.signing_key.serialize_der();
	let config = ServerConfig::builder_with_provider(Arc::new(
		tokio_rustls::rustls::crypto::ring::default_provider(),
	))
	.with_safe_default_protocol_versions()
	.unwrap()
	.with_no_client_auth()
	.with_single_cert(
		vec![CertificateDer::from(cert_der.clone())],
		PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
	)
	.unwrap();
	let acceptor = TlsAcceptor::from(Arc::new(config));
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (stop, mut stopping) = watch::channel(false);
	tokio::spawn(async move {
		loop {
			let accepted = tokio::select! {
				_ = stopping.changed() => break,
				res = listener.accept() => res,
			};
			let Ok((stream, _)) = accepted else { break };
			let acceptor = acceptor.clone();
			let router = router.clone();
			tokio::spawn(async move {
				let Ok(tls) = acceptor.accept(stream).await else {
					return;
				};
				let service = TowerToHyperService::new(router);
				let _ = AutoBuilder::new(TokioExecutor::new())
					.serve_connection(TokioIo::new(tls), service)
					.await;
			});
		}
	});
	TlsUpstream {
		addr,
		cert_der,
		stop,
	}
}

struct TestGateway {
	addr: SocketAddr,
	stop: watch::Sender<bool>,
	revocations: crate::egress::Revocations,
}

impl Drop for TestGateway {
	fn drop(&mut self) {
		let _ = self.stop.send(true);
	}
}

async fn start_gateway(
	scopes: Arc<dyn EgressScopes>,
	packages: Arc<dyn PackageAuthority>,
	objects: Arc<dyn PackageObjects>,
	hosts: Vec<(String, SocketAddr)>,
	roots: Vec<Vec<u8>>,
) -> TestGateway {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let (stop, stopping) = watch::channel(false);
	let revocations = crate::egress::Revocations::default();
	let settings = GatewaySettings {
		packages: Some(packages),
		package_objects: Some(objects),
		revocations: revocations.clone(),
		..Default::default()
	};
	let certs: Vec<reqwest::Certificate> = roots
		.iter()
		.map(|der| reqwest::Certificate::from_der(der).unwrap())
		.collect();
	let hosts_clone = hosts.clone();
	let upstreams = Upstreams::new(move |mut builder| {
		builder = builder.tls_certs_merge(certs.clone());
		for (host, target) in &hosts_clone {
			builder = builder.resolve(host, *target);
		}
		builder
	})
	.unwrap();
	let routes: HashMap<String, SocketAddr> = hosts
		.into_iter()
		.map(|(h, a)| (h.to_ascii_lowercase(), a))
		.collect();
	let manager = proxy::TunnelManager::new(stopping.clone()).with_routes(routes);
	tokio::spawn(async move {
		let _ = serve_with_manager(listener, scopes, settings, stopping, upstreams, manager).await;
	});
	TestGateway {
		addr,
		stop,
		revocations,
	}
}

fn proxy_client(gateway: SocketAddr, credential: &str) -> reqwest::Client {
	reqwest::Client::builder()
		.proxy(reqwest::Proxy::all(format!("http://aidash:{credential}@{gateway}")).unwrap())
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(15))
		.build()
		.unwrap()
}

#[test]
fn deb_packages_index_parses_plain_and_gzip_and_evicts_lru() {
	let hash = "a".repeat(64);
	let text = format!(
		"Package: curl\nVersion: 7.88.1-1\nFilename: pool/main/c/curl/curl_7.88.1-1_amd64.deb\nSHA256: {}\n\n",
		hash.to_uppercase()
	);
	let plain = parse_deb_packages_index(
		"deb.debian.org",
		"/debian/dists/bookworm/main/binary-amd64/Packages",
		text.as_bytes(),
	);
	assert_eq!(
		plain.get("deb.debian.org/debian/pool/main/c/curl/curl_7.88.1-1_amd64.deb"),
		Some(&hash)
	);

	let mut gz = GzEncoder::new(Vec::new(), Compression::default());
	gz.write_all(text.as_bytes()).unwrap();
	let gz_bytes = gz.finish().unwrap();
	let parsed_gz = parse_deb_packages_index(
		"deb.debian.org",
		"/debian/dists/bookworm/main/binary-amd64/Packages.gz",
		&gz_bytes,
	);
	assert_eq!(parsed_gz, plain);

	let cache = DebIndexCache::default();
	for i in 0..70 {
		let mut entries = HashMap::new();
		entries.insert(
			format!("deb.debian.org/pool/pkg_{i}_1.0_amd64.deb"),
			format!("{i:064x}"),
		);
		cache.insert(format!("idx-{i}"), entries);
	}
	assert!(
		cache
			.lookup("deb.debian.org", "/pool/pkg_0_1.0_amd64.deb")
			.is_none()
	);
	assert_eq!(
		cache.lookup("deb.debian.org", "/pool/pkg_69_1.0_amd64.deb"),
		Some(format!("{:064x}", 69))
	);
}

#[test]
fn pypi_simple_rewrite_updates_html_and_json_and_caps_at_32_mib() {
	let html = br#"<a href="https://files.pythonhosted.org/packages/ab/demo-1.0.whl">demo</a>"#;
	let rewritten = String::from_utf8(rewrite_pypi_simple_body(html).unwrap()).unwrap();
	assert!(rewritten.contains(
		"http://files.pythonhosted.org.packages.aidash.internal/packages/ab/demo-1.0.whl"
	));
	assert!(!rewritten.contains("https://files.pythonhosted.org/"));

	let json_body =
		br#"{"files":[{"url":"https://files.pythonhosted.org/packages/cd/demo-1.0.tar.gz"}]}"#;
	let rewritten_json = String::from_utf8(rewrite_pypi_simple_body(json_body).unwrap()).unwrap();
	assert!(rewritten_json.contains(
		"http://files.pythonhosted.org.packages.aidash.internal/packages/cd/demo-1.0.tar.gz"
	));

	let huge = vec![b'a'; MAX_PYPI_SIMPLE_BYTES + 1];
	assert!(rewrite_pypi_simple_body(&huge).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn npm_miss_then_hit_calls_upstream_once_and_debits_received_bytes() {
	let payload = b"authentic-lodash-tarball-payload".to_vec();
	let integrity = format!(
		"sha512-{}",
		base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&payload))
	);
	let tarball_hits = Arc::new(AtomicUsize::new(0));
	let state = (payload.clone(), integrity, tarball_hits.clone());

	let router = Router::new()
		.fallback(any(
			|State((body, integrity, hits)): State<(Vec<u8>, String, Arc<AtomicUsize>)>,
			 uri: Uri| async move {
				if uri.path().ends_with(".tgz") {
					hits.fetch_add(1, Ordering::SeqCst);
					(AxumStatus::OK, body)
				} else {
					let meta = serde_json::json!({
						"name": "lodash",
						"version": "4.17.21",
						"dist": {
							"tarball": "https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz",
							"integrity": integrity
						}
					});
					(AxumStatus::OK, serde_json::to_vec(&meta).unwrap())
				}
			},
		))
		.with_state(state);

	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(tenant, AllowedHosts::default(), false, vec![]),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let backend: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
	let objects = Arc::new(ObjectPackageObjects::new(backend));
	let gw = start_gateway(
		scopes.clone(),
		packages.clone(),
		objects,
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let url = "http://registry.npmjs.org.packages.aidash.internal/lodash/-/lodash-4.17.21.tgz";

	// Miss: fetches upstream, verifies dist.integrity, and publishes to Tenant cache.
	let first = client.get(url).send().await.unwrap();
	assert_eq!(first.status(), StatusCode::OK);
	assert_eq!(first.bytes().await.unwrap().as_ref(), payload.as_slice());
	assert_eq!(tarball_hits.load(Ordering::SeqCst), 1);

	// Wait briefly for streaming settle to complete cache publication.
	tokio::time::sleep(Duration::from_millis(100)).await;
	assert!(
		packages
			.cache
			.lock()
			.unwrap()
			.contains_key("https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz")
	);

	// Reset debit counter so we prove the cache hit still debits Direction::Received (EG4).
	scopes.debited_received.store(0, Ordering::Release);
	let second = client.get(url).send().await.unwrap();
	assert_eq!(second.status(), StatusCode::OK);
	assert_eq!(second.bytes().await.unwrap().as_ref(), payload.as_slice());
	assert_eq!(
		tarball_hits.load(Ordering::SeqCst),
		1,
		"cache hit must not call upstream tarball again"
	);
	assert!(
		scopes.debited_received.load(Ordering::Acquire) >= payload.len() as u64,
		"cache hit must debit Direction::Received"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupted_cached_object_is_never_delivered_refetches_upstream_and_calls_broken() {
	let payload = b"authentic-pkg-bytes-v1".to_vec();
	let integrity = format!(
		"sha512-{}",
		base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&payload))
	);
	let tarball_hits = Arc::new(AtomicUsize::new(0));
	let router = Router::new()
		.fallback(any(
			|State((body, integrity, hits)): State<(Vec<u8>, String, Arc<AtomicUsize>)>,
			 uri: Uri| async move {
				if uri.path().ends_with(".tgz") {
					hits.fetch_add(1, Ordering::SeqCst);
					(AxumStatus::OK, body)
				} else {
					let meta = serde_json::json!({
						"dist": {
							"tarball": "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
							"integrity": integrity
						}
					});
					(AxumStatus::OK, serde_json::to_vec(&meta).unwrap())
				}
			},
		))
		.with_state((payload.clone(), integrity, tarball_hits.clone()));

	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(tenant, AllowedHosts::default(), false, vec![]),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let backend = Arc::new(object_store::memory::InMemory::new());
	let objects = Arc::new(ObjectPackageObjects::new(backend.clone()));
	let gw = start_gateway(
		scopes,
		packages.clone(),
		objects.clone(),
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let url = "http://registry.npmjs.org.packages.aidash.internal/pkg/-/pkg-1.0.0.tgz";
	assert_eq!(
		client.get(url).send().await.unwrap().bytes().await.unwrap(),
		payload
	);
	tokio::time::sleep(Duration::from_millis(100)).await;

	// Corrupt the stored object in place without changing the cache row metadata.
	let entry_id = packages
		.cache
		.lock()
		.unwrap()
		.get("https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz")
		.unwrap()
		.entry;
	objects
		.put(
			tenant,
			entry_id,
			Box::pin(std::io::Cursor::new(b"TAMPERED-BYTES-EVIL!!")),
		)
		.await
		.unwrap();

	// Next request must verify SHA-256 BEFORE byte 0, mark broken, and refetch authentic bytes.
	let resp = client.get(url).send().await.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	assert_eq!(resp.bytes().await.unwrap().as_ref(), payload.as_slice());
	assert_eq!(tarball_hits.load(Ordering::SeqCst), 2);
	assert_eq!(packages.broken.lock().unwrap().as_slice(), &[entry_id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_upstream_hash_is_delivered_unverified_and_never_published() {
	let payload = b"actual-tarball-content".to_vec();
	let wrong_integrity = format!(
		"sha512-{}",
		base64::engine::general_purpose::STANDARD.encode(Sha512::digest(b"different-bytes"))
	);
	let router = Router::new()
		.fallback(any(
			|State((body, integrity)): State<(Vec<u8>, String)>, uri: Uri| async move {
				if uri.path().ends_with(".tgz") {
					(AxumStatus::OK, body)
				} else {
					let meta = serde_json::json!({
						"dist": {
							"tarball": "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
							"integrity": integrity
						}
					});
					(AxumStatus::OK, serde_json::to_vec(&meta).unwrap())
				}
			},
		))
		.with_state((payload.clone(), wrong_integrity));

	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(tenant, AllowedHosts::default(), false, vec![]),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes,
		packages.clone(),
		objects,
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let resp = client
		.get("http://registry.npmjs.org.packages.aidash.internal/bad/-/bad-1.0.0.tgz")
		.send()
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	assert_eq!(resp.bytes().await.unwrap().as_ref(), payload.as_slice());
	tokio::time::sleep(Duration::from_millis(100)).await;
	assert!(packages.cache.lock().unwrap().is_empty());
	let settled = packages.settled.lock().unwrap();
	assert_eq!(settled.len(), 1);
	assert_eq!(settled[0].verification, Verification::Unverifiable);
	assert!(settled[0].staged.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirect_to_forbidden_host_is_refused_with_403() {
	let router = Router::new().fallback(any(|| async move {
		(
			AxumStatus::FOUND,
			[(
				axum::http::header::LOCATION,
				"https://evil.example/payload.tgz",
			)],
		)
	}));
	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(
			tenant,
			AllowedHosts {
				hosts: vec!["registry.npmjs.org".into()],
				allow_all: false,
			},
			false,
			vec![],
		),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes,
		packages,
		objects,
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let resp = client
		.get("http://registry.npmjs.org.packages.aidash.internal/redirect/-/redirect-1.0.0.tgz")
		.send()
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::FORBIDDEN);
	assert!(resp.text().await.unwrap().contains("egress_host_forbidden"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_headers_range_and_query_are_forwarded_and_never_cached() {
	let payload = b"private-tarball-bytes".to_vec();
	let integrity = format!(
		"sha512-{}",
		base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&payload))
	);
	let router = Router::new()
		.fallback(any(
			|State((body, integrity)): State<(Vec<u8>, String)>, uri: Uri| async move {
				if uri.path().ends_with(".tgz") {
					(AxumStatus::OK, body)
				} else {
					let meta = serde_json::json!({
						"dist": {
							"tarball": "https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz",
							"integrity": integrity
						}
					});
					(AxumStatus::OK, serde_json::to_vec(&meta).unwrap())
				}
			},
		))
		.with_state((payload.clone(), integrity));

	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(tenant, AllowedHosts::default(), false, vec![]),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes,
		packages.clone(),
		objects,
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let base = "http://registry.npmjs.org.packages.aidash.internal/priv/-/priv-1.0.0.tgz";

	// 1) Authorization header
	assert_eq!(
		client
			.get(base)
			.header("authorization", "Bearer secret-registry-token")
			.send()
			.await
			.unwrap()
			.bytes()
			.await
			.unwrap(),
		payload
	);
	// 2) Cookie header
	assert_eq!(
		client
			.get(base)
			.header("cookie", "sid=secret")
			.send()
			.await
			.unwrap()
			.bytes()
			.await
			.unwrap(),
		payload
	);
	// 3) Range header
	assert_eq!(
		client
			.get(base)
			.header("range", "bytes=0-10")
			.send()
			.await
			.unwrap()
			.bytes()
			.await
			.unwrap(),
		payload
	);
	// 4) Query string with signed token
	assert_eq!(
		client
			.get(format!("{base}?token=top-secret-sig"))
			.send()
			.await
			.unwrap()
			.bytes()
			.await
			.unwrap(),
		payload
	);
	tokio::time::sleep(Duration::from_millis(120)).await;

	assert!(packages.cache.lock().unwrap().is_empty());
	let opened = packages.opened.lock().unwrap();
	assert_eq!(opened.len(), 4);
	assert!(opened.iter().all(|o| !o.cacheable));
	assert!(opened[3].query_dropped);
	assert!(
		!opened[3].url.contains("top-secret-sig"),
		"query must never appear in recorded URL"
	);
	let settled = packages.settled.lock().unwrap();
	assert_eq!(settled.len(), 4);
	assert!(settled[3].query_dropped);
	assert!(!settled[3].url.contains("top-secret-sig"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_mid_body_cuts_stream_and_deletes_staged_object() {
	let release_second = Arc::new(Notify::new());
	let router = Router::new()
		.fallback(any(|State(release): State<Arc<Notify>>| async move {
			let stream = async_stream::stream! {
				yield Ok::<_, std::io::Error>(Bytes::from_static(b"first-chunk-"));
				release.notified().await;
				yield Ok::<_, std::io::Error>(Bytes::from_static(b"second-chunk-never-sent"));
			};
			AxumBody::from_stream(stream)
		}))
		.with_state(release_second.clone());

	let upstream = start_tls_upstream(vec!["registry.npmjs.org".into()], router).await;
	let tenant = TenantId::from(Uuid::new_v4());
	let run_scope = scope_for(tenant, AllowedHosts::default(), false, vec![]);
	let scopes = Arc::new(TestScopes::new([(RUN_CRED.into(), run_scope.clone())]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes.clone(),
		packages,
		objects.clone(),
		vec![("registry.npmjs.org".into(), upstream.addr)],
		vec![upstream.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	let mut resp = client
		.get("http://registry.npmjs.org.packages.aidash.internal/slow/-/slow-1.0.0.tgz")
		.send()
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::OK);
	let first = resp.chunk().await.unwrap().unwrap();
	assert_eq!(first.as_ref(), b"first-chunk-");

	// Revoke mid-body!
	scopes.revoked.store(true, Ordering::Release);
	gw.revocations.revoke(
		run_scope.id.workspace_id,
		run_scope.id.run_id,
		run_scope.execution_generation,
	);
	release_second.notify_waiters();

	let next = resp.chunk().await;
	assert!(
		next.is_err() || next.unwrap().is_none(),
		"revoked mid-body stream must abort and never deliver second chunk"
	);
	tokio::time::sleep(Duration::from_millis(120)).await;
	let leftover = objects
		.list_older_than(tenant, chrono::Utc::now() + chrono::Duration::hours(1))
		.await
		.unwrap();
	assert!(
		leftover.is_empty(),
		"aborted download must delete staged object, found {leftover:?}"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspection_mode_refuses_connect_holds_bytes_until_verdict_inspects_post_and_separates_vendor_hosts()
 {
	let payload = b"inspected-artifact-bytes".to_vec();
	let post_payload = b"git-pack-response-bytes".to_vec();
	let router = Router::new()
		.fallback(any(
			|State((get_body, post_body)): State<(Vec<u8>, Vec<u8>)>,
			 method: axum::http::Method| async move {
				if method == axum::http::Method::POST {
					(AxumStatus::OK, post_body)
				} else {
					(AxumStatus::OK, get_body)
				}
			},
		))
		.with_state((payload.clone(), post_payload.clone()));

	let upstream = start_tls_upstream(
		vec!["registry.npmjs.org".into(), "github.com".into()],
		router,
	)
	.await;
	// Plain TCP listener acting as vendor TLS endpoint for CONNECT check.
	let vendor_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let vendor_addr = vendor_listener.local_addr().unwrap();
	let _vendor_accept = tokio::spawn(async move {
		while let Ok((mut s, _)) = vendor_listener.accept().await {
			let _ = s.shutdown().await;
		}
	});

	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([
		(
			RUN_CRED.into(),
			scope_for(tenant, AllowedHosts::default(), true, vec![]),
		),
		(
			HARNESS_CRED.into(),
			scope_for(
				tenant,
				AllowedHosts::none(),
				true,
				vec!["api.anthropic.com".into()],
			),
		),
	]));

	let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
	let release = Arc::new(Notify::new());
	let packages = Arc::new(FakePackages::new(SettlePolicy::HoldThen(
		Arc::new(Mutex::new(Some(entered_tx))),
		release.clone(),
		Verdict::Refused {
			code: PACKAGE_REFUSED.into(),
			findings: vec![],
		},
	)));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes,
		packages.clone(),
		objects,
		vec![
			("registry.npmjs.org".into(), upstream.addr),
			("github.com".into(), upstream.addr),
			("api.anthropic.com".into(), vendor_addr),
		],
		vec![upstream.cert_der.clone()],
	)
	.await;

	// 1) CONNECT under inspection mode: sandbox refused with 403 egress_inspection_required,
	//    even for vendor host; harness credential allowed for its vendor host!
	async fn raw_connect(addr: SocketAddr, host: &str, cred: &str) -> String {
		let mut sock = TcpStream::connect(addr).await.unwrap();
		let req = format!(
			"CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\nProxy-Authorization: {}\r\n\r\n",
			basic_auth(cred)
		);
		sock.write_all(req.as_bytes()).await.unwrap();
		let mut buf = vec![0u8; 1024];
		let n = sock.read(&mut buf).await.unwrap();
		String::from_utf8_lossy(&buf[..n]).into_owned()
	}
	let sandbox_pkg_connect = raw_connect(gw.addr, "registry.npmjs.org", RUN_CRED).await;
	assert!(
		sandbox_pkg_connect.starts_with("HTTP/1.1 403")
			&& sandbox_pkg_connect.contains(aidash_domain::egress::INSPECTION_REQUIRED),
		"unexpected response: {sandbox_pkg_connect}"
	);
	let sandbox_vendor_connect = raw_connect(gw.addr, "api.anthropic.com", RUN_CRED).await;
	assert!(
		sandbox_vendor_connect.starts_with("HTTP/1.1 403")
			&& sandbox_vendor_connect.contains(aidash_domain::egress::INSPECTION_REQUIRED),
		"sandbox must not tunnel vendor host: {sandbox_vendor_connect}"
	);
	let harness_vendor_connect = raw_connect(gw.addr, "api.anthropic.com", HARNESS_CRED).await;
	assert!(
		harness_vendor_connect.starts_with("HTTP/1.1 200"),
		"harness credential must keep CONNECT to vendor_hosts under inspection: {harness_vendor_connect}"
	);

	// 2) No byte delivered before settle verdict; refused verdict returns 403 package_refused.
	let client = proxy_client(gw.addr, RUN_CRED);
	let client_clone = client.clone();
	let mut req_task = tokio::spawn(async move {
		client_clone
			.get("http://registry.npmjs.org.packages.aidash.internal/blocked/-/blocked-1.0.0.tgz")
			.send()
			.await
			.unwrap()
	});
	entered_rx.await.unwrap();
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut req_task)
			.await
			.is_err(),
		"response must not start before settle verdict"
	);
	release.notify_waiters();
	let resp = req_task.await.unwrap();
	assert_eq!(resp.status(), StatusCode::FORBIDDEN);
	let body = resp.text().await.unwrap();
	assert!(body.contains(PACKAGE_REFUSED));
	assert!(!body.contains("inspected-artifact-bytes"));

	// 3) Inspector unavailable fails closed with 503 package_inspection_unavailable.
	*packages.policy.lock().unwrap() = SettlePolicy::Always(Verdict::Refused {
		code: INSPECTION_UNAVAILABLE.into(),
		findings: vec![],
	});
	let unavail = client
		.get("http://registry.npmjs.org.packages.aidash.internal/pkg/-/pkg-1.0.0.tgz")
		.send()
		.await
		.unwrap();
	assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);
	assert!(
		unavail
			.text()
			.await
			.unwrap()
			.contains(INSPECTION_UNAVAILABLE)
	);

	// 4) Pending inspection returns 503 package_inspection_pending + Retry-After: 30.
	*packages.policy.lock().unwrap() = SettlePolicy::Always(Verdict::Pending);
	let pending = client
		.get("http://registry.npmjs.org.packages.aidash.internal/pkg/-/pkg-1.0.0.tgz")
		.send()
		.await
		.unwrap();
	assert_eq!(pending.status(), StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(
		pending
			.headers()
			.get(RETRY_AFTER)
			.and_then(|v| v.to_str().ok()),
		Some("30")
	);
	assert!(pending.text().await.unwrap().contains(INSPECTION_PENDING));

	// 5) POST response (e.g. git-upload-pack) is inspected as Ecosystem::File before delivery.
	*packages.policy.lock().unwrap() = SettlePolicy::Always(Verdict::Deliver { publish: false });
	let git_resp = client
		.post("http://github.com.packages.aidash.internal/org/repo.git/git-upload-pack")
		.body("want 1234")
		.send()
		.await
		.unwrap();
	assert_eq!(git_resp.status(), StatusCode::OK);
	assert_eq!(
		git_resp.bytes().await.unwrap().as_ref(),
		post_payload.as_slice()
	);
	let last_settled = packages.settled.lock().unwrap().last().unwrap().clone();
	assert_eq!(last_settled.artifact.ecosystem, Ecosystem::File);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pypi_simple_rewrites_links_and_deb_gz_index_verifies_deb_artifact() {
	let deb_bytes = b"simulated-debian-package-binary".to_vec();
	let deb_sha = format!("{:x}", Sha256::digest(&deb_bytes));
	let packages_txt = format!(
		"Package: curl\nVersion: 7.88.1-1\nFilename: pool/main/c/curl/curl_7.88.1-1_amd64.deb\nSHA256: {deb_sha}\n\n"
	);
	let mut gz = GzEncoder::new(Vec::new(), Compression::default());
	gz.write_all(packages_txt.as_bytes()).unwrap();
	let packages_gz = gz.finish().unwrap();

	let pypi_router = Router::new().fallback(any(|| async move {
		let mut headers = AxumHeaderMap::new();
		headers.insert(axum::http::header::ETAG, "\"etag-123\"".parse().unwrap());
		(
			AxumStatus::OK,
			headers,
			r#"<a href="https://files.pythonhosted.org/packages/11/requests-2.32.3-py3-none-any.whl">whl</a>"#,
		)
	}));
	let deb_router = Router::new()
		.fallback(any(
			|State((gz_body, deb_body)): State<(Vec<u8>, Vec<u8>)>, uri: Uri| async move {
				if uri.path().ends_with("Packages.gz") {
					(AxumStatus::OK, gz_body)
				} else {
					(AxumStatus::OK, deb_body)
				}
			},
		))
		.with_state((packages_gz, deb_bytes.clone()));

	let pypi_up = start_tls_upstream(vec!["pypi.org".into()], pypi_router).await;
	let deb_up = start_tls_upstream(vec!["deb.debian.org".into()], deb_router).await;

	let tenant = TenantId::from(Uuid::new_v4());
	let scopes = Arc::new(TestScopes::new([(
		RUN_CRED.into(),
		scope_for(tenant, AllowedHosts::default(), false, vec![]),
	)]));
	let packages = Arc::new(FakePackages::new(SettlePolicy::PublishVerified));
	let objects = Arc::new(ObjectPackageObjects::new(Arc::new(
		object_store::memory::InMemory::new(),
	)));
	let gw = start_gateway(
		scopes,
		packages.clone(),
		objects,
		vec![
			("pypi.org".into(), pypi_up.addr),
			("deb.debian.org".into(), deb_up.addr),
		],
		vec![pypi_up.cert_der.clone(), deb_up.cert_der.clone()],
	)
	.await;

	let client = proxy_client(gw.addr, RUN_CRED);
	// PyPI /simple/ rewrite drops ETag and rewrites files.pythonhosted.org links.
	let simple = client
		.get("http://pypi.org.packages.aidash.internal/simple/requests/")
		.send()
		.await
		.unwrap();
	assert_eq!(simple.status(), StatusCode::OK);
	assert!(simple.headers().get(ETAG).is_none());
	let simple_html = simple.text().await.unwrap();
	assert!(simple_html.contains(
		"http://files.pythonhosted.org.packages.aidash.internal/packages/11/requests-2.32.3-py3-none-any.whl"
	));

	// Debian apt HTTP fetches Packages.gz (upgraded to HTTPS) then verifies .deb against it!
	let idx = client
		.get("http://deb.debian.org/debian/dists/bookworm/main/binary-amd64/Packages.gz")
		.send()
		.await
		.unwrap();
	assert_eq!(idx.status(), StatusCode::OK);
	let _ = idx.bytes().await.unwrap();

	let deb = client
		.get("http://deb.debian.org/debian/pool/main/c/curl/curl_7.88.1-1_amd64.deb")
		.send()
		.await
		.unwrap();
	assert_eq!(deb.status(), StatusCode::OK);
	assert_eq!(deb.bytes().await.unwrap().as_ref(), deb_bytes.as_slice());
	tokio::time::sleep(Duration::from_millis(100)).await;

	let settled = packages.settled.lock().unwrap();
	assert_eq!(settled.len(), 1);
	assert_eq!(settled[0].artifact.ecosystem, Ecosystem::Deb);
	assert_eq!(
		settled[0].verification,
		Verification::verified("deb_packages_index", format!("sha256:{deb_sha}"))
	);
	assert!(
		packages
			.cache
			.lock()
			.unwrap()
			.contains_key("https://deb.debian.org/debian/pool/main/c/curl/curl_7.88.1-1_amd64.deb")
	);
}
