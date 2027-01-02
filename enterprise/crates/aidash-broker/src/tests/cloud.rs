// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Acceptance through the real Cloud ProviderAccess, issuer, HTTP broker and fakes.
use super::*;
use aidash_application::{
	ports::NoProgress,
	provider_access::{
		ConfiguratorTurn, Context, CredentialAccess, Inference, KeylessAccess, MaintenancePurpose,
		Operation as CallOperation, ProviderAccess, Source as AccessSource,
	},
	provider_credentials::{Claim, ClaimOutcome, Repository},
};
use aidash_domain::provider_credentials::{
	Binding, Provider, ProviderCredential, State as CredentialState,
};
use aidash_integrations::inference::{CapabilityIssuer, run_context};
use base64::Engine;
use uuid::Uuid;

mod live;

#[derive(Clone, Default)]
struct Repo {
	rows: Arc<Mutex<HashMap<Uuid, ProviderCredential>>>,
	bindings: Arc<Mutex<Vec<Binding>>>,
	begins: Arc<AtomicUsize>,
}
#[async_trait]
impl Repository for Repo {
	async fn check_run(
		&self,
		authority: aidash_domain::RunAuthority,
	) -> aidash_application::Result<()> {
		if authority == active_run() {
			Ok(())
		} else {
			Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			))
		}
	}

	async fn get(
		&self,
		_tenant_id: TenantId,
		id: Uuid,
	) -> aidash_application::Result<ProviderCredential> {
		self.begins.fetch_add(1, Ordering::SeqCst);
		self.rows
			.lock()
			.unwrap()
			.get(&id)
			.cloned()
			.ok_or_else(|| aidash_application::Error::NotFound("Provider Credential".into()))
	}
	async fn bindings(&self, _tenant_id: TenantId) -> aidash_application::Result<Vec<Binding>> {
		Ok(self.bindings.lock().unwrap().clone())
	}
	async fn list(
		&self,
		_: TenantId,
		_: usize,
		_: usize,
	) -> aidash_application::Result<Vec<ProviderCredential>> {
		unreachable!()
	}
	async fn count(&self, _: TenantId) -> aidash_application::Result<usize> {
		unreachable!()
	}
	async fn acquire_claim(&self, _: TenantId, _: i64) -> aidash_application::Result<ClaimOutcome> {
		unreachable!()
	}
	async fn release_claim(&self, _: TenantId, _: Claim) -> aidash_application::Result<()> {
		unreachable!()
	}
	async fn get_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: Uuid,
	) -> aidash_application::Result<ProviderCredential> {
		unreachable!()
	}
	async fn bindings_fenced(
		&self,
		_: TenantId,
		_: Claim,
	) -> aidash_application::Result<Vec<Binding>> {
		unreachable!()
	}
	async fn insert_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: usize,
		_: &ProviderCredential,
	) -> aidash_application::Result<()> {
		unreachable!()
	}
	async fn save_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: i64,
		_: &ProviderCredential,
		_: &str,
		_: &str,
	) -> aidash_application::Result<()> {
		unreachable!()
	}
	async fn bind_fenced(
		&self,
		_: TenantId,
		_: Claim,
		_: i64,
		_: &Binding,
		_: &str,
	) -> aidash_application::Result<()> {
		unreachable!()
	}
	async fn reconciliation_candidates(
		&self,
		_: TenantId,
		_after: Option<Uuid>,
		_limit: usize,
	) -> aidash_application::Result<Vec<ProviderCredential>> {
		Ok(vec![])
	}
}
struct Signer {
	inner: InMemorySigner,
	claims: Mutex<Vec<Claims>>,
	unavailable: AtomicBool,
}
#[async_trait]
impl TokenSigner for Signer {
	fn kid(&self) -> &str {
		self.inner.kid()
	}
	async fn sign(&self, input: &[u8]) -> Result<[u8; 64], aidash_capability::SignError> {
		let payload = std::str::from_utf8(input)
			.unwrap()
			.split('.')
			.nth(1)
			.unwrap();
		let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(payload)
			.unwrap();
		self.claims
			.lock()
			.unwrap()
			.push(serde_json::from_slice(&bytes).unwrap());
		if self.unavailable.load(Ordering::SeqCst) {
			return Err(aidash_capability::SignError);
		}
		self.inner.sign(input).await
	}
}
struct Cloud {
	fixture: Fixture,
	access: Arc<CredentialAccess>,
	repo: Repo,
	signer: Arc<Signer>,
	context: Context,
	endpoint: String,
	broker_calls: Arc<AtomicUsize>,
	server: tokio::task::JoinHandle<()>,
}
impl Drop for Cloud {
	fn drop(&mut self) {
		self.server.abort();
	}
}
fn active_run() -> aidash_domain::RunAuthority {
	let run = test_run();
	aidash_domain::RunAuthority {
		workspace_id: run.workspace_id.into(),
		task_id: run.task_id.into(),
		run_id: run.run_id.into(),
		generation: run.execution_generation.try_into().unwrap(),
	}
}

