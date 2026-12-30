//! Preview gateway: session lifetime, host folding and periodic expiry.
use super::*;
use aidash_domain::preview::{PreviewLabel, PreviewSecret, SESSION_SECONDS};
use aidash_server::capabilities::preview_gateway_for_test;
use chrono::{Duration, Utc};

/// The fixture token's Tenant, subject and credential. The identity type is
/// private to the server crate, so read the credential id from its store.
async fn identity(c: &CoreFixture) -> (String, String, Uuid) {
	let credential: Uuid = sqlx::query_scalar(
		"SELECT id FROM authorization_credentials
		 WHERE tenant = 'acme' AND subject = 'alice' LIMIT 1",
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	("acme".into(), "alice".into(), credential)
}

async fn insert_preview(c: &CoreFixture, preview: Uuid, tenant: &str, label: &str, subject: &str) {
	let run = admit(c).await;
	let live = Uuid::new_v4();
	let now = Utc::now();
	let db = c.f.store.pool.fixture_driver();
	sqlx::query(
		"INSERT INTO core_live_previews
		 (id, tenant, run_id, port, state, idle_seconds, absolute_seconds, started_at, last_request_at, expires_at)
		 VALUES ($1, $2, $3, 3000, 'running', 900, 7200, $4, $4, $5)",
	)
	.bind(live).bind(tenant).bind(run.id).bind(now).bind(now + Duration::hours(2))
	.execute(db).await.unwrap();
	sqlx::query(
		"INSERT INTO core_previews (id, tenant, kind, live_preview_id, label, created_by)
		 VALUES ($1, $2, 'live', $3, $4, $5)",
	)
	.bind(preview)
	.bind(tenant)
	.bind(live)
	.bind(label)
	.bind(subject)
	.execute(db)
	.await
	.unwrap();
}

async fn insert_session(
	c: &CoreFixture,
	preview: Uuid,
	tenant: &str,
	subject: &str,
	credential: Uuid,
	secret: &str,
	expires_at: chrono::DateTime<Utc>,
) {
	sqlx::query(
		"INSERT INTO core_preview_sessions
		 (id, tenant, preview_id, subject, credential_id, origin, digest, served_bytes, expires_at)
		 VALUES ($1, $2, $3, $4, $5, 'https://dashboard.example', $6, 0, $7)",
	)
	.bind(Uuid::new_v4())
	.bind(tenant)
	.bind(preview)
	.bind(subject)
	.bind(credential)
	.bind(PreviewSecret::parse(secret).unwrap().digest())
	.bind(expires_at)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
}

async fn insert_ticket(
	c: &CoreFixture,
	preview: Uuid,
	tenant: &str,
	subject: &str,
	credential: Uuid,
	secret: &str,
	expires_at: chrono::DateTime<Utc>,
) {
	sqlx::query(
		"INSERT INTO core_preview_tickets
		 (id, tenant, preview_id, subject, credential_id, origin, digest, expires_at)
		 VALUES ($1, $2, $3, $4, $5, 'https://dashboard.example', $6, $7)",
	)
	.bind(Uuid::new_v4())
	.bind(tenant)
	.bind(preview)
	.bind(subject)
	.bind(credential)
	.bind(PreviewSecret::parse(secret).unwrap().digest())
	.bind(expires_at)
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
}

async fn count(c: &CoreFixture, table: &str) -> i64 {
	sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// The gateway over a store of its own database role, as its Pod runs it: a
/// right that the role lacks fails here as it does there (#2748).
async fn gateway(c: &CoreFixture) -> std::sync::Arc<dyn aidash_application::preview::Authority> {
	let pool = sqlx::PgPool::connect(&common::with_login(
		&c.f.config.database_url,
		"aidash_preview",
	))
	.await
	.unwrap();
	let store =
		aidash_server::store::Store::from_gateway_pool(pool.into(), c.f.config.deployment.clone())
			.await
			.unwrap()
			.with_dashboard_policy(c.f.config.dashboard_policy())
			.with_preview(Some("localhost".into()), Some(3000));
	preview_gateway_for_test(store, "localhost")
}

#[rstest::rstest]
#[tokio::test]
async fn a_preview_ticket_is_single_use_and_expires(#[future] capability_fixture: CoreFixture) {
	let c = capability_fixture.await;
	let (tenant, subject, credential) = identity(&c).await;
	let preview = Uuid::new_v4();
	let label = PreviewLabel::generate().unwrap();
	insert_preview(&c, preview, &tenant, label.as_str(), &subject).await;
	let ticket = "t".repeat(43);
	insert_ticket(
		&c,
		preview,
		&tenant,
		&subject,
		credential,
		&ticket,
		Utc::now() + Duration::seconds(60),
	)
	.await;
	let host = format!("{}.localhost", label.as_str());
	gateway(&c).await.exchange(&host, &ticket).await.unwrap();
	assert!(
		gateway(&c)
			.await
			.exchange(&host, &ticket)
			.await
			.unwrap_err()
			.is_forbidden(),
		"a consumed ticket cannot be exchanged twice"
	);
	let expired = "x".repeat(43);
	insert_ticket(
		&c,
		preview,
		&tenant,
		&subject,
		credential,
		&expired,
		Utc::now() - Duration::seconds(1),
	)
	.await;
	assert!(
		gateway(&c)
			.await
			.exchange(&host, &expired)
			.await
			.unwrap_err()
			.is_forbidden(),
		"an expired ticket cannot be exchanged"
	);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn the_reclamation_sweep_removes_expired_tickets_and_sessions(
	#[future] capability_fixture: CoreFixture,
) {
	let c = capability_fixture.await;
	let (tenant, subject, credential) = identity(&c).await;
	let preview = Uuid::new_v4();
	let label = PreviewLabel::generate().unwrap();
	insert_preview(&c, preview, &tenant, label.as_str(), &subject).await;
	let expired = Utc::now() - Duration::seconds(1);
	insert_ticket(
		&c,
		preview,
		&tenant,
		&subject,
		credential,
		&"q".repeat(43),
		expired,
	)
	.await;
	insert_session(
		&c,
		preview,
		&tenant,
		&subject,
		credential,
		&"r".repeat(43),
		expired,
	)
	.await;
	insert_session(
		&c,
		preview,
		&tenant,
		&subject,
		credential,
		&"s".repeat(43),
		Utc::now() + Duration::seconds(SESSION_SECONDS),
	)
	.await;
	assert_eq!(count(&c, "core_preview_tickets").await, 1);
	assert_eq!(count(&c, "core_preview_sessions").await, 2);
	let WorkerControl { stop, receiver: rx } = worker_control();
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		c.f.store.clone(),
		rx,
	));
	tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
	assert_eq!(
		count(&c, "core_preview_tickets").await,
		0,
		"the sweep removes an expired ticket"
	);
	assert_eq!(
		count(&c, "core_preview_sessions").await,
		1,
		"the sweep removes only the expired session"
	);
	let _ = stop.send(true);
	worker.await.unwrap().unwrap();
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deployment_startup_refuses_preview_and_dashboard_domains_on_the_same_site(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: common::RuntimeFixture,
) {
	let (f, url, schema) = runtime.parts();
	let mut settings = common::settings_for(&url);
	settings.deployment.endpoint = "https://dashboard.example.com".into();
	settings.preview.domain = Some("example.com".into());
	let context = reinhardt::test::fixtures::injection_context::default();

	let result =
		aidash_server::bootstrap::initialize(&context, &settings, f.store.pool.connection()).await;
	let Err(error) = result else {
		panic!("startup must refuse the shared site");
	};
	assert_eq!(
		error.to_string(),
		"preview domain and dashboard origin share a registrable domain",
		"{error:?}"
	);
	common::cleanup(f, &url, &schema).await;
}

/// The dashboard origin a ticket is requested from; it becomes the only
/// origin that may frame the preview (ADR 0068, ADR 0069).
pub(super) const DASHBOARD: &str = "https://dashboard.example";

/// The Preview gateway listening on loopback over this fixture's store, as
/// `RuntimeTasks` starts it in-process. Requests name the preview's subdomain
/// in `Host` themselves, so no resolver needs to know `*.localhost`.
pub(super) struct PreviewGateway {
	pub address: std::net::SocketAddr,
	stop: tokio::sync::watch::Sender<bool>,
	serving: tokio::task::JoinHandle<aidash_integrations::Result<()>>,
	client: reqwest::Client,
}

impl PreviewGateway {
	pub async fn start(c: &CoreFixture, sizes: Option<(usize, usize, usize)>) -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let authority = gateway(c).await;
		let serving = match sizes {
			Some(sizes) => tokio::spawn(aidash_integrations::preview::serve_with_slot_sizes(
				listener, authority, sizes, stopping,
			)),
			None => tokio::spawn(aidash_integrations::preview::serve(
				listener, authority, stopping,
			)),
		};
		let client = reqwest::Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			// An idle pooled connection would hold one of the gateway's slots.
			.pool_max_idle_per_host(0)
			.timeout(std::time::Duration::from_secs(30))
			.build()
			.unwrap();
		Self {
			address,
			stop,
			serving,
			client,
		}
	}

	pub fn request(
		&self,
		method: reqwest::Method,
		host: &str,
		path: &str,
		cookie: Option<&str>,
	) -> reqwest::RequestBuilder {
		let mut request = self
			.client
			.request(method, format!("http://{}{path}", self.address))
			.header("host", host);
		if let Some(cookie) = cookie {
			request = request.header(
				"cookie",
				format!("{}={cookie}", aidash_domain::preview::COOKIE),
			);
		}
		request
	}

	pub async fn get(&self, host: &str, path: &str, cookie: Option<&str>) -> reqwest::Response {
		self.request(reqwest::Method::GET, host, path, cookie)
			.send()
			.await
			.unwrap()
	}

	/// Exchange `ticket` and return the session cookie's value. The cookie is
	/// `Secure`, so a client jar would not send it back over plain HTTP.
	pub async fn exchange(&self, host: &str, ticket: &str) -> String {
		let response = self
			.get(host, &format!("/__aidash/ticket?t={ticket}"), None)
			.await;
		assert_eq!(response.status(), 303, "the ticket is exchanged once");
		let cookie = response.headers()["set-cookie"].to_str().unwrap();
		cookie
			.split(';')
			.next()
			.unwrap()
			.strip_prefix(&format!("{}=", aidash_domain::preview::COOKIE))
			.unwrap()
			.to_owned()
	}

	pub async fn stop(self) {
		self.stop.send_replace(true);
		self.serving.await.unwrap().unwrap();
	}
}

/// Give the fixture's application a preview domain, as `[preview]` does.
pub(super) fn offer_previews(c: &CoreFixture) -> Federation {
	let mut f = c.f.clone();
	f.config.preview = Some(
		aidash_server::apps::execution::serializers::preview::PreviewConfig {
			domain: "localhost".into(),
			listen: "127.0.0.1:8960".parse().unwrap(),
			in_process: false,
			public_port: None,
			pod_port: 3000,
			handover_port: 6080,
			federation_hold_days: 30,
		},
	);
	f.store.preview_domain = Some("localhost".into());
	c.app.context.set_singleton(f.clone());
	f
}

/// Ask the dashboard API for a ticket the way the dashboard does.
pub(super) async fn issue_ticket(c: &CoreFixture, path: &str, body: Value) -> (u16, Value) {
	let response = c
		.app
		.api_http
		.request(http::Method::POST, path)
		.header("authorization", format!("Bearer {}", c.token))
		.header("origin", DASHBOARD)
		.json(&body)
		.send()
		.await
		.unwrap();
	let status = response.status_code();
	(status, serde_json::from_slice(response.body()).unwrap())
}

/// The preview's host and the ticket secret from an issued ticket URL.
pub(super) fn ticket_parts(issued: &Value) -> (String, String) {
	let url = reqwest::Url::parse(issued["url"].as_str().unwrap()).unwrap();
	assert_eq!(url.scheme(), "https");
	assert_eq!(url.path(), aidash_domain::preview::TICKET_PATH);
	let ticket = url
		.query_pairs()
		.find(|(name, _)| name == "t")
		.unwrap()
		.1
		.into_owned();
	(url.host_str().unwrap().to_owned(), ticket)
}

/// The headers ADR 0068 and ADR 0069 put on every Preview response.
pub(super) fn assert_confined(response: &reqwest::Response, frame_ancestor: Option<&str>) {
	let headers = response.headers();
	assert_eq!(headers["x-content-type-options"], "nosniff");
	assert_eq!(headers["referrer-policy"], "no-referrer");
	assert_eq!(headers["cache-control"], "no-store");
	assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
	assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
	assert_eq!(headers["origin-agent-cluster"], "?1");
	if let Some(origin) = frame_ancestor {
		let policy = headers["content-security-policy"].to_str().unwrap();
		assert!(policy.contains("default-src 'self'"), "{policy}");
		assert!(policy.contains("connect-src 'self'"), "{policy}");
		assert!(
			policy.contains(&format!("frame-ancestors {origin};")),
			"only the requesting dashboard frames it: {policy}"
		);
	}
}

/// One HTTP/1.1 exchange on a connection the test keeps, so it knows which
/// connection holds which slot. Returns the status, the lower-case headers
/// and the body.
pub(super) async fn on_connection(
	stream: &mut tokio::net::TcpStream,
	host: &str,
	path: &str,
	cookie: Option<&str>,
) -> (u16, std::collections::HashMap<String, String>, String) {
	use tokio::io::AsyncWriteExt;
	let cookie = cookie
		.map(|value| format!("Cookie: {}={value}\r\n", aidash_domain::preview::COOKIE))
		.unwrap_or_default();
	stream
		.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{cookie}\r\n").as_bytes())
		.await
		.unwrap();
	read_response(stream).await
}

/// Read one response head and its `Content-Length` body.
pub(super) async fn read_response(
	stream: &mut tokio::net::TcpStream,
) -> (u16, std::collections::HashMap<String, String>, String) {
	use tokio::io::AsyncReadExt;
	let mut buffer = Vec::new();
	let mut chunk = [0_u8; 4096];
	let read = async {
		loop {
			if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
				let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
				let mut lines = head.lines();
				let status = lines.next().unwrap().split_whitespace().nth(1).unwrap();
				let headers: std::collections::HashMap<String, String> = lines
					.filter_map(|line| line.split_once(':'))
					.map(|(name, value)| {
						(name.trim().to_ascii_lowercase(), value.trim().to_owned())
					})
					.collect();
				let length: usize = headers
					.get("content-length")
					.map_or(0, |value| value.parse().unwrap());
				while buffer.len() < end + 4 + length {
					let read = stream.read(&mut chunk).await.unwrap();
					assert!(read > 0, "the connection closed inside a body");
					buffer.extend_from_slice(&chunk[..read]);
				}
				let body = String::from_utf8_lossy(&buffer[end + 4..end + 4 + length]).into_owned();
				return (status.parse().unwrap(), headers, body);
			}
			let read = stream.read(&mut chunk).await.unwrap();
			assert!(read > 0, "the connection closed before a response");
			buffer.extend_from_slice(&chunk[..read]);
		}
	};
	tokio::time::timeout(std::time::Duration::from_secs(20), read)
		.await
		.expect("the gateway answers")
}

