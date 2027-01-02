//! Ways a request ends other than with the service's own answer: what its caller reads, what its
//! record says, and whether anything was sent.
use super::*;
use aidash_application::workspace_secrets::SecretRoute;
use aidash_domain::{
	TenantId,
	egress::Authentication,
	ids::{AttemptId, OperationId},
};
use hyper::HeaderMap;
use rstest::rstest;
use std::{
	pin::Pin,
	task::{Context, Poll},
};
use tokio::{io::AsyncWriteExt as _, sync::mpsc};

/// Answers a service request without ever admitting it.
struct Answers {
	settings: fn() -> GatewaySettings,
	resolve: fn() -> Result<ScopeSettings>,
	answer: fn() -> Result<ExternalAdmission>,
}
#[async_trait]
impl Authority for Answers {
	fn settings(&self) -> GatewaySettings {
		(self.settings)()
	}
	async fn resolve(&self) -> Result<ScopeSettings> {
		(self.resolve)()
	}
	async fn admit(&self, _: &str, _: &str, _: DispatchPermit) -> Result<Admission> {
		unreachable!("`answer` decides")
	}
	async fn answer(&self, _: &str, _: &str, _: DispatchPermit) -> Result<ExternalAdmission> {
		(self.answer)()
	}
}

fn with_services() -> GatewaySettings {
	gateway_settings("127.0.0.1", Vec::new())
}

fn known_scope() -> Result<ScopeSettings> {
	Ok(scope_settings())
}

fn store_away() -> Result<ScopeSettings> {
	Err(aidash_application::Error::upstream(
		Service::Egress,
		"call Egress gateway",
		"pool timed out",
	))
}

fn credential_revoked() -> Result<ExternalAdmission> {
	Err(aidash_application::Error::Unauthorized)
}

fn secret_lost() -> Result<ExternalAdmission> {
	Err(aidash_application::Error::Invalid(
		"secret_unavailable".into(),
	))
}

fn never_asked() -> Result<ExternalAdmission> {
	unreachable!("the request was refused before its admission")
}

