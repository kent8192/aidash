//! What a Host connection reads, and leaves behind, when its credential, its budget or the store
//! fails at an awkward moment.
use super::*;
use crate::egress::proxy;
use aidash_application::{
	Error, Result,
	egress::{ConnectionRecord, Direction, ExternalAdmission, RefusalTally},
};
use hyper::StatusCode;
use rstest::rstest;
use std::{net::SocketAddr, sync::Mutex, time::Duration};
use uuid::Uuid;

/// How the store takes something that nobody waits for.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
	None,
	Fails,
	Hangs,
}
impl Fault {
	async fn strike(self) -> Result<()> {
		match self {
			Self::None => Ok(()),
			Self::Fails => Err(away()),
			Self::Hangs => std::future::pending().await,
		}
	}
}

fn away() -> Error {
	Error::upstream(Service::Egress, "call Egress gateway", "pool timed out")
}

/// [`MemoryScopes`] with one thing wrong.
struct Store {
	memory: MemoryScopes,
	/// Turns the current settings into what a check of the open connection answers.
	check: fn(ScopeSettings) -> Result<ScopeSettings>,
	/// Failures of the next reports, the last one first.
	reports: Mutex<Vec<Error>>,
	refund: Fault,
	refusals: Fault,
	notice: Fault,
}
impl Store {
	fn new(settings: &ScopeSettings) -> Self {
		Self {
			memory: MemoryScopes::new(CREDENTIAL.into(), settings.clone()),
			check: Ok,
			reports: Mutex::default(),
			refund: Fault::None,
			refusals: Fault::None,
			notice: Fault::None,
		}
	}
}
#[async_trait::async_trait]
impl EgressScopes for Store {
	async fn resolve(&self, credential: &str) -> Result<ScopeSettings> {
		self.memory.resolve(credential).await
	}
	async fn admit_external(
		&self,
		credential: &str,
		service: &str,
		permit: aidash_domain::external_operations::DispatchPermit,
	) -> Result<ExternalAdmission> {
		self.memory
			.admit_external(credential, service, permit)
			.await
	}
	async fn admit_connection(&self, scope: &ScopeSettings) -> Result<()> {
		self.memory.admit_connection(scope).await
	}
	async fn check_active(&self, scope: &ScopeSettings, credential: &str) -> Result<ScopeSettings> {
		(self.check)(self.memory.check_active(scope, credential).await?)
	}
	async fn debit(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: chrono::NaiveDate,
		connection: Uuid,
	) -> Result<()> {
		self.memory
			.debit(scope, direction, bytes, day, connection)
			.await
	}
	async fn report_forwarded(
		&self,
		scope: &ScopeSettings,
		connection: Uuid,
		direction: Direction,
		bytes: u64,
		day: chrono::NaiveDate,
	) -> Result<()> {
		let failure = self.reports.lock().unwrap().pop();
		if let Some(failure) = failure {
			return Err(failure);
		}
		self.memory
			.report_forwarded(scope, connection, direction, bytes, day)
			.await
	}
	async fn refund(
		&self,
		scope: &ScopeSettings,
		direction: Direction,
		bytes: u64,
		day: chrono::NaiveDate,
	) -> Result<()> {
		self.refund.strike().await?;
		self.memory.refund(scope, direction, bytes, day).await
	}
	async fn record(&self, record: ConnectionRecord) -> Result<()> {
		self.memory.record(record).await
	}
	async fn record_refusals(&self, tallies: Vec<RefusalTally>) -> Result<()> {
		self.refusals.strike().await?;
		self.memory.record_refusals(tallies).await
	}
	async fn notify_many_hosts(&self, scope: &ScopeId, hosts: usize) -> Result<()> {
		self.notice.strike().await?;
		self.memory.notify_many_hosts(scope, hosts).await
	}
}