fn row(id: Uuid, tenant_id: TenantId, version: &str) -> ProviderCredential {
	let resource = format!("projects/byok/secrets/aidash-environment-cred-{id}");
	ProviderCredential {
		id,
		tenant_id,
		provider: Provider::Openrouter,
		base_url: Provider::Openrouter.base_url().into(),
		secret_resource: resource.clone(),
		pinned_version: Some(format!("{resource}/versions/{version}")),
		fingerprint: "fixture".into(),
		last4: "test".into(),
		key_digest: None,
		key_origin: Default::default(),
		state: CredentialState::Active,
		created_at: chrono::Utc::now(),
		rotated_at: None,
		revoked_at: None,
		revision: 1,
	}
}
impl Cloud {
	async fn new(expired_broker: bool) -> Self {
		Self::with_deadline(expired_broker, Duration::from_secs(5)).await
	}
	async fn with_deadline(expired_broker: bool, deadline: Duration) -> Self {
		Self::with_limits(expired_broker, deadline, 100, 100.0).await
	}
	async fn with_limits(
		expired_broker: bool,
		deadline: Duration,
		burst: u32,
		requests_per_second: f64,
	) -> Self {
		let fixture = Fixture::new().await;
		let source = fixture.source.clone();
		let catalog = fixture.broker.catalog.clone();
		Self::with_upstream(
			fixture,
			source,
			catalog,
			expired_broker,
			deadline,
			burst,
			requests_per_second,
		)
		.await
	}
	/// `source` and `catalog` name the Provider the Broker calls: the fake one,
	/// or the real one in [`live`].
	async fn with_upstream(
		fixture: Fixture,
		source: Arc<dyn KeyMaterialSource>,
		catalog: HashMap<String, String>,
		expired_broker: bool,
		deadline: Duration,
		burst: u32,
		requests_per_second: f64,
	) -> Self {
		let signer = Arc::new(Signer {
			inner: InMemorySigner::new("kms/1".into(), [7; 32]),
			claims: Mutex::new(vec![]),
			unavailable: AtomicBool::new(false),
		});
		let mut keys = PublicKeys::default();
		keys.insert(signer.kid().into(), signer.inner.public_key());
		let mut configuration = config();
		configuration.secret_prefix = "aidash-environment-cred-".into();
		configuration.inference_deadline = deadline;
		configuration.burst = burst;
		configuration.requests_per_second = requests_per_second;
		let mut broker = Broker::new(
			configuration,
			keys,
			source,
			fixture.logs.clone(),
			fixture.authority.clone(),
		)
		.unwrap()
		.with_configurator(configurator::signed_by(&fixture.server_signer))
		.unwrap();
		broker.catalog = catalog;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let endpoint = format!("http://{}/api/v1", listener.local_addr().unwrap());
		let router = if expired_broker {
			Router::new().fallback(any(|| async {
				(
					StatusCode::UNAUTHORIZED,
					Json(json!({"error":{"code":"capability_expired","message":CANARY}})),
				)
			}))
		} else {
			Arc::new(broker).router()
		};
		let broker_calls = Arc::new(AtomicUsize::new(0));
		let calls = broker_calls.clone();
		let router = router.layer(axum::middleware::from_fn(
			move |request: axum::extract::Request, next: axum::middleware::Next| {
				let calls = calls.clone();
				async move {
					calls.fetch_add(1, Ordering::SeqCst);
					next.run(request).await
				}
			},
		));
		let server = tokio::spawn(async move {
			axum::serve(listener, router).await.unwrap();
		});
		let repo = Repo::default();
		let id = Uuid::now_v7();
		repo.rows.lock().unwrap().insert(id, row(id, TENANT, "1"));
		let issuer = CapabilityIssuer::new(
			endpoint.clone(),
			"worker".into(),
			"environment".into(),
			"byok".into(),
			signer.clone(),
		)
		.unwrap();
		// The fixture provider is a Keyless endpoint on loopback (ADR 0036).
		let keyless = KeylessAccess::permitting(
			aidash_domain::keyless::PermittedOrigins::parse([reqwest::Url::parse(
				&fixture.broker.catalog["openrouter"],
			)
			.unwrap()
			.origin()
			.ascii_serialization()])
			.unwrap(),
		);
		let access = Arc::new(CredentialAccess {
			keyless,
			repository: Arc::new(repo.clone()),
			reader: None,
			issuer: Some(Arc::new(issuer)),
		});
		let context = run_context(
			TENANT,
			active_run(),
			Uuid::now_v7().into(),
			Some(id),
			Context::default().data_protection,
			"author/model",
		)
		.unwrap();
		Self {
			fixture,
			access,
			repo,
			signer,
			context,
			endpoint,
			broker_calls,
			server,
		}
	}
	fn config(&self) -> aidash_domain::model::ModelConfig {
		aidash_domain::model::ModelConfig {
			provider: "openrouter".into(),
			model_id: "author/model".into(),
			endpoint: Provider::Openrouter.base_url().into(),
			provider_credential: Some("openrouter".into()),
			plan_connection: None,
			wire_api: None,
			request_timeout_secs: Some(5),
			// The fake upstream holds a stream open for the broker's own stream
			// tests; these cases cover the access path of a whole completion.
			streaming: Some(false),
			stream_stall_timeout_secs: None,
			reasoning_effort: None,
			context_window: 32768,
			compaction_threshold: None,
			provider_max_output_tokens: Some(10),
			max_images_per_request: None,
			modalities: vec!["text".into(), "image".into()],
			media_routes: vec![],
			cost: json!({}),
			cache_mode: None,
			provider_route: None,

			reasoning_passback: None,
			model_family: None,
		}
	}
	fn request() -> aidash_domain::provider::ModelRequest {
		aidash_domain::provider::ModelRequest {
			provider_tools: vec![],
			instructions: "test".into(),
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
		}
	}
	async fn embed(&self, context: &Context) {
		let access = broker_root(async |outside| {
			self.access
				.resolve(
					outside,
					context,
					Provider::Openrouter.base_url(),
					&AccessSource::Tenant {
						provider: "openrouter".into(),
					},
				)
				.await
		})
		.await
		.unwrap();
		let response = reqwest::Client::new()
			.post(format!("{}/embeddings", access.endpoint))
			.bearer_auth(access.bearer.expose_secret())
			.json(
				&json!({"model":"author/model","input":"test","provider":{"zdr":true,"only":["vendor/route"]}}),
			)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.json::<Value>()
			.await
			.unwrap();
		assert_eq!(response["data"][0]["embedding"], json!([1.0, 0.0]));
	}

	fn scoped(&self, operation: CallOperation) -> Context {
		let mut context = self.context.clone();
		context.inference = Some(Inference {
			provider_tools: vec![],
			model: "author/model".into(),
			operations: vec![operation],
			max_output_tokens: Some(if operation == CallOperation::Chat {
				10
			} else {
				1
			}),
			cache_breakpoints: false,
			extended_cache_ttl: false,
			call: self.context.inference.as_ref().unwrap().call,
		});
		context
	}
}