#[rstest]
#[case::store_away(with_services, store_away, never_asked, 503, "egress_unavailable")]
#[case::no_services(
	GatewaySettings::default,
	known_scope,
	never_asked,
	403,
	"egress_forbidden"
)]
#[case::credential_revoked(
	with_services,
	known_scope,
	credential_revoked,
	407,
	"proxy_auth_required"
)]
#[case::secret_lost(with_services, known_scope, secret_lost, 424, "secret_unavailable")]
#[tokio::test]
async fn a_request_that_is_not_admitted_names_its_reason(
	#[case] settings: fn() -> GatewaySettings,
	#[case] resolve: fn() -> Result<ScopeSettings>,
	#[case] answer: fn() -> Result<ExternalAdmission>,
	#[case] status: u16,
	#[case] code: &str,
) {
	let authority = Arc::new(Answers {
		settings,
		resolve,
		answer,
	});
	let (origin, gateway, stop) = gateway_with(authority).await;
	let (line, body) = raw_get(&origin, "images/download").await;
	assert!(line.starts_with(&format!("HTTP/1.1 {status}")), "{line}");
	assert_eq!(body, format!(r#"{{"error":"{code}"}}"#));
	shutdown(vec![gateway], stop).await;
}

/// A person has to act on this one, so the Agent reads whom to ask and for what.
#[tokio::test]
async fn a_connection_that_ran_out_asks_for_a_new_sign_in() {
	let authority = Arc::new(Answers {
		settings: with_services,
		resolve: known_scope,
		answer: || {
			Ok(ExternalAdmission::Reconnect {
				resource: "https://mcp.example/tools".into(),
			})
		},
	});
	let (origin, gateway, stop) = gateway_with(authority).await;
	let (line, body) = raw_get(&origin, "images/download").await;
	assert!(line.starts_with("HTTP/1.1 424"), "{line}");
	let body: serde_json::Value = serde_json::from_str(&body).unwrap();
	assert_eq!(body["error"], "connection_required");
	assert_eq!(body["resource"], "https://mcp.example/tools");
	assert_eq!(
		body["hint"],
		aidash_domain::oauth_connections::reconnect("https://mcp.example/tools")
	);
	shutdown(vec![gateway], stop).await;
}

#[tokio::test]
async fn an_address_that_names_no_service_is_refused_before_admission() {
	let host = aidash_domain::egress::SERVICES_HOST;
	let (origin, gateway, stop) = gateway_with(Arc::new(Answers {
		settings: with_services,
		resolve: || unreachable!("the address alone is refused"),
		answer: never_asked,
	}))
	.await;
	for address in [
		format!("http://{host}:8080/images/x"),
		format!("http://somebody@{host}/images/x"),
		format!("http://{host}/"),
		format!("http://{host}/im!ages/x"),
		format!("http://{host}/{}/x", "a".repeat(101)),
	] {
		let head = format!(
			"GET {address} HTTP/1.1\r\nhost: {host}\r\nproxy-authorization: {}\r\nconnection: close\r\n\r\n",
			basic(CREDENTIAL),
		);
		let (line, body) = raw_exchange(&origin, &head).await;
		assert!(line.starts_with("HTTP/1.1 400"), "{address}: {line}");
		assert_eq!(body, r#"{"error":"invalid_egress_route"}"#, "{address}");
	}
	shutdown(vec![gateway], stop).await;
}

/// An admitted request with settings of its own for the gateway.
struct Configured {
	admits: ShapedAuthority,
	configure: Box<dyn Fn(&mut GatewaySettings) + Send + Sync>,
}
#[async_trait]
impl Authority for Configured {
	fn settings(&self) -> GatewaySettings {
		let mut settings = with_services();
		(self.configure)(&mut settings);
		settings
	}
	async fn admit(&self, token: &str, service: &str, permit: DispatchPermit) -> Result<Admission> {
		self.admits.admit(token, service, permit).await
	}
}

fn admits(
	base: String,
	audit: &Arc<Audit>,
	shape: impl Fn(&mut Admission) + Send + Sync + 'static,
) -> ShapedAuthority {
	ShapedAuthority {
		audit: audit.clone(),
		service: "images",
		base,
		methods: vec!["GET".into(), "HEAD".into()],
		shape: Box::new(shape),
	}
}

type Requests = Arc<Mutex<Vec<HeaderMap>>>;

/// A service that keeps the headers of each request. Its paths are the statuses it answers with.
async fn service() -> (String, Requests, tokio::task::JoinHandle<()>) {
	let requests = Requests::default();
	let seen = requests.clone();
	let app = Router::new().route(
		"/{status}",
		any(
			move |axum::extract::Path(status): axum::extract::Path<u16>, headers: HeaderMap| async move {
				seen.lock().unwrap().push(headers);
				let body = if status == 200 { "0123456789" } else { "" };
				(StatusCode::from_u16(status).unwrap(), body)
			},
		),
	);
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}/", listener.local_addr().unwrap());
	let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(base, requests, task)
}

/// A caller must not learn the secret, nor put its own value where the secret goes.
#[tokio::test]
async fn a_secret_in_a_named_header_replaces_what_the_caller_sent_there() {
	let (base, requests, upstream) = service().await;
	let audit = Arc::new(Audit::default());
	let authority = admits(base, &audit, |admission| {
		admission.definition.secret = Some("image-key".into());
		admission.definition.authentication = Authentication::Header {
			name: "x-workspace-key".into(),
		};
		admission.credential = Some("canary".into());
	});
	let (origin, gateway, stop) = gateway_with(Arc::new(authority)).await;
	let response = proxy_client(&origin)
		.get(service_url("images/200"))
		.header("x-workspace-key", "spoofed")
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(response.text().await.unwrap(), "0123456789");
	{
		let requests = requests.lock().unwrap();
		assert_eq!(requests.len(), 1);
		let sent: Vec<_> = requests[0].get_all("x-workspace-key").iter().collect();
		assert_eq!(sent, ["canary"]);
		assert!(!requests[0].contains_key("proxy-authorization"));
	}
	shutdown(vec![gateway, upstream], stop).await;
}

/// These answers have no body, which must not read as a download that was cut short.
#[rstest]
#[case::head(hyper::Method::HEAD, 200)]
#[case::no_content(hyper::Method::GET, 204)]
#[case::not_modified(hyper::Method::GET, 304)]
#[tokio::test]
async fn an_answer_without_a_body_is_recorded_as_complete(
	#[case] method: hyper::Method,
	#[case] status: u16,
) {
	let (base, requests, upstream) = service().await;
	let audit = Arc::new(Audit::default());
	let (origin, gateway, stop) = gateway_with(Arc::new(admits(base, &audit, |_| {}))).await;
	let response = proxy_client(&origin)
		.request(method.clone(), service_url(&format!("images/{status}")))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), status);
	if method == hyper::Method::HEAD {
		assert_eq!(response.headers()["content-length"], "10");
	}
	assert_eq!(response.headers()["cache-control"], "no-store");
	assert_eq!(response.bytes().await.unwrap(), Bytes::new());
	assert_eq!(requests.lock().unwrap().len(), 1);
	assert_eq!(*audit.finished_records.lock().unwrap(), [(status, None)]);
	shutdown(vec![gateway, upstream], stop).await;
}

