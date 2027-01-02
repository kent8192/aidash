//! End-to-end gateway checks. Only the upstream DNS records and trust roots
//! differ from production. Requests pass through the migrated Workspace store.
use super::*;
use crate::{
	database::{test_database::DatabaseFixture, test_root},
	http::{Actor, Request},
};
use aidash_application::{
	external_operations::{Action, OperationReply, send_external},
	provider_access::KeylessAccess,
};
use aidash_domain::{
	ExternalOperation,
	agent_plugin::schema_digest,
	egress::SERVICES_HOST,
	external_operations::Payload,
	ids::{ConnectionId, IdentityId},
	keyless::PermittedOrigins,
	task::{GoalText, NewTask, TaskLimits, specialist::WorkingSet},
	tool::{Replay, ToolConfig},
};
use aidash_integrations::{
	egress::{self, TestUpstreams, UploadChunk},
	tools::ToolClients,
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Mutex, time::Duration};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	time::timeout,
};
use tokio_rustls::rustls;
use uuid::Uuid;

mod s5_egress;

const TLS_HOST: &str = "pypi.org";
const SERVICE_HOST: &str = "service.test";
const SECRET: &str = "upstream-credential-3192";
const HEADER: &str = "header-canary";
const QUERY: &str = "query-canary";
const BODY: &str = "upload-canary";
const CLIENT: &str = "client-canary";

struct Rig {
	_db: DatabaseFixture,
	store: Store,
	person: IdentityId,
	auth: RunAuthority,
	connection: ConnectionId,
	credential: SecretString,
}

