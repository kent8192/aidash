// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_capability::{InMemorySigner, TokenSigner, TokenSubject, mint};
use async_trait::async_trait;
use axum::{Json, routing::any};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;
mod cloud;
mod secret;

const CANARY: &str = "canary-provider-key-never-in-errors-or-logs";
#[derive(Default)]
struct Logs(Mutex<Vec<String>>);
impl AuditSink for Logs {
	fn record(&self, audit: &Audit) {
		self.0
			.lock()
			.unwrap()
			.push(serde_json::to_string(audit).unwrap());
	}
}
#[derive(Default)]
struct Source {
	reads: AtomicUsize,
	unavailable: AtomicBool,
	secrets: Mutex<Vec<String>>,
}
#[async_trait]
impl KeyMaterialSource for Source {
	async fn access(&self, secret: &str, _: &str) -> Result<SecretString, KeyMaterialError> {
		self.reads.fetch_add(1, Ordering::SeqCst);
		self.secrets.lock().unwrap().push(secret.into());
		if self.unavailable.load(Ordering::SeqCst) {
			Err(KeyMaterialError::Unavailable)
		} else {
			Ok(CANARY.into())
		}
	}
}
#[derive(Default)]
struct ProviderState {
	calls: AtomicUsize,
	bearer: Mutex<Vec<String>>,
	paths: Mutex<Vec<String>>,
	/// What the Provider received on the Chat and the Responses path.
	chats: Mutex<Vec<Value>>,
	responses: Mutex<Vec<Value>>,
	finish: tokio::sync::Notify,
	completed: AtomicBool,
	/// The connection of a streamed response ended.
	closed: tokio::sync::Notify,
}
/// Dropped with the streamed response body.
struct Streaming(Arc<ProviderState>);
impl Drop for Streaming {
	fn drop(&mut self) {
		self.0.closed.notify_one();
	}
}
async fn upstream(State(state): State<Arc<ProviderState>>, request: Request) -> Response {
	state.calls.fetch_add(1, Ordering::SeqCst);
	// A keyless call records an empty bearer.
	state.bearer.lock().unwrap().push(
		request
			.headers()
			.get(header::AUTHORIZATION)
			.map(|value| value.to_str().unwrap().to_owned())
			.unwrap_or_default(),
	);
	let path = request.uri().path().to_owned();
	state.paths.lock().unwrap().push(path.clone());
	let body = to_bytes(request.into_body(), CHAT_REQUEST_LIMIT)
		.await
		.unwrap();
	let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
	match path.as_str() {
		"/api/v1/chat/completions" => state.chats.lock().unwrap().push(value.clone()),
		"/api/v1/responses" => state.responses.lock().unwrap().push(value.clone()),
		_ => {}
	}
	match value.get("test").and_then(Value::as_str) {
		Some("context") => {
			return (
				StatusCode::BAD_REQUEST,
				Json(json!({"error":{"code":"context_length_exceeded", "message":CANARY}})),
			)
				.into_response();
		}
		Some("payload") => {
			return (
				StatusCode::BAD_REQUEST,
				Json(json!({"error":{"message":format!("Image too large {CANARY}")}})),
			)
				.into_response();
		}
		Some("bare") => return (StatusCode::PAYLOAD_TOO_LARGE, CANARY).into_response(),
		Some("uncertain") => {
			return (
				StatusCode::BAD_GATEWAY,
				Json(json!({"error":{"code":"context_length_exceeded","message":CANARY}})),
			)
				.into_response();
		}
		Some("error") => {
			return (
				StatusCode::BAD_REQUEST,
				Json(json!({"error":{"message":CANARY}})),
			)
				.into_response();
		}
		Some("audio") => {
			return (
				StatusCode::BAD_REQUEST,
				Json(json!({"error":{"message":format!("audio exceeds duration limit {CANARY}")}})),
			)
				.into_response();
		}
		Some("redirect") => {
			return Response::builder()
				.status(302)
				.header(header::LOCATION, "http://127.0.0.1:1/exfiltrate")
				.body(Body::empty())
				.unwrap();
		}
		Some("huge") => return Response::new(Body::from(vec![b'x'; 1_048_577])),
		Some(
			mode @ ("stream_multiline" | "stream_malformed" | "stream_oversized"
			| "stream_ordinary"),
		) => {
			let events = match mode {
				// A failure whose JSON spans two `data:` lines, with provider
				// text in a comment and in a non-token field.
				"stream_multiline" => format!(
					": {CANARY}\nid: {CANARY} trace\nevent: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"status\":\"failed\",\ndata: \"error\":{{\"code\":\"invalid_prompt\",\"message\":\"Prompt rejected {CANARY}\"}},\"error_type\":\"context_length_exceeded\"}}}}\n\n"
				),
				"stream_malformed" => {
					format!("data: {{\"error\":{{\"message\":\"request too large {CANARY}\"\n\n")
				}
				"stream_oversized" => format!(
					"data: {{\"error\":{{\"code\":413,\"message\":\"{CANARY} {}\"}}}}\n\n",
					"x".repeat(1024 * 1024)
				),
				_ => ": OPENROUTER PROCESSING\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"more\"}}]}\n\ndata: {\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n\ndata: [DONE]\n\n".to_owned(),
			};
			let mut chunks =
				vec!["data: {\"choices\":[{\"delta\":{\"content\":\"early\"}}]}\n\n".to_owned()];
			// Split every event across small chunks to exercise event framing.
			chunks.extend(
				events
					.as_bytes()
					.chunks(7)
					.map(|chunk| String::from_utf8_lossy(chunk).into_owned()),
			);
			let stream = futures_util::stream::iter(
				chunks
					.into_iter()
					.map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk))),
			);
			return Response::builder()
				.header(header::CONTENT_TYPE, "text/event-stream")
				.body(Body::from_stream(stream))
				.unwrap();
		}
		Some(mode @ ("stream_context" | "stream_choice" | "responses_context")) => {
			let failure = match mode {
				"stream_context" => format!(
					"data: {{\"error\":{{\"code\":400,\"message\":\"This model's maximum context length is 8192 tokens {CANARY}\"}},\"usage\":{{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}}}\n\n"
				),
				"stream_choice" => format!(
					"data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"partial\"}},\"finish_reason\":\"error\",\"error\":{{\"code\":502,\"message\":\"upstream {CANARY}\",\"metadata\":{{\"error_type\":\"provider_unavailable\",\"raw\":\"{CANARY}\"}}}}}}]}}\n\n"
				),
				_ => format!(
					"event: response.failed\r\ndata: {{\"type\":\"response.failed\",\"response\":{{\"status\":\"failed\",\"error\":{{\"code\":\"invalid_prompt\",\"message\":\"Prompt rejected {CANARY}\"}},\"error_type\":\"context_length_exceeded\",\"usage\":{{\"input_tokens\":7,\"output_tokens\":0}}}}}}\r\n\r\n"
				),
			};
			// Split the failure across chunks to exercise line framing.
			let (head, tail) = failure.split_at(failure.len() / 2);
			let chunks = [
				"data: {\"choices\":[{\"delta\":{\"content\":\"early\"}}]}\n\n".to_owned(),
				head.to_owned(),
				tail.to_owned(),
			];
			let stream = futures_util::stream::iter(
				chunks.map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk))),
			);
			return Response::builder()
				.header(header::CONTENT_TYPE, "text/event-stream")
				.body(Body::from_stream(stream))
				.unwrap();
		}
		_ => {}
	}
	if value.get("stream") == Some(&Value::Bool(true)) {
		let streaming = Streaming(state.clone());
		let stream = async_stream::stream! {
			let _streaming = streaming;
			yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"early\"}}]}\n\n"));
			state.finish.notified().await;
			state.completed.store(true, Ordering::SeqCst);
			yield Ok(Bytes::from_static(b"data: {\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n\ndata: [DONE]\n\n"));
		};
		return Response::builder()
			.header(header::CONTENT_TYPE, "text/event-stream")
			.body(Body::from_stream(stream))
			.unwrap();
	}
	Json(match path.as_str() {
		"/api/v1/models/author/model/endpoints" => json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"vendor/route","context_length":131072}]}}),
		"/api/v1/models/openai/gpt-6.1-terra/endpoints" => json!({"data":{"architecture":{"input_modalities":["text","image","audio"]},"endpoints":[{"tag":"vendor/route","context_length":131072}]}}),
		"/api/v1/models/user" => json!({"data":[
			{"id":"author/model","supported_parameters":["structured_outputs"]},
			{"id":"other/private-model","supported_parameters":[]}
		]}),
		"/api/v1/endpoints/zdr" => json!({"data":[
			{"model_id":"author/model","tag":"vendor/route","safety_retention":false},
			{"model_id":"author/model","tag":"other/kept","safety_retention":true},
			{"model_id":"author/model","tag":"host","safety_retention":false},
			{"model_id":"author/model","tag":"host/eu","safety_retention":true},
			{"model_id":"openai/gpt-6.1-terra","tag":"vendor/route","safety_retention":false}
		]}),
		"/api/v1/embeddings" => json!({"model":"author/model","data":[{"index":0,"embedding":[1.0,0.0]}],"usage":{"prompt_tokens":4,"total_tokens":4}}),
		// One answer per question: a large question map yields a provider-sized answer map.
		"/api/v1/systemone" if value.pointer("/state/large_answer") == Some(&Value::Bool(true)) => json!({"model":"typesafe/jev-1.13-20260917","answers":{"keep":{"type":"noul","noul":0.9}},"padding":"x".repeat(REQUEST_LIMIT),"usage":{"input_tokens":12,"output_tokens":3,"cost":0.000002}}),
		"/api/v1/systemone" => json!({"model":"typesafe/jev-1.13-20260917","answers":{"keep":{"type":"noul","noul":0.9}},"usage":{"input_tokens":12,"output_tokens":3,"cost":0.000002,"untrusted":CANARY}}),
		"/api/v1/responses" => json!({"id":"resp-1","object":"response","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6,"untrusted":CANARY}}),
		"/api/alpha/decisions" => json!({"model":"cloudflare/clef","provider":"DeepInfra","answers":{"keep":{"type":"noul","noul":0.8}},"usage":{"input_tokens":12,"output_tokens":0,"cost":0.000001}}),
		_ => json!({"choices":[{"finish_reason":"stop","message":{"content":"ok"}}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"untrusted":CANARY}})
	}).into_response()
}
struct Fixture {
	broker: Arc<Broker>,
	signer: InMemorySigner,
	source: Arc<Source>,
	logs: Arc<Logs>,
	provider: Arc<ProviderState>,
	server: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
	fn drop(&mut self) {
		self.server.abort();
	}
}
fn config() -> Config {
	Config {
		issuer: "worker".into(),
		audience: "environment".into(),
		byok_project_number: "1234".into(),
		secret_prefix: "aidash-develop-cred-".into(),
		requests_per_second: 100.0,
		burst: 100,
		inference_deadline: Duration::from_secs(5),
	}
}
impl Fixture {
	async fn new() -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
		let provider = Arc::new(ProviderState::default());
		let router = Router::new()
			.fallback(any(upstream))
			.with_state(provider.clone());
		let server = tokio::spawn(async move {
			axum::serve(listener, router).await.unwrap();
		});
		let signer = InMemorySigner::new("kms/1".into(), [7; 32]);
		let mut keys = PublicKeys::default();
		keys.insert(signer.kid().into(), signer.public_key());
		let source = Arc::new(Source::default());
		let logs = Arc::new(Logs::default());
		let mut broker = Broker::new(config(), keys, source.clone(), logs.clone()).unwrap();
		// Only this private test module can replace the code-defined Provider Catalog.
		broker.catalog.insert("openrouter".into(), base);
		Self {
			broker: Arc::new(broker),
			signer,
			source,
			logs,
			provider,
			server,
		}
	}
	fn claims(&self) -> Claims {
		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap()
			.as_secs();
		Claims {
			provider_tools: vec![],
			// Strict zero data retention needs a catalog read per Tenant; the
			// tests that are not about it sign Safety Retention instead.
			data_protection: aidash_capability::DataProtectionRequirement::SafetyRetention,
			iss: "worker".into(),
			aud: "environment".into(),
			iat: now,
			exp: now + 60,
			jti: uuid::Uuid::new_v4(),
			kid: self.signer.kid().into(),
			tenant: "tenant-a".into(),
			provider: "openrouter".into(),
			credential: uuid::Uuid::from_u128(100),
			version: "1".into(),
			sub: TokenSubject::Run {
				run: "run-1".into(),
				call: uuid::Uuid::new_v4(),
			},
			ops: vec![Operation::Chat, Operation::Discovery, Operation::Embeddings],
			model: "author/model".into(),
			output_limit: None,
			max_output_tokens: Some(10),
			cache_breakpoints: false,
			extended_cache_ttl: false,
			hosts: vec![],
		}
	}
	async fn request(&self, claims: &Claims, method: &str, uri: &str, body: Value) -> Response {
		let body = if body.is_null() {
			Body::empty()
		} else {
			Body::from(body.to_string())
		};
		self.request_body(claims, method, uri, body).await
	}
	async fn request_body(&self, claims: &Claims, method: &str, uri: &str, body: Body) -> Response {
		let token = mint(claims, &self.signer).await.unwrap();
		self.broker
			.clone()
			.router()
			.oneshot(
				Request::builder()
					.method(method)
					.uri(uri)
					.header(
						header::AUTHORIZATION,
						format!("Bearer {}", token.expose_secret()),
					)
					.header(header::HOST, "attacker.invalid")
					.body(body)
					.unwrap(),
			)
			.await
			.unwrap()
	}
}
fn chat() -> Value {
	json!({"model":"author/model","max_tokens":10,"provider":{"zdr":true,"require_parameters":true}})
}
async fn json_body(response: Response) -> Value {
	serde_json::from_slice(
		&to_bytes(response.into_body(), 8 * 1024 * 1024)
			.await
			.unwrap(),
	)
	.unwrap()
}