#[tokio::test]
async fn cloud_chat_accepts_the_full_raw_media_allowance_after_base64_encoding() {
	// Debug builds must serialize and parse the full 8 MiB allowance several times.
	// The two concurrent discovery requests, the ZDR list a Safety Retention
	// call reads (#963) and chat must fit without a refill.
	let c = Cloud::with_limits(false, Duration::from_secs(60), 4, 0.001).await;
	let mut config = c.config();
	config.context_window = 131_072;
	config.request_timeout_secs = Some(60);
	config.media_routes = vec![aidash_domain::model::MediaRouteEvidence {
		compression_opt_out: None,
		tag: "vendor/route".into(),
		formats: vec!["image/png".into()],
		source: "fixture".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::seconds(10),
		expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
	}];
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		config,
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
	bytes.resize(8 * 1024 * 1024, 0);
	let mut request = Cloud::request();
	request
		.content_parts
		.push(aidash_domain::provider::ContentPart::Image {
			media_type: "image/png".into(),
			bytes,
		});
	let size = request.input_body().to_string().len();
	assert!(size > REQUEST_LIMIT && size < CHAT_REQUEST_LIMIT);
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await
		))
		.await
		.unwrap()
		.text,
		"ok"
	);
	// The ZDR list may already be cached for this Workspace by another test.
	assert!((3..=4).contains(&c.broker_calls.load(Ordering::SeqCst)));
	assert!(
		c.fixture
			.provider
			.paths
			.lock()
			.unwrap()
			.iter()
			.any(|p| p.ends_with("/chat/completions"))
	);
}

#[tokio::test]
async fn worker_distinguishes_the_broker_body_limit_and_delivers_only_the_reduced_page_prefix() {
	use aidash_domain::{
		context::{Context as RunContext, ContextEvent, page_images::delivered_page_images},
		media::{MediaOmission, MediaReference, ModelMedia, PageImageSelection},
		projection::native::native_context,
		provider::{ContentPart, ModelContext, ToolCall},
	};

	let c = Cloud::with_deadline(false, Duration::from_secs(60)).await;
	let mut config = c.config();
	config.request_timeout_secs = Some(60);
	config.media_routes = vec![aidash_domain::model::MediaRouteEvidence {
		compression_opt_out: None,
		tag: "vendor/route".into(),
		formats: vec!["image/png".into()],
		source: "fixture".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::seconds(10),
		expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
	}];
	let credential = c.context.provider_credential_id.unwrap();
	let revision = c.repo.rows.lock().unwrap()[&credential].revision;
	let route = &mut config.media_routes[0];
	route.compression_opt_out = Some(aidash_domain::registry::rules::digest(&json!([
		"openrouter/context-compression:disabled/v1",
		credential,
		revision,
		config.model_id,
		"chat",
		null,
		route.tag,
		route.formats,
		route.source,
		route.verified_at.timestamp_millis(),
		route.expires_at.timestamp_millis()
	])));
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		config.clone(),
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	let mut run = RunContext::default();
	let mut request = Cloud::request();
	request.max_output_tokens = None;
	run.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: 1,
		text: String::new(),
		calls: vec!["read-1".into(), "read-2".into()],
		reasoning: None,
	});
	for page in 1..=2 {
		let media = MediaReference {
			name: format!("Page {page} of book.pdf"),
			audio: false,
			selection: ModelMedia::PageImage(PageImageSelection {
				page,
				source_digest: "version".into(),
				page_image: format!("page-{page}"),
				visual: None,
				source: aidash_domain::media::DocumentSource {
					file_id: Uuid::from_u128(17),
					version: 1,
					scope: aidash_domain::capabilities::operations::FileScope::ReferenceDocuments,
					path: "book.pdf".into(),
				},
			}),
			unavailable: false,
			format: None,
		};
		run.push(ContextEvent::Tool {
			call: ToolCall {
				id: format!("read-{page}"),
				name: "file_read".into(),
				arguments: json!({"path":"book.pdf","page":page,"representation":"page_image"}),
			},
			result: json!({"status":"completed"}),
			media: Some(Box::new(media.clone())),
		});
		let start = request.content_parts.len();
		let key = run.history.last().unwrap().media().next().unwrap().key;
		request.media_anchors.insert(key, start..start + 2);
		// Each image is 8 MiB on wire. JSON framing puts the pair over 16 MiB.
		let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
		bytes.resize(6 * 1024 * 1024, page as u8);
		request.content_parts.push(ContentPart::Text(media.name));
		request.content_parts.push(ContentPart::Image {
			media_type: "image/png".into(),
			bytes,
		});
	}
	request.context = ModelContext::Native(native_context(&run, &Value::Null));
	// Catalog discovery is independent of forwarding the model request.
	let forwarded = || {
		c.fixture
			.provider
			.paths
			.lock()
			.unwrap()
			.iter()
			.filter(|p| p.ends_with("/chat/completions"))
			.count()
	};
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request.clone(), &NoProgress).await,
		))
		.await
		.unwrap_err();
	assert!(
		matches!(error, aidash_application::Error::BrokerRequestBodyTooLarge),
		"{error:?}"
	);
	assert_eq!(forwarded(), 0);
	assert!(run.accepted_page_images.is_empty());

	let trailing = run.history.last().unwrap().media().next().unwrap();
	request.content_parts.truncate(2);
	request
		.content_parts
		.push(trailing.reference.omission(MediaOmission::Limit));
	request.media_anchors.insert(trailing.key, 2..3);
	assert!(config.permits_delivery_evidence(&request.content_parts, Some((credential, revision))));
	let deliveries = delivered_page_images(&request);
	let answer =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await,
		))
		.await
		.unwrap();
	assert_eq!(answer.text, "ok");
	assert_eq!(forwarded(), 1);
	run.record_accepted_page_images(&deliveries);
	assert_eq!(
		run.accepted_page_images
			.iter()
			.map(|page| page.page)
			.collect::<Vec<_>>(),
		vec![1]
	);
}