#[test]
fn a_proxy_credential_is_read_from_one_well_formed_header() {
	use base64::Engine;
	let basic = |pair: &str| {
		format!(
			"Basic {}",
			base64::engine::general_purpose::STANDARD.encode(pair)
		)
	};
	let read = |values: &[String]| {
		let mut headers = hyper::HeaderMap::new();
		for value in values {
			headers.append(hyper::header::PROXY_AUTHORIZATION, value.parse().unwrap());
		}
		proxy::credential(&headers)
	};
	for accepted in ["Bearer token".to_owned(), basic("aidash:token")] {
		assert_eq!(
			read(std::slice::from_ref(&accepted)).as_deref(),
			Some("token"),
			"{accepted}"
		);
	}
	for refused in [
		vec![],
		vec!["Bearer token".to_owned(), "Bearer other".to_owned()],
		vec![format!("Bearer {}", "a".repeat(4096))],
		vec!["Bearer ".to_owned()],
		vec!["Digest token".to_owned()],
		vec!["token".to_owned()],
		vec![basic("aidash:")],
		vec![basic("token")],
		vec!["Basic ?".to_owned()],
	] {
		assert_eq!(read(&refused), None, "{refused:?}");
	}
}

fn narrowed(mut current: ScopeSettings) -> Result<ScopeSettings> {
	current.allowed_hosts = AllowedHosts {
		hosts: Vec::new(),
		allow_all: false,
	};
	Ok(current)
}

fn exhausted(_: ScopeSettings) -> Result<ScopeSettings> {
	Err(Error::Refused("egress_budget_exhausted".into()))
}

fn revoked(_: ScopeSettings) -> Result<ScopeSettings> {
	Err(Error::Unauthorized)
}

fn unreachable_store(_: ScopeSettings) -> Result<ScopeSettings> {
	Err(away())
}

/// One answer of the store means the same to a connection that is about to dial and to one that is
/// open. One that still waits for its turn ends only when its Run or its budget has.
#[rstest]
#[case::host_removed(narrowed, 403, "egress_host_revoked", false)]
#[case::budget_spent(exhausted, 429, "egress_budget_exhausted", true)]
#[case::credential_revoked(revoked, 403, "egress_credential_revoked", true)]
#[case::store_away(unreachable_store, 503, "egress_authority_unavailable", false)]
#[tokio::test(start_paused = true)]
async fn a_check_decides_alike_before_and_during_a_connection(
	#[case] check: fn(ScopeSettings) -> Result<ScopeSettings>,
	#[case] status: u16,
	#[case] code: &'static str,
	#[case] ends_a_wait: bool,
) {
	let settings = settings_allowing_any_host();
	let mut store = Store::new(&settings);
	assert_eq!(
		proxy::still_active(&store, &settings, CREDENTIAL, HOST, true).await,
		Ok(())
	);
	store.check = check;
	let refusal = (StatusCode::from_u16(status).unwrap(), code);
	assert_eq!(
		proxy::still_active(&store, &settings, CREDENTIAL, HOST, true).await,
		Err(refusal)
	);
	assert_eq!(
		proxy::stopped_by(Ok(check(settings.clone()))),
		ends_a_wait.then_some(refusal)
	);

	let (_client, gateway_client) = tokio::io::duplex(64);
	let (gateway_server, _server) = tokio::io::duplex(64);
	let (_stop, stopping) = tokio::sync::watch::channel(false);
	let (_, _, ended) = proxy::tunnel_controlled(
		gateway_client,
		gateway_server,
		Arc::new(store),
		settings,
		CREDENTIAL.into(),
		HOST.into(),
		proxy::TunnelReports::default(),
		stopping,
	)
	.await;
	assert_eq!(proxy::tunnel_outcome(&ended), code, "{ended:?}");
}

fn batch(scopes: Arc<dyn EgressScopes>, settings: ScopeSettings) -> proxy::Batch {
	proxy::Batch::new(scopes, settings, Direction::Sent, report_for(HOST))
}

/// The last bytes of a day's budget are still worth sending, though no whole batch is left.
#[tokio::test]
async fn a_budget_is_spent_to_its_last_byte() {
	let mut settings = test_settings();
	settings.budget.sent_bytes = 5;
	let store = Arc::new(Store::new(&settings));
	let mut batch = batch(store.clone(), settings);
	batch.charge(5).await.unwrap();
	batch.remaining -= 5;
	let refused = batch.charge(1).await.unwrap_err();
	assert_eq!(refused.to_string(), "egress_budget_exhausted");
	let today = chrono::Utc::now().date_naive();
	assert_eq!(store.memory.usage(today), (5, 0));
}

