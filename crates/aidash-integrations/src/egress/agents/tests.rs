use super::*;
use crate::Error;
use aidash_application::egress::test_support::MemoryScopes;
use aidash_application::workspace_secrets::SecretRoute;
use aidash_domain::egress::{AllowedHosts, AnomalyRule, DailyBudget, ScopeId};
use aidash_domain::provider::usage::ReportedUsage;
use hyper::Method;
use rstest::rstest;
use serde_json::json;
use std::{
	collections::BTreeMap,
	net::SocketAddr,
	sync::{Mutex, atomic::AtomicBool},
};
use tokio::{io::AsyncWriteExt as _, sync::mpsc};

const TOKEN: &str = "token-of-one-operation";
const KEY: &str = "key-of-the-workspace";

/// Every token count that a provider can report.
fn completed(model: &str, id: &str, tokens: [Option<u64>; 5]) -> UsageOutcome {
	let [input, read, write, output, reasoning] = tokens;
	UsageOutcome::Completed(ReportedUsage {
		input_tokens: input,
		cache_read_tokens: read,
		cache_write_tokens: write,
		output_tokens: output,
		reasoning_tokens: reasoning,
		provider_identity: Some(aidash_domain::provider::usage::ProviderIdentity {
			reported_model: Some(model.into()),
			provider_request_id: Some(id.into()),
			..Default::default()
		}),
		..Default::default()
	})
}

/// One whole answer of each provider as events, and what it used.
fn stream(api: ModelApi) -> (String, UsageOutcome) {
	let event = |value: serde_json::Value| format!("data: {value}\n\n");
	match api {
		ModelApi::Anthropic => (
			[
				json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "model": "claude-1", "content": [], "usage": {"input_tokens": 100, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 3, "output_tokens": 1}}}),
				json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hi"}}),
				json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 20, "output_tokens_details": {"thinking_tokens": 2}}}),
				json!({"type": "message_stop"}),
			]
			.map(|value| format!("event: {}\n{}", value["type"].as_str().unwrap(), event(value.clone())))
			.concat(),
			completed("claude-1", "msg_1", [Some(110), Some(7), Some(3), Some(20), Some(2)]),
		),
		ModelApi::OpenAi => (
			[
				json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-1", "usage": null}}),
				json!({"type": "response.output_text.delta", "item_id": "item_1", "delta": "Hi"}),
				json!({"type": "response.completed", "response": {"id": "resp_1", "model": "gpt-1", "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 7}, "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 2}, "total_tokens": 120}}}),
			]
			.map(event)
			.concat(),
			completed("gpt-1", "resp_1", [Some(100), Some(7), None, Some(20), Some(2)]),
		),
		ModelApi::Google => (
			[
				json!({"candidates": [{"content": {"parts": [{"text": "H"}]}}], "usageMetadata": {"promptTokenCount": 90}, "modelVersion": "gemini-1", "responseId": "r1"}),
				json!({"candidates": [{"content": {"parts": [{"text": "i"}]}, "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 90, "toolUsePromptTokenCount": 10, "cachedContentTokenCount": 7, "candidatesTokenCount": 18, "thoughtsTokenCount": 2}, "modelVersion": "gemini-1", "responseId": "r1"}),
			]
			.map(|value| event(value).replace('\n', "\r\n"))
			.concat(),
			completed("gemini-1", "r1", [Some(100), Some(7), None, Some(20), Some(2)]),
		),
	}
}

fn reader(api: ModelApi, content_type: &str) -> UsageReader {
	let headers = [(hyper::header::CONTENT_TYPE, content_type.parse().unwrap())];
	UsageReader::new(api, &headers.into_iter().collect())
}

#[rstest]
fn usage_is_read_from_events_however_they_are_split(
	#[values(ModelApi::Anthropic, ModelApi::OpenAi, ModelApi::Google)] api: ModelApi,
	#[values(1, 7, usize::MAX)] size: usize,
) {
	let (text, expected) = stream(api);
	let mut whole = reader(api, "text/event-stream; charset=utf-8");
	for part in text.as_bytes().chunks(size) {
		whole.read(part);
	}
	// A harness may hang up on the last event, before the body ends.
	assert_eq!(whole.outcome(), expected);

	let mut cut = reader(api, "text/event-stream");
	cut.read(&text.as_bytes()[..text.len() / 2]);
	cut.end();
	assert_eq!(cut.outcome(), UsageOutcome::Unknown);
}

#[rstest]
#[case::anthropic(
	ModelApi::Anthropic,
	json!({"type": "message", "id": "msg_1", "model": "claude-1", "usage": {"input_tokens": 100, "output_tokens": 20}}),
	completed("claude-1", "msg_1", [Some(100), None, None, Some(20), None])
)]
#[case::openai(
	ModelApi::OpenAi,
	json!({"object": "response", "id": "resp_1", "model": "gpt-1", "usage": {"input_tokens": 100, "output_tokens": 20}}),
	completed("gpt-1", "resp_1", [Some(100), None, None, Some(20), None])
)]
#[case::google_array(
	ModelApi::Google,
	json!([{"modelVersion": "gemini-1", "responseId": "r1", "usageMetadata": {"promptTokenCount": 100}}, {"usageMetadata": {"promptTokenCount": 100, "candidatesTokenCount": 20}}]),
	completed("gemini-1", "r1", [Some(100), None, None, Some(20), None])
)]
#[case::goes_on_in_the_background(
	ModelApi::OpenAi,
	json!({"object": "response", "id": "resp_1", "status": "queued", "usage": null}),
	UsageOutcome::Unknown
)]
fn usage_is_read_from_a_whole_answer(
	#[case] api: ModelApi,
	#[case] answer: serde_json::Value,
	#[case] expected: UsageOutcome,
) {
	let mut whole = reader(api, "application/json");
	whole.read(answer.to_string().as_bytes());
	whole.end();
	assert_eq!(whole.outcome(), expected);

	let mut cut = reader(api, "application/json");
	cut.read(answer.to_string().as_bytes());
	assert_eq!(cut.outcome(), UsageOutcome::Unknown);
}