#[tokio::test]
async fn transient_signing_failure_reports_unavailability_and_recovers_before_any_broker_call() {
	let c = Cloud::new(false).await;
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		c.config(),
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	c.signer.unavailable.store(true, Ordering::SeqCst);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, Cloud::request(), &NoProgress).await,
		))
		.await
		.unwrap_err();
	assert!(matches!(error, aidash_application::Error::Unavailable(_)));
	assert_eq!(error.to_string(), "Capability Token signing unavailable");
	assert_eq!(c.signer.claims.lock().unwrap().len(), 1);
	assert_eq!(c.broker_calls.load(Ordering::SeqCst), 0);
	assert_eq!(c.fixture.source.reads.load(Ordering::SeqCst), 0);
	c.signer.unavailable.store(false, Ordering::SeqCst);
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, Cloud::request(), &NoProgress).await
		))
		.await
		.unwrap()
		.text,
		"ok"
	);
	// The failed mint never reached the broker. Recovery resolves ZDR and
	// chat separately for this credential.
	let claims = c.signer.claims.lock().unwrap();
	assert_eq!(claims.len(), 3);
	assert_eq!(claims[1].ops, [Operation::Discovery]);
	assert_eq!(claims[2].ops, [Operation::Chat]);
	assert_eq!(c.broker_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cloud_mint_routes_chat_media_discovery_embeddings_and_early_streaming() {
	let c = Cloud::new(false).await;
	let client = reqwest::Client::new();
	let provider = aidash_integrations::inference::provider(
		clients(client.clone()),
		c.config(),
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	let mut ordinary = Cloud::request();
	ordinary.max_output_tokens = None;
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, ordinary, &NoProgress).await
		))
		.await
		.unwrap()
		.text,
		"ok"
	);
	let ordinary_claims = c.signer.claims.lock().unwrap().last().unwrap().clone();
	assert_eq!(
		ordinary_claims.output_limit,
		Some(aidash_capability::OutputLimit::ModelDefault)
	);
	assert_eq!(ordinary_claims.max_output_tokens, None);
	let mut config = c.config();
	config.media_routes = vec![aidash_domain::model::MediaRouteEvidence {
		compression_opt_out: None,
		tag: "vendor/route".into(),
		formats: vec!["image/png".into()],
		source: "fixture".into(),
		verified_at: chrono::Utc::now() - chrono::Duration::seconds(10),
		expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
	}];
	let provider = aidash_integrations::inference::provider(
		clients(client.clone()),
		config,
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	let mut request = Cloud::request();
	request
		.content_parts
		.push(aidash_domain::provider::ContentPart::Image {
			media_type: "image/png".into(),
			bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
		});
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await
		))
		.await
		.unwrap()
		.text,
		"ok"
	);
	c.embed(&c.scoped(CallOperation::Embeddings)).await;
	let access =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				c.access
					.resolve(
						outside,
						&c.scoped(CallOperation::Chat),
						Provider::Openrouter.base_url(),
						&AccessSource::Tenant {
							provider: "openrouter".into(),
						},
					)
					.await
			},
		))
		.await
		.unwrap();
	let mut body = chat();
	body["stream"] = json!(true);
	body["provider"]["only"] = json!(["vendor/route"]);
	let mut response = client
		.post(format!("{}/chat/completions", access.endpoint))
		.bearer_auth(access.bearer.expose_secret())
		.json(&body)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	let chunk = tokio::time::timeout(Duration::from_secs(1), response.chunk())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(std::str::from_utf8(&chunk).unwrap().contains("early"));
	assert!(!c.fixture.provider.completed.load(Ordering::SeqCst));
	c.fixture.provider.finish.notify_one();
	assert!(response.text().await.unwrap().contains("prompt_tokens"));
	let claims = c.signer.claims.lock().unwrap();
	// Plain chat loads this credential's ZDR catalog. Media chat reads
	// endpoint and retention evidence with two independent discovery grants.
	let discoveries = claims
		.iter()
		.filter(|claim| claim.ops == vec![Operation::Discovery])
		.count();
	assert_eq!(discoveries, 3);
	assert_eq!(claims.len(), 4 + discoveries);
	assert!(
		claims
			.iter()
			.filter(|c| !c.ops.contains(&Operation::Chat))
			.all(|c| c.output_limit.is_none() && c.max_output_tokens == Some(1))
	);
	assert!(claims.iter().any(|c| c.output_limit
		== Some(aidash_capability::OutputLimit::Capped(10))
		&& c.max_output_tokens.is_none()));
	assert_eq!(
		claims
			.iter()
			.map(|claim| claim.jti)
			.collect::<std::collections::HashSet<_>>()
			.len(),
		claims.len()
	);
	let expected = aidash_integrations::inference::run_subject(&c.context).unwrap();
	assert!(
		claims
			.iter()
			.all(|claim| claim.sub == TokenSubject::Run(expected))
	);
	assert!(
		claims
			.iter()
			.any(|claim| claim.ops == vec![Operation::Discovery])
	);
	assert!(
		claims
			.iter()
			.any(|claim| claim.ops == vec![Operation::Embeddings])
	);
	// The broker also verifies the catalog on the first strict request.
	assert_eq!(
		c.fixture.provider.calls.load(Ordering::SeqCst),
		5 + discoveries
	);
	assert!(
		c.fixture
			.logs
			.0
			.lock()
			.unwrap()
			.iter()
			.all(|line| !line.contains(CANARY))
	);
}

impl Cloud {
	/// The real adapter for a GPT route over Responses with explicit caching.
	fn responses_provider(
		&self,
		modality: &str,
		format: &str,
	) -> Arc<dyn aidash_application::ports::ModelProvider> {
		self.provider(self.gpt_config(aidash_domain::model::WireApi::Responses, modality, format))
	}