impl Rig {
	async fn start() -> Self {
		let (_db, store, ws, person) = crate::testing::workspace().await;
		let (connection, auth) = test_root(async |outside| {
			let actor = Actor {
				person,
				subject: String::new(),
				email: None,
				run: None,
				script: None,
			};
			let request = Request {
				method: "POST".into(),
				path: String::new(),
				headers: Default::default(),
				body: serde_json::to_vec(
					&json!({"name":"service","provider":"http","destinations":[SERVICE_HOST],
                    "operations":["POST","send"],"credential":SECRET}),
				)
				.unwrap()
				.into(),
				query: Default::default(),
			};
			let tenant = crate::testing::tenant_of(&store, outside, ws).await;
			let response = crate::identity::handle(
				&store,
				outside,
				&actor,
				tenant,
				&["connections"],
				&request,
			)
			.await
			.unwrap();
			let body: Value = serde_json::from_slice(&response.body).unwrap();
			let connection: ConnectionId = serde_json::from_value(body["id"].clone()).unwrap();
			let uses = WorkingSet {
				connections: [connection].into(),
				..Default::default()
			};
			let agent =
				crate::testing::hire_with(&store, outside, ws, "peer", "Check the upstream.", uses)
					.await;
			let auth = store
				.transact(outside, ws, |state, now| {
					state.start_task(
						NewTask {
							id: Uuid::new_v4().into(),
							workspace_id: ws,
							requester: person,
							title: "Delivery".into(),
							goal: GoalText::parse("Send a sample")?,
							limits: TaskLimits {
								initial_participants: 1,
								..Default::default()
							},
							duty_event_id: None,
						},
						&[agent],
						now,
					)?;
					Ok(state
						.acquire_next("worker", chrono::Duration::minutes(5), now)?
						.unwrap())
				})
				.await
				.unwrap();
			(connection, auth)
		})
		.await;
		let credential = issue(&store, auth).unwrap();
		Self {
			_db,
			store,
			person,
			auth,
			connection,
			credential,
		}
	}
	async fn reserve(
		&self,
		operation: &str,
		target: String,
		arguments: Value,
	) -> ExternalOperation {
		let action = Action {
			request: None,
			connection_id: self.connection,
			operation: operation.into(),
			target,
			payload: Payload {
				destination: SERVICE_HOST.into(),
				arguments,
			},
			effect: CallEffect::Uncertain,
			claim: None,
			attempt_id: None,
		};
		test_root(async |outside| {
			let (op, consent) = self
				.store
				.transact(outside, self.auth.workspace_id, |state, now| {
					let op = state.reserve_external(self.auth, action, now)?;
					assert_eq!(op.state, OperationState::ConsentPending);
					Ok((
						op,
						state.task(self.auth.task_id)?.consents.last().unwrap().id,
					))
				})
				.await
				.unwrap();
			self.store
				.transact(outside, self.auth.workspace_id, |state, now| {
					state.decide_consent(
						self.person,
						self.auth.task_id,
						consent,
						&op.call(),
						true,
						now,
					)
				})
				.await
				.unwrap();
			op
		})
		.await
	}
	async fn revoke(&self) {
		test_root(async |outside| {
			self.store
				.transact(outside, self.auth.workspace_id, |state, now| {
					state.stop_task(self.auth.task_id, self.person, now)
				})
				.await
		})
		.await
		.unwrap();
	}
	async fn rows(&self) -> Vec<Value> {
		timeout(Duration::from_secs(12), async {
			loop {
				let records = test_root(async |outside| {
					self.store
						.transact(outside, self.auth.workspace_id, |state, _| {
							Ok(state
								.task(self.auth.task_id)?
								.contexts
								.get(&self.auth.run_id)
								.map(|c| c["egress"]["records"].clone())
								.unwrap_or_default())
						})
						.await
				})
				.await
				.unwrap();
				if let Some(rows) = records.as_object()
					&& !rows.is_empty()
					&& rows
						.values()
						.all(|v| v["duration_ms"].is_number() && v["outcome"] != "unsettled")
				{
					return rows.values().cloned().collect();
				}
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("gateway settled its records")
	}
	async fn gateway(&self) -> Gateway {
		let pki = pki();
		let upstream = TlsUpstream::start(pki.server).await;
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let hosts = [
			(SERVICE_HOST.into(), upstream.address),
			(TLS_HOST.into(), upstream.address),
		]
		.into();
		let routes = TestUpstreams {
			hosts,
			roots: vec![pki.ca.clone()],
		};
		let (stop, rx) = watch::channel(false);
		let (scopes, settings) = gateway(self.store.clone()).await.unwrap();
		let task = tokio::spawn(egress::serve_with_test_upstreams(
			listener, scopes, settings, rx, routes,
		));
		let client = reqwest::Client::builder()
			.proxy(
				reqwest::Proxy::all(format!("http://{address}"))
					.unwrap()
					.basic_auth("aidash", self.credential.expose_secret()),
			)
			.tls_certs_merge([reqwest::Certificate::from_der(&pki.ca).unwrap()])
			.timeout(Duration::from_secs(60))
			.build()
			.unwrap();
		Gateway {
			client,
			upstream,
			stop,
			task,
		}
	}
	async fn service(&self, gateway: &Gateway, path: &str) -> reqwest::Response {
		let service = self.connection.to_string();
		let uri = format!("http://{SERVICES_HOST}/{service}/{path}?key={QUERY}");
		let request = http::Request::post(&uri)
			.header("host", SERVICES_HOST)
			.header("content-length", BODY.len())
			.header("accept", "*/*")
			.header("authorization", format!("Bearer {CLIENT}"))
			.header("x-canary", HEADER)
			.body(())
			.unwrap();
		let request = ServiceRequest::new(&service, path, &request);
		let target = request.target();
		let args = ServiceArguments {
			request,
			upload: vec![UploadChunk::of(BODY.as_bytes())],
		};
		self.reserve("POST", target, json!(args)).await;
		gateway
			.client
			.post(uri)
			.header("authorization", format!("Bearer {CLIENT}"))
			.header("x-canary", HEADER)
			.header("accept", "*/*")
			.body(BODY)
			.send()
			.await
			.unwrap()
	}
	async fn cut(&self, mut response: reqwest::Response) {
		assert_eq!(response.status(), 200);
		assert!(response.chunk().await.unwrap().is_some());
		self.revoke().await;
		timeout(Duration::from_secs(12), async {
			while let Ok(Some(_)) = response.chunk().await {}
		})
		.await
		.expect("a revoked Run must lose this response within two checks");
	}
}

struct Gateway {
	client: reqwest::Client,
	upstream: TlsUpstream,
	stop: watch::Sender<bool>,
	task: tokio::task::JoinHandle<Result<()>>,
}
impl Gateway {
	async fn stop(self) {
		self.stop.send(true).unwrap();
		drop(self.client);
		timeout(Duration::from_secs(15), self.task)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_run_cuts_its_open_tunnel_within_the_check_interval() {
	let rig = Rig::start().await;
	let gateway = rig.gateway().await;
	let response = gateway
		.client
		.get(format!("https://{TLS_HOST}/slow"))
		.send()
		.await
		.unwrap();
	rig.cut(response).await;
	let rows = rig.rows().await;
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0]["outcome"], "egress_credential_revoked");
	assert!(
		gateway
			.client
			.get(format!("https://{TLS_HOST}/again"))
			.send()
			.await
			.is_err()
	);
	assert_eq!(gateway.upstream.requests().len(), 1);
	assert!(rows[0]["received_bytes"].as_u64().unwrap() > 0);
	gateway.stop().await;
}

#[test]
fn an_operator_who_says_anything_but_yes_keeps_the_host_lists() {
	assert!(operator_allows_all(None));
	for (value, allows) in [
		("true", true),
		("TRUE", true),
		("1", true),
		("false", false),
		("0", false),
		("", false),
		("ture", false),
	] {
		assert_eq!(operator_allows_all(Some(value.as_ref())), allows, "{value}");
	}
	assert!(has_gateway(
		&json!({"egress": {"endpoint": "http://192.0.2.1:8950"}})
	));
	assert!(!has_gateway(&json!({"runner": {}})));
	assert!(!has_gateway(&json!({"egress": {"endpoint": ""}})));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_is_checked_without_the_locks_of_others() {
	let rig = Rig::start().await;
	let ws = rig.auth.workspace_id;
	let rival = crate::testing::rival(&rig.store, ws).await;
	test_root(async |outside| {
		let limit = Duration::from_secs(20);
		let tenant = crate::testing::tenant_of(&rig.store, outside, ws).await;
		let in_pod = issue_for_pod(&rig.store, tenant, rig.auth).unwrap();
		for credential in [&rig.credential, &in_pod] {
			let credential = credential.expose_secret();
			let (auth, scope) = timeout(limit, resolve(&rig.store, outside, credential))
				.await
				.expect("the check of a credential waited for the lock")
				.unwrap();
			assert_eq!(auth, rig.auth);
			assert!(scope.allowed_hosts.allow_all);
		}
		// The check still refuses a Run that has another lease by now.
		let generation = rig.auth.generation.get() + 1;
		let auth = RunAuthority {
			generation: generation.try_into().unwrap(),
			..rig.auth
		};
		let stale = issue(&rig.store, auth).unwrap();
		timeout(limit, resolve(&rig.store, outside, stale.expose_secret()))
			.await
			.unwrap()
			.unwrap_err();
	})
	.await;
	rival.rollback().await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_decides_which_public_hosts_its_runs_reach() {
	let mut rig = Rig::start().await;
	let ws = rig.auth.workspace_id;
	let tenant = test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&rig.store, outside, ws).await;
		// A process in a Pod can read its credential. It opens the gateway and nothing else.
		let credential = issue_for_pod(&rig.store, tenant, rig.auth).unwrap();
		assert!(
			credential.expose_secret().len() <= 512,
			"the Runner takes no more"
		);
		for (token, opens) in [(&rig.credential, true), (&credential, false)] {
			let bearer = format!("Bearer {}", token.expose_secret());
			let request = Request {
				method: "GET".into(),
				path: format!("/api/workspaces/{ws}/members"),
				headers: [(http::header::AUTHORIZATION, bearer.parse().unwrap())]
					.into_iter()
					.collect(),
				body: Default::default(),
				query: Default::default(),
			};
			let answer = crate::http::dispatch(&rig.store, outside, &request).await;
			assert_eq!(answer.is_ok(), opens);
		}
		tenant
	})
	.await;
	rig.credential = issue_for_pod(&rig.store, tenant, rig.auth).unwrap();
	let gateway = rig.gateway().await;
	let set = async |hosts: &[&str], allow_all| {
		let network = AllowedHosts {
			hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
			allow_all,
		};
		let change = aidash_application::workspaces::Settings {
			network: Some(network),
			..Default::default()
		};
		test_root(async |outside| {
			rig.store
				.transact(outside, ws, |state, now| {
					state.change_settings(rig.person, change, now)
				})
				.await
		})
		.await
		.unwrap();
	};
	let reaches = async |host: &str| {
		let page = gateway.client.get(format!("https://{host}/")).send().await;
		page.is_ok_and(|page| page.status() == 200)
	};

	assert!(
		reaches(TLS_HOST).await && reaches(SERVICE_HOST).await,
		"by default"
	);
	for private in ["127.0.0.1", "169.254.169.254", "10.0.0.1"] {
		let page = gateway.client.get(format!("http://{private}/"));
		let page = page.send().await.unwrap();
		assert_eq!(page.status(), 403);
		let reason = page.text().await.unwrap();
		assert!(
			reason.contains("egress_destination_forbidden"),
			"{private}: {reason}"
		);
	}
	let mut open = gateway
		.client
		.get(format!("https://{SERVICE_HOST}/slow"))
		.send()
		.await
		.unwrap();
	set(&[TLS_HOST], false).await;
	assert!(reaches(TLS_HOST).await && !reaches(SERVICE_HOST).await);
	timeout(Duration::from_secs(12), async {
		while let Ok(Some(_)) = open.chunk().await {}
	})
	.await
	.expect("an open connection ends once its host is taken from the list");
	set(&[], false).await;
	assert!(!reaches(TLS_HOST).await && !reaches(SERVICE_HOST).await);
	set(&[], true).await;
	assert!(reaches(SERVICE_HOST).await);
	gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_external_service_request_carries_its_secret_only_upstream() {
	let rig = Rig::start().await;
	let gateway = rig.gateway().await;
	let response = rig.service(&gateway, "tiles/1").await;
	assert_eq!(response.status(), 200);
	assert_eq!(response.text().await.unwrap(), "hello");
	let requests = gateway.upstream.requests();
	assert_eq!(requests.len(), 1);
	let sent = &requests[0];
	assert!(sent.starts_with(&format!("POST /tiles/1?key={QUERY} HTTP/1.1")));
	assert!(
		sent.to_lowercase()
			.contains(&format!("authorization: bearer {SECRET}"))
	);
	assert!(sent.contains(HEADER) && sent.ends_with(BODY));
	assert!(!sent.contains(CLIENT) && !sent.to_lowercase().contains("proxy-authorization"));
	// Neither a different service nor an undeclared verb can use the
	// approved operation. A replay of the same request has spent its permit.
	let origin = format!("http://{SERVICES_HOST}");
	let path = format!("{origin}/{}/tiles/1?key={QUERY}", rig.connection);
	for request in [
		gateway.client.get(format!("{origin}/elsewhere/tiles")),
		gateway.client.delete(&path),
		gateway
			.client
			.post(&path)
			.header("x-canary", HEADER)
			.header("accept", "*/*")
			.header("authorization", format!("Bearer {CLIENT}"))
			.body(BODY),
	] {
		assert_eq!(request.send().await.unwrap().status(), 403);
	}
	assert_eq!(gateway.upstream.requests().len(), 1);
	let rows = rig.rows().await;
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0]["path"], "/tiles/1");
	assert_eq!(rows[0]["status"], 200);
	assert_eq!(rows[0]["sent_bytes"], BODY.len());
	assert_eq!(rows[0]["received_bytes"], 5);
	assert_eq!(
		rows[0]["query_digest"],
		format!(
			"{:x}",
			<Sha256 as sha2::Digest>::digest(format!("key={QUERY}"))
		)
	);
	for value in [
		SECRET,
		HEADER,
		QUERY,
		BODY,
		CLIENT,
		rig.credential.expose_secret(),
	] {
		assert!(!json!(rows).to_string().contains(value));
	}
	gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_egress_forwards_the_admitted_generation_and_never_uses_a_local_key() {
	let mut rig = Rig::start().await;
	let tenant = test_root(async |outside| {
		crate::testing::tenant_of(&rig.store, outside, rig.auth.workspace_id).await
	})
	.await;
	let broker = crate::identity::TestBroker::install(
		&mut rig.store,
		tenant,
		&format!("https://{TLS_HOST}/v1/forward"),
	);
	let gateway = rig.gateway().await;
	let response = rig.service(&gateway, "tiles/1").await;
	assert_eq!(response.status(), 200);
	response.bytes().await.unwrap();
	let sent = gateway.upstream.requests();
	assert_eq!(sent.len(), 1);
	assert!(sent[0].starts_with(&format!("POST /v1/forward/tiles/1?key={QUERY} HTTP/1.1")));
	assert!(
		sent[0]
			.to_ascii_lowercase()
			.contains("x-aidash-secret-call: managed-call-capability")
	);
	assert!(!sent[0].contains(SECRET) && !sent[0].contains(CLIENT));
	{
		let calls = broker.calls.lock().unwrap();
		let [(owner, connection, call)] = calls.as_slice() else {
			panic!("expected one forwarded call")
		};
		assert_eq!((*owner, *connection), (tenant, rig.connection));
		assert_eq!(call.destination.origin, format!("https://{SERVICE_HOST}"));
		assert_eq!(call.destination.path_prefix, "/");
		assert_eq!(call.methods, ["POST"]);
		let aidash_capability::workspace_secret::SecretSubject::Run(subject) = &call.subject else {
			panic!("expected a Run")
		};
		assert_eq!(subject.workspace_id, rig.auth.workspace_id.get());
		assert_eq!(subject.task_id, rig.auth.task_id.get());
		assert_eq!(subject.run_id, rig.auth.run_id.get());
		assert_eq!(subject.execution_generation, rig.auth.generation.get());
		assert!(!subject.call.is_nil());
	}
	gateway.stop().await;
	rig.store.connection_broker = Some(Arc::new(crate::identity::TestBroker::default()));
	let gateway = rig.gateway().await;
	let response = rig.service(&gateway, "tiles/2").await;
	assert_eq!(response.status(), 503);
	assert!(gateway.upstream.requests().is_empty());
	assert_eq!(rig.rows().await.len(), 1);
	gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_run_cuts_its_external_service_response() {
	let rig = Rig::start().await;
	let gateway = rig.gateway().await;
	rig.cut(rig.service(&gateway, "slow").await).await;
	let after = gateway
		.client
		.get(format!("http://{SERVICES_HOST}/{}/tiles/2", rig.connection))
		.send()
		.await
		.unwrap();
	assert_eq!(after.status(), 403);
	drop(after);
	let rows = rig.rows().await;
	assert_eq!(rows.len(), 1);
	assert!(rows[0]["error"].is_string());
	assert!(rows[0]["received_bytes"].as_u64().unwrap() > 0);
	assert_eq!(gateway.upstream.requests().len(), 1);
	gateway.stop().await;
}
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
/// body, as text. A slow response stays open for revocation.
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
	let request: Value = serde_json::from_slice(&received[head_end..]).unwrap_or_default();
	let (status, body) = if path.starts_with("/tiles/") {
		(200, "hello".to_owned())
	} else {
		let method = request["method"].as_str().unwrap_or_default();
		let id = &request["id"];
		let mode = if method.is_empty() {
			&request["mode"]
		} else {
			&request["params"]["arguments"]["mode"]
		};
		let result = match method {
			"initialize" => {
				json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1.0.0"}})
			}
			"notifications/initialized" => json!({}),
			"tools/list" => json!({"tools":[{"name":"send","inputSchema":input_schema()}]}),
			_ => match mode.as_str() {
				Some("lost") => return,
				Some("invalid") => json!({"message":"order id is required"}),
				Some("tool_error") => {
					json!({"content":[{"type":"text","text":"no such record"}],"isError":true})
				}
				_ => json!({}),
			},
		};
		let reply = if mode == "rpc_error" {
			json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"refused this query"}})
		} else if method.is_empty() {
			result
		} else {
			json!({"jsonrpc":"2.0","id":id,"result":result})
		};
		match mode.as_str() {
			Some("busy") => (429, String::new()),
			Some("invalid") => (422, reply.to_string()),
			Some("broken") => (500, "boom".into()),
			Some("patient") => (503, "not ready".into()),
			Some("unreadable") => (200, "not json".into()),
			_ => (200, reply.to_string()),
		}
	};
	let response = format!(
		"HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nContent-Type: application/json\r\nRetry-After: 7\r\nConnection: close\r\n\r\n{body}",
		body.len()
	);
	let _ = stream.write_all(response.as_bytes()).await;
	let _ = stream.shutdown().await;
}