#[test]
fn server_tools_are_counted_apart_from_tokens() {
	let mut answer = reader(ModelApi::Anthropic, "application/json");
	answer
		.read(br#"{"usage": {"output_tokens": 1, "server_tool_use": {"web_search_requests": 2}}}"#);
	answer.end();
	let UsageOutcome::Completed(usage) = answer.outcome() else {
		panic!("the answer is whole")
	};
	assert_eq!(
		usage.server_tool_use,
		BTreeMap::from([("web_search_requests".to_owned(), 2)])
	);
}

/// The server's side of the gateway, for one operation with [`TOKEN`].
struct Server {
	operation: OperationId,
	tenant: TenantId,
	run: Mutex<RunAuthority>,
	attach: Attach,
	broker: Option<SecretRoute>,
	is_subscription: bool,
	subscription_generation: Option<i64>,
	rejected_generations: Mutex<Vec<i64>>,
	fail_auth_rejected: AtomicBool,
	/// Why the next request is refused.
	refusal: Mutex<Option<Error>>,
	admitted: Mutex<Vec<(ModelApi, ModelCall)>>,
	settled: mpsc::UnboundedSender<UsageOutcome>,
	/// How many settlements fail before one succeeds.
	failures: AtomicU64,
}

impl Server {
	fn new(api: ModelApi) -> (Self, mpsc::UnboundedReceiver<UsageOutcome>) {
		let (state, runs) = aidash_application::test_support::participants(1, chrono::Utc::now());
		let (settled, outcomes) = mpsc::unbounded_channel();
		let server = Self {
			operation: Uuid::new_v4().into(),
			tenant: state.tenant.id,
			run: Mutex::new(runs[0]),
			attach: api.attach(),
			broker: None,
			is_subscription: false,
			subscription_generation: None,
			rejected_generations: Mutex::default(),
			fail_auth_rejected: AtomicBool::new(false),
			refusal: Mutex::new(None),
			admitted: Mutex::default(),
			settled,
			failures: AtomicU64::new(0),
		};
		(server, outcomes)
	}

	fn run(&self) -> RunAuthority {
		*self.run.lock().unwrap()
	}
}

#[async_trait::async_trait]
impl ExternalAgentAuthority for Server {
	async fn admit_external_agent_gateway(
		&self,
		operation_id: OperationId,
		api: ModelApi,
		token: &str,
		call: ModelCall,
	) -> crate::Result<ExternalAgentGatewayAdmission> {
		if operation_id != self.operation || token != TOKEN {
			return Err(Error::Unauthorized);
		}
		if let Some(refusal) = self.refusal.lock().unwrap().take() {
			return Err(refusal);
		}
		self.admitted.lock().unwrap().push((api, call));
		Ok(ExternalAgentGatewayAdmission {
			tenant_id: self.tenant,
			authority: self.run(),
			destination: Destination::PublicOnly,
			expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
			credential: self.broker.is_none().then(|| KEY.into()),
			attach: self.attach.clone(),
			route: self.broker.clone(),
			is_subscription: self.is_subscription,
			subscription_generation: self.subscription_generation,
		})
	}

	async fn external_agent_gateway_active(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
	) -> crate::Result<()> {
		assert_eq!(operation_id, self.operation);
		if *authority == self.run() {
			return Ok(());
		}
		let changed = aidash_domain::ForbiddenReason::AuthorityChanged;
		Err(Error::ForbiddenBecause(changed))
	}

	async fn settle_external_agent_gateway(
		&self,
		operation_id: OperationId,
		_: &RunAuthority,
		attempt: AttemptId,
		outcome: &UsageOutcome,
	) -> crate::Result<()> {
		assert_eq!(operation_id, self.operation);
		let reserved = |(_, call): &(_, ModelCall)| *call == ModelCall::Inference(attempt);
		assert!(self.admitted.lock().unwrap().iter().any(reserved));
		let failing = |left: u64| left.checked_sub(1);
		if self
			.failures
			.fetch_update(Ordering::SeqCst, Ordering::SeqCst, failing)
			.is_ok()
		{
			return Err(Error::Unavailable("the database is away".into()));
		}
		self.settled.send(outcome.clone()).unwrap();
		Ok(())
	}

	async fn report_subscription_auth_rejected(
		&self,
		operation_id: OperationId,
		_: &RunAuthority,
		generation: i64,
	) -> crate::Result<()> {
		assert_eq!(operation_id, self.operation);
		if self.fail_auth_rejected.load(Ordering::SeqCst) {
			return Err(Error::Unavailable(
				"server rejected-generation store down".into(),
			));
		}
		self.rejected_generations.lock().unwrap().push(generation);
		Ok(())
	}
}

/// What a stand-in for the providers answers.
#[derive(Clone)]
enum Answer {
	Whole(StatusCode, &'static str, String),
	/// The first event, and then nothing until the gateway hangs up.
	Silent(String),
	/// Nothing at all for this long, then an empty answer.
	Late(Duration),
}

struct Seen {
	uri: String,
	headers: HeaderMap,
}

/// A stand-in for the hosts of all three providers.
struct Provider {
	address: SocketAddr,
	certificate: Option<reqwest::Certificate>,
	requests: mpsc::UnboundedReceiver<Seen>,
	/// One message for each silent answer that the gateway dropped.
	dropped: mpsc::UnboundedReceiver<()>,
}

impl Provider {
	async fn start(answer: Answer, encrypted: bool) -> Self {
		let hosts = [ModelApi::Anthropic, ModelApi::OpenAi, ModelApi::Google].map(|api| {
			Url::parse(api.origin())
				.unwrap()
				.host_str()
				.unwrap()
				.to_owned()
		});
		let certified = rcgen::generate_simple_self_signed(hosts).unwrap();
		let certificate = certified.cert.der().clone();
		let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::Pkcs8(
			certified.signing_key.serialize_der().into(),
		);
		let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
		let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(vec![certificate.clone()], key)
			.unwrap();
		let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (seen, requests) = mpsc::unbounded_channel();
		let (drops, dropped) = mpsc::unbounded_channel();
		tokio::spawn(async move {
			while let Ok((socket, _)) = listener.accept().await {
				let (acceptor, answer) = (acceptor.clone(), answer.clone());
				let (seen, drops) = (seen.clone(), drops.clone());
				let service = service_fn(move |request: Request<hyper::body::Incoming>| {
					let _ = seen.send(Seen {
						uri: request.uri().to_string(),
						headers: request.headers().clone(),
					});
					let (answer, drops) = (answer.clone(), drops.clone());
					async move {
						let _ = request.into_body().collect().await;
						Ok::<_, Infallible>(answer.response(drops).await)
					}
				});
				tokio::spawn(async move {
					let connection = hyper::server::conn::http1::Builder::new();
					if encrypted {
						let Ok(socket) = acceptor.accept(socket).await else {
							return;
						};
						let _ = connection
							.serve_connection(TokioIo::new(socket), service)
							.await;
					} else {
						let _ = connection
							.serve_connection(TokioIo::new(socket), service)
							.await;
					}
				});
			}
		});
		Self {
			address,
			certificate: encrypted
				.then(|| reqwest::Certificate::from_der(certificate.as_ref()).unwrap()),
			requests,
			dropped,
		}
	}

	/// Clients that take this stand-in for every provider.
	fn clients(&self, silence: Duration) -> Clients {
		Clients::new(silence, |mut builder| {
			for api in [ModelApi::Anthropic, ModelApi::OpenAi, ModelApi::Google] {
				let origin = Url::parse(api.origin()).unwrap();
				builder = builder.resolve(origin.host_str().unwrap(), self.address);
			}
			builder.tls_certs_merge(self.certificate.clone())
		})
		.unwrap()
	}
}

impl Answer {
	async fn response(self, dropped: mpsc::UnboundedSender<()>) -> Response<Body> {
		let whole = |status, content_type: &str, text: String| {
			let body = Full::new(Bytes::from(text)).map_err(|never| match never {});
			Response::builder()
				.status(status)
				.header("content-type", content_type)
				.body(body.boxed_unsync())
				.unwrap()
		};
		match self {
			Self::Whole(status, content_type, text) => whole(status, content_type, text),
			Self::Late(delay) => {
				tokio::time::sleep(delay).await;
				whole(StatusCode::OK, "application/json", "{}".into())
			}
			Self::Silent(first) => {
				struct Told(mpsc::UnboundedSender<()>);
				impl Drop for Told {
					fn drop(&mut self) {
						let _ = self.0.send(());
					}
				}
				let told = Told(dropped);
				let events = async_stream::stream! {
					let _told = told;
					yield Ok::<_, BoxError>(Frame::data(Bytes::from(first)));
					std::future::pending::<()>().await;
				};
				Response::builder()
					.header("content-type", "text/event-stream")
					.body(StreamBody::new(events).boxed_unsync())
					.unwrap()
			}
		}
	}
}

struct Gateway {
	origin: String,
	revocations: Revocations,
	_stop: watch::Sender<bool>,
}

impl Gateway {
	async fn start(server: Arc<Server>, services: Clients, models: Clients) -> Self {
		Self::start_with_settings(
			server.clone(),
			services,
			models,
			GatewaySettings {
				agents: Some(server),
				..Default::default()
			},
		)
		.await
	}

	async fn start_with_settings(
		server: Arc<Server>,
		services: Clients,
		models: Clients,
		settings: GatewaySettings,
	) -> Self {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let origin = format!("http://{}", listener.local_addr().unwrap());
		let (stop, stopping) = watch::channel(false);
		let run = server.run();
		let scopes = MemoryScopes::new(
			"proxy-credential".into(),
			ScopeSettings {
				tenant_id: uuid::Uuid::nil().into(),
				execution_generation: run.generation,
				services: None,
				id: ScopeId {
					workspace_id: run.workspace_id,
					run_id: run.run_id,
				},
				allowed_hosts: AllowedHosts::default(),
				denied_hosts: Default::default(),
				inspect_downloads: false,
				budget: DailyBudget::default(),
				anomaly: AnomalyRule {
					distinct_hosts_per_minute: 0,
				},
				operator_allows_all: false,
				tunnel_limits: Default::default(),
				vendor_hosts: Vec::new(),
			},
		);
		let revocations = settings.revocations.clone();
		let packages = services.clone();
		tokio::spawn(serve_with_upstreams(
			listener,
			Arc::new(scopes),
			settings,
			stopping,
			Upstreams {
				services,
				models,
				packages,
			},
		));
		Self {
			origin,
			revocations,
			_stop: stop,
		}
	}

	/// A gateway in front of `provider`.
	async fn before(provider: &Provider, server: Arc<Server>) -> Self {
		let clients = provider.clients(SILENCE);
		Self::start(server, clients.clone(), clients).await
	}

	/// A harness asks for `path` below the base URL that it was given.
	fn request(
		&self,
		method: Method,
		api: ModelApi,
		operation: OperationId,
		path: &str,
	) -> reqwest::RequestBuilder {
		let base = api.base_url(&self.origin, operation);
		let harness = reqwest::Client::builder().no_proxy().build().unwrap();
		harness.request(method, format!("{base}{path}"))
	}

	fn post(&self, api: ModelApi, operation: OperationId, path: &str) -> reqwest::RequestBuilder {
		self.request(Method::POST, api, operation, path).body("{}")
	}
}

/// The path each pinned adapter appends to its base URL.
fn model_path(api: ModelApi) -> &'static str {
	match api {
		ModelApi::Anthropic => "/v1/messages?beta=true",
		ModelApi::OpenAi => "/responses",
		ModelApi::Google => "/v1beta/models/gemini-1:streamGenerateContent?alt=sse",
	}
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
	// Shorter than the interval at which the gateway asks about the Run itself.
	tokio::time::timeout(Duration::from_secs(2), what)
		.await
		.expect("nothing happened within two seconds")
}

#[rstest]
#[tokio::test]
async fn each_provider_gets_the_workspace_key_and_its_usage_is_settled(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
	#[values(true, false)] token_in_its_own_header: bool,
) {
	let api = ModelApi::from(harness);
	let (events, usage) = stream(api);
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", events.clone());
	let mut provider = Provider::start(answer, true).await;
	let (server, mut settled) = Server::new(api);
	let server = Arc::new(server);
	let gateway = Gateway::before(&provider, server.clone()).await;

	let (key_header, attached, spoofed) = match api.attach() {
		Attach::Bearer => (
			"authorization".to_owned(),
			format!("Bearer {KEY}"),
			format!("Bearer {TOKEN}"),
		),
		Attach::Header { name } => (name, KEY.to_owned(), TOKEN.to_owned()),
		Attach::Basic { .. } => unreachable!("model APIs do not use Basic auth"),
	};
	let path = model_path(api);
	let request = gateway
		.post(api, server.operation, path)
		.header(&key_header, spoofed)
		.header("accept-encoding", "gzip")
		.header("x-harness", "kept");
	let request = if token_in_its_own_header {
		request
			.header(GATEWAY_HEADER, TOKEN)
			.header(&key_header, "placeholder")
	} else {
		request
	};
	let response = request.send().await.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(response.text().await.unwrap(), events);

	let seen = soon(provider.requests.recv()).await.unwrap();
	let version = if api == ModelApi::OpenAi { "/v1" } else { "" };
	assert_eq!(seen.uri, format!("{version}{path}"));
	assert_eq!(
		seen.headers["host"].to_str().unwrap(),
		api.origin().trim_start_matches("https://")
	);
	let keys: Vec<_> = seen.headers.get_all(&key_header).iter().collect();
	assert_eq!(keys, [attached.as_str()]);
	assert_eq!(seen.headers["x-harness"], "kept");
	assert!(!seen.headers.contains_key("accept-encoding"));
	assert!(!format!("{:?}", seen.headers).contains(TOKEN));
	assert_eq!(soon(settled.recv()).await.unwrap(), usage);
	let admitted = server.admitted.lock().unwrap();
	assert!(matches!(admitted[..], [(asked, ModelCall::Inference(_))] if asked == api));
}

#[rstest]
#[case::anthropic_count(
	ModelApi::Anthropic,
	Method::POST,
	"/v1/messages/count_tokens?beta=true"
)]
#[case::openai_model(ModelApi::OpenAi, Method::GET, "/models/gpt-1")]
#[case::google_models(ModelApi::Google, Method::GET, "/v1beta/models?pageSize=1000")]
#[case::google_count(ModelApi::Google, Method::POST, "/v1beta/models/gemini-1:countTokens")]
#[tokio::test]
async fn a_lookup_gets_the_workspace_key_and_reserves_nothing(
	#[case] api: ModelApi,
	#[case] method: Method,
	#[case] path: &str,
) {
	let answer = Answer::Whole(StatusCode::OK, "application/json", "{}".into());
	let mut provider = Provider::start(answer, true).await;
	let (server, _settled) = Server::new(api);
	let server = Arc::new(server);
	let gateway = Gateway::before(&provider, server.clone()).await;
	let response = gateway
		.request(method, api, server.operation, path)
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let seen = soon(provider.requests.recv()).await.unwrap();
	assert!(format!("{:?}", seen.headers).contains(KEY));
	assert_eq!(*server.admitted.lock().unwrap(), [(api, ModelCall::Lookup)]);
}