	fn gpt_config(
		&self,
		wire: aidash_domain::model::WireApi,
		modality: &str,
		format: &str,
	) -> aidash_domain::model::ModelConfig {
		use aidash_domain::model::{CacheMode, MediaRouteEvidence};
		let mut config = self.config();
		config.model_id = "openai/gpt-6.1-terra".into();
		config.wire_api = Some(wire);
		config.cache_mode = Some(CacheMode::Explicit);
		config.modalities = vec!["text".into(), modality.into()];
		config.media_routes = vec![MediaRouteEvidence {
			compression_opt_out: None,
			tag: "vendor/route".into(),
			formats: vec![format.into()],
			source: "fixture".into(),
			verified_at: chrono::Utc::now() - chrono::Duration::seconds(10),
			expires_at: chrono::Utc::now() + chrono::Duration::minutes(10),
		}];
		config
	}

	fn context_for(&self, model: &str) -> Context {
		let mut context = self.context.clone();
		context.inference.as_mut().unwrap().model = model.to_owned();
		context
	}

	fn provider(
		&self,
		config: aidash_domain::model::ModelConfig,
	) -> Arc<dyn aidash_application::ports::ModelProvider> {
		let context = self.context_for(&config.model_id);
		aidash_integrations::inference::provider(
			clients(reqwest::Client::new()),
			config,
			self.access.clone(),
			context,
		)
		.unwrap()
	}
}

/// The Broker admits a Responses breakpoint on `input_text` only, so wherever
/// the Stable Prefix ends the adapter must mark such a part.
#[rstest::rstest]
#[case::human_answer("human", "user")]
#[case::data("data", "user")]
#[case::assistant_text("assistant", "assistant")]
#[case::provider_activity("activity", "function_call_output")]
#[case::tool_image("image", "user")]
#[case::tool_audio("audio", "user")]
#[tokio::test]
async fn cloud_responses_admit_the_breakpoint_wherever_the_history_ends(
	#[case] end: &str,
	#[case] marked: &str,
) {
	use aidash_domain::{
		context::{Context as RunContext, ContextEvent},
		media::{FileSelection, MediaReference, ModelMedia},
		projection::native::{Envelope, NativeMessage, Source, Trust, native_context},
		provider::{ContentPart, InputFormat, ModelContext, ToolCall},
	};

	// Arrange
	let c = Cloud::new(false).await;
	let audio = end == "audio";
	let media = audio || end == "image";
	let provider = if audio {
		c.responses_provider("audio", "wav")
	} else {
		c.responses_provider("image", "image/png")
	};
	let mut run = RunContext::default();
	run.push(ContextEvent::Assistant {
		epoch: 1,
		calls: vec!["call-1".into()],
		text: String::new(),
		provider_activity: vec![],
		reasoning: None,
	});
	run.push(ContextEvent::Tool {
		call: ToolCall {
			id: "call-1".into(),
			name: "file_read".into(),
			arguments: json!({}),
		},
		result: json!({"status":"completed"}),
		media: media.then(|| {
			Box::new(MediaReference {
				selection: ModelMedia::File(FileSelection {
					file_id: Uuid::new_v4(),
					expected_digest: "digest".into(),
					scope: aidash_domain::capabilities::operations::FileScope::WorkspaceFiles,
					version: 1,
					wav: audio,
				}),
				name: "sample".into(),
				audio,
				unavailable: false,
				format: None,
			})
		}),
	});
	let mut request = Cloud::request();
	request.input_format = InputFormat::Responses;
	request.cache_breakpoints = true;
	if media {
		let key = run.history[1].media().next().unwrap().key;
		request.content_parts = vec![
			ContentPart::Text("sample".into()),
			if audio {
				ContentPart::from_media("audio/wav", b"RIFF0000WAVE".to_vec()).unwrap()
			} else {
				ContentPart::from_media("image/png", b"\x89PNG\r\n\x1a\nfixture".to_vec()).unwrap()
			},
		];
		request.media_anchors = [(key, 0..2)].into();
	}
	let mut native = native_context(&run, &Value::Null);
	let envelope = || Envelope {
		source: Source::Tool,
		provenance: json!({}),
		revision: None,
		trust: Trust::Data,
		content: json!("content"),
	};
	match end {
		"human" => native.history.push(NativeMessage::Human {
			request: envelope(),
			response: json!("yes"),
		}),
		"data" => native.history.push(NativeMessage::Data {
			envelope: envelope(),
			media: vec![],
		}),
		"assistant" => native.history.push(NativeMessage::Assistant {
			text: Some("Continuing.".into()),
			tool_calls: vec![],
			reasoning: None,
		}),
		"activity" => native.history.push(NativeMessage::ProviderActivity {
			items: vec![
				json!({"type":"openrouter:advisor","id":"a1","instance_name":"advisor_0","status":"ok","advice":"observable advice"}),
			],
		}),
		_ => {}
	}
	request.context = ModelContext::Native(native);

	// Act
	let answer =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await,
		))
		.await
		.unwrap();

	// Assert
	assert_eq!(answer.text, "ok");
	let received = c.fixture.provider.responses.lock().unwrap();
	let items = received[0]["input"].as_array().unwrap();
	let (kind, part) = items
		.iter()
		.rev()
		.find_map(|item| {
			let (kind, parts) = match item["type"].as_str() {
				Some("function_call_output") => ("function_call_output", &item["output"]),
				_ => (item["role"].as_str()?, &item["content"]),
			};
			let part = parts
				.as_array()?
				.iter()
				.find(|part| part.get("prompt_cache_breakpoint").is_some())?;
			Some((kind, part))
		})
		.unwrap();
	assert_eq!(kind, marked, "{items:?}");
	assert_eq!(part["type"], "input_text");
	if media {
		// OpenRouter takes what a tool returned in the user message right
		// after its result, once (ADR 0208).
		let result = items
			.iter()
			.position(|item| item["type"] == "function_call_output")
			.unwrap();
		let sent = if audio { "input_audio" } else { "input_image" };
		assert_eq!(items[result + 1]["role"], "user");
		assert_eq!(items[result + 1]["content"][1]["type"], sent);
		assert_eq!(
			received[0]
				.to_string()
				.matches(&format!(r#""type":"{sent}""#))
				.count(),
			1
		);
	}
}

/// A step resends the reasoning of every earlier turn (#942). Each family
/// returns its own shape of a Responses `reasoning` item, and the Provider must
/// receive it unchanged.
#[rstest::rstest]
#[case::gpt(json!({"type":"reasoning","id":"rs-1","status":"completed","summary":[],"encrypted_content":"opaque"}))]
#[case::claude(json!({"type":"reasoning","id":"rs-1","status":"completed","signature":"opaque","content":[{"type":"reasoning_text","text":"I look it up."}]}))]
#[case::gemini(json!({"type":"reasoning","id":"rs-1","status":"completed","content":[{"type":"reasoning_text","text":"I look it up."}],"encrypted_content":"opaque"}))]
#[tokio::test]
async fn cloud_responses_resend_the_reasoning_of_earlier_turns(#[case] item: Value) {
	use aidash_domain::{
		context::{Context as RunContext, ContextEvent},
		projection::native::native_context,
		provider::{InputFormat, ModelContext, ToolCall, reasoning::Reasoning},
	};

	// Arrange
	let c = Cloud::new(false).await;
	let provider = c.responses_provider("image", "image/png");
	let mut run = RunContext::default();
	run.push(ContextEvent::Assistant {
		epoch: 1,
		calls: vec!["call-1".into()],
		text: String::new(),
		provider_activity: vec![],
		reasoning: Some(Reasoning::Responses {
			items: vec![item.clone()],
		}),
	});
	run.push(ContextEvent::Tool {
		call: ToolCall {
			id: "call-1".into(),
			name: "file_read".into(),
			arguments: json!({}),
		},
		result: json!({"status":"completed"}),
		media: None,
	});
	let request = aidash_domain::provider::ModelRequest {
		context: ModelContext::Native(native_context(&run, &Value::Null)),
		input_format: InputFormat::Responses,
		cache_breakpoints: true,
		..Cloud::request()
	};

	// Act
	let answer =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await,
		))
		.await
		.unwrap();

	// Assert
	assert_eq!(answer.text, "ok");
	let received = c.fixture.provider.responses.lock().unwrap();
	let input = received[0]["input"].as_array().unwrap();
	let at = input.iter().position(|sent| *sent == item).unwrap();
	assert_eq!(input[at + 1]["type"], "function_call");
}