#[tokio::test]
async fn discovery_accepts_validated_model_paths_and_rejects_other_signed_models() {
	let f = Fixture::new().await;
	for model in ["single-model", "author/model", "organization/family/model"] {
		aidash_domain::provider_credentials::validate_model_id(model).unwrap();
		let mut claims = f.claims();
		claims.model = model.into();
		let uri = format!("/api/v1/models/{model}/endpoints");
		let response = f.request(&claims, "GET", &uri, Value::Null).await;
		assert_eq!(response.status(), 200, "validated model {model}");
		json_body(response).await;
		assert_eq!(f.provider.paths.lock().unwrap().last(), Some(&uri));

		let calls = f.provider.calls.load(Ordering::SeqCst);
		let reads = f.source.reads.load(Ordering::SeqCst);
		let response = f
			.request(
				&claims,
				"GET",
				"/api/v1/models/other/model/endpoints",
				Value::Null,
			)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_model"
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), calls);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), reads);
	}
}

#[tokio::test]
async fn memory_retention_discovery_returns_only_the_signed_model() {
	let f = Fixture::new().await;
	let uri = "/api/v1/models/user";
	let mut claims = f.claims();
	claims.ops = vec![Operation::Discovery];
	claims.max_output_tokens = Some(1);
	let refused = f.request(&claims, "GET", uri, Value::Null).await;
	assert_eq!(refused.status(), 403);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	claims.sub = TokenSubject::Maintenance {
		maintenance: aidash_capability::Maintenance::MemoryRetention,
		tenant: claims.tenant.clone(),
	};
	let admitted = f.request(&claims, "GET", uri, Value::Null).await;
	assert_eq!(admitted.status(), 200);
	assert_eq!(
		json_body(admitted).await,
		json!({"data":[{"id":"author/model","supported_parameters":["structured_outputs"]}]})
	);
	claims.model = "other/absent".into();
	let absent = f.request(&claims, "GET", uri, Value::Null).await;
	assert_eq!(absent.status(), 200);
	assert_eq!(json_body(absent).await, json!({"data":[]}));
}