#[tokio::test]
async fn a_revoked_run_loses_its_answer_at_once() {
	let api = ModelApi::Anthropic;
	let (events, _) = stream(api);
	let first = events.split_inclusive("\n\n").next().unwrap().to_owned();
	let mut provider = Provider::start(Answer::Silent(first.clone()), true).await;
	let (server, mut settled) = Server::new(api);
	let server = Arc::new(server);
	let gateway = Gateway::before(&provider, server.clone()).await;
	let ask = || {
		gateway
			.post(api, server.operation, model_path(api))
			.header(GATEWAY_HEADER, TOKEN)
			.send()
	};

	let mut old = ask().await.unwrap();
	assert_eq!(soon(old.chunk()).await.unwrap().unwrap(), first);
	let before = server.run();
	let next = RunAuthority {
		generation: before.generation.next().unwrap(),
		..before
	};
	*server.run.lock().unwrap() = next;
	let mut new = ask().await.unwrap();
	assert_eq!(soon(new.chunk()).await.unwrap().unwrap(), first);

	gateway
		.revocations
		.revoke(before.workspace_id, before.run_id, before.generation);
	assert!(
		soon(old.chunk()).await.is_err(),
		"the answer must not end cleanly"
	);
	soon(provider.dropped.recv()).await.unwrap();
	assert_eq!(soon(settled.recv()).await.unwrap(), UsageOutcome::Unknown);
	// The Run's next execution goes on with its own answer.
	let quiet = tokio::time::timeout(Duration::from_millis(300), new.chunk()).await;
	assert!(quiet.is_err(), "the new generation lost its answer");
	assert!(settled.try_recv().is_err());
}