/// ADR 0251: one step of a Run over the Responses API, with a marked Stable
/// Prefix and an audio attachment, passes the adapter, the issuer and the
/// Broker, and the Provider receives exactly what the adapter encoded.
#[tokio::test]
async fn cloud_responses_deliver_signed_breakpoints_and_audio() {
	use aidash_domain::{
		context::{Context as RunContext, ContextEvent},
		projection::native::native_context,
		provider::{ContentPart, InputFormat, ModelContext, ToolCall},
	};

	// Arrange
	let c = Cloud::new(false).await;
	let provider = c.responses_provider("audio", "wav");
	let mut run = RunContext::default();
	for (epoch, id) in [(1, "call-1"), (2, "call-2")] {
		run.push(ContextEvent::Assistant {
			epoch,
			calls: vec![id.into()],
			text: String::new(),
			provider_activity: vec![],
			reasoning: None,
		});
		run.push(ContextEvent::Tool {
			call: ToolCall {
				id: id.into(),
				name: "file_read".into(),
				arguments: json!({}),
			},
			result: json!({"status":"completed"}),
			media: None,
		});
	}
	let step = |cache_breakpoints| aidash_domain::provider::ModelRequest {
		context: ModelContext::Native(native_context(&run, &Value::Null)),
		content_parts: vec![ContentPart::Audio {
			format: "wav".into(),
			bytes: b"RIFF0000WAVE".to_vec(),
		}],
		input_format: InputFormat::Responses,
		cache_breakpoints,
		..Cloud::request()
	};

	// Act
	for cache_breakpoints in [true, false] {
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, step(cache_breakpoints), &NoProgress)
						.await
				}
			))
			.await
			.unwrap()
			.text,
			"ok"
		);
	}

	// Assert: the token signs breakpoints for the marked call only.
	let signed: Vec<bool> = c
		.signer
		.claims
		.lock()
		.unwrap()
		.iter()
		.filter(|claims| claims.ops == [Operation::Chat])
		.map(|claims| claims.cache_breakpoints)
		.collect();
	assert_eq!(signed, [true, false]);
	let received = c.fixture.provider.responses.lock().unwrap();
	let [marked, plain] = received.as_slice() else {
		panic!("one Provider call per step: {received:?}");
	};
	let outputs = |body: &Value| -> Vec<Value> {
		body["input"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|item| item["type"] == "function_call_output")
			.map(|item| item["output"].clone())
			.collect()
	};
	let marker = json!({"mode":"explicit"});
	assert_eq!(
		marked["input"][0]["content"][0]["prompt_cache_breakpoint"],
		marker
	);
	let results = outputs(marked);
	assert_eq!(results.len(), 2);
	// Both the previous step's end and this one's are marked on a GPT route.
	for result in &results {
		assert_eq!(result[0]["prompt_cache_breakpoint"], marker);
	}
	assert_eq!(
		marked
			.to_string()
			.matches("prompt_cache_breakpoint")
			.count(),
		3
	);
	assert!(!plain.to_string().contains("prompt_cache_breakpoint"));
	assert!(outputs(plain).iter().all(Value::is_string));
	for body in [marked, plain] {
		assert_eq!(body["prompt_cache_options"], marker);
		assert!(body.to_string().contains(
			r#"{"input_audio":{"data":"UklGRjAwMDBXQVZF","format":"wav"},"type":"input_audio"}"#
		));
	}
}