#[tokio::test]
async fn discovery_without_a_model_fails_closed_before_key_lookup() {
	let f = Fixture::new().await;
	let response = f
		.request(&f.claims(), "GET", "/api/v1/models/endpoints", Value::Null)
		.await;
	assert_eq!(response.status(), 403);
	assert_eq!(
		json_body(response).await["error"]["code"],
		"capability_model"
	);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn chat_rejects_unsigned_tools_and_plugin_overrides_but_preserves_function_tools() {
	let f = Fixture::new().await;
	for (field, value) in [
		("tools", json!([{"type":"openrouter:web_search"}])),
		("tools", json!([{"type":"openrouter:web_fetch"}])),
		(
			"tools",
			json!([{"type":"function"}, {"type":"openrouter:web_search"}]),
		),
		("tools", json!([{"type":"unknown"}])),
		("tools", json!([{}])),
		("tools", json!({"type":"function"})),
		("tools", Value::Null),
		("plugins", json!([{"id":"web"}])),
		("plugins", json!([{"id":"context-compression"}])),
		(
			"plugins",
			json!([{"id":"context-compression","enabled":true}]),
		),
		(
			"plugins",
			json!([{"id":"context-compression","enabled":false,"other":false}]),
		),
		(
			"plugins",
			json!([{"id":"context-compression","enabled":false},{"id":"web"}]),
		),
		(
			"plugins",
			json!([{"id":"context-compression","enabled":false},{"id":"context-compression","enabled":false}]),
		),
		("transforms", json!(["middle-out"])),
		("truncation", json!("auto")),
		("plugins", json!([])),
		("plugins", Value::Null),
	] {
		let mut body = chat();
		body[field] = value;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403, "unauthorized {field}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
	}
	for tools in [
		json!([]),
		json!([{"type":"function","function":{"name":"workspace_read","parameters":{"type":"object","properties":{}}}}]),
	] {
		let mut body = chat();
		body["tools"] = tools;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 200);
		json_body(response).await;
	}
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn chat_requires_provider_parameter_enforcement_before_key_lookup() {
	let f = Fixture::new().await;
	for provider in [
		json!({"zdr":true}),
		json!({"zdr":true,"require_parameters":false}),
		json!({"zdr":true,"require_parameters":null}),
		json!({"zdr":true,"require_parameters":"true"}),
		json!({"zdr":true,"require_parameters":1}),
	] {
		let mut body = chat();
		body["provider"] = provider;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", chat())
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
}

#[tokio::test]
async fn chat_rejects_legacy_x_search_activation_before_key_lookup() {
	let f = Fixture::new().await;
	for value in [
		json!({"allowed_x_handles":["test"]}),
		json!({}),
		Value::Null,
		json!(false),
	] {
		let mut body = chat();
		body["x_search_filter"] = value;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
}

#[tokio::test]
async fn chat_rejects_server_side_presets_before_key_lookup() {
	let f = Fixture::new().await;
	for value in [
		json!("@preset/search"),
		json!("ignored-slug"),
		json!(""),
		Value::Null,
		json!({}),
	] {
		let mut body = chat();
		body["preset"] = value;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
}

#[tokio::test]
async fn chat_rejects_non_text_output_and_media_configuration_before_key_lookup() {
	let f = Fixture::new().await;
	for (field, value) in [
		("modalities", json!(["image"])),
		("modalities", json!(["text", "image"])),
		("modalities", json!(["audio"])),
		("modalities", json!(["text", "audio"])),
		("modalities", json!(["unknown"])),
		("modalities", json!([])),
		("modalities", json!("text")),
		("modalities", Value::Null),
		("image_config", json!({"aspect_ratio":"1:1"})),
		("image_config", Value::Null),
		("audio", json!({"voice":"alloy","format":"wav"})),
		("audio", Value::Null),
	] {
		let mut body = chat();
		body[field] = value;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403, "unauthorized {field}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
	}
	let mut body = chat();
	body["modalities"] = json!(["text"]);
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_allows_only_the_default_service_tier_before_key_lookup() {
	let f = Fixture::new().await;
	for tier in [
		json!("priority"),
		json!("scale"),
		json!("fast"),
		json!("ultrafast"),
		json!("flex"),
		json!("auto"),
		Value::Null,
		json!(5),
	] {
		let mut body = chat();
		body["service_tier"] = tier;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let mut body = chat();
	body["service_tier"] = json!("default");
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
}

#[tokio::test]
async fn inference_rejects_speed_aliases_before_key_lookup() {
	let f = Fixture::new().await;
	for (path, base) in [
		("/api/v1/chat/completions", chat()),
		(
			"/api/v1/embeddings",
			json!({"model":"author/model", "input":"one", "provider":{"zdr":true}}),
		),
	] {
		for speed in [json!("fast"), json!("standard"), Value::Null, json!(true)] {
			let mut body = base.clone();
			body["speed"] = speed;
			let response = f.request(&f.claims(), "POST", path, body).await;
			assert_eq!(response.status(), 403);
			assert_eq!(
				json_body(response).await["error"]["code"],
				"capability_claim_violation"
			);
			assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
			assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
		}
		let mut body = base;
		body["service_tier"] = json!("priority");
		let response = f.request(&f.claims(), "POST", path, body).await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
}

#[tokio::test]
async fn chat_rejects_native_web_search_before_key_lookup() {
	let f = Fixture::new().await;
	for options in [
		json!({}),
		json!({"search_context_size":"high"}),
		Value::Null,
		json!([]),
		json!(true),
	] {
		let mut body = chat();
		body["web_search_options"] = options;
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
}

#[tokio::test]
async fn embeddings_authorize_one_string_input_before_key_lookup() {
	let f = Fixture::new().await;
	for input in [
		json!(["one", "two"]),
		json!(["one"]),
		json!([]),
		json!([1, 2]),
		json!(5),
		Value::Null,
	] {
		let body = json!({"model":"author/model", "provider":{"zdr":true}, "input":input});
		let response = f
			.request(&f.claims(), "POST", "/api/v1/embeddings", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let body = json!({"model":"author/model", "provider":{"zdr":true}});
	let response = f
		.request(&f.claims(), "POST", "/api/v1/embeddings", body)
		.await;
	assert_eq!(response.status(), 403);
	assert_eq!(
		json_body(response).await["error"]["code"],
		"capability_claim_violation"
	);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	let body = json!({"model":"author/model", "provider":{"zdr":true}, "input":"one"});
	let response = f
		.request(&f.claims(), "POST", "/api/v1/embeddings", body)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(
		json_body(response).await["data"].as_array().unwrap().len(),
		1
	);
}

#[tokio::test]
async fn embeddings_admit_only_a_single_inline_image() {
	let f = Fixture::new().await;
	let image =
		json!({"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}});
	for input in [
		json!([{"content":[]}]),
		json!([{"content":[image.clone(), image.clone()]}]),
		json!([{"content":[image.clone()]}, {"content":[image.clone()]}]),
		json!([{"content":[{"type":"image_url","image_url":{"url":"https://example.com/image.png"}}]}]),
		json!([{"content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,!!"}}]}]),
		json!([{"content":[image.clone()], "extra":true}]),
		json!([{"content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo=", "detail":"high"}}]}]),
	] {
		let response = f
			.request(
				&f.claims(),
				"POST",
				"/api/v1/embeddings",
				json!({"model":"author/model","provider":{"zdr":true},"input":input}),
			)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let response = f
		.request(
			&f.claims(),
			"POST",
			"/api/v1/embeddings",
			json!({"model":"author/model","provider":{"zdr":true},"input":[{"content":[image]}]}),
		)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_image_may_carry_one_bounded_description_before_it() {
	// Arrange
	let f = Fixture::new().await;
	let image =
		json!({"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}});
	let text = |words: &str| json!({"type":"text","text":words});
	let refused = [
		json!([{"content":[image.clone(), text("after the image")]}]),
		json!([{"content":[text("one"), text("two")]}]),
		json!([{"content":[text(" "), image.clone()]}]),
		json!([{"content":[text(&"x".repeat(8001)), image.clone()]}]),
		json!([{"content":[{"type":"text","text":"extra","cache_control":{"type":"ephemeral"}}, image.clone()]}]),
		json!([{"content":[text("one"), text("two"), image.clone()]}]),
	];

	// Act and Assert: every other shape is refused before any key lookup.
	for input in refused {
		let response = f
			.request(
				&f.claims(),
				"POST",
				"/api/v1/embeddings",
				json!({"model":"author/model","provider":{"zdr":true},"input":input}),
			)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let response = f
		.request(
			&f.claims(),
			"POST",
			"/api/v1/embeddings",
			json!({"model":"author/model","provider":{"zdr":true},"input":[{"content":[text("A red bicycle"), image]}]}),
		)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn image_embedding_accepts_media_above_the_text_request_limit() {
	use base64::Engine;
	let f = Fixture::new().await;
	let mut bytes = vec![0; REQUEST_LIMIT];
	bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
	let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
	let body = json!({"model":"author/model","provider":{"zdr":true},"input":[{"content":[{"type":"image_url","image_url":{"url":format!("data:image/png;base64,{encoded}")}}]}]});
	let response = f
		.request(&f.claims(), "POST", "/api/v1/embeddings", body)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_rejects_prompt_cache_directives_recursively_before_key_lookup() {
	let f = Fixture::new().await;
	for extra in [
		json!({"cache_control":{"type":"ephemeral"}}),
		json!({"cache_control":null}),
		json!({"messages":[{"role":"user","content":[{"type":"text","text":"test","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}),
		json!({"tools":[{"type":"function","function":{"name":"test","cache_control":{"type":"ephemeral"}}}]}),
		json!({"provider":{"zdr":true,"require_parameters":true,"nested":[{"cache_control":{"type":"ephemeral"}}]}}),
	] {
		let mut body = chat();
		body.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	}
	let mut body = chat();
	body["messages"] =
		json!([{"role":"user","content":"A literal cache_control name is ordinary text"}]);
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
}

#[rstest::rstest]
#[case("openai/gpt-5.6")]
#[case("openai/gpt-6")]
fn chat_policy_accepts_the_previous_image_steps_text_breakpoint(#[case] model: &str) {
	use aidash_domain::{
		context::{Context, ContextEvent},
		media::{MediaReference, ModelFileSelection, ModelMedia},
		projection::native::native_context,
		provider::{ContentPart, ModelContext, ModelRequest, ToolCall},
	};
	let config = serde_json::from_value(json!({
		"provider":"openrouter","model_id":model,"cache_mode":"explicit",
		"endpoint":"https://openrouter.ai/api/v1","context_window":128000,
		"provider_max_output_tokens":1024,"modalities":["text","image"],"cost":{}
	}))
	.unwrap();
	let mut context = Context::default();
	for (epoch, id) in [(1, "image"), (2, "text")] {
		context.push(ContextEvent::Assistant {
			epoch,
			calls: vec![id.into()],
			text: String::new(),
			provider_activity: vec![],
			reasoning: None,
		});
		context.push(ContextEvent::Tool {
			call: ToolCall {
				id: id.into(),
				name: "file_read".into(),
				arguments: json!({}),
			},
			result: json!({"status":"completed"}),
			media: (epoch == 1).then(|| {
				Box::new(MediaReference {
					selection: ModelMedia::File(ModelFileSelection {
						file_id: uuid::Uuid::new_v4(),
						expected_digest: "digest".into(),
						thread_id: None,
						area_id: None,
					}),
					name: "sample.png".into(),
					audio: false,
					unavailable: false,
					format: None,
				})
			}),
		});
	}
	let key = context.history[1].media().next().unwrap().key;
	let request = ModelRequest {
		context: ModelContext::Native(native_context(&context, &Value::Null)),
		cache_breakpoints: true,
		content_parts: vec![
			ContentPart::Text("sample.png".into()),
			ContentPart::from_media("image/png", b"\x89PNG\r\n\x1a\nfixture".to_vec()).unwrap(),
		],
		media_anchors: [(key, 0..2)].into(),
		..Default::default()
	};
	let body = aidash_integrations::inference::chat_request_body(&config, &request);
	assert_eq!(body["prompt_cache_options"]["mode"], "explicit");
	policy::chat_input(&body, true, false).unwrap();
	let messages = body["messages"].as_array().unwrap();
	let last = messages
		.iter()
		.rposition(|m| m["role"] == "assistant")
		.unwrap();
	let parts = &messages[last - 1]["content"];
	assert_eq!(parts[0]["type"], "text");
	assert_eq!(parts[0]["cache_control"], json!({"type":"ephemeral"}));
	assert_eq!(parts[1]["type"], "image_url");
	assert!(parts[1].get("cache_control").is_none());
}

fn marked_text(text: &str) -> Value {
	json!({"type":"text","text":text,"cache_control":{"type":"ephemeral"}})
}
fn chat_with_messages(messages: Value) -> Value {
	let mut body = chat();
	body["messages"] = messages;
	body
}

#[tokio::test]
async fn chat_admits_only_the_opaque_session_id_and_explicit_cache_mode() {
	let f = Fixture::new().await;
	let opaque = format!(
		"{}{}",
		aidash_domain::projection::SESSION_ID_PREFIX,
		"0123456789abcdef".repeat(2)
	);
	let mut body = chat();
	body["session_id"] = json!(opaque);
	body["prompt_cache_options"] = json!({"mode":"explicit"});
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
	for (field, value) in [
		// Reaches observability destinations, so a caller may not choose its value.
		("session_id", json!("run-1234")),
		("session_id", json!(format!("{opaque}0"))),
		(
			"session_id",
			json!(format!(
				"{}{}",
				aidash_domain::projection::SESSION_ID_PREFIX,
				"0123456789ABCDEF".repeat(2)
			)),
		),
		("session_id", json!(1)),
		// A longer lifetime raises the cost of the signed call.
		("prompt_cache_options", json!({"ttl":"12h"})),
		(
			"prompt_cache_options",
			json!({"mode":"explicit","ttl":"12h"}),
		),
		("prompt_cache_options", json!({"mode":"implicit"})),
	] {
		let mut body = chat();
		body[field] = value;
		let reads = f.source.reads.load(Ordering::SeqCst);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403, "{field}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), reads);
	}
}

#[tokio::test]
async fn chat_admits_one_to_four_ephemeral_breakpoints_on_text_parts_only_with_the_claim() {
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	for count in 1..=4 {
		// The system message and later user parts both carry content arrays.
		let mut parts = vec![marked_text("system"); count];
		parts.push(json!({"type":"text","text":"volatile"}));
		let body = chat_with_messages(json!([
			{"role":"system","content":parts[..1]},
			{"role":"user","content":parts[1..]}
		]));
		let response = f
			.request(&granted, "POST", "/api/v1/chat/completions", body.clone())
			.await;
		assert_eq!(response.status(), 200, "{count} breakpoints");
		json_body(response).await;
		// The same body without the claim is a claim violation before Key Material lookup.
		let reads = f.source.reads.load(Ordering::SeqCst);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(
			response.status(),
			403,
			"{count} breakpoints without the claim"
		);
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), reads);
	}
}

#[tokio::test]
async fn chat_rejects_breakpoints_beyond_four_or_outside_message_text_parts() {
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	let png = "data:image/png;base64,iVBORw0KGgo=";
	let cases = [
		(
			"five",
			chat_with_messages(json!([{"role":"user","content":vec![marked_text("x"); 5]}])),
		),
		(
			"five across messages",
			chat_with_messages(json!([
				{"role":"system","content":vec![marked_text("x"); 3]},
				{"role":"user","content":vec![marked_text("x"); 2]}
			])),
		),
		(
			"other type",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"persistent"}}]}]),
			),
		),
		(
			"ttl",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]),
			),
		),
		(
			"null",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"text","text":"x","cache_control":null}]}]),
			),
		),
		(
			"string",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"text","text":"x","cache_control":"ephemeral"}]}]),
			),
		),
		(
			"image part",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"image_url","image_url":{"url":png},"cache_control":{"type":"ephemeral"}}]}]),
			),
		),
		(
			"message level",
			chat_with_messages(
				json!([{"role":"user","content":"x","cache_control":{"type":"ephemeral"}}]),
			),
		),
		(
			"string content",
			chat_with_messages(
				json!([{"role":"system","content":"x","cache_control":{"type":"ephemeral"}}]),
			),
		),
		(
			"nested in a text part",
			chat_with_messages(
				json!([{"role":"user","content":[{"type":"text","text":"x","extra":{"cache_control":{"type":"ephemeral"}}}]}]),
			),
		),
		(
			"alongside a valid breakpoint",
			chat_with_messages(
				json!([{"role":"user","content":[marked_text("x")],"extra":[{"cache_control":{"type":"ephemeral"}}]}]),
			),
		),
		("top level", {
			let mut body =
				chat_with_messages(json!([{"role":"user","content":[marked_text("x")]}]));
			body["cache_control"] = json!({"type":"ephemeral"});
			body
		}),
		("tools", {
			let mut body =
				chat_with_messages(json!([{"role":"user","content":[marked_text("x")]}]));
			body["tools"] = json!([{"type":"function","function":{"name":"test","cache_control":{"type":"ephemeral"}}}]);
			body
		}),
		("provider", {
			let mut body =
				chat_with_messages(json!([{"role":"user","content":[marked_text("x")]}]));
			body["provider"]["nested"] = json!([{"cache_control":{"type":"ephemeral"}}]);
			body
		}),
		("without messages", {
			let mut body = chat();
			body["tools"] = json!([{"type":"function","function":{"name":"test","cache_control":{"type":"ephemeral"}}}]);
			body
		}),
	];
	for (name, body) in cases {
		let response = f
			.request(&granted, "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), 403, "{name}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation",
			"{name}"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0, "{name}");
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0, "{name}");
	}
}

#[tokio::test]
async fn chat_rejects_duplicate_object_members_before_key_lookup() {
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	let provider = r#""provider":{"zdr":true,"require_parameters":true}"#;
	let cases = [
		(
			"first cache_control is unauthorized",
			format!(
				r#"{{"model":"author/model","max_tokens":10,{provider},"messages":[{{"role":"user","content":[{{"type":"text","text":"x","cache_control":{{"type":"persistent"}},"cache_control":{{"type":"ephemeral"}}}}]}}]}}"#
			),
		),
		(
			"escaped duplicate cache_control",
			format!(
				r#"{{"model":"author/model","max_tokens":10,{provider},"messages":[{{"role":"user","content":[{{"type":"text","text":"x","cache\u005fcontrol":{{"type":"ephemeral","ttl":"1h"}},"cache_control":{{"type":"ephemeral"}}}}]}}]}}"#
			),
		),
		(
			"first model is unauthorized",
			format!(
				r#"{{"model":"other/model","model":"author/model","max_tokens":10,{provider}}}"#
			),
		),
	];
	for (name, body) in cases {
		let response = f
			.request_body(
				&granted,
				"POST",
				"/api/v1/chat/completions",
				Body::from(body),
			)
			.await;
		assert_eq!(response.status(), 403, "{name}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation",
			"{name}"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), 0, "{name}");
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0, "{name}");
	}
}

#[tokio::test]
async fn chat_rejects_remote_and_invalid_media_before_key_lookup() {
	use base64::Engine;
	let f = Fixture::new().await;
	let encoded = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
	let image = |url: String| json!({"type":"image_url","image_url":{"url":url}});
	let png = b"\x89PNG\r\n\x1a\n";
	let valid_image = image(format!("data:image/png;base64,{}", encoded(png)));
	for parts in [
		vec![image("https://example.invalid/large.png".into())],
		vec![image("http://example.invalid/large.png".into())],
		vec![image("//example.invalid/large.png".into())],
		vec![image("data:image/png;base64,!!".into())],
		vec![image(format!(
			"data:image/png;base64,{}",
			encoded(b"wrong signature")
		))],
		vec![image(format!(
			"data:image/svg+xml;base64,{}",
			encoded(b"<svg/>")
		))],
		vec![
			json!({"type":"input_audio","input_audio":{"data":"https://example.invalid/audio.wav","format":"wav"}}),
		],
		vec![
			json!({"type":"input_audio","input_audio":{"data":encoded(b"not wav"),"format":"wav"}}),
		],
		vec![json!({"type":"video_url","video_url":{"url":"https://example.invalid/clip"}})],
	] {
		let separate_messages: Vec<_> = parts
			.iter()
			.map(|part| json!({"role":"user","content":[part]}))
			.collect();
		for messages in [
			json!([{"role":"user","content":parts}]),
			json!(separate_messages),
		] {
			let mut body = chat();
			body["messages"] = messages;
			let response = f
				.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
				.await;
			assert_eq!(response.status(), 403);
			assert_eq!(
				json_body(response).await["error"]["code"],
				"capability_claim_violation"
			);
			assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
			assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
		}
	}
	let mut body = chat();
	body["messages"] = json!([{"role":"user","content":[valid_image,{"type":"input_audio","input_audio":{"data":encoded(b"RIFF\x00\x00\x00\x00WAVE"),"format":"wav"}}]}]);
	let response = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
}