#[tokio::test]
async fn a_debit_of_a_run_that_another_worker_took_over_ends_the_connection() {
	let settings = test_settings();
	let store = Arc::new(Store::new(&settings));
	let next = settings.execution_generation.next().unwrap();
	store.memory.take_over("next".into(), next).unwrap();
	let refused = batch(store, settings).charge(1).await.unwrap_err();
	assert_eq!(refused.to_string(), "egress_credential_revoked");
}

/// Bytes that left the gateway stay owed while the store is away. A decision ends that.
#[tokio::test(start_paused = true)]
async fn forwarded_bytes_are_reported_until_the_store_decides() {
	let settings = test_settings();
	let store = Arc::new(Store::new(&settings));
	let mut batch = batch(store.clone(), settings);
	batch.charge(5).await.unwrap();
	batch.remaining -= 5;
	*store.reports.lock().unwrap() = vec![away(), away()];
	let started = tokio::time::Instant::now();
	batch.report_forwarded().await.unwrap();
	assert_eq!(batch.reported, 5);
	assert!(batch.unanswered.is_none());
	assert!(started.elapsed() >= proxy::DEBIT_RETRY * 3);

	batch.remaining -= 1;
	store.reports.lock().unwrap().push(Error::Unauthorized);
	let refused = batch.report_forwarded().await.unwrap_err();
	assert_eq!(refused.to_string(), "egress_credential_revoked");
	assert_eq!(batch.reported, 5);
}

#[tokio::test(start_paused = true)]
async fn a_refund_that_is_never_answered_does_not_hold_the_connection() {
	let settings = test_settings();
	let mut store = Store::new(&settings);
	store.refund = Fault::Hangs;
	let mut batch = batch(Arc::new(store), settings);
	batch.charge(1).await.unwrap();
	let started = tokio::time::Instant::now();
	let error = batch.settle().await.unwrap_err();
	assert_eq!(error.to_string(), "egress_refund_timeout");
	assert!(started.elapsed() < proxy::REFUND_WAIT + Duration::from_secs(1));
}

/// Nothing else says that these connections were refused, so the loss itself has to be visible.
#[rstest]
#[case::fails(Fault::Fails, "pool timed out")]
#[case::hangs(Fault::Hangs, "attempt timed out")]
#[tokio::test(start_paused = true)]
async fn counts_that_could_not_be_written_are_reported_as_lost(
	#[case] fault: Fault,
	#[case] cause: &str,
) {
	let observed = crate::egress::tests::Observed::start();
	let settings = test_settings();
	let mut store = Store::new(&settings);
	store.refusals = fault;
	let (_stop, manager) = manager();
	manager.tally(&settings, HOST, "egress_host_forbidden");
	manager.flush_tallies(&store).await;
	let logs = observed.logs();
	assert_eq!(
		lines_at(&logs, "ERROR", "refusal_tallies").len(),
		1,
		"{logs}"
	);
	assert!(logs.contains(cause), "{logs}");
	assert_private(&logs);
	assert_eq!(
		observed.count(
			r#"aidash_egress_settle_failures_total{stage="refusal_tallies",outcome="abandoned"}"#
		),
		1
	);
	assert!(store.memory.refusals().is_empty());
}

#[tokio::test]
async fn many_hosts_are_reported_once_in_each_minute() {
	let (_stop, manager) = manager();
	let mut settings = test_settings();
	settings.anomaly.distinct_hosts_per_minute = 1;
	assert_eq!(manager.reached(&settings, "a.example"), None);
	assert_eq!(manager.reached(&settings, "b.example"), Some(2));
	assert_eq!(manager.reached(&settings, "c.example"), None);
	// The minute passes.
	manager
		.reach
		.lock()
		.unwrap()
		.get_mut(&settings.id)
		.unwrap()
		.minute -= 1;
	assert_eq!(manager.reached(&settings, "c.example"), None);
	assert_eq!(manager.reached(&settings, "d.example"), Some(2));
}