/// The server signs for it, not the Worker, and only while the answer is still going on.
#[tokio::test]
async fn the_tenants_openrouter_account_pays_for_an_answer_of_the_configurator() {
	let c = Cloud::new(false).await;
	let server = InMemorySigner::new(c.fixture.server_signer.kid().into(), [8; 32]);
	let issuer = CapabilityIssuer::new(
		c.endpoint.clone(),
		"server".into(),
		"environment".into(),
		"byok".into(),
		Arc::new(server),
	)
	.unwrap()
	.for_configurator();
	let access = Arc::new(CredentialAccess {
		keyless: KeylessAccess::default(),
		repository: Arc::new(c.repo.clone()),
		reader: None,
		issuer: Some(Arc::new(issuer)),
	});
	let turn = ConfiguratorTurn {
		session: Uuid::now_v7(),
		message: Uuid::now_v7(),
	};
	let context = Context {
		workspace_id: None,
		run: None,
		turn: Some(turn),
		..c.context.clone()
	};
	let account = context.provider_credential_id.unwrap();
	*c.fixture.authority.2.lock().unwrap() =
		Some((turn.message, LentCredential::Connection(account)));
	let clients = clients(reqwest::Client::new());
	let provider =
		aidash_integrations::inference::provider(clients, c.config(), access, context).unwrap();
	let ask = async || {
		broker_root(async |outside| provider.infer(outside, Cloud::request(), &NoProgress).await)
			.await
	};
	assert_eq!(ask().await.unwrap().text, "ok");
	let bearers = c.fixture.provider.bearer.lock().unwrap().clone();
	let key = format!("Bearer {CANARY}");
	assert!(!bearers.is_empty() && bearers.iter().all(|bearer| *bearer == key));
	assert!(c.signer.claims.lock().unwrap().is_empty());

	*c.fixture.authority.2.lock().unwrap() = None;
	ask().await.unwrap_err();
	assert_eq!(
		c.fixture.provider.bearer.lock().unwrap().len(),
		bearers.len()
	);
}

#[tokio::test]
async fn mint_rechecks_metadata_and_run_pin_but_maintenance_uses_current_local_binding() {
	let c = Cloud::new(false).await;
	let source = AccessSource::Tenant {
		provider: "openrouter".into(),
	};
	let context = c.scoped(CallOperation::Chat);
	let id = context.provider_credential_id.unwrap();
	let original = c.repo.rows.lock().unwrap()[&id].clone();
	for change in 0..9 {
		let mut record = original.clone();
		match change {
			0 => record.tenant_id = Uuid::now_v7().into(),
			1 => record.state = CredentialState::Pending,
			2 => record.state = CredentialState::Revoked,
			3 => record.state = CredentialState::Deleted,
			4 => record.pinned_version = None,
			5 => record.base_url = "http://attacker.invalid".into(),
			6 => {
				record.pinned_version = Some(format!("{}/versions/latest", record.secret_resource))
			}
			7 => record.secret_resource = "projects/other/secrets/foreign".into(),
			8 => record.pinned_version = Some(format!("{}/versions/01", record.secret_resource)),
			_ => unreachable!(),
		}
		c.repo.rows.lock().unwrap().insert(id, record);
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					c.access
						.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
						.await
				},
			))
			.await
			.unwrap_err();
		assert!(!error.to_string().contains(CANARY));
	}
	assert_eq!(c.signer.claims.lock().unwrap().len(), 0);
	assert_eq!(c.fixture.source.reads.load(Ordering::SeqCst), 0);
	c.repo.rows.lock().unwrap().insert(id, original);
	let other = Uuid::now_v7();
	c.repo
		.rows
		.lock()
		.unwrap()
		.insert(other, row(other, TENANT, "3"));
	*c.repo.bindings.lock().unwrap() = vec![Binding {
		tenant_id: TENANT,
		provider: Provider::Openrouter,
		provider_credential_id: Some(other),
		revision: 1,
	}];
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			c.access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		c.signer.claims.lock().unwrap().last().unwrap().credential,
		id
	);
	c.repo.rows.lock().unwrap().insert(id, row(id, TENANT, "2"));
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			c.access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		},
	))
	.await
	.unwrap();
	assert_eq!(c.signer.claims.lock().unwrap().last().unwrap().version, "2");
	for purpose in [
		MaintenancePurpose::MemoryIndexing,
		MaintenancePurpose::MemoryRetrieval,
	] {
		let mut maintenance = c.scoped(CallOperation::Embeddings);
		maintenance.run = None;
		maintenance.maintenance = Some(purpose);
		// Maintenance carries no Run pin; it follows the current local binding.
		maintenance.provider_credential_id = None;
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				c.access
					.resolve(
						outside,
						&maintenance,
						Provider::Openrouter.base_url(),
						&source,
					)
					.await
			},
		))
		.await
		.unwrap();
		assert_eq!(
			c.signer.claims.lock().unwrap().last().unwrap().credential,
			other
		);
		assert!(
			matches!(&c.signer.claims.lock().unwrap().last().unwrap().sub,TokenSubject::Maintenance{workspace_id,..} if *workspace_id==WORKSPACE)
		);
	}
}