#[rstest]
#[case::no_such_provider(
	"/mistral/OPERATION/v1/chat",
	TOKEN,
	None,
	404,
	"egress_route_not_found"
)]
#[case::no_operation("/anthropic/v1/messages", TOKEN, None, 404, "egress_route_not_found")]
#[case::batch(
	"/anthropic/OPERATION/v1/messages/batches",
	TOKEN,
	None,
	404,
	"egress_route_not_found"
)]
#[case::images(
	"/openai/OPERATION/v1/images/generations",
	TOKEN,
	None,
	404,
	"egress_route_not_found"
)]
#[case::video(
	"/google/OPERATION/v1beta/models/veo-1:predictLongRunning",
	TOKEN,
	None,
	404,
	"egress_route_not_found"
)]
#[case::another_operation(
	"/anthropic/00000000-0000-4000-8000-000000000000/v1/messages",
	TOKEN,
	None,
	401,
	"gateway_token_invalid"
)]
#[case::no_token(
	"/anthropic/OPERATION/v1/messages",
	"",
	None,
	401,
	"gateway_token_required"
)]
#[case::wrong_token(
	"/openai/OPERATION/v1/responses",
	"guess",
	None,
	401,
	"gateway_token_invalid"
)]
#[case::path_escape(
	"/google/OPERATION/../../secret",
	TOKEN,
	None,
	400,
	"invalid_egress_route"
)]
#[case::stopped(
	"/anthropic/OPERATION/v1/messages",
	TOKEN,
	Some(Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)),
	403,
	"gateway_forbidden"
)]
#[case::no_key(
	"/anthropic/OPERATION/v1/messages",
	TOKEN,
	Some(Error::Invalid("secret_unavailable".into())),
	424,
	"secret_unavailable"
)]
#[tokio::test]
async fn a_request_that_is_not_admitted_never_reaches_a_provider(
	#[case] path: &str,
	#[case] token: &str,
	#[case] refusal: Option<Error>,
	#[case] status: u16,
	#[case] code: &str,
) {
	let answer = Answer::Whole(StatusCode::OK, "application/json", "{}".into());
	let mut provider = Provider::start(answer, true).await;
	let (server, mut settled) = Server::new(ModelApi::Anthropic);
	*server.refusal.lock().unwrap() = refusal;
	let path = path.replace("OPERATION", &server.operation.to_string());
	let gateway = Gateway::before(&provider, Arc::new(server)).await;

	// A client library would resolve `..` itself.
	let address = gateway.origin.strip_prefix("http://").unwrap();
	let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
	let request = format!(
		"POST /v3/external-agent-gateway{path} HTTP/1.1\r\nhost: gateway\r\n{GATEWAY_HEADER}: {token}\r\ncontent-length: 0\r\n\r\n"
	);
	socket.write_all(request.as_bytes()).await.unwrap();
	let mut response = String::new();
	let mut socket = tokio::io::BufReader::new(socket);
	soon(tokio::io::AsyncReadExt::read_to_string(
		&mut socket,
		&mut response,
	))
	.await
	.unwrap();
	assert!(
		response.starts_with(&format!("HTTP/1.1 {status} ")),
		"{response}"
	);
	assert!(
		response.ends_with(&format!("{{\"error\":\"{code}\"}}")),
		"{response}"
	);
	assert!(provider.requests.try_recv().is_err());
	assert!(settled.try_recv().is_err());
}

