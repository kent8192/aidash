// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Keep both tracing captures in this single-test process. Parallel tests with
//! scoped subscribers can race tracing's process-wide callsite interest cache.
use aidash_application::{
	Error, Result,
	provider_access::{Access, Context, ProviderAccess, Source, TokenIssuer},
};
use aidash_broker::{Audit, AuditSink, CloudLogging};
use aidash_capability::{Claims, InMemorySigner, Operation, SignError, TokenSigner};
use aidash_domain::provider_credentials::{Provider, ProviderCredential, State};
use aidash_gcp::capability::AuditedSigner;
use aidash_integrations::inference::{CapabilityIssuer, run_context};
use axum::{
	Router,
	extract::{Json, State as HttpState},
	http::{HeaderMap, StatusCode, header},
	routing::post,
};
use base64::Engine;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicUsize, Ordering},
};
use uuid::Uuid;

const CANARY: &str = "canary-key-must-not-appear-9e74bd";

struct Writer(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Writer {
	fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(bytes);
		Ok(bytes.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

struct Signer {
	inner: InMemorySigner,
	claims: Mutex<Vec<Claims>>,
}
#[async_trait::async_trait]
impl TokenSigner for Signer {
	fn kid(&self) -> &str {
		self.inner.kid()
	}
	async fn sign(&self, input: &[u8]) -> std::result::Result<[u8; 64], SignError> {
		let payload = std::str::from_utf8(input)
			.unwrap()
			.split('.')
			.nth(1)
			.unwrap();
		let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(payload)
			.unwrap();
		self.claims
			.lock()
			.unwrap()
			.push(serde_json::from_slice(&payload).unwrap());
		self.inner.sign(input).await
	}
}

/// Supply the validated metadata to the real worker issuer. Workspace ownership,
/// admission pinning and binding resolution remain exercised by the Cloud suite.
struct AccessFixture {
	issuer: CapabilityIssuer,
	credential: ProviderCredential,
}
#[async_trait::async_trait]
impl ProviderAccess for AccessFixture {
	async fn resolve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		assert_eq!(endpoint, Provider::Openrouter.base_url());
		assert!(matches!(source, Source::Tenant { provider } if provider == "openrouter"));
		self.issuer.mint(outside, context, &self.credential).await
	}
	async fn check(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Context,
		_: &str,
		_: &Source,
	) -> Result<()> {
		unreachable!("inference never preflights a credential")
	}
}

#[derive(Default)]
struct Attempts {
	calls: AtomicUsize,
	bearer: Mutex<Option<SecretString>>,
}
async fn expired(
	HttpState(state): HttpState<Arc<Attempts>>,
	headers: HeaderMap,
	Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
	state.calls.fetch_add(1, Ordering::SeqCst);
	assert!(body["messages"].to_string().contains(CANARY));
	let bearer = headers[header::AUTHORIZATION]
		.to_str()
		.unwrap()
		.strip_prefix("Bearer ")
		.unwrap();
	*state.bearer.lock().unwrap() = Some(bearer.to_owned().into());
	(
		StatusCode::UNAUTHORIZED,
		Json(json!({"error":{"code":"capability_expired","message":CANARY}})),
	)
}

#[tokio::test]
async fn worker_mint_and_broker_audit_are_correlated_and_never_log_secrets() {
	let output = Arc::new(Mutex::new(Vec::new()));
	let capture = output.clone();
	// Permanent global installation before any mint/audit callsite is used. This
	// binary intentionally has one test, so there are no competing dispatchers.
	tracing::subscriber::set_global_default(
		tracing_subscriber::fmt()
			.json()
			.with_max_level(tracing::Level::TRACE)
			.with_writer(move || Writer(capture.clone()))
			.finish(),
	)
	.unwrap();
	let attempts = Arc::new(Attempts::default());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
	let router = Router::new()
		.route("/api/v1/chat/completions", post(expired))
		.with_state(attempts.clone());
	let server = tokio::spawn(async move {
		axum::serve(listener, router).await.unwrap();
	});
	let signer = Arc::new(Signer {
		inner: InMemorySigner::new("kms/1".into(), [7; 32]),
		claims: Mutex::new(vec![]),
	});
	let id = Uuid::now_v7();
	let resource = format!("projects/byok/secrets/aidash-environment-cred-{id}");
	let tenant_id = Uuid::now_v7().into();
	let workspace_id = Uuid::now_v7().into();
	let access = AccessFixture {
		issuer: CapabilityIssuer::new(
			endpoint,
			"aidash-worker".into(),
			"environment".into(),
			"byok".into(),
			Arc::new(AuditedSigner(signer.clone())),
		)
		.unwrap(),
		credential: ProviderCredential {
			id,
			tenant_id,
			provider: Provider::Openrouter,
			base_url: Provider::Openrouter.base_url().into(),
			pinned_version: Some(format!("{resource}/versions/1")),
			secret_resource: resource,
			fingerprint: "fixture".into(),
			last4: "test".into(),
			key_digest: None,
			key_origin: Default::default(),
			state: State::Active,
			created_at: chrono::Utc::now(),
			rotated_at: None,
			revoked_at: None,
			revision: 1,
		},
	};
	// A new Tenant's level: one token for the call, with no ZDR list to read.
	let context = run_context(
		tenant_id,
		aidash_domain::RunAuthority {
			workspace_id,
			task_id: Uuid::now_v7().into(),
			run_id: Uuid::now_v7().into(),
			generation: 1.try_into().unwrap(),
		},
		Uuid::now_v7().into(),
		Some(id),
		Default::default(),
		"author/model",
	)
	.unwrap();
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		aidash_domain::model::ModelConfig {
			provider: "openrouter".into(),
			model_id: "author/model".into(),
			endpoint: Provider::Openrouter.base_url().into(),
			provider_credential: Some("openrouter".into()),
			plan_connection: None,
			wire_api: None,
			request_timeout_secs: Some(5),
			streaming: None,
			stream_stall_timeout_secs: None,
			reasoning_effort: None,
			context_window: 32768,
			compaction_threshold: None,
			provider_max_output_tokens: Some(10),
			max_images_per_request: None,
			modalities: vec!["text".into()],
			media_routes: vec![],
			cost: json!({}),
			cache_mode: None,
			provider_route: None,

			reasoning_passback: None,
			model_family: None,
		},
		Arc::new(access),
		context,
	)
	.unwrap();
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(
						outside,
						aidash_domain::provider::ModelRequest {
							provider_tools: vec![],
							instructions: CANARY.into(),
							context: json!({}).into(),
							tools: vec![],
							max_output_tokens: Some(10),
							response_format: None,
							media_anchors: Default::default(),
							content_parts: vec![],
							cache_scope: None,
							cache_breakpoints: false,
							cache_ttl: None,
							tool_choice_none: false,
							in_history_exposure: false,
							routing_run: None,
							input_format: Default::default(),
						},
						&aidash_application::ports::NoProgress,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(matches!(error, Error::Invalid(_)));
	assert!(error.to_string().contains("capability_expired"));
	assert!(!error.to_string().contains(CANARY));
	assert_eq!(attempts.calls.load(Ordering::SeqCst), 1);
	let claims = signer.claims.lock().unwrap().clone();
	assert_eq!(claims.len(), 1);
	let claim = &claims[0];
	let mut audit = Audit {
		jti: claim.jti,
		subject: claim.sub.clone(),
		tenant_id: claim.tenant_id,
		workspace_id: claim.workspace_id,
		credential: claim.credential,
		version: claim.version.clone(),
		provider: claim.provider.clone(),
		model: claim.model.clone(),
		operation: Operation::Chat,
		status: 401,
		latency_ms: 1,
		usage: Some(
			json!({"prompt_tokens":4,"completion_tokens":2,"total_tokens":6,"untrusted":CANARY}),
		),
	};
	CloudLogging.record(&audit);
	server.abort();
	let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
	let entries: Vec<Value> = text
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	for message in ["Capability Token minted", "provider_call"] {
		let matching: Vec<_> = entries
			.iter()
			.filter(|entry| entry["fields"]["message"] == message)
			.collect();
		assert_eq!(
			matching.len(),
			1,
			"must capture exactly one {message} event"
		);
		assert_eq!(matching[0]["fields"]["jti"], claim.jti.to_string());
		assert!(
			matching[0]["fields"]["subject"]
				.as_str()
				.unwrap()
				.contains("Run")
		);
	}
	let provider_event = entries
		.iter()
		.find(|entry| entry["fields"]["message"] == "provider_call")
		.unwrap();
	assert_eq!(provider_event["fields"]["prompt_tokens"].as_u64(), Some(4));
	assert_eq!(
		provider_event["fields"]["completion_tokens"].as_u64(),
		Some(2)
	);
	assert_eq!(provider_event["fields"]["total_tokens"].as_u64(), Some(6));
	assert!(provider_event["fields"].get("usage").is_none());
	assert!(!text.contains(CANARY));
	assert!(!text.contains("Bearer "));
	assert!(
		!text.contains(
			attempts
				.bearer
				.lock()
				.unwrap()
				.as_ref()
				.unwrap()
				.expose_secret()
		)
	);
	let last = || -> Value {
		serde_json::from_str(
			std::str::from_utf8(&output.lock().unwrap())
				.unwrap()
				.lines()
				.last()
				.unwrap(),
		)
		.unwrap()
	};
	// The Responses API uses different usage fields.
	audit.usage = Some(json!({"input_tokens":12,"output_tokens":3,"cost":0.000002}));
	CloudLogging.record(&audit);
	let responses = last();
	assert_eq!(responses["fields"]["input_tokens"].as_u64(), Some(12));
	assert_eq!(responses["fields"]["output_tokens"].as_u64(), Some(3));
	assert_eq!(responses["fields"]["cost"].as_f64(), Some(0.000002));
	assert!(responses["fields"].get("prompt_tokens").is_none());
	audit.usage = None;
	CloudLogging.record(&audit);
	let last = last();
	for field in [
		"usage",
		"prompt_tokens",
		"completion_tokens",
		"total_tokens",
		"input_tokens",
		"output_tokens",
		"cost",
	] {
		assert!(last["fields"].get(field).is_none());
	}
}

/// Catalog calls use the direct client; the public-only one serves Keyless endpoints (ADR 0036).
fn clients(direct: reqwest::Client) -> aidash_integrations::keyless::Clients {
	aidash_integrations::keyless::Clients::new(
		direct,
		std::time::Duration::from_secs(120),
		std::time::Duration::from_secs(10),
	)
	.unwrap()
}