#[tokio::test]
async fn neither_a_stopping_gateway_nor_a_revoked_run_opens_another_connection() {
	let settings = test_settings();
	let (stop, manager) = manager();
	let _open = manager.try_acquire(&settings).unwrap();
	manager.revocations.revoke(
		settings.id.workspace_id,
		settings.id.run_id,
		settings.execution_generation,
	);
	assert_eq!(
		manager.acquire_watched(&settings, || None).await.err(),
		Some((StatusCode::FORBIDDEN, "egress_credential_revoked"))
	);
	let other = test_settings();
	assert!(manager.acquire_watched(&other, || None).await.is_ok());
	stop.send(true).unwrap();
	assert_eq!(
		manager.acquire_watched(&other, || None).await.err(),
		Some((StatusCode::SERVICE_UNAVAILABLE, "egress_stopping"))
	);
}

/// A record that cannot be written in time holds the client for seconds, and nothing leaves.
#[tokio::test(start_paused = true)]
async fn a_start_record_that_is_never_answered_gives_up() {
	let observed = crate::egress::tests::Observed::start();
	let settings = test_settings();
	let mut scopes = FaultyScopes::new(&settings);
	scopes.record_hangs = true;
	let (_stop, manager) = manager();
	let mut audit = audit_for(&manager, Arc::new(scopes), &settings);
	let started = tokio::time::Instant::now();
	assert!(!audit.start().await);
	assert!(started.elapsed() < Duration::from_secs(10));
	let logs = observed.logs();
	assert_eq!(lines_at(&logs, "ERROR", "start_record").len(), 1, "{logs}");
	assert!(logs.contains("attempt timed out"), "{logs}");
}

fn connect_request() -> String {
	format!(
		"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
	)
}

#[tokio::test]
async fn a_spent_budget_refuses_a_connection_before_it_has_a_record() {
	let mut settings = settings_allowing_any_host();
	settings.budget.sent_bytes = 0;
	let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings));
	let response = proxy_response(scopes.clone(), connect_request()).await;
	assert!(response.starts_with("HTTP/1.1 429"), "{response}");
	assert!(response.contains("egress_budget_exhausted"), "{response}");
	assert!(scopes.records().is_empty());
}

/// The address is no host, so its count names none.
#[tokio::test]
async fn an_address_that_is_no_host_is_counted_without_a_name() {
	let settings = settings_allowing_any_host();
	let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings));
	let response = proxy_response(
		scopes.clone(),
		format!(
			"GET http://999.1.1.1/ HTTP/1.1\r\nHost: 999.1.1.1\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
		),
	)
	.await;
	assert!(response.starts_with("HTTP/1.1 400"), "{response}");
	assert!(response.contains("invalid_proxy_target"), "{response}");
	let refusals = scopes.refusals();
	assert_eq!(refusals.len(), 1);
	assert_eq!(refusals[0].host, "");
	assert_eq!(refusals[0].reason, "invalid_proxy_target");
}

/// Sends one request through [`proxy::forward`] and returns the raw response. Every host
/// resolves to `address`, after `resolving` has run.
async fn forwarded(
	manager: &Arc<proxy::TunnelManager>,
	scopes: Arc<dyn EgressScopes>,
	request: &str,
	address: SocketAddr,
	resolving: &dyn Fn(),
) -> String {
	let (mut client, gateway) = tokio::io::duplex(4096);
	let service = hyper::service::service_fn(|request| {
		let (manager, scopes) = (manager.clone(), scopes.clone());
		async move {
			let response = proxy::forward(
				request,
				scopes,
				manager,
				Arc::default(),
				Default::default(),
				Default::default(),
				Default::default(),
				async |_, _| {
					resolving();
					Ok(vec![address])
				},
			)
			.await;
			Ok::<_, std::convert::Infallible>(response)
		}
	});
	let serving = hyper::server::conn::http1::Builder::new()
		.serve_connection(hyper_util::rt::TokioIo::new(gateway), service);
	let asking = async {
		client.write_all(request.as_bytes()).await.unwrap();
		let mut response = Vec::new();
		client.read_to_end(&mut response).await.unwrap();
		String::from_utf8(response).unwrap()
	};
	let (served, response) = tokio::join!(serving, asking);
	served.unwrap();
	manager.drain().await;
	response
}