#[tokio::test]
async fn expired_capability_is_non_retryable_without_remint_or_key_read() {
	let c = Cloud::new(true).await;
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		c.config(),
		c.access.clone(),
		c.context.clone(),
	)
	.unwrap();
	let mut request = Cloud::request();
	request.instructions = CANARY.into();
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &NoProgress).await,
		))
		.await
		.unwrap_err();
	assert!(matches!(error, aidash_application::Error::Invalid(_)));
	assert!(error.to_string().contains("capability_expired"));
	assert!(!error.to_string().contains(CANARY));
	assert_eq!(c.signer.claims.lock().unwrap().len(), 1);
	assert_eq!(c.broker_calls.load(Ordering::SeqCst), 1);
	assert_eq!(c.fixture.source.reads.load(Ordering::SeqCst), 0);
	assert_eq!(c.fixture.provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reference_maintenance_mints_only_the_embedding_operation() {
	let c = Cloud::new(false).await;
	let id = c.context.provider_credential_id.unwrap();
	*c.repo.bindings.lock().unwrap() = vec![Binding {
		tenant_id: TENANT,
		provider: Provider::Openrouter,
		provider_credential_id: Some(id),
		revision: 1,
	}];
	let mut context = c.scoped(CallOperation::Embeddings);
	context.run = None;
	context.maintenance = Some(MaintenancePurpose::ReferenceIndexing);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			c.access
				.resolve(
					outside,
					&context,
					Provider::Openrouter.base_url(),
					&AccessSource::Tenant {
						provider: "openrouter".into(),
					},
				)
				.await
		},
	))
	.await
	.unwrap();
	let claim = c.signer.claims.lock().unwrap().last().unwrap().clone();
	assert_eq!(
		serde_json::to_value(claim.sub).unwrap(),
		json!({"maintenance":"reference_indexing","workspace_id":WORKSPACE})
	);
	assert_eq!(claim.ops, vec![aidash_capability::Operation::Embeddings]);
}

#[tokio::test]
async fn script_tool_inference_mints_its_own_subject_and_keeps_admitted_credential() {
	let c = Cloud::new(false).await;
	let id = c.context.provider_credential_id.unwrap();
	*c.repo.bindings.lock().unwrap() = vec![Binding {
		tenant_id: TENANT,
		provider: Provider::Openrouter,
		provider_credential_id: Some(id),
		revision: 1,
	}];
	let mut context = c.context.clone();
	context.run = None;
	context.maintenance = Some(MaintenancePurpose::ScriptTool);
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		c.config(),
		c.access.clone(),
		context,
	)
	.unwrap();
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, Cloud::request(), &NoProgress).await,
		))
		.await
		.unwrap();
	assert_eq!(response.text, "ok");
	let claims = c.signer.claims.lock().unwrap();
	assert!(!claims.is_empty());
	assert_eq!(
		claims
			.iter()
			.filter(|claim| claim.ops == [aidash_capability::Operation::Chat])
			.count(),
		1,
	);
	for claim in claims.iter() {
		assert_eq!(
			serde_json::to_value(&claim.sub).unwrap(),
			json!({"maintenance":"script_tool","workspace_id":WORKSPACE})
		);
		assert_eq!(claim.credential, id);
		assert!(claim.provider_tools.is_empty());
		assert!(!claim.cache_breakpoints);
		if claim.ops == [aidash_capability::Operation::Chat] {
			assert_eq!(
				claim.generative_limit(),
				Some(aidash_capability::OutputLimit::Capped(10))
			);
		} else {
			assert_eq!(claim.ops, [aidash_capability::Operation::Discovery]);
			assert_eq!(claim.max_output_tokens, Some(1));
		}
	}
	assert_eq!(c.fixture.provider.chats.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn runless_memory_inference_mints_exact_purposes_and_rebinds_per_call() {
	let c = Cloud::new(false).await;
	let id = c.context.provider_credential_id.unwrap();
	*c.repo.bindings.lock().unwrap() = vec![Binding {
		tenant_id: TENANT,
		provider: Provider::Openrouter,
		provider_credential_id: Some(id),
		revision: 1,
	}];
	for (purpose, expected) in [
		(MaintenancePurpose::MemoryIndexing, "memory_indexing"),
		(MaintenancePurpose::MemoryRetrieval, "memory_retrieval"),
	] {
		let mut context = c.scoped(CallOperation::Embeddings);
		context.run = None;
		context.maintenance = Some(purpose);
		context.provider_credential_id = None;
		c.embed(&context).await;
		let claim = c.signer.claims.lock().unwrap().last().unwrap().clone();
		assert_eq!(
			serde_json::to_value(claim.sub).unwrap(),
			json!({"maintenance":expected,"workspace_id":WORKSPACE})
		);
		assert_eq!(claim.credential, id);
	}
	let replacement = Uuid::now_v7();
	c.repo
		.rows
		.lock()
		.unwrap()
		.insert(replacement, row(replacement, TENANT, "2"));
	c.repo.bindings.lock().unwrap()[0].provider_credential_id = Some(replacement);
	let mut context = c.scoped(CallOperation::Embeddings);
	context.run = None;
	context.maintenance = Some(MaintenancePurpose::MemoryIndexing);
	context.provider_credential_id = None;
	c.embed(&context).await;
	let claim = c.signer.claims.lock().unwrap().last().unwrap().clone();
	assert_eq!(claim.credential, replacement);
	assert_eq!(claim.version, "2");
	assert_eq!(claim.ops, vec![Operation::Embeddings]);
	assert_eq!(c.fixture.provider.calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn keyless_configurations_stay_direct_and_send_no_key() {
	// ADR 0006: no environment source exists; without a Provider Credential the
	// configured endpoint is called without any Authorization header.
	let c = Cloud::new(false).await;
	let mut config = c.config();
	config.provider_credential = None;
	config.endpoint = c.fixture.broker.catalog["openrouter"].clone();
	config.request_timeout_secs = Some(3601);
	let provider = aidash_integrations::inference::provider(
		clients(reqwest::Client::new()),
		config,
		c.access.clone(),
		Context::default(),
	)
	.unwrap();
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, Cloud::request(), &NoProgress).await
		))
		.await
		.unwrap()
		.text,
		"ok"
	);
	let bearers = c.fixture.provider.bearer.lock().unwrap().clone();
	assert!(!bearers.is_empty() && bearers.iter().all(String::is_empty));
	assert_eq!(c.repo.begins.load(Ordering::SeqCst), 0);
	assert_eq!(c.signer.claims.lock().unwrap().len(), 0);
	assert_eq!(c.fixture.source.reads.load(Ordering::SeqCst), 0);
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