#[tokio::test]
async fn script_tool_maintenance_rejects_other_operations_before_provider() {
	let f = Fixture::new().await;
	let mut claims = f.claims();
	claims.sub = serde_json::from_value(json!({
		"maintenance": "script_tool",
		"tenant": "tenant-a",
	}))
	.unwrap();
	claims.ops = vec![Operation::Embeddings];
	let rejected = f
		.request(
			&claims,
			"POST",
			"/api/v1/embeddings",
			json!({"model":"author/model","input":"test","provider":{"zdr":true}}),
		)
		.await;
	assert!(matches!(rejected.status().as_u16(), 401 | 403));
	assert_eq!(
		json_body(rejected).await["error"]["code"],
		"capability_operation"
	);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);

	claims.ops = vec![Operation::Chat];
	claims.provider_tools.push(aidash_capability::ProviderTool {
		tool_type: "openrouter:web_search".into(),
		parameters_digest: format!("sha256:{}", "0".repeat(64)),
		max_tool_calls: 1,
	});
	let rejected = f
		.request(&claims, "POST", "/api/v1/chat/completions", chat())
		.await;
	assert!(matches!(rejected.status().as_u16(), 401 | 403));
	assert_eq!(
		json_body(rejected).await["error"]["code"],
		"capability_claim_violation"
	);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	claims.provider_tools.clear();
	let mut foreign_model = chat();
	foreign_model["model"] = json!("other/model");
	let rejected = f
		.request(&claims, "POST", "/api/v1/chat/completions", foreign_model)
		.await;
	assert!(matches!(rejected.status().as_u16(), 401 | 403));
	assert_eq!(
		json_body(rejected).await["error"]["code"],
		"capability_model"
	);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);

	claims.ops = vec![Operation::Discovery];
	claims.max_output_tokens = Some(1);
	let rejected = f
		.request(&claims, "GET", "/api/v1/models/user", Value::Null)
		.await;
	assert!(matches!(rejected.status().as_u16(), 401 | 403));
	assert_eq!(
		json_body(rejected).await["error"]["code"],
		"capability_operation"
	);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn maintenance_purposes_authorize_only_the_explicit_operation() {
	let f = Fixture::new().await;
	for purpose in [
		aidash_capability::Maintenance::ReferenceIndexing,
		aidash_capability::Maintenance::MemoryIndexing,
		aidash_capability::Maintenance::MemoryRetention,
		aidash_capability::Maintenance::MemoryReflection,
		aidash_capability::Maintenance::MemoryRetrieval,
	] {
		for (operation, path, body, other_path, other_body) in [
			(
				Operation::Chat,
				"/api/v1/chat/completions",
				chat(),
				"/api/v1/embeddings",
				json!({"model":"author/model", "input":"test", "provider":{"zdr":true}}),
			),
			(
				Operation::Embeddings,
				"/api/v1/embeddings",
				json!({"model":"author/model", "input":"test", "provider":{"zdr":true}}),
				"/api/v1/chat/completions",
				chat(),
			),
		] {
			if purpose == aidash_capability::Maintenance::ReferenceIndexing
				&& operation == Operation::Chat
			{
				continue;
			}
			let mut c = f.claims();
			c.sub = TokenSubject::Maintenance {
				maintenance: purpose,
				tenant: c.tenant.clone(),
			};
			c.ops = vec![operation];
			let response = f.request(&c, "POST", path, body).await;
			assert_eq!(response.status(), 200);
			json_body(response).await;
			let response = f.request(&c, "POST", other_path, other_body).await;
			assert_eq!(response.status(), 403);
			assert_eq!(
				json_body(response).await["error"]["code"],
				"capability_operation"
			);
		}
	}
}

#[tokio::test]
async fn deterministic_capability_and_body_rejections_never_call_provider() {
	let f = Fixture::new().await;
	for (change, reason) in [
		(0, "audience"),
		(1, "expired"),
		(2, "tenant"),
		(3, "credential"),
		(4, "credential"),
		(5, "operation"),
		(6, "tenant"),
	] {
		let mut c = f.claims();
		match change {
			0 => c.aud = "other".into(),
			1 => {
				c.iat -= 61;
				c.exp -= 61;
			}
			2 => {
				c.sub = TokenSubject::Maintenance {
					maintenance: aidash_capability::Maintenance::MemoryIndexing,
					tenant: "other".into(),
				}
			}
			3 => c.credential = uuid::Uuid::nil(),
			4 => c.version = "latest".into(),
			5 => c.ops = vec![Operation::Embeddings],
			6 => c.provider = "https://attacker.invalid".into(),
			_ => unreachable!(),
		}
		let r = f
			.request(&c, "POST", "/api/v1/chat/completions", chat())
			.await;
		assert!(matches!(r.status().as_u16(), 401 | 403));
		assert_eq!(
			json_body(r).await["error"]["code"],
			format!("capability_{reason}")
		);
	}
	for (field, value, reason) in [
		("model", json!("other/model"), "model"),
		("models", json!(["author/model", "other/model"]), "model"),
		("models", json!(["author/model"]), "model"),
		("models", json!([]), "model"),
		("models", Value::Null, "model"),
		("max_tokens", json!(11), "claim_violation"),
		("max_tokens", Value::Null, "claim_violation"),
		("max_completion_tokens", json!(11), "claim_violation"),
		("max_completion_tokens", json!(10), "claim_violation"),
		("max_completion_tokens", Value::Null, "claim_violation"),
		("provider", json!({"zdr":false}), "claim_violation"),
	] {
		let mut body = chat();
		body[field] = value;
		let r = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(r.status(), 403);
		assert_eq!(
			json_body(r).await["error"]["code"],
			format!("capability_{reason}")
		);
	}
	for (signer, reason) in [
		(
			InMemorySigner::new("unknown".into(), [7; 32]),
			"unknown_kid",
		),
		(
			InMemorySigner::new("kms/1".into(), [8; 32]),
			"invalid_signature",
		),
	] {
		let mut c = f.claims();
		c.kid = signer.kid().into();
		let token = mint(&c, &signer).await.unwrap();
		let r = f
			.broker
			.clone()
			.router()
			.oneshot(
				Request::builder()
					.method("POST")
					.uri("/api/v1/chat/completions")
					.header(
						header::AUTHORIZATION,
						format!("Bearer {}", token.expose_secret()),
					)
					.body(Body::from(chat().to_string()))
					.unwrap(),
			)
			.await
			.unwrap();
		assert_eq!(r.status(), 401);
		assert_eq!(
			json_body(r).await["error"]["code"],
			format!("capability_{reason}")
		);
	}
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cannot_redirect_or_override_catalog_through_uri_or_headers() {
	let f = Fixture::new().await;
	for uri in [
		"/api/v1/../chat/completions",
		"/api/v1/%2e%2e/chat/completions",
		"/api/v1//chat/completions",
		"/api/v1/chat/completions?url=https://attacker.invalid",
		"https://attacker.invalid/api/v1/chat/completions",
		"/api/v1/models/other/model/endpoints",
	] {
		let r = f.request(&f.claims(), "POST", uri, chat()).await;
		assert_eq!(r.status(), 403, "{uri}");
	}
	let r = f
		.request(
			&f.claims(),
			"GET",
			"/api/v1/models/other/model/endpoints",
			Value::Null,
		)
		.await;
	assert_eq!(json_body(r).await["error"]["code"], "capability_model");
	let mut body = chat();
	body["test"] = json!("redirect");
	let r = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(r.status(), 302);
	assert!(r.headers().get(header::LOCATION).is_none());
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_discovery_and_embeddings_relay_and_cache_only_the_pinned_version() {
	let f = Fixture::new().await;
	let mut c = f.claims();
	for (method, path, body) in [
		("POST", "chat/completions", chat()),
		("GET", "models/author/model/endpoints", Value::Null),
		("GET", "endpoints/zdr", Value::Null),
		(
			"POST",
			"embeddings",
			json!({"model":"author/model","provider":{"zdr":true},"input":"text"}),
		),
	] {
		let r = f
			.request(&c, method, &format!("/api/v1/{path}"), body)
			.await;
		assert_eq!(r.status(), 200);
		json_body(r).await;
	}
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 4);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 1);
	c.version = "2".into();
	let r = f
		.request(&c, "POST", "/api/v1/chat/completions", chat())
		.await;
	json_body(r).await;
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 2);
	assert!(
		f.source
			.secrets
			.lock()
			.unwrap()
			.iter()
			.all(|s| s == &format!("projects/1234/secrets/aidash-develop-cred-{}", c.credential))
	);
	assert!(
		f.provider
			.bearer
			.lock()
			.unwrap()
			.iter()
			.all(|b| b == &format!("Bearer {CANARY}"))
	);
	let logs = f.logs.0.lock().unwrap();
	assert_eq!(logs.len(), 5);
	assert!(
		logs.iter()
			.all(|l| !l.contains(CANARY) && !l.contains("untrusted"))
	);
}