fn input_schema() -> Value {
	json!({"type":"object","properties":{"mode":{"type":"string"}}})
}

async fn outcomes(mcp: bool, expected: &[(&str, OperationState)]) {
	let rig = Rig::start().await;
	let pki = pki();
	let upstream = TlsUpstream::start(pki.server).await;
	let client = reqwest::Client::builder()
		.resolve(SERVICE_HOST, upstream.address)
		.tls_certs_merge([reqwest::Certificate::from_der(&pki.ca).unwrap()])
		.redirect(reqwest::redirect::Policy::none())
		.retry(reqwest::retry::never())
		.no_proxy()
		.build()
		.unwrap();
	let clients = ToolClients::new().unwrap().with_test_client(client);
	let endpoint = format!("https://{SERVICE_HOST}/");
	let origins = KeylessAccess::permitting(PermittedOrigins::parse([&endpoint]).unwrap());
	let replay = Replay::Unsafe;
	let config = if mcp {
		ToolConfig::Mcp {
			endpoint,
			replay,
			tool_name: "send".into(),
			schema_digest: schema_digest(&input_schema()),
			idempotency_argument: None,
		}
	} else {
		ToolConfig::Http { endpoint, replay }
	};
	let tenant = test_root(async |outside| {
		crate::testing::tenant_of(&rig.store, outside, rig.auth.workspace_id).await
	})
	.await;
	for &(mode, want) in expected {
		let op = rig
			.reserve(
				if mcp { "send" } else { "POST" },
				mode.into(),
				json!({"mode":mode}),
			)
			.await;
		let transport = transport(
			&rig.store,
			tenant,
			rig.auth,
			op.call(),
			config.clone(),
			origins.clone(),
			clients.clone(),
		)
		.unwrap();
		test_root(async |outside| {
			let reply = send_external(
				outside,
				&rig.store,
				&transport,
				rig.auth,
				op.id,
				CallEffect::Uncertain,
			)
			.await
			.unwrap();
			let OperationReply::Observed {
				state,
				output,
				retry_after,
			} = reply
			else {
				panic!("consent was already granted")
			};
			assert_eq!(state, want, "{mode}: {output}");
			assert_eq!(
				retry_after,
				(mode == "busy").then_some(Duration::from_secs(7))
			);
			match mode {
				"tool_error" => assert!(output.to_string().contains("no such record")),
				"invalid" => assert!(output.to_string().contains("order id is required")),
				"unreadable" => assert!(output.to_string().contains("succeeded")),
				_ => {}
			}
			let saved = rig
				.store
				.transact(outside, rig.auth.workspace_id, |s, _| {
					Ok(s.task(rig.auth.task_id)?
						.operations
						.iter()
						.find(|item| item.id == op.id)
						.unwrap()
						.clone())
				})
				.await
				.unwrap();
			assert_eq!(saved.state, want);
			assert_eq!(
				saved.receipts.is_empty(),
				want == OperationState::DispatchedOutcomeUnknown
			);
			// A missing receipt never authorizes replay.
			if want == OperationState::DispatchedOutcomeUnknown {
				assert!(
					send_external(
						outside,
						&rig.store,
						&transport,
						rig.auth,
						op.id,
						CallEffect::Uncertain
					)
					.await
					.is_err()
				);
			}
		})
		.await;
	}
	let sent = upstream.requests();
	let count = sent
		.iter()
		.filter(|r| !mcp || r.contains("tools/call"))
		.count();
	assert_eq!(count, expected.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_outcomes_split_failed_not_delivered_and_uncertain_calls() {
	use OperationState::*;
	outcomes(
		false,
		&[
			("invalid", FailedAfterSend),
			("busy", DefinitelyNotSent),
			("broken", DispatchedOutcomeUnknown),
			// Even a Retry-After on a server failure is not a delivery receipt.
			("patient", DispatchedOutcomeUnknown),
			("lost", DispatchedOutcomeUnknown),
			("unreadable", Succeeded),
		],
	)
	.await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_outcomes_split_failed_not_delivered_and_uncertain_calls() {
	use OperationState::*;
	outcomes(
		true,
		&[
			("tool_error", FailedAfterSend),
			("busy", DefinitelyNotSent),
			("broken", DispatchedOutcomeUnknown),
			("rpc_error", DispatchedOutcomeUnknown),
			("lost", DispatchedOutcomeUnknown),
		],
	)
	.await;
}

/// M-R2-09 & M-R2-10: When External Agents are disabled in the capability profile, `gateway()`
/// succeeds cleanly with `settings.agents == None` even without provider-credential keys; when
/// `egress.tenant_groups` is configured, `gateway()` populates `settings.tenant_groups`.
#[tokio::test]
async fn gateway_disables_agents_when_acp_disabled_and_loads_tenant_groups() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	crate::identity::configure_store_for_test(&mut store, None, None).unwrap();
	let tenant_eu = TenantId::from(Uuid::new_v4());
	store.runner = Some(
		crate::registry::Runner::from_profile_value_for_test(json!({
			"admission": true,
			"runner": {
				"endpoint": "https://runner.test",
				"image": "runner",
				"external_agent_jobs": false
			},
			"egress": {
				"endpoint": "http://10.96.0.90:8950",
				"tenant_groups": {
					tenant_eu.to_string(): "eu"
				}
			}
		}))
		.unwrap(),
	);
	let (_, settings) = gateway(store.clone()).await.unwrap();
	assert!(
		settings.agents.is_none(),
		"disabled ACP must keep GatewaySettings.agents = None without requiring transit keys"
	);
	assert_eq!(
		settings.tenant_groups.get(&tenant_eu).map(String::as_str),
		Some("eu")
	);

	// When ACP IS enabled without any fingerprint/master key, standalone authority fails closed.
	store.runner = Some(crate::registry::Runner::with_gateway_only());
	assert!(gateway(store).await.is_err());
}