/// Resolving a name takes time, and the Run can end in it. Then nothing may be dialed.
#[rstest]
#[tokio::test]
async fn a_run_that_ends_while_a_name_resolves_dials_nothing(
	#[values(false, true)] told_of_the_end: bool,
) {
	let settings = settings_allowing_any_host();
	let (_stop, manager) = manager();
	let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
	let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	upstream.set_nonblocking(true).unwrap();
	let ends = || {
		if told_of_the_end {
			manager.revocations.revoke(
				settings.id.workspace_id,
				settings.id.run_id,
				settings.execution_generation,
			);
		} else {
			scopes.revoke();
		}
	};
	let response = forwarded(
		&manager,
		scopes.clone(),
		&connect_request(),
		upstream.local_addr().unwrap(),
		&ends,
	)
	.await;
	assert!(response.starts_with("HTTP/1.1 403"), "{response}");
	assert!(response.contains("egress_credential_revoked"), "{response}");
	assert_eq!(
		upstream.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
	let records = scopes.records();
	assert_eq!(records.len(), 1);
	assert_eq!(
		records[0].error.as_deref(),
		Some("egress_credential_revoked")
	);
}

/// The notice is for people. Losing it must not cost the Run its connection.
#[tokio::test]
async fn a_lost_notice_of_many_hosts_leaves_the_connection_to_its_own_fate() {
	let observed = crate::egress::tests::Observed::start();
	let mut settings = settings_allowing_any_host();
	settings.anomaly.distinct_hosts_per_minute = 0;
	let mut store = Store::new(&settings);
	store.notice = Fault::Fails;
	let store = Arc::new(store);
	let (_stop, manager) = manager();
	// No test can be given port 1, so the host refuses the connection.
	let closed = SocketAddr::from(([127, 0, 0, 1], 1));
	let response = forwarded(&manager, store.clone(), &connect_request(), closed, &|| {}).await;
	assert!(response.starts_with("HTTP/1.1 502"), "{response}");
	assert!(response.contains("egress_connect_failed"), "{response}");
	assert_eq!(store.memory.records()[0].outcome, "connect_error");
	assert_eq!(observed.count(&failures("connect")), 1);
	assert_eq!(observed.count("aidash_egress_many_hosts_total"), 1);
	let logs = observed.logs();
	assert_eq!(
		lines_at(&logs, "ERROR", "many_hosts_notice").len(),
		1,
		"{logs}"
	);
	assert_private(&logs);
}

/// `Connection` names headers that are meant for the next hop alone, in both directions.
#[tokio::test]
async fn headers_for_one_hop_go_no_further() {
	let settings = settings_allowing_any_host();
	let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings));
	let (_stop, manager) = manager();
	let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = upstream.local_addr().unwrap();
	let served = tokio::spawn(async move {
		let (mut socket, _) = upstream.accept().await.unwrap();
		let mut head = Vec::new();
		while !head.ends_with(b"\r\n\r\n") {
			head.push(socket.read_u8().await.unwrap());
		}
		socket
			.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close, x-from-host\r\nx-from-host: 1\r\nx-kept: 1\r\n\r\nok")
			.await
			.unwrap();
		String::from_utf8(head).unwrap().to_ascii_lowercase()
	});
	let request = format!(
		"GET http://{HOST}/path HTTP/1.1\r\nHost: {HOST}\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close, X-From-Client\r\nX-From-Client: 1\r\nX-Kept: 1\r\n\r\n"
	);
	let response = forwarded(&manager, scopes, &request, address, &|| {}).await;
	assert!(response.starts_with("HTTP/1.1 200"), "{response}");
	assert!(response.ends_with("ok"), "{response}");
	assert!(response.contains("x-kept: 1"), "{response}");
	assert!(!response.contains("x-from-host"), "{response}");
	let request = served.await.unwrap();
	assert!(request.starts_with("get /path http/1.1\r\n"), "{request}");
	assert!(request.contains("x-kept: 1"), "{request}");
	assert!(!request.contains("x-from-client"), "{request}");
	assert!(!request.contains(CREDENTIAL), "{request}");
}