#[tokio::test]
async fn stream_progress_arrives_before_completion_and_usage_is_audited() {
	let f = Fixture::new().await;
	let c = f.claims();
	let mut body = chat();
	body["stream"] = json!(true);
	let response = f
		.request(&c, "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(response.status(), 200);
	let mut stream = response.into_body().into_data_stream();
	let chunk = tokio::time::timeout(Duration::from_secs(1), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(std::str::from_utf8(&chunk).unwrap().contains("early"));
	assert!(!f.provider.completed.load(Ordering::SeqCst));
	assert!(f.logs.0.lock().unwrap().is_empty());
	f.provider.finish.notify_one();
	while let Some(chunk) = stream.next().await {
		chunk.unwrap();
	}
	let logs = f.logs.0.lock().unwrap();
	assert_eq!(logs.len(), 1);
	let entry: Value = serde_json::from_str(&logs[0]).unwrap();
	assert_eq!(entry["jti"], c.jti.to_string());
	assert_eq!(entry["usage"]["total_tokens"], 6);
}

#[tokio::test]
async fn sanitized_errors_and_audits_omit_canary_and_disconnects_are_audited() {
	let f = Fixture::new().await;
	for mode in ["error", "audio"] {
		let mut body = chat();
		body["test"] = json!(mode);
		let r = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(r.status(), 400);
		let body = json_body(r).await.to_string();
		assert!(!body.contains(CANARY));
	}
	let mut body = chat();
	body["stream"] = json!(true);
	let r = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	let mut stream = r.into_body().into_data_stream();
	stream.next().await.unwrap().unwrap();
	drop(stream);
	// The task that reads the provider's body ends with its client.
	tokio::time::timeout(Duration::from_secs(5), f.provider.closed.notified())
		.await
		.unwrap();
	let logs = f.logs.0.lock().unwrap();
	assert_eq!(logs.len(), 3);
	assert!(
		logs.iter()
			.all(|l| !l.contains(CANARY) && !l.contains("Bearer") && !l.contains("choices"))
	);
	assert_eq!(
		serde_json::from_str::<Value>(&logs[2]).unwrap()["status"],
		499
	);
}

/// ADR 0245: a provider failure on an open stream reaches the Worker only as
/// machine codes and a typed class. Earlier output and usage survive.
#[tokio::test]
async fn streamed_failures_are_classified_without_exposing_provider_errors() {
	let f = Fixture::new().await;
	for (mode, code, kind) in [
		("stream_context", json!(400), "context_length_exceeded"),
		("stream_choice", json!(502), "provider_unavailable"),
		(
			"responses_context",
			json!("invalid_prompt"),
			"context_length_exceeded",
		),
	] {
		let mut request = chat();
		request["stream"] = json!(true);
		request["test"] = json!(mode);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", request)
			.await;
		assert_eq!(response.status(), 200, "{mode}");
		let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
		let text = String::from_utf8(bytes.to_vec()).unwrap();
		assert!(!text.contains(CANARY), "{mode}: {text}");
		assert!(text.contains("early"), "{mode}: {text}");
		let events: Vec<Value> = text
			.lines()
			.filter_map(|line| line.trim_end_matches('\r').strip_prefix("data: "))
			.filter_map(|data| serde_json::from_str(data).ok())
			.collect();
		let error = match mode {
			"stream_context" => {
				let failure = &events[1];
				assert_eq!(failure["usage"]["total_tokens"], 6);
				failure["error"].clone()
			}
			"stream_choice" => {
				let choice = &events[1]["choices"][0];
				assert_eq!(choice["delta"]["content"], "partial");
				assert_eq!(choice["finish_reason"], "error");
				choice["error"].clone()
			}
			_ => {
				let failed = &events[1]["response"];
				assert_eq!(events[1]["type"], "response.failed");
				assert_eq!(failed["status"], "failed");
				assert_eq!(failed["error_type"], kind);
				assert_eq!(failed["usage"]["input_tokens"], 7);
				// Every line ending is relayed as one line feed.
				assert!(text.contains("event: response.failed\n"), "{text}");
				failed["error"].clone()
			}
		};
		assert_eq!(
			error,
			json!({"code": code, "message": "upstream rejected the request", "metadata": {"error_type": kind}}),
			"{mode}"
		);
	}
	let logs = f.logs.0.lock().unwrap();
	assert!(logs.iter().all(|line| !line.contains(CANARY)));
	let first: Value = serde_json::from_str(&logs[0]).unwrap();
	assert_eq!(first["usage"]["total_tokens"], 6);
}

/// ADR 0245 § 3: the Broker inspects whole SSE events, so a failure split
/// across `data:` lines is still rewritten, and an event it cannot inspect
/// (malformed or over the budget) ends the stream with a failure that is never
/// read as a proven input-size refusal. Ordinary output and usage survive.
#[tokio::test]
async fn uninspectable_stream_events_fail_closed() {
	let f = Fixture::new().await;
	for mode in [
		"stream_multiline",
		"stream_malformed",
		"stream_oversized",
		"stream_ordinary",
	] {
		let mut request = chat();
		request["stream"] = json!(true);
		request["test"] = json!(mode);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", request)
			.await;
		assert_eq!(response.status(), 200, "{mode}");
		// An uninspectable event ends the stream with an error after the safe
		// failure, so collect the frames that arrived before it.
		let mut body = response.into_body().into_data_stream();
		let mut bytes = Vec::new();
		let mut ended_with_error = false;
		while let Some(frame) = body.next().await {
			match frame {
				Ok(frame) => bytes.extend_from_slice(&frame),
				Err(_) => {
					ended_with_error = true;
					break;
				}
			}
		}
		assert_eq!(
			ended_with_error,
			matches!(mode, "stream_malformed" | "stream_oversized"),
			"{mode}"
		);
		let text = String::from_utf8(bytes).unwrap();
		assert!(!text.contains(CANARY), "{mode}: {text}");
		assert!(
			text.starts_with("data: {\"choices\":[{\"delta\":{\"content\":\"early\"}}]}\n\n"),
			"{mode}"
		);
		let events: Vec<Value> = text
			.lines()
			.filter_map(|line| line.strip_prefix("data: "))
			.filter_map(|data| serde_json::from_str(data).ok())
			.collect();
		match mode {
			"stream_multiline" => {
				let failed = &events[1]["response"];
				assert_eq!(events[1]["type"], "response.failed");
				assert_eq!(failed["error_type"], "context_length_exceeded");
				assert_eq!(failed["error"]["message"], "upstream rejected the request");
				assert!(
					text.contains("\n:\nevent: response.failed\ndata: "),
					"{text}"
				);
				assert!(!text.contains("id:"), "{text}");
			}
			"stream_malformed" | "stream_oversized" => {
				assert_eq!(events.len(), 2, "{mode}: {text}");
				let error = &events[1]["error"];
				assert_eq!(
					events[1],
					json!({"type": "error", "error": {"code": 502, "message": "upstream rejected the request"}}),
					"{mode}"
				);
				// The Worker's classifier never reads it as an input-size refusal.
				assert_eq!(
					aidash_integrations::inference::input_rejection_code(
						502,
						Some(&json!({"error": error}))
					),
					None,
					"{mode}"
				);
			}
			_ => {
				assert_eq!(events[1]["choices"][0]["delta"]["content"], "more");
				assert_eq!(events[2]["usage"]["total_tokens"], 6);
				assert!(text.contains(":\n\n"), "{text}");
				assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
			}
		}
	}
	let logs = f.logs.0.lock().unwrap();
	assert!(logs.iter().all(|line| !line.contains(CANARY)));
}

#[tokio::test]
async fn known_size_rejections_are_classified_without_exposing_provider_errors() {
	let f = Fixture::new().await;
	for (mode, status, class) in [
		("context", 400, "provider_context_overflow"),
		("payload", 413, "provider_payload_too_large"),
		("bare", 413, "provider_payload_too_large"),
		("uncertain", 502, "uncertain_failure"),
	] {
		let mut request = chat();
		request["test"] = json!(mode);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/chat/completions", request)
			.await;
		assert_eq!(response.status(), status);
		let body = json_body(response).await;
		assert!(!body.to_string().contains(CANARY));
		assert_eq!(body["error"]["class"], class);
		if class != "uncertain_failure" {
			assert_eq!(body["error"]["code"], class);
		}
	}
	assert!(!f.logs.0.lock().unwrap().join("").contains(CANARY));
}

#[tokio::test]
async fn unavailable_version_and_body_limits_fail_closed() {
	let f = Fixture::new().await;
	f.source.unavailable.store(true, Ordering::SeqCst);
	let r = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", chat())
		.await;
	assert_eq!(r.status(), 403);
	let denial = json_body(r).await;
	assert_eq!(denial["error"]["code"], "capability_credential");
	assert_eq!(denial["error"]["class"], "capability_violation");
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	f.source.unavailable.store(false, Ordering::SeqCst);
	let mut body = chat();
	body["input"] = json!("x".repeat(CHAT_REQUEST_LIMIT));
	let r = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert_eq!(r.status(), 413);
	assert_eq!(
		json_body(r).await["error"]["code"],
		"broker_request_body_too_large"
	);
	let broken = Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
		std::io::Error::other(CANARY),
	)]));
	let r = f
		.request_body(&f.claims(), "POST", "/api/v1/chat/completions", broken)
		.await;
	assert_eq!(r.status(), 502);
	let body = json_body(r).await;
	assert_eq!(body["error"]["class"], "uncertain_failure");
	assert!(!body.to_string().contains(CANARY));
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	let mut body = chat();
	body["input"] = json!("x".repeat(REQUEST_LIMIT));
	let r = f
		.request(&f.claims(), "POST", "/api/v1/embeddings", body)
		.await;
	assert_eq!(r.status(), 403);
	assert_eq!(
		json_body(r).await["error"]["code"],
		"capability_claim_violation"
	);
	let mut body = chat();
	body["test"] = json!("huge");
	let r = f
		.request(&f.claims(), "POST", "/api/v1/chat/completions", body)
		.await;
	assert!(to_bytes(r.into_body(), 2 * 1024 * 1024).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn cache_expiry_and_token_bucket_refill_are_bounded() {
	let signer = InMemorySigner::new("kms/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let source = Arc::new(Source::default());
	let mut cfg = config();
	cfg.burst = 3;
	cfg.requests_per_second = 1.0;
	let broker = Broker::new(cfg, keys, source.clone(), Arc::new(Logs::default())).unwrap();
	let c = Claims {
		provider_tools: vec![],
		data_protection: aidash_capability::DataProtectionRequirement::SafetyRetention,
		iss: "worker".into(),
		aud: "environment".into(),
		iat: 1,
		exp: 61,
		jti: uuid::Uuid::new_v4(),
		kid: signer.kid().into(),
		tenant: "tenant-a".into(),
		provider: "openrouter".into(),
		credential: uuid::Uuid::from_u128(100),
		version: "1".into(),
		sub: TokenSubject::Run {
			run: "run".into(),
			call: uuid::Uuid::new_v4(),
		},
		ops: vec![Operation::Chat],
		model: "author/model".into(),
		output_limit: None,
		max_output_tokens: Some(10),
		cache_breakpoints: false,
		extended_cache_ttl: false,
		hosts: vec![],
	};
	broker.key(&c).await.unwrap();
	source.unavailable.store(true, Ordering::SeqCst);
	assert!(broker.key(&c).await.is_ok());
	assert_eq!(source.reads.load(Ordering::SeqCst), 1);
	assert!(broker.rate_limit(c.credential));
	assert!(broker.rate_limit(c.credential));
	assert!(broker.rate_limit(c.credential));
	assert!(!broker.rate_limit(c.credential));
	tokio::time::advance(Duration::from_secs(1)).await;
	assert!(broker.rate_limit(c.credential));
	tokio::time::advance(Duration::from_secs(59)).await;
	assert!(broker.key(&c).await.is_err());
	assert_eq!(source.reads.load(Ordering::SeqCst), 2);
}

#[test]
fn configuration_rejects_bursts_that_cannot_admit_one_media_flow() {
	for burst in 0..3 {
		let mut cfg = config();
		cfg.burst = burst;
		assert!(
			Broker::new(
				cfg,
				PublicKeys::default(),
				Arc::new(Source::default()),
				Arc::new(Logs::default()),
			)
			.is_err()
		);
	}
}

fn decision_claims(f: &Fixture) -> Claims {
	let mut claims = f.claims();
	claims.ops = vec![Operation::Decision];
	claims.model = "typesafe/jev-1.13".into();
	claims.max_output_tokens = Some(0);
	claims
}
fn decision() -> Value {
	json!({"model":"typesafe/jev-1.13","state":{"events":[]},"questions":{"keep":{"type":"noul","instructions":"Keep it?"}},"provider":{"zdr":true}})
}

#[tokio::test]
async fn the_decisions_api_relays_only_to_the_hosts_a_route_names() {
	let f = Fixture::new().await;
	let mut claims = decision_claims(&f);
	claims.model = "cloudflare/clef".into();
	claims.hosts = vec!["cloudflare".into(), "deepinfra".into()];
	let routed = |provider: Value| {
		let mut body = decision();
		body["model"] = "cloudflare/clef".into();
		body["provider"] = provider;
		body
	};
	let response = f
		.request(
			&claims,
			"POST",
			"/api/alpha/decisions",
			routed(json!({"zdr":true,"only":["cloudflare","deepinfra"],"allow_fallbacks":true})),
		)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(json_body(response).await["answers"]["keep"]["noul"], 0.8);
	assert_eq!(
		f.provider.paths.lock().unwrap().last().map(String::as_str),
		Some("/api/alpha/decisions")
	);
	let sent = f.provider.paths.lock().unwrap().len();
	for provider in [
		json!({"zdr":true}),
		json!({"zdr":false,"only":["cloudflare"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":[],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["Cloudflare"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["cloudflare","cloudflare"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["cloudflare"],"allow_fallbacks":true,"sort":"price"}),
		json!({"zdr":true,"only":["cloudflare"]}),
		// Only the signed hosts, in the Route's order, may serve the decision.
		json!({"zdr":true,"only":["cloudflare"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["deepinfra","cloudflare"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["cloudflare","deepinfra","novita"],"allow_fallbacks":true}),
		json!({"zdr":true,"only":["novita","parasail"],"allow_fallbacks":true}),
	] {
		let response = f
			.request(
				&claims,
				"POST",
				"/api/alpha/decisions",
				routed(provider.clone()),
			)
			.await;
		assert_eq!(response.status(), 403, "{provider}");
	}
	// System One keeps its zero-retention-only routing.
	let mut hosted = decision();
	hosted["provider"] = json!({"zdr":true,"only":["typesafe"],"allow_fallbacks":true});
	let response = f
		.request(&decision_claims(&f), "POST", "/api/v1/systemone", hosted)
		.await;
	assert_eq!(response.status(), 403);
	// A token signed for a Route's hosts cannot reach System One either.
	let response = f
		.request(&claims, "POST", "/api/v1/systemone", decision())
		.await;
	assert_eq!(response.status(), 403);
	// Without signed hosts, no Decisions API body is relayed.
	let response = f
		.request(
			&decision_claims(&f),
			"POST",
			"/api/alpha/decisions",
			routed(json!({"zdr":true,"only":["cloudflare","deepinfra"],"allow_fallbacks":true})),
		)
		.await;
	assert_eq!(response.status(), 403);
	// Neither a refused body nor another alpha path reaches the provider.
	let response = f
		.request(
			&claims,
			"POST",
			"/api/alpha/other",
			routed(json!({"zdr":true})),
		)
		.await;
	assert_ne!(response.status(), 200);
	assert_eq!(f.provider.paths.lock().unwrap().len(), sent);
}

#[tokio::test]
async fn system_one_relays_a_zero_retention_decision_and_audits_only_numeric_usage() {
	let f = Fixture::new().await;
	let response = f
		.request(
			&decision_claims(&f),
			"POST",
			"/api/v1/systemone",
			decision(),
		)
		.await;
	assert_eq!(response.status(), 200);
	let body = json_body(response).await;
	assert_eq!(body["answers"]["keep"]["noul"], 0.9);
	assert_eq!(
		f.provider.paths.lock().unwrap().last().map(String::as_str),
		Some("/api/v1/systemone")
	);
	let logs = f.logs.0.lock().unwrap();
	let audit: Value = serde_json::from_str(logs.last().unwrap()).unwrap();
	assert_eq!(audit["operation"], "decision");
	assert_eq!(
		audit["usage"],
		json!({"input_tokens":12,"output_tokens":3,"cost":0.000002})
	);
	assert!(!logs.last().unwrap().contains(CANARY));
}

#[tokio::test]
async fn system_one_admits_decisions_and_answers_beyond_the_non_chat_bound_up_to_the_chat_bound() {
	let f = Fixture::new().await;
	// The Decision Gate sends whatever the provider's capacity admits.
	let mut body = decision();
	body["state"] = json!({"history":"x".repeat(REQUEST_LIMIT)});
	let response = f
		.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
	// The answer map of a provider-sized decision is relayed whole, beyond 1 MiB.
	let mut body = decision();
	body["state"] = json!({"large_answer":true});
	let response = f
		.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
		.await;
	assert_eq!(response.status(), 200);
	let answered = json_body(response).await;
	assert_eq!(answered["answers"]["keep"]["noul"], 0.9);
	assert_eq!(answered["padding"].as_str().unwrap().len(), REQUEST_LIMIT);
	let logs = f.logs.0.lock().unwrap().clone();
	let audit: Value = serde_json::from_str(logs.last().unwrap()).unwrap();
	assert_eq!(
		(audit["operation"].clone(), audit["usage"]["cost"].clone()),
		(json!("decision"), json!(0.000002))
	);
	let mut body = decision();
	body["state"] = json!({"history":"x".repeat(CHAT_REQUEST_LIMIT)});
	let response = f
		.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
		.await;
	assert_eq!(response.status(), 403);
	assert_eq!(
		json_body(response).await["error"]["code"],
		"capability_claim_violation"
	);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn system_one_requires_a_decision_token_and_an_exact_body() {
	let f = Fixture::new().await;
	// An inference token never reaches System One, and a decision token never reaches chat.
	let response = f
		.request(&f.claims(), "POST", "/api/v1/systemone", decision())
		.await;
	assert_eq!(response.status(), 403);
	assert_eq!(
		json_body(response).await["error"]["code"],
		"capability_operation"
	);
	let mut chat_body = chat();
	chat_body["model"] = json!("typesafe/jev-1.13");
	let response = f
		.request(
			&decision_claims(&f),
			"POST",
			"/api/v1/chat/completions",
			chat_body,
		)
		.await;
	assert_eq!(response.status(), 403);
	assert_eq!(
		json_body(response).await["error"]["code"],
		"capability_operation"
	);
	for (field, value) in [
		// Zero data retention is mandatory and no other routing preference is signed.
		("provider", Value::Null),
		("provider", json!({"zdr":false})),
		("provider", json!({"zdr":true,"allow_fallbacks":true})),
		("provider", json!({"zdr":true,"only":["typesafe"]})),
		// Observability fields reach OpenRouter's broadcast destinations.
		("trace", json!({"trace_id":"t"})),
		("user", json!("someone")),
		("session_id", json!("session")),
		("questions", json!({})),
		("questions", json!([])),
	] {
		let mut body = decision();
		if value.is_null() {
			body.as_object_mut().unwrap().remove(field);
		} else {
			body[field] = value;
		}
		let response = f
			.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
			.await;
		assert_eq!(response.status(), 403, "{field}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation",
			"{field}"
		);
	}
	let mut body = decision();
	body.as_object_mut().unwrap().remove("state");
	let response = f
		.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
		.await;
	assert_eq!(response.status(), 403);
	// A capability authorizes one exact model; OpenRouter fallbacks and aliases are refused.
	for (field, value) in [
		("model", json!("~typesafe/jev-latest")),
		("models", json!(["typesafe/jev-1.13"])),
	] {
		let mut body = decision();
		body[field] = value;
		let response = f
			.request(&decision_claims(&f), "POST", "/api/v1/systemone", body)
			.await;
		assert_eq!(response.status(), 403, "{field}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_model"
		);
	}
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 0);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn signed_data_protection_requirement_controls_all_model_bodies() {
	use aidash_capability::DataProtectionRequirement as Requirement;
	let f = Fixture::new().await;
	let mut legacy = serde_json::to_value(f.claims()).unwrap();
	legacy.as_object_mut().unwrap().remove("data_protection");
	let legacy: Claims = serde_json::from_value(legacy).unwrap();
	assert_eq!(legacy.data_protection, Requirement::Zdr);
	for (path, is_responses) in [
		("/api/v1/chat/completions", false),
		("/api/v1/responses", true),
	] {
		for (requirement, provider, status) in [
			// Safety Retention and strict ZDR both send `zdr: true`; strict
			// ZDR is also pinned, which the next test covers.
			(
				Requirement::SafetyRetention,
				json!({"require_parameters":true,"zdr":true}),
				200,
			),
			(
				Requirement::SafetyRetention,
				json!({"require_parameters":true,"data_collection":"deny"}),
				403,
			),
			(
				Requirement::Zdr,
				json!({"require_parameters":true,"zdr":false}),
				403,
			),
			(
				Requirement::NoTraining,
				json!({"require_parameters":true,"zdr":true}),
				200,
			),
			(Requirement::Zdr, json!({"require_parameters":true}), 403),
			(
				Requirement::Zdr,
				json!({"require_parameters":true,"data_collection":"deny"}),
				403,
			),
			(
				Requirement::NoTraining,
				json!({"require_parameters":true,"data_collection":"deny"}),
				200,
			),
			(
				Requirement::NoTraining,
				json!({"require_parameters":true,"data_collection":"allow"}),
				403,
			),
			(Requirement::None, json!({"require_parameters":true}), 200),
		] {
			let mut claims = f.claims();
			claims.data_protection = requirement;
			let mut body = if is_responses { responses() } else { chat() };
			body["provider"] = provider;
			let response = f.request(&claims, "POST", path, body).await;
			assert_eq!(response.status(), status);
			json_body(response).await;
		}
	}
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 1);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn strict_zdr_bodies_must_pin_routes_the_current_catalog_admits() {
	use aidash_capability::DataProtectionRequirement as Requirement;
	let f = Fixture::new().await;
	let mut claims = f.claims();
	claims.data_protection = Requirement::Zdr;
	for (only, status) in [
		(Some(json!(["vendor/route"])), 200),
		// `host` is strict but would admit `host/eu`, which is Safety Retention.
		(Some(json!(["vendor/route", "host"])), 403),
		// No pin lets `zdr: true` reach Safety Retention endpoints.
		(None, 403),
		(Some(json!([])), 403),
		(Some(json!(["other/kept"])), 403),
		(Some(json!(["host/eu"])), 403),
		(Some(json!(["unlisted"])), 403),
	] {
		let mut body = chat();
		if let Some(only) = only {
			body["provider"]["only"] = only;
		}
		let response = f
			.request(&claims, "POST", "/api/v1/chat/completions", body)
			.await;
		assert_eq!(response.status(), status);
		json_body(response).await;
	}
	let paths = f.provider.paths.lock().unwrap().clone();
	assert_eq!(
		paths
			.iter()
			.filter(|path| *path == "/api/v1/endpoints/zdr")
			.count(),
		1,
		"one catalog read serves the Tenant for 30 s"
	);
	assert_eq!(
		paths
			.iter()
			.filter(|path| *path == "/api/v1/chat/completions")
			.count(),
		1
	);
}

fn responses() -> Value {
	json!({
		"model":"author/model",
		"max_output_tokens":10,
		"provider":{"zdr":true,"require_parameters":true},
		"input":[{"role":"user","content":[{"type":"input_text","text":"hello"}]}],
		"tools":[{"type":"function","name":"search","description":"Search","parameters":{"type":"object"}}]
	})
}

#[tokio::test]
async fn responses_uses_chat_authority_and_reaches_the_provider_path() {
	let f = Fixture::new().await;
	let response = f
		.request(&f.claims(), "POST", "/api/v1/responses", responses())
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
	assert_eq!(
		f.provider.paths.lock().unwrap().last(),
		Some(&"/api/v1/responses".to_owned())
	);
	assert_eq!(
		f.provider.bearer.lock().unwrap().last(),
		Some(&format!("Bearer {CANARY}"))
	);
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn responses_rejects_unbounded_or_provider_side_authority_before_key_lookup() {
	let f = Fixture::new().await;
	let png = "data:image/png;base64,iVBORw0KGgo=";
	let mut missing_bound = responses();
	missing_bound
		.as_object_mut()
		.unwrap()
		.remove("max_output_tokens");
	let mut over_bound = responses();
	over_bound["max_output_tokens"] = json!(11);
	let mut media = responses();
	media["input"] = json!([{"role":"user","content":[
		{"type":"input_text","text":"look"},
		{"type":"input_image","image_url":png}
	]}]);
	let cases = vec![
		("web search option", {
			let mut body = responses();
			body["web_search_options"] = json!({});
			body
		}),
		("search filter", {
			let mut body = responses();
			body["x_search_filter"] = json!({});
			body
		}),
		("server tool stop condition", {
			let mut body = responses();
			body["stop_server_tools_when"] = json!([]);
			body
		}),
		("missing output bound", missing_bound),
		("over the signed bound", over_bound),
		("alternate completion name", {
			let mut body = responses();
			body["max_tokens"] = json!(10);
			body
		}),
		("provider tool", {
			let mut body = responses();
			body["tools"] = json!([{"type":"web_search"}]);
			body
		}),
		("plugin", {
			let mut body = responses();
			body["plugins"] = json!([{"id":"web"}]);
			body
		}),
		("deferred tools", {
			let mut body = responses();
			body["deferred_tools"] = json!({"protocol":"v1"});
			body
		}),
		("stateful store", {
			let mut body = responses();
			body["store"] = json!(true);
			body
		}),
		("previous response", {
			let mut body = responses();
			body["previous_response_id"] = json!("resp-1");
			body
		}),
		("background", {
			let mut body = responses();
			body["background"] = json!(true);
			body
		}),
		("stored prompt", {
			let mut body = responses();
			body["prompt"] = json!({"id":"prompt-1"});
			body
		}),
		("image output", {
			let mut body = responses();
			body["modalities"] = json!(["text", "image"]);
			body
		}),
		("image config", {
			let mut body = responses();
			body["image_config"] = json!({"aspect_ratio":"1:1"});
			body
		}),
		("chat messages", {
			let mut body = responses();
			body["messages"] = json!([{"role":"user","content":"x"}]);
			body
		}),
		("remote image", {
			let mut body = responses();
			body["input"] = json!([{"role":"user","content":[
				{"type":"input_image","image_url":"https://example.invalid/x.png"}
			]}]);
			body
		}),
		("wrong image signature", {
			let mut body = responses();
			body["input"] = json!([{"role":"user","content":[
				{"type":"input_image","image_url":"data:image/png;base64,d3Jvbmc="}
			]}]);
			body
		}),
		("array tool output", {
			let mut body = responses();
			body["input"] = json!([
				{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}"},
				{"type":"function_call_output","call_id":"call-1","output":[{"type":"input_text","text":"x"}]}
			]);
			body
		}),
		("remote content in a reasoning item", {
			let mut body = responses();
			body["input"] = json!([{"type":"reasoning","id":"rs-1","content":[
				{"type":"input_image","image_url":"https://example.invalid/x.png"}
			]}]);
			body
		}),
		("unknown key in a reasoning item", {
			let mut body = responses();
			body["input"] =
				json!([{"type":"reasoning","id":"rs-1","tools":[{"type":"web_search"}]}]);
			body
		}),
		("top level cache control", {
			let mut body = responses();
			body["cache_control"] = json!({"type":"ephemeral"});
			body
		}),
		("cache control on an image", {
			let mut body = responses();
			body["input"] = json!([{"role":"user","content":[
				{"type":"input_text","text":"look"},
				{"type":"input_image","image_url":png,"cache_control":{"type":"ephemeral"}}
			]}]);
			body
		}),
	];
	for (name, body) in cases {
		let reads = f.source.reads.load(Ordering::SeqCst);
		let calls = f.provider.calls.load(Ordering::SeqCst);
		let response = f
			.request(&f.claims(), "POST", "/api/v1/responses", body)
			.await;
		assert_eq!(response.status(), 403, "{name}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation",
			"{name}"
		);
		assert_eq!(f.source.reads.load(Ordering::SeqCst), reads, "{name}");
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), calls, "{name}");
	}
	let response = f
		.request(&f.claims(), "POST", "/api/v1/responses", media)
		.await;
	assert_eq!(response.status(), 200);
	json_body(response).await;
	assert_eq!(f.source.reads.load(Ordering::SeqCst), 1);
	assert_eq!(f.provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn responses_admits_only_signed_text_part_breakpoints() {
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	let marked = |count: usize| {
		let mut parts = vec![
			json!({"type":"input_text","text":"cached","cache_control":{"type":"ephemeral"}});
			count
		];
		parts.push(json!({"type":"input_text","text":"volatile"}));
		let mut body = responses();
		body["input"] = json!([{"role":"user","content":parts}]);
		body
	};
	for count in 1..=4 {
		let response = f
			.request(&granted, "POST", "/api/v1/responses", marked(count))
			.await;
		assert_eq!(response.status(), 200, "{count} breakpoints");
		json_body(response).await;
	}
	for count in [5] {
		let response = f
			.request(&granted, "POST", "/api/v1/responses", marked(count))
			.await;
		assert_eq!(response.status(), 403, "{count} breakpoints");
		json_body(response).await;
	}
	let response = f
		.request(&f.claims(), "POST", "/api/v1/responses", marked(1))
		.await;
	assert_eq!(response.status(), 403);
	json_body(response).await;
}

/// The API reads a cache breakpoint on `input` blocks from this marker.
fn marked_input(text: &str) -> Value {
	json!({"type":"input_text","text":text,"prompt_cache_breakpoint":{"mode":"explicit"}})
}
fn responses_with(input: Value) -> Value {
	let mut body = responses();
	body["input"] = input;
	body
}
fn user_parts(parts: Value) -> Value {
	responses_with(json!([{"role":"user","content":parts}]))
}
fn tool_result(output: Value) -> Value {
	responses_with(json!([
		{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}"},
		{"type":"function_call_output","call_id":"call-1","output":output}
	]))
}
impl Fixture {
	/// Refused with a claim violation, before any key read or upstream call.
	async fn refuses(&self, claims: &Claims, path: &str, name: &str, body: Value) {
		let reads = self.source.reads.load(Ordering::SeqCst);
		let calls = self.provider.calls.load(Ordering::SeqCst);
		let response = self.request(claims, "POST", path, body).await;
		assert_eq!(response.status(), 403, "{name}");
		assert_eq!(
			json_body(response).await["error"]["code"],
			"capability_claim_violation",
			"{name}"
		);
		assert_eq!(self.source.reads.load(Ordering::SeqCst), reads, "{name}");
		assert_eq!(self.provider.calls.load(Ordering::SeqCst), calls, "{name}");
	}
	async fn admits(&self, claims: &Claims, path: &str, name: &str, body: Value) {
		let response = self.request(claims, "POST", path, body).await;
		assert_eq!(response.status(), 200, "{name}");
		json_body(response).await;
	}
}

#[tokio::test]
async fn responses_admits_signed_prompt_cache_breakpoints_on_input_text_only() {
	const PATH: &str = "/api/v1/responses";
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	let ephemeral = json!({"type":"ephemeral"});
	let marker = json!({"mode":"explicit"});
	let png = "data:image/png;base64,iVBORw0KGgo=";
	let with = |key: &str, value: Value| {
		let mut part = json!({"type":"input_text","text":"x"});
		part[key] = value;
		user_parts(json!([part]))
	};
	for (name, body) in [
		("one", user_parts(json!([marked_input("x")]))),
		(
			"four across the head, a message and a tool result",
			responses_with(json!([
				{"role":"developer","content":[marked_input("head")]},
				{"role":"user","content":[marked_input("a"), marked_input("b"), {"type":"input_text","text":"volatile"}]},
				{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}"},
				{"type":"function_call_output","call_id":"call-1","output":[marked_input("result")]}
			])),
		),
		("a tool result", tool_result(json!([marked_input("x")]))),
		(
			"an earlier, unmarked tool result",
			tool_result(json!([{"type":"input_text","text":"x"}])),
		),
		(
			"both spellings within the cap",
			user_parts(json!([
				marked_input("x"),
				{"type":"input_text","text":"y","cache_control":ephemeral}
			])),
		),
	] {
		f.admits(&granted, PATH, name, body.clone()).await;
		f.refuses(&f.claims(), PATH, &format!("unsigned: {name}"), body)
			.await;
	}
	for (name, body) in [
		("five", user_parts(json!(vec![marked_input("x"); 5]))),
		(
			"five with a tool result",
			responses_with(json!([
				{"role":"user","content":vec![marked_input("x"); 4]},
				{"type":"function_call_output","call_id":"call-1","output":[marked_input("x")]}
			])),
		),
		(
			"five across both spellings",
			user_parts(json!([
				marked_input("a"), marked_input("b"), marked_input("c"),
				{"type":"input_text","text":"d","cache_control":ephemeral},
				{"type":"input_text","text":"e","cache_control":ephemeral}
			])),
		),
		(
			"a lifetime",
			with(
				"prompt_cache_breakpoint",
				json!({"mode":"explicit","ttl":"1h"}),
			),
		),
		(
			"another mode",
			with("prompt_cache_breakpoint", json!({"mode":"implicit"})),
		),
		("null", with("prompt_cache_breakpoint", Value::Null)),
		("true", with("prompt_cache_breakpoint", json!(true))),
		(
			"the Chat value",
			with("prompt_cache_breakpoint", ephemeral.clone()),
		),
		(
			"the Responses value under the Chat key",
			with("cache_control", marker.clone()),
		),
		(
			"a Chat lifetime",
			with("cache_control", json!({"type":"ephemeral","ttl":"1h"})),
		),
		(
			"output text",
			responses_with(json!([{"role":"assistant","content":[
				{"type":"output_text","text":"x","prompt_cache_breakpoint":marker}
			]}])),
		),
		(
			"an image",
			user_parts(
				json!([{"type":"input_image","image_url":png,"prompt_cache_breakpoint":marker}]),
			),
		),
		(
			"message level",
			responses_with(json!([{"role":"user","content":"x","prompt_cache_breakpoint":marker}])),
		),
		(
			"nested in a text part",
			user_parts(
				json!([{"type":"input_text","text":"x","extra":{"prompt_cache_breakpoint":marker}}]),
			),
		),
		(
			"a tool call",
			responses_with(json!([
				{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}","prompt_cache_breakpoint":marker}
			])),
		),
		(
			"beside a tool result",
			responses_with(json!([
				{"type":"function_call_output","call_id":"call-1","output":"x","prompt_cache_breakpoint":marker}
			])),
		),
		("top level", {
			let mut body = responses();
			body["prompt_cache_breakpoint"] = marker.clone();
			body
		}),
		("a tool", {
			let mut body = responses();
			body["tools"][0]["prompt_cache_breakpoint"] = marker.clone();
			body
		}),
		// The one array shape a signed tool result takes stays closed.
		("an empty tool result", tool_result(json!([]))),
		(
			"two parts in a tool result",
			tool_result(
				json!([{"type":"input_text","text":"x"}, {"type":"input_text","text":"y"}]),
			),
		),
		(
			"an image in a tool result",
			tool_result(json!([{"type":"input_image","image_url":png}])),
		),
		(
			"an unknown key in a tool result",
			tool_result(json!([{"type":"input_text","text":"x","extra":1}])),
		),
		(
			"the Chat key in a tool result",
			tool_result(json!([{"type":"input_text","text":"x","cache_control":ephemeral}])),
		),
		(
			"a tool result without text",
			tool_result(json!([{"type":"input_text"}])),
		),
		("an object tool result", tool_result(json!({"text":"x"}))),
	] {
		f.refuses(&granted, PATH, name, body).await;
	}
	// Chat reads this key too, and its policy admits only `cache_control`.
	f.refuses(
		&granted,
		"/api/v1/chat/completions",
		"the Responses key on Chat",
		chat_with_messages(json!([{"role":"user","content":[
			{"type":"text","text":"x","prompt_cache_breakpoint":marker}
		]}])),
	)
	.await;

	let mut extended = granted.clone();
	extended.extended_cache_ttl = true;
	f.admits(
		&extended,
		"/api/v1/chat/completions",
		"Chat 1h breakpoint with signed extended_cache_ttl",
		chat_with_messages(json!([{"role":"user","content":[
			{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}}
		]}])),
	)
	.await;
	f.admits(
		&extended,
		PATH,
		"Responses 1h breakpoint with signed extended_cache_ttl",
		responses_with(json!([
			{"role":"developer","content":[{"type":"input_text","text":"head","prompt_cache_breakpoint":{"mode":"explicit","ttl":"1h"}}]},
			{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}"},
			{"type":"function_call_output","call_id":"call-1","output":[{"type":"input_text","text":"result","prompt_cache_breakpoint":{"mode":"explicit","ttl":"1h"}}]}
		])),
	)
	.await;
}

#[tokio::test]
async fn responses_admits_only_validated_nested_audio() {
	const PATH: &str = "/api/v1/responses";
	let f = Fixture::new().await;
	let mut granted = f.claims();
	granted.cache_breakpoints = true;
	let encode =
		|bytes: &[u8]| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
	let audio = |format: &str, bytes: &[u8]| json!({"type":"input_audio","input_audio":{"data":encode(bytes),"format":format}});
	let wav: &[u8] = b"RIFF0000WAVE";
	for (format, bytes) in [
		("wav", wav),
		("mp3", b"ID3\x04"),
		("m4a", b"0000ftypM4A "),
		("ogg", b"OggS"),
		("webm", b"\x1a\x45\xdf\xa3"),
	] {
		let body = user_parts(json!([
			{"type":"input_text","text":"listen"},
			audio(format, bytes)
		]));
		f.admits(&f.claims(), PATH, format, body).await;
	}
	// OpenRouter refuses these two on Responses only; Chat takes them.
	for (format, bytes) in [("aac", b"\xff\xf1".as_slice()), ("flac", b"fLaC")] {
		f.refuses(
			&granted,
			PATH,
			format,
			user_parts(json!([audio(format, bytes)])),
		)
		.await;
		f.admits(
			&granted,
			"/api/v1/chat/completions",
			format,
			chat_with_messages(json!([{"role":"user","content":[audio(format, bytes)]}])),
		)
		.await;
	}
	let with = |change: &dyn Fn(&mut Value)| {
		let mut part = audio("wav", wav);
		change(&mut part);
		user_parts(json!([part]))
	};
	for (name, body) in [
		(
			"another format's bytes",
			user_parts(json!([audio("mp3", wav)])),
		),
		("no audio", user_parts(json!([audio("wav", b"")]))),
		(
			"an unknown format",
			with(&|part| part["input_audio"]["format"] = json!("pcm")),
		),
		(
			"a MIME type",
			with(&|part| part["input_audio"]["format"] = json!("audio/wav")),
		),
		(
			"data that is not base64",
			with(&|part| part["input_audio"]["data"] = json!("%%%")),
		),
		(
			"a data URL",
			with(&|part| {
				part["input_audio"]["data"] =
					json!(format!("data:audio/wav;base64,{}", encode(wav)))
			}),
		),
		(
			"a remote URL as data",
			with(&|part| part["input_audio"]["data"] = json!("https://example.invalid/x.wav")),
		),
		(
			"missing data",
			with(&|part| {
				part["input_audio"].as_object_mut().unwrap().remove("data");
			}),
		),
		(
			"missing format",
			with(&|part| {
				part["input_audio"]
					.as_object_mut()
					.unwrap()
					.remove("format");
			}),
		),
		(
			"a string",
			with(&|part| part["input_audio"] = json!(encode(wav))),
		),
		("null", with(&|part| part["input_audio"] = Value::Null)),
		(
			"a sample rate",
			with(&|part| part["input_audio"]["sample_rate"] = json!(16000)),
		),
		(
			"a remote URL beside the data",
			with(&|part| part["audio_url"] = json!("https://example.invalid/x.wav")),
		),
		(
			"a sibling format",
			with(&|part| part["format"] = json!("wav")),
		),
		("a sibling text", with(&|part| part["text"] = json!("x"))),
		(
			"only a remote URL",
			user_parts(json!([{"type":"input_audio","audio_url":"https://example.invalid/x.wav"}])),
		),
		(
			"a Chat breakpoint",
			with(&|part| part["cache_control"] = json!({"type":"ephemeral"})),
		),
		(
			"a Responses breakpoint",
			with(&|part| part["prompt_cache_breakpoint"] = json!({"mode":"explicit"})),
		),
		(
			"a breakpoint inside the audio",
			with(&|part| {
				part["input_audio"]["prompt_cache_breakpoint"] = json!({"mode":"explicit"})
			}),
		),
		(
			"audio as a tool result",
			tool_result(json!([audio("wav", wav)])),
		),
		(
			"a file",
			user_parts(json!([{"type":"input_file","file_data":encode(wav)}])),
		),
		(
			"a video",
			user_parts(json!([{"type":"input_video","video_url":"https://example.invalid/x.mp4"}])),
		),
	] {
		f.refuses(&granted, PATH, name, body).await;
	}
}

#[test]
fn responses_stream_usage_is_audited_from_the_terminal_event() {
	let usage = usage(&json!({
		"type":"response.completed",
		"response":{"usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7,"cost":0.000002}}
	}))
	.unwrap();
	assert_eq!(usage["input_tokens"], 3);
	assert_eq!(usage["output_tokens"], 4);
	assert_eq!(usage["total_tokens"], 7);
	assert_eq!(usage["cost"], 0.000002);
}

#[tokio::test]
async fn provider_tools_require_the_signed_parameters_and_spending_caps_on_both_apis() {
	let f = Fixture::new().await;
	let declaration =
		aidash_domain::tool::provider_tools::declaration("openrouter:web_search").unwrap();
	let pinned = aidash_domain::tool::provider_tools::PinnedTool {
		tool_type: declaration.tool_type.into(),
		binding: declaration.defaults(),
	};
	let mut claims = f.claims();
	claims.ops = vec![Operation::Chat];
	claims.provider_tools.push(aidash_capability::ProviderTool {
		tool_type: pinned.tool_type.clone(),
		parameters_digest: pinned.digest(),
		max_tool_calls: pinned.binding.max_tool_calls,
	});
	for path in ["/api/v1/chat/completions", "/api/v1/responses"] {
		let mut valid = chat();
		if path.ends_with("responses") {
			let limit = valid.as_object_mut().unwrap().remove("max_tokens").unwrap();
			valid["max_output_tokens"] = limit;
			valid["input"] = json!([]);
		}
		aidash_domain::tool::provider_tools::append(&mut valid, std::slice::from_ref(&pinned));
		for (key, replacement) in [
			(
				"parameters",
				json!({"engine":"exa","max_results":1,"max_total_results":15}),
			),
			(
				"parameters",
				json!({"engine":"exa","max_results":11,"max_total_results":15}),
			),
			("type", json!("openrouter:shell")),
		] {
			let before = f.provider.calls.load(Ordering::SeqCst);
			let mut invalid = valid.clone();
			invalid["tools"][0][key] = replacement;
			let response = f.request(&claims, "POST", path, invalid).await;
			assert_eq!(response.status(), 403);
			assert_eq!(f.provider.calls.load(Ordering::SeqCst), before);
		}
		// Tool authority cannot weaken the independently signed data policy.
		let before = f.provider.calls.load(Ordering::SeqCst);
		let mut unprotected = valid.clone();
		unprotected["provider"] = json!({});
		assert_eq!(
			f.request(&claims, "POST", path, unprotected).await.status(),
			403
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), before);
		let mut invalid = valid.clone();
		invalid["max_tool_calls"] = json!(4);
		assert_eq!(
			f.request(&claims, "POST", path, invalid).await.status(),
			403
		);
		let mut invalid = valid.clone();
		invalid["stop_server_tools_when"] = json!([]);
		assert_eq!(
			f.request(&claims, "POST", path, invalid).await.status(),
			403
		);
		assert_eq!(
			f.request(&f.claims(), "POST", path, valid.clone())
				.await
				.status(),
			403
		);
		let mut online_claims = claims.clone();
		online_claims.model = "openai/gpt-4.1:online".into();
		let mut online = valid.clone();
		online["model"] = json!(online_claims.model);
		assert_eq!(
			f.request(&online_claims, "POST", path, online)
				.await
				.status(),
			403
		);
		let response = f.request(&claims, "POST", path, valid).await;
		let status = response.status();
		let body = json_body(response).await;
		assert_eq!(status, 200, "{path}: {body}");
	}
}

#[tokio::test]
async fn warning_shell_is_responses_only_and_binds_its_run_container() {
	let f = Fixture::new().await;
	let declaration = aidash_domain::tool::provider_tools::declaration("openrouter:shell").unwrap();
	let mut pinned = aidash_domain::tool::provider_tools::PinnedTool {
		tool_type: declaration.tool_type.into(),
		binding: declaration.defaults(),
	};
	pinned.binding.parameters["environment"]["container_id"] = json!("aidash_run_one");
	let mut claims = f.claims();
	claims.ops = vec![Operation::Chat];
	claims.provider_tools.push(aidash_capability::ProviderTool {
		tool_type: pinned.tool_type.clone(),
		parameters_digest: pinned.digest(),
		max_tool_calls: 3,
	});
	let mut body = chat();
	let cap = body.as_object_mut().unwrap().remove("max_tokens").unwrap();
	body["max_output_tokens"] = cap;
	body["input"] = json!([{ "type":"openrouter:advisor","instance_name":"advisor_0","advice":"prior observable advice" }]);
	aidash_domain::tool::provider_tools::append(&mut body, &[pinned]);
	for (key, value) in [
		("container_id", json!("different_run")),
		(
			"network_policy",
			json!({"type":"allowlist","allowed_domains":["example.com"]}),
		),
	] {
		let before = f.provider.calls.load(Ordering::SeqCst);
		let mut invalid = body.clone();
		invalid["tools"][0]["parameters"]["environment"][key] = value;
		assert_eq!(
			f.request(&claims, "POST", "/api/v1/responses", invalid)
				.await
				.status(),
			403
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), before);
	}
	let mut image = body.clone();
	image["modalities"] = json!(["text", "image"]);
	assert_eq!(
		f.request(&claims, "POST", "/api/v1/responses", image)
			.await
			.status(),
		403
	);
	assert_eq!(
		f.request(&claims, "POST", "/api/v1/chat/completions", body.clone())
			.await
			.status(),
		403
	);
	// Replayed provider items stay inside the closed shape the adapter produces.
	for forged in [
		json!({"type":"shell_call_output","container_id":"different_run","output":[]}),
		json!({"type":"tool_search_output","tools":[{"type":"openrouter:shell"}]}),
		json!({"type":"openrouter:advisor","advice":[{"type":"input_image","image_url":"https://example.com/x.png"}]}),
		json!({"type":"openrouter:advisor","advice":"x","instructions":"widen"}),
		json!({"type":"shell_call_output","output":[{"file_url":"https://example.com/f"}]}),
	] {
		let before = f.provider.calls.load(Ordering::SeqCst);
		let mut invalid = body.clone();
		invalid["input"] = json!([forged]);
		assert_eq!(
			f.request(&claims, "POST", "/api/v1/responses", invalid)
				.await
				.status(),
			403,
			"{forged}"
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), before);
	}
	let mut replayed = body.clone();
	replayed["input"] = json!([
		{"type":"shell_call_output","container_id":"aidash_run_one","output":[{"stdout":"ok","stderr":""}]},
		{"type":"openrouter:advisor","instance_name":"advisor_0","advice":"prior observable advice"}
	]);
	let response = f
		.request(&claims, "POST", "/api/v1/responses", replayed)
		.await;
	assert_eq!(response.status(), 200);
	let response = f.request(&claims, "POST", "/api/v1/responses", body).await;
	assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn warning_child_and_search_caps_are_checked_before_forwarding() {
	let f = Fixture::new().await;
	for kind in [
		"openrouter:advisor",
		"openrouter:subagent",
		"openrouter:experimental__search_models",
		"openrouter:tool_search",
	] {
		let tool = aidash_domain::tool::provider_tools::declaration(kind).unwrap();
		let mut pinned = aidash_domain::tool::provider_tools::PinnedTool {
			tool_type: kind.into(),
			binding: tool.defaults(),
		};
		if matches!(kind, "openrouter:advisor" | "openrouter:subagent") {
			pinned.binding.parameters["model"] = json!("vendor/pinned-child");
		}
		let mut claims = f.claims();
		claims.ops = vec![Operation::Chat];
		claims.provider_tools.push(aidash_capability::ProviderTool {
			tool_type: kind.into(),
			parameters_digest: pinned.digest(),
			max_tool_calls: 3,
		});
		let mut body = chat();
		claims.output_limit = Some(aidash_capability::OutputLimit::ModelDefault);
		claims.max_output_tokens = None;
		body.as_object_mut().unwrap().remove("max_tokens");
		body["input"] = json!([]);
		aidash_domain::tool::provider_tools::append(&mut body, &[pinned]);
		let mut changed = body.clone();
		let key = if matches!(kind, "openrouter:advisor" | "openrouter:subagent") {
			"max_completion_tokens"
		} else {
			"max_results"
		};
		changed["tools"][0]["parameters"][key] = json!(1);
		let before = f.provider.calls.load(Ordering::SeqCst);
		assert_eq!(
			f.request(&claims, "POST", "/api/v1/responses", changed)
				.await
				.status(),
			403
		);
		assert_eq!(f.provider.calls.load(Ordering::SeqCst), before);
		assert_eq!(
			f.request(&claims, "POST", "/api/v1/responses", body)
				.await
				.status(),
			200
		);
	}
}

#[tokio::test]
async fn signed_limits_require_exactly_the_authorized_wire_mode() {
	use aidash_capability::OutputLimit;
	let f = Fixture::new().await;
	for (path, field) in [
		("/api/v1/chat/completions", "max_tokens"),
		("/api/v1/responses", "max_output_tokens"),
	] {
		let mut claims = f.claims();
		let mut ordinary = chat();
		ordinary.as_object_mut().unwrap().remove("max_tokens");
		ordinary["plugins"] = json!([{"id":"context-compression","enabled":false}]);
		if field == "max_output_tokens" {
			ordinary["input"] = json!([]);
			ordinary["truncation"] = json!("disabled");
		} else {
			ordinary["transforms"] = json!([]);
		}
		// A pre-upgrade token with only the numeric claim must still enforce
		// the original finite limit on both APIs.
		for (limit, status) in [(None, 403), (Some(10), 200), (Some(11), 403)] {
			let mut body = ordinary.clone();
			if let Some(n) = limit {
				body[field] = json!(n);
			}
			assert_eq!(
				f.request(&claims, "POST", path, body).await.status(),
				status
			);
		}
		claims.ops = vec![Operation::Chat];
		claims.max_output_tokens = None;
		for alias in ["max_tokens", "max_output_tokens", "max_completion_tokens"] {
			if alias == field {
				continue;
			}
			for mode in [OutputLimit::Capped(10), OutputLimit::ModelDefault] {
				claims.output_limit = Some(mode);
				let mut bad = ordinary.clone();
				if mode == OutputLimit::Capped(10) {
					bad[field] = json!(1);
				}
				bad[alias] = json!(1);
				assert_eq!(
					f.request(&claims, "POST", path, bad).await.status(),
					403,
					"{path} {mode:?} {alias}"
				);
			}
		}
		for (mode, value, allowed) in [
			(OutputLimit::ModelDefault, None, true),
			(OutputLimit::ModelDefault, Some(json!(1)), false),
			(OutputLimit::ModelDefault, Some(Value::Null), false),
			(OutputLimit::Capped(10), None, false),
			(OutputLimit::Capped(10), Some(json!(0)), false),
			(OutputLimit::Capped(10), Some(json!(1)), true),
			(OutputLimit::Capped(10), Some(json!(10)), true),
			(OutputLimit::Capped(10), Some(json!(11)), false),
		] {
			claims.output_limit = Some(mode);
			let mut input = ordinary.clone();
			if let Some(limit) = value {
				input[field] = limit;
			}
			let response = f.request(&claims, "POST", path, input).await;
			assert_eq!(
				response.status().as_u16(),
				if allowed { 200 } else { 403 },
				"{path} {:?}",
				claims.output_limit
			);
		}
	}
}