#[test]
fn a_google_client_cannot_send_the_token_in_the_query() {
	let target = |query| {
		let path = "v1beta/models/gemini-1:generateContent";
		let url = ModelApi::Google.target(path, Some(query)).unwrap();
		url.query().map(str::to_owned)
	};
	assert_eq!(target("alt=sse&key=token").as_deref(), Some("alt=sse"));
	assert_eq!(target("key=token"), None);
}

#[tokio::test]
async fn a_model_may_think_for_longer_than_a_service_may_be_silent() {
	let provider = Provider::start(Answer::Late(Duration::from_millis(600)), true).await;
	let (server, _settled) = Server::new(ModelApi::Google);
	let operation = server.operation;
	let services = provider.clients(Duration::from_millis(100));
	let gateway = Gateway::start(Arc::new(server), services, provider.clients(SILENCE)).await;
	let response = gateway
		.post(ModelApi::Google, operation, model_path(ModelApi::Google))
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_request_without_an_answer_gives_its_reservation_back() {
	let api = ModelApi::OpenAi;
	let body = r#"{"error":{"message":"slow down"}}"#;
	let answer = Answer::Whole(
		StatusCode::TOO_MANY_REQUESTS,
		"application/json",
		body.into(),
	);
	let provider = Provider::start(answer, true).await;
	let (server, mut settled) = Server::new(api);
	let server = Arc::new(server);
	let ask = async |gateway: &Gateway| {
		gateway
			.post(api, server.operation, model_path(api))
			.header(GATEWAY_HEADER, TOKEN)
			.send()
			.await
			.unwrap()
	};

	let refused = ask(&Gateway::before(&provider, server.clone()).await).await;
	assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
	assert_eq!(refused.text().await.unwrap(), body);
	assert_eq!(
		soon(settled.recv()).await.unwrap(),
		UsageOutcome::Rejected {
			class: "provider_refused".into()
		}
	);

	let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let nobody = Provider {
		address: closed.local_addr().unwrap(),
		..provider
	};
	drop(closed);
	let unreachable = ask(&Gateway::before(&nobody, server.clone()).await).await;
	assert_eq!(unreachable.status(), StatusCode::BAD_GATEWAY);
	assert_eq!(
		soon(settled.recv()).await.unwrap(),
		UsageOutcome::not_dispatched()
	);
}

#[tokio::test]
async fn the_broker_adds_the_key_that_the_gateway_never_has() {
	let api = ModelApi::Anthropic;
	let (events, usage) = stream(api);
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", events.clone());
	let mut broker = Provider::start(answer, false).await;
	let (mut server, mut settled) = Server::new(api);
	server.broker = Some(SecretRoute {
		tenant_id: server.tenant,
		base: Url::parse(&format!("http://{}/v1/forward", broker.address)).unwrap(),
		token: "proof-for-the-broker".into(),
	});
	let operation = server.operation;
	let gateway = Gateway::before(&broker, Arc::new(server)).await;
	let response = gateway
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.header(SECRET_CALL, "spoofed")
		.send()
		.await
		.unwrap();
	assert_eq!(response.text().await.unwrap(), events);
	let seen = soon(broker.requests.recv()).await.unwrap();
	assert_eq!(seen.uri, "/v1/forward/v1/messages?beta=true");
	assert_eq!(seen.headers[SECRET_CALL], "proof-for-the-broker");
	assert!(!seen.headers.contains_key("x-api-key"));
	assert!(!format!("{:?}", seen.headers).contains(TOKEN));
	assert_eq!(soon(settled.recv()).await.unwrap(), usage);
}

#[tokio::test]
async fn a_broker_route_of_another_tenant_is_never_used() {
	let api = ModelApi::Anthropic;
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", stream(api).0);
	let mut broker = Provider::start(answer, false).await;
	let (mut server, _settled) = Server::new(api);
	server.broker = Some(SecretRoute {
		tenant_id: Uuid::new_v4().into(),
		base: Url::parse(&format!("http://{}/v1/forward", broker.address)).unwrap(),
		token: "proof-for-the-broker".into(),
	});
	let operation = server.operation;
	let gateway = Gateway::before(&broker, Arc::new(server)).await;
	let ask = gateway.post(api, operation, model_path(api));
	let response = ask.header(GATEWAY_HEADER, TOKEN).send().await.unwrap();
	assert!(!response.status().is_success());
	assert!(broker.requests.try_recv().is_err());
}

#[tokio::test]
async fn a_settlement_is_repeated_until_the_server_takes_it() {
	let api = ModelApi::Google;
	let (events, usage) = stream(api);
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", events);
	let provider = Provider::start(answer, true).await;
	let (server, mut settled) = Server::new(api);
	server.failures.store(1, Ordering::SeqCst);
	let operation = server.operation;
	let gateway = Gateway::before(&provider, Arc::new(server)).await;
	let ask = gateway.post(api, operation, model_path(api));
	let response = ask.header(GATEWAY_HEADER, TOKEN).send().await.unwrap();
	response.bytes().await.unwrap();
	assert_eq!(settled.recv().await.unwrap(), usage);
}

#[tokio::test]
async fn claude_subscription_sends_bearer_strips_auth_headers_and_merges_oauth_beta() {
	let api = ModelApi::Anthropic;
	let (events, usage) = stream(api);
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", events.clone());
	let mut provider = Provider::start(answer, true).await;
	let (mut server, mut settled) = Server::new(api);
	server.attach = Attach::Bearer;
	server.is_subscription = true;
	let operation = server.operation;
	let gateway = Gateway::before(&provider, Arc::new(server)).await;

	let response = gateway
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.header("x-api-key", "placeholder-api-key")
		.header("authorization", "Bearer placeholder-auth")
		.header("anthropic-beta", "prompt-caching-2024-07-31, extra-beta")
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(response.text().await.unwrap(), events);

	let seen = soon(provider.requests.recv()).await.unwrap();
	assert_eq!(seen.headers["authorization"], format!("Bearer {KEY}"));
	assert!(!seen.headers.contains_key("x-api-key"));
	assert!(!seen.headers.contains_key(GATEWAY_HEADER));
	assert!(!format!("{:?}", seen.headers).contains(TOKEN));
	assert!(!format!("{:?}", seen.headers).contains("placeholder"));
	assert_eq!(
		seen.headers["anthropic-beta"],
		"prompt-caching-2024-07-31,extra-beta,oauth-2025-04-20"
	);
	assert_eq!(soon(settled.recv()).await.unwrap(), usage);
}

#[tokio::test]
async fn claude_subscription_adds_oauth_beta_without_duplicating_it() {
	let api = ModelApi::Anthropic;
	let (events, _) = stream(api);
	let answer = Answer::Whole(StatusCode::OK, "text/event-stream", events);
	let mut provider = Provider::start(answer, true).await;
	let (mut server, _settled) = Server::new(api);
	server.attach = Attach::Bearer;
	server.is_subscription = true;
	let operation = server.operation;
	let gateway = Gateway::before(&provider, Arc::new(server)).await;

	// Without any incoming anthropic-beta header.
	let response = gateway
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let seen = soon(provider.requests.recv()).await.unwrap();
	assert_eq!(seen.headers["anthropic-beta"], "oauth-2025-04-20");

	// When the incoming header already includes oauth-2025-04-20.
	let response = gateway
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.header("anthropic-beta", "oauth-2025-04-20, another-flag")
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let seen = soon(provider.requests.recv()).await.unwrap();
	assert_eq!(
		seen.headers["anthropic-beta"],
		"oauth-2025-04-20,another-flag"
	);
}

/// M-R2-10 & M-R2-07: Dedicated IP group gateways accept ACP requests whose Tenant belongs to
/// `tenant_groups` (refusing unassigned Tenants and refusing assigned Tenants on `shared`),
/// and upstream HTTP 401 reports the exact `subscription_generation` that was injected.
#[tokio::test]
async fn dedicated_ip_group_accepts_assigned_tenant_and_401_reports_rejected_generation() {
	let api = ModelApi::Anthropic;
	let (events, _) = stream(api);
	let provider = Provider::start(
		Answer::Whole(StatusCode::OK, "text/event-stream", events),
		true,
	)
	.await;
	let (server, _settled) = Server::new(api);
	let tenant = server.tenant;
	let operation = server.operation;
	let server = Arc::new(server);
	let clients = provider.clients(SILENCE);

	// Dedicated group "eu" with `tenant` mapped in `tenant_groups` -> ACCEPTED (200).
	let mut tenant_groups = std::collections::HashMap::new();
	tenant_groups.insert(tenant, "eu".to_owned());
	let dedicated = Gateway::start_with_settings(
		server.clone(),
		clients.clone(),
		clients.clone(),
		GatewaySettings {
			agents: Some(server.clone()),
			group: Some("eu".into()),
			tenant_groups: tenant_groups.clone(),
			..Default::default()
		},
	)
	.await;
	let ok = dedicated
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(ok.status(), StatusCode::OK);

	// Dedicated group "us" does NOT own `tenant` -> 403 `egress_wrong_ip_group`.
	let wrong_group = Gateway::start_with_settings(
		server.clone(),
		clients.clone(),
		clients.clone(),
		GatewaySettings {
			agents: Some(server.clone()),
			group: Some("us".into()),
			tenant_groups: tenant_groups.clone(),
			..Default::default()
		},
	)
	.await;
	let refused = wrong_group
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(refused.status(), StatusCode::FORBIDDEN);
	assert!(
		refused
			.text()
			.await
			.unwrap()
			.contains("egress_wrong_ip_group")
	);

	// Shared group rejects a Tenant assigned to dedicated group "eu".
	let shared = Gateway::start_with_settings(
		server.clone(),
		clients.clone(),
		clients,
		GatewaySettings {
			agents: Some(server.clone()),
			group: Some("shared".into()),
			tenant_groups,
			..Default::default()
		},
	)
	.await;
	let refused_shared = shared
		.post(api, operation, model_path(api))
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(refused_shared.status(), StatusCode::FORBIDDEN);
	assert!(
		refused_shared
			.text()
			.await
			.unwrap()
			.contains("egress_wrong_ip_group")
	);

	// M-R2-07 & M-R3-04: Upstream HTTP 401 synchronously persists the exact injected
	// `subscription_generation` BEFORE forwarding 401 to the harness (zero race with `/complete`).
	let rejecting = Provider::start(
		Answer::Whole(
			StatusCode::UNAUTHORIZED,
			"application/json",
			r#"{"error":{"type":"authentication_error"}}"#.into(),
		),
		true,
	)
	.await;
	let (mut sub_server, _settled) = Server::new(api);
	sub_server.attach = Attach::Bearer;
	sub_server.is_subscription = true;
	sub_server.subscription_generation = Some(7);
	let sub_op = sub_server.operation;
	let sub_server = Arc::new(sub_server);
	let sub_gw = Gateway::before(&rejecting, sub_server.clone()).await;
	let resp = sub_gw
		.request(Method::GET, api, sub_op, "/v1/models")
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
	// MUST already be recorded BEFORE reading the body or waiting (no async race with `/complete`).
	assert_eq!(*sub_server.rejected_generations.lock().unwrap(), vec![7]);
	let _ = resp.text().await;
	// Dropping/finishing the response must NOT double-report the rejected generation.
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert_eq!(*sub_server.rejected_generations.lock().unwrap(), vec![7]);

	// M-R3-04 fail-closed: If persisting the rejected generation fails all retries, the gateway
	// MUST return 503 (`broker_unavailable`) rather than forwarding an unrecorded 401.
	sub_server.fail_auth_rejected.store(true, Ordering::SeqCst);
	let resp_unrecorded = sub_gw
		.request(Method::GET, api, sub_op, "/v1/models")
		.header(GATEWAY_HEADER, TOKEN)
		.send()
		.await
		.unwrap();
	assert_eq!(resp_unrecorded.status(), StatusCode::SERVICE_UNAVAILABLE);
	assert!(
		resp_unrecorded
			.text()
			.await
			.unwrap()
			.contains("broker_unavailable")
	);
}