/// The operation may stop between its admission and the moment its request is ready.
#[tokio::test]
async fn an_operation_that_stopped_after_its_admission_sends_nothing() {
	let (base, requests, upstream) = service().await;
	let audit = Arc::new(Audit::default());
	audit.stopped.store(true, Ordering::Release);
	let (origin, gateway, stop) = gateway_with(Arc::new(admits(base, &audit, |_| {}))).await;
	let (line, body) = raw_get(&origin, "images/200").await;
	let code = aidash_domain::egress::OPERATION_EXPIRED;
	assert!(line.starts_with("HTTP/1.1 403"), "{line}");
	assert_eq!(body, format!(r#"{{"error":"{code}"}}"#));
	assert_eq!(
		*audit.finished_records.lock().unwrap(),
		[(403, Some(code.to_owned()))]
	);
	assert!(requests.lock().unwrap().is_empty());
	shutdown(vec![gateway, upstream], stop).await;
}

/// Without the server that holds the secret the request must not go out bare.
#[tokio::test]
async fn a_secret_whose_holder_cannot_be_reached_stops_the_request() {
	let (base, requests, upstream) = service().await;
	let audit = Arc::new(Audit::default());
	let certificates = tempfile::tempdir().unwrap();
	let directory = certificates.path().to_owned();
	let authority = Configured {
		admits: admits(base, &audit, |admission| {
			admission.definition.secret = Some("image-key".into());
		}),
		configure: Box::new(move |settings| {
			settings.attacher = attachment::ServerAddress {
				directory: directory.clone(),
				connect_host: None,
				port: 1,
			};
		}),
	};
	let (origin, gateway, stop) = gateway_with(Arc::new(authority)).await;
	let (line, body) = raw_get(&origin, "images/200").await;
	assert!(line.starts_with("HTTP/1.1 503"), "{line}");
	assert_eq!(body, r#"{"error":"broker_unavailable"}"#);
	assert_eq!(
		*audit.finished_records.lock().unwrap(),
		[(503, Some("broker_unavailable".to_owned()))]
	);
	assert!(requests.lock().unwrap().is_empty());
	shutdown(vec![gateway, upstream], stop).await;
}

#[tokio::test]
async fn a_revoked_run_does_not_wait_for_a_service_that_has_not_answered() {
	let arrived = Arc::new(Notify::new());
	let told = arrived.clone();
	let app = Router::new().route(
		"/slow",
		any(move || async move {
			told.notify_one();
			std::future::pending::<StatusCode>().await
		}),
	);
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}/", listener.local_addr().unwrap());
	let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let audit = Arc::new(Audit::default());
	let revocations = Revocations::default();
	let shared = revocations.clone();
	let authority = Configured {
		admits: admits(base, &audit, |_| {}),
		configure: Box::new(move |settings| settings.revocations = shared.clone()),
	};
	let (origin, gateway, stop) = gateway_with(Arc::new(authority)).await;
	let request = tokio::spawn(async move { raw_get(&origin, "images/slow").await });
	arrived.notified().await;
	let scope = scope_settings();
	revocations.revoke(
		scope.id.workspace_id,
		scope.id.run_id,
		scope.execution_generation,
	);
	let (line, body) = tokio::time::timeout(Duration::from_secs(10), request)
		.await
		.expect("the revoked request still waits")
		.unwrap();
	assert!(line.starts_with("HTTP/1.1 403"), "{line}");
	assert_eq!(body, r#"{"error":"egress_forbidden"}"#);
	tokio::time::timeout(Duration::from_secs(10), audit.finished.notified())
		.await
		.unwrap();
	assert_eq!(
		*audit.finished_records.lock().unwrap(),
		[(403, Some("egress_forbidden".to_owned()))]
	);
	shutdown(vec![gateway, upstream], stop).await;
}

/// A named Connection vouches for one resource, whatever the service's base address allows.
#[test]
fn an_oauth_connection_reaches_only_its_own_resource() {
	let definition = ExternalService {
		oauth_connection: Some("https://mcp.example/tools".into()),
		base_url: "https://mcp.example/".into(),
		methods: vec!["GET".into()],
		secret: None,
		authentication: Default::default(),
		limits: None,
	};
	assert_eq!(
		service_target(&definition, "tools/list", Some("page=2"))
			.unwrap()
			.as_str(),
		"https://mcp.example/tools/list?page=2"
	);
	for path in ["admin", "tools-of-others", "tools/a%2Fb"] {
		assert!(service_target(&definition, path, None).is_err(), "{path}");
	}
}

/// The store takes the first debit and the first record and never answers.
#[derive(Default)]
struct HangsOnce {
	audit: Audit,
	charged: AtomicBool,
	recorded: AtomicBool,
}
#[async_trait]
impl Meter for HangsOnce {
	async fn check_active(&self) -> Result<()> {
		self.audit.check_active().await
	}
	async fn charge(&self, direction: Direction, bytes: usize) -> Result<()> {
		if !self.charged.swap(true, Ordering::AcqRel) {
			std::future::pending::<()>().await;
		}
		self.audit.charge(direction, bytes).await
	}
	async fn finish(&self, status: u16, times: RequestTimes, error: Option<&str>) -> Result<()> {
		if !self.recorded.swap(true, Ordering::AcqRel) {
			std::future::pending::<()>().await;
		}
		self.audit.finish(status, times, error).await
	}
}

#[tokio::test(start_paused = true)]
async fn a_store_that_never_answers_is_asked_again() {
	let observed = Observed::start();
	let meter = Arc::new(HangsOnce::default());
	let completion = completion(meter.clone(), Some(100));
	completion.debits.count(Direction::Received, 100);
	drop(completion);
	tokio::time::sleep(SETTLE_BUDGET).await;
	assert_eq!(meter.audit.received.load(Ordering::Relaxed), 100);
	assert_eq!(*meter.audit.finished_records.lock().unwrap(), [(200, None)]);
	for stage in ["debit", "record"] {
		assert_eq!(
			observed.count(&format!(
				r#"aidash_egress_settle_failures_total{{stage="{stage}",outcome="retried"}}"#
			)),
			1,
			"{stage}"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn an_upload_whose_debit_failed_is_still_charged_once() {
	let meter = FlakyMeter::failing(1, 0);
	let completion = completion(meter.clone(), Some(0));
	completion.debits.count(Direction::Sent, 100);
	let refusal = completion
		.debits
		.flush(Direction::Sent, completion.deadline)
		.await
		.unwrap_err();
	assert_eq!(refusal, Refusal::UNAVAILABLE);
	drop(completion);
	tokio::time::sleep(SETTLE_BUDGET).await;
	assert_eq!(meter.audit.sent.load(Ordering::Relaxed), 100);
}

#[tokio::test]
async fn a_request_has_one_record_however_often_it_ends() {
	let meter = FlakyMeter::failing(0, 0);
	let mut completion = completion(meter.clone(), None);
	assert!(completion.finish(None).await.is_none());
	assert!(completion.finish(Some("late")).await.is_none());
	completion.close(Some("later")).await;
	drop(completion);
	assert_eq!(*meter.audit.finished_records.lock().unwrap(), [(200, None)]);
}

/// A socket that fails each read. Its writes never finish when it is stuck.
struct Socket {
	stuck: bool,
}
impl Socket {
	fn after_write<T>(&self, done: T) -> Poll<std::io::Result<T>> {
		if self.stuck {
			Poll::Pending
		} else {
			Poll::Ready(Ok(done))
		}
	}
}
impl tokio::io::AsyncRead for Socket {
	fn poll_read(
		self: Pin<&mut Self>,
		_: &mut Context<'_>,
		_: &mut tokio::io::ReadBuf<'_>,
	) -> Poll<std::io::Result<()>> {
		Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
	}
}
impl tokio::io::AsyncWrite for Socket {
	fn poll_write(
		self: Pin<&mut Self>,
		_: &mut Context<'_>,
		bytes: &[u8],
	) -> Poll<std::io::Result<usize>> {
		self.after_write(bytes.len())
	}
	fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		self.after_write(())
	}
	fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
		self.after_write(())
	}
}

#[tokio::test(start_paused = true)]
async fn a_client_that_takes_nothing_cannot_hold_the_end_of_a_connection() {
	let limit = Duration::from_secs(2);
	for closing in [false, true] {
		let started = tokio::time::Instant::now();
		let mut socket = WriteDeadline::new(Socket { stuck: true }, limit);
		let ended = if closing {
			socket.shutdown().await
		} else {
			socket.flush().await
		};
		assert_eq!(ended.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
		assert!(started.elapsed() >= limit);
	}
}

#[tokio::test(start_paused = true)]
async fn a_client_that_resets_its_unread_upload_is_not_waited_for() {
	let unread = UnreadBody::default();
	unread.0.store(true, Ordering::Relaxed);
	let started = tokio::time::Instant::now();
	LingeringClose::new(Socket { stuck: false }, unread)
		.shutdown()
		.await
		.unwrap();
	assert_eq!(started.elapsed(), Duration::ZERO);
}

/// The server's side of one External Agent whose key a broker holds.
struct Agents {
	broker: Url,
	lifetime: chrono::Duration,
	active: AtomicBool,
	settled: mpsc::UnboundedSender<UsageOutcome>,
}
#[async_trait]
impl ExternalAgentAuthority for Agents {
	async fn admit_external_agent_gateway(
		&self,
		_: OperationId,
		api: ModelApi,
		_: &str,
		_: ModelCall,
	) -> Result<ExternalAgentGatewayAdmission> {
		let tenant_id: TenantId = participant().0.tenant.id;
		Ok(ExternalAgentGatewayAdmission {
			authority: participant().1,
			tenant_id,
			destination: Destination::Permitted,
			expires_at: chrono::Utc::now() + self.lifetime,
			credential: None,
			attach: api.attach(),
			route: Some(SecretRoute {
				tenant_id,
				base: self.broker.clone(),
				token: "capability".into(),
			}),
			is_subscription: false,
			subscription_generation: None,
		})
	}
	async fn external_agent_gateway_active(&self, _: OperationId, _: &RunAuthority) -> Result<()> {
		if self.active.load(Ordering::Acquire) {
			Ok(())
		} else {
			Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		}
	}
	async fn settle_external_agent_gateway(
		&self,
		_: OperationId,
		_: &RunAuthority,
		_: AttemptId,
		outcome: &UsageOutcome,
	) -> Result<()> {
		let _ = self.settled.send(outcome.clone());
		Ok(())
	}
}

/// Asks a gateway over `agents` for one inference, as Claude Code does.
async fn ask_model(
	agents: Arc<Agents>,
) -> (
	reqwest::Response,
	tokio::task::JoinHandle<()>,
	watch::Sender<bool>,
) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}", listener.local_addr().unwrap());
	let (stop, stopping) = watch::channel(false);
	let settings = GatewaySettings {
		agents: Some(agents),
		..Default::default()
	};
	let scopes = Arc::new(AuthorityScopes(Arc::new(UnavailableAuthority)));
	let gateway = tokio::spawn(async move {
		serve_with_scopes(listener, scopes, settings, stopping)
			.await
			.unwrap()
	});
	let base = ModelApi::Anthropic.base_url(&origin, Uuid::new_v4().into());
	let response = reqwest::Client::builder()
		.no_proxy()
		.build()
		.unwrap()
		.post(format!("{base}/v1/messages"))
		.header(aidash_domain::external_agent::GATEWAY_HEADER, "token")
		.body("{}")
		.send()
		.await
		.unwrap();
	(response, gateway, stop)
}

async fn settlement(outcomes: &mut mpsc::UnboundedReceiver<UsageOutcome>) -> UsageOutcome {
	tokio::time::timeout(Duration::from_secs(10), outcomes.recv())
		.await
		.expect("the reservation was never settled")
		.unwrap()
}

/// The Tenant pays for a model request unless the provider certainly never had it.
#[rstest]
#[case::expired(-1, true, 200, None, 403, aidash_domain::egress::OPERATION_EXPIRED, Some(0))]
#[case::run_ended(60, false, 200, None, 403, "gateway_forbidden", Some(0))]
#[case::broker_refused(
	60,
	true,
	424,
	Some("secret_unavailable"),
	424,
	"secret_unavailable",
	Some(1)
)]
#[case::provider_lost(
	60,
	true,
	502,
	Some("upstream_unreachable"),
	502,
	"upstream_unreachable",
	None
)]
#[case::empty_answer(60, true, 204, None, 204, "", None)]
#[tokio::test]
async fn a_model_request_without_an_answer_settles_what_it_can_have_cost(
	#[case] lifetime: i64,
	#[case] active: bool,
	#[case] answer: u16,
	#[case] broker_error: Option<&'static str>,
	#[case] status: u16,
	#[case] code: &str,
	// How many requests the broker took, when the provider had none of them.
	#[case] unsent: Option<usize>,
) {
	let taken = Arc::new(AtomicU64::new(0));
	let count = taken.clone();
	let app = Router::new().fallback(move || async move {
		count.fetch_add(1, Ordering::Relaxed);
		let mut headers = HeaderMap::new();
		if let Some(code) = broker_error {
			headers.insert(BROKER_ERROR, code.parse().unwrap());
		}
		(StatusCode::from_u16(answer).unwrap(), headers)
	});
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let broker = format!("http://{}/v1/forward", listener.local_addr().unwrap());
	let broker_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let (settled, mut outcomes) = mpsc::unbounded_channel();
	let (response, gateway, stop) = ask_model(Arc::new(Agents {
		broker: broker.parse().unwrap(),
		lifetime: chrono::Duration::seconds(lifetime),
		active: AtomicBool::new(active),
		settled,
	}))
	.await;

	assert_eq!(response.status().as_u16(), status);
	let expected = if code.is_empty() {
		String::new()
	} else {
		format!(r#"{{"error":"{code}"}}"#)
	};
	assert_eq!(response.text().await.unwrap(), expected);
	let outcome = settlement(&mut outcomes).await;
	match unsent {
		Some(requests) => {
			assert_eq!(outcome, UsageOutcome::not_dispatched());
			assert_eq!(taken.load(Ordering::Relaxed), requests as u64);
		}
		None => {
			assert_eq!(outcome, UsageOutcome::Unknown);
			assert_eq!(taken.load(Ordering::Relaxed), 1);
		}
	}
	shutdown(vec![gateway, broker_task], stop).await;
}

/// No message tells the gateway that this Run ended, so its own check has to find out.
#[tokio::test]
async fn an_answer_is_cut_once_a_check_finds_that_its_run_ended() {
	let app = Router::new().fallback(|| async {
		AxumBody::from_stream(async_stream::stream! {
			yield Ok::<_, std::io::Error>(Bytes::from_static(b"event: ping\n\n"));
			std::future::pending::<()>().await;
		})
	});
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let broker = format!("http://{}/v1/forward", listener.local_addr().unwrap());
	let broker_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let (settled, mut outcomes) = mpsc::unbounded_channel();
	let agents = Arc::new(Agents {
		broker: broker.parse().unwrap(),
		lifetime: chrono::Duration::seconds(60),
		active: AtomicBool::new(true),
		settled,
	});
	let (response, gateway, stop) = ask_model(agents.clone()).await;
	let mut body = response.bytes_stream();
	assert_eq!(
		body.next().await.unwrap().unwrap(),
		Bytes::from_static(b"event: ping\n\n")
	);
	agents.active.store(false, Ordering::Release);
	let next = tokio::time::timeout(Duration::from_secs(10), body.next())
		.await
		.expect("the answer outlived its Run");
	assert!(matches!(next, Some(Err(_))));
	assert_eq!(settlement(&mut outcomes).await, UsageOutcome::Unknown);
	shutdown(vec![gateway, broker_task], stop).await;
}