/// Drive File previews request the selected version by path, even when a
/// later publication has replaced the file (ADR 0160).
#[rstest::rstest]
#[tokio::test]
async fn a_drive_file_preview_reads_the_selected_publication(
	#[future] capability_fixture: CoreFixture,
) {
	let c = capability_fixture.await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let drive = format!("/api/nodes/{node}/drive");
	let filename = "report.md";
	let publish = async |bytes: &[u8], base: Value| {
		let upload = common::tus_upload(&c.app, &c.token, filename, "text/markdown", bytes).await;
		let (status, receipt) = c
			.app
			.post_as(
				&c.token,
				&format!("{drive}/uploads"),
				json!({"upload_id": upload, "path": filename, "base_version": base, "index": false}),
			)
			.await;
		assert_eq!(status, 200, "{receipt}");
		assert_eq!(receipt["status"], "published", "{receipt}");
		receipt["version"]["version"].as_i64().unwrap()
	};
	let original = b"Original report";
	let revised = b"Revised report";
	let first = publish(original, json!("new")).await;
	let second = publish(revised, json!(first)).await;
	assert!(second > first);
	let authorization = format!("Bearer {}", c.token);
	for (version, expected) in [(first, original.as_slice()), (second, revised.as_slice())] {
		let response = common::http_response(
			&c.app,
			"GET",
			&format!("{drive}/file?path={filename}&version={version}"),
			&[("Authorization", &authorization)],
			b"",
		)
		.await;
		assert_eq!(response.status_code(), 200);
		assert_eq!(response.body(), expected);
	}
	c.close().await;
}

#[rstest::fixture]
fn drive_usage_runner() -> Shared<BoxFuture<'static, Arc<reinhardt_test::msw::MockServiceWorker>>> {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	async {
		let runner = MockServiceWorker::new();
		let pod = ObservedPod::new("volume-1");
		let observed = pod.clone();
		runner.handle(
			rest::get("/v3/task-pods/observations")
				.respond_with(move |_| MockResponse::json(observed.observations())),
		);
		runner.handle(
			rest::post("/v3/tasks/:task/pods/ensure").respond_with(move |request| {
				MockResponse::json(pod.ensure(&request.body_json().unwrap()))
			}),
		);
		runner.handle(
			rest::post("/v3/tasks/:task/files/patch")
				.respond(MockResponse::json(json!({"changed":["scratch.md"]}))),
		);
		runner.handle(
			rest::post("/v3/tasks/:task/files/usage")
				.once()
				.delay(std::time::Duration::from_secs(15))
				.respond(MockResponse::json(json!({"bytes": 1024}))),
		);
		runner.handle(
			rest::post("/v3/tasks/:task/files/usage")
				.respond(MockResponse::json(json!({"bytes": 1024}))),
		);
		runner.start().await;
		Arc::new(runner)
	}
	.boxed()
	.shared()
}

#[rstest::rstest]
#[tokio::test]
async fn drive_browse_preserves_the_catalog_and_upload_access_when_usage_is_slow(
	#[from(drive_usage_runner)] runner: Shared<
		BoxFuture<'static, Arc<reinhardt_test::msw::MockServiceWorker>>,
	>,
	#[from(capability_fixture)]
	#[with("aidash://drive-usage", super::deferred_exposure_tests::msw_endpoint(runner.clone()), FixtureRunner::Stub(super::deferred_exposure_tests::msw_endpoint(runner.clone())))]
	core: CoreFuture,
	worker_control: WorkerControl,
) {
	if std::env::var_os("AIDASH_SCRATCH_PATCH_TEST_CHILD").is_none() {
		super::scratch_patch::with_runner_profile().await;
		return;
	}
	let c = core.await;
	let run = admit(&c).await;
	let _worker = start_capability_worker(&c.f.store, worker_control);
	// A Scratch write places the Task Pod that will answer usage requests.
	let (status, patched) = c
		.app
		.post_as(
			&c.token,
			&format!("/api/executions/{}/patch", run.id),
			json!({
				"idempotency_key":Uuid::new_v4(),
				"patch":"*** Begin Patch\n*** Add File: scratch.md\n+Scratch contents\n*** End Patch",
			}),
		)
		.await;
	assert_eq!(status, 200, "{patched}");
	assert_eq!(patched["changed"], json!(["scratch.md"]));
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let drive = format!("/api/nodes/{node}/drive");
	let upload =
		common::tus_upload(&c.app, &c.token, "report.md", "text/markdown", b"Report").await;
	let (status, published) = c
		.app
		.post_as(
			&c.token,
			&format!("{drive}/uploads"),
			json!({"upload_id":upload,"path":"report.md","base_version":"new","index":false}),
		)
		.await;
	assert_eq!(status, 200, "{published}");

	let (status, partial) = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		c.app.get_as(&c.token, &drive),
	)
	.await
	.expect("browse must finish before the delayed Runner");
	assert_eq!(status, 200, "{partial}");
	assert_eq!(partial["files"][0]["path"], "report.md");
	assert_eq!(partial["can_write"], true);
	assert!(
		partial["versions"]
			.as_array()
			.is_some_and(|versions| !versions.is_empty())
	);
	assert!(partial["scratch_bytes"].is_null(), "{partial}");

	let (status, measured) = c.app.get_as(&c.token, &drive).await;
	assert_eq!(status, 200, "{measured}");
	assert_eq!(measured["scratch_bytes"], 1024);
	c.close().await;
	runner.await.stop().await;
}
