// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_capability::InMemorySigner;
use axum::{
	Json, Router,
	extract::{Request, State},
	http::StatusCode,
	response::{IntoResponse, Response},
};
use std::sync::atomic::{AtomicUsize, Ordering};

const KID: &str =
	"projects/app/locations/us-central1/keyRings/broker/cryptoKeys/capability/cryptoKeyVersions/1";
const CANARY: &str = "canary-material-should-never-be-in-errors";
#[derive(Default)]
struct Tokens(AtomicUsize);
#[async_trait]
impl AccessTokenSource for Tokens {
	async fn token(&self) -> Result<SecretString, SignError> {
		self.0.fetch_add(1, Ordering::SeqCst);
		Ok("metadata-oauth".into())
	}
}
struct Api {
	mode: Mutex<String>,
	calls: AtomicUsize,
}
async fn handle(State(api): State<Arc<Api>>, request: Request) -> Response {
	api.calls.fetch_add(1, Ordering::SeqCst);
	let path = request.uri().path().to_owned();
	let mode = api.mode.lock().await.clone();
	if path.ends_with("/token") {
		assert_eq!(request.headers()["Metadata-Flavor"], "Google");
		return (
			[("Metadata-Flavor", "Google")],
			Json(
				serde_json::json!({"access_token":"metadata-oauth","token_type":"Bearer","expires_in":3600}),
			),
		)
			.into_response();
	}
	assert_eq!(request.headers()["Authorization"], "Bearer metadata-oauth");
	if mode == "denied" {
		return (StatusCode::FORBIDDEN, CANARY).into_response();
	}
	if mode == "disabled" {
		return (
			StatusCode::BAD_REQUEST,
			Json(
				serde_json::json!({"error":{"code":400,"status":"FAILED_PRECONDITION","message":CANARY}}),
			),
		)
			.into_response();
	}
	if mode == "outage" {
		return (StatusCode::SERVICE_UNAVAILABLE, CANARY).into_response();
	}
	if mode == "oversize" {
		return "x".repeat(65_537).into_response();
	}
	if path.ends_with(":asymmetricSign") {
		let body = axum::body::to_bytes(request.into_body(), 8192)
			.await
			.unwrap();
		let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
		assert!(value.get("digest").is_none());
		let input = STANDARD.decode(value["data"].as_str().unwrap()).unwrap();
		assert_eq!(value["dataCrc32c"], crc32c::crc32c(&input).to_string());
		let signature = InMemorySigner::new(KID.into(), [7; 32])
			.sign(&input)
			.await
			.unwrap();
		return Json(serde_json::json!({"name":if mode=="name" {"wrong"} else {KID},"signature":STANDARD.encode(signature),
			"signatureCrc32c":if mode=="checksum" {"0".into()} else {crc32c::crc32c(&signature).to_string()},"verifiedDataCrc32c":mode!="verified"})).into_response();
	}
	let name = path.trim_start_matches("/v1/").trim_end_matches(":access");
	let bytes = if mode == "sealed" {
		aidash_capability::tenant_secret::sealed::seal(&["api.example.com".into()], CANARY)
			.unwrap()
			.to_vec()
	} else {
		CANARY.as_bytes().to_vec()
	};
	Json(serde_json::json!({"name":if mode=="name" {"wrong"} else {name},"payload":{"data":STANDARD.encode(&bytes),
		"dataCrc32c":if mode=="checksum" {"0".into()} else {crc32c::crc32c(&bytes).to_string()}}})).into_response()
}
struct Server {
	base: String,
	api: Arc<Api>,
	task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
	fn drop(&mut self) {
		self.task.abort();
	}
}
async fn server() -> Server {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}/v1", listener.local_addr().unwrap());
	let api = Arc::new(Api {
		mode: Mutex::new("ok".into()),
		calls: AtomicUsize::new(0),
	});
	let router = Router::new().fallback(handle).with_state(api.clone());
	let task = tokio::spawn(async move {
		axum::serve(listener, router).await.unwrap();
	});
	Server { base, api, task }
}
#[tokio::test]
async fn kms_signs_raw_input_and_verifies_response_integrity_without_retry() {
	let s = server().await;
	let tokens = Arc::new(Tokens::default());
	let mut signer = KmsTokenSigner::new(KID.into(), tokens.clone()).unwrap();
	signer.base = s.base.clone();
	let signature = signer.sign(b"header.claims").await.unwrap();
	assert_eq!(
		signature,
		InMemorySigner::new(KID.into(), [7; 32])
			.sign(b"header.claims")
			.await
			.unwrap()
	);
	for mode in ["name", "checksum", "verified", "denied"] {
		*s.api.mode.lock().await = mode.into();
		assert_eq!(
			signer.sign(b"header.claims").await.unwrap_err().to_string(),
			"Capability Token signing unavailable"
		);
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), 5);
	assert_eq!(tokens.0.load(Ordering::SeqCst), 5);
}
#[tokio::test]
async fn secret_manager_reads_only_pinned_environment_resources_and_redacts_errors() {
	let s = server().await;
	let mut source = SecretManagerKeyMaterialSource::new(
		"1234",
		"aidash-test-cred-",
		Arc::new(Tokens::default()),
	)
	.unwrap();
	source.base = s.base.clone();
	let secret = format!(
		"projects/1234/secrets/aidash-test-cred-{}",
		uuid::Uuid::from_u128(100)
	);
	assert_eq!(
		source.access(&secret, "1").await.unwrap().expose_secret(),
		CANARY
	);
	for mode in ["name", "checksum", "denied", "oversize"] {
		*s.api.mode.lock().await = mode.into();
		let error = source.access(&secret, "1").await.unwrap_err();
		assert!(!error.to_string().contains(CANARY));
	}
	let before = s.api.calls.load(Ordering::SeqCst);
	for (resource, version) in [
		(secret.replace("test", "other"), "1"),
		(secret.clone(), "latest"),
		(format!("{secret}/../../escape"), "1"),
	] {
		assert!(source.access(&resource, version).await.is_err());
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), before);
}
#[tokio::test]
async fn tenant_secret_source_reads_only_sealed_tsec_resources() {
	use aidash_capability::tenant_secret::{SealedSecretSource, sealed};
	let s = server().await;
	*s.api.mode.lock().await = "sealed".into();
	let mut source = SecretManagerTenantSecretSource::new(
		"1234",
		"aidash-test-tsec-",
		Arc::new(Tokens::default()),
	)
	.unwrap();
	source.base = s.base.clone();
	let secret = format!(
		"projects/1234/secrets/aidash-test-tsec-{}",
		uuid::Uuid::from_u128(100)
	);
	let bytes = source.access(&secret, "1").await.unwrap();
	let opened = sealed::open(&bytes).unwrap();
	assert_eq!(opened.value.expose_secret(), CANARY);
	assert_eq!(opened.hosts, ["api.example.com"]);
	for mode in ["name", "checksum", "denied", "disabled", "outage"] {
		*s.api.mode.lock().await = mode.into();
		let error = source.access(&secret, "1").await.unwrap_err();
		assert!(!error.to_string().contains(CANARY));
	}
	let before = s.api.calls.load(Ordering::SeqCst);
	for (resource, version) in [
		(secret.replace("test", "other"), "1"),
		(secret.clone(), "latest"),
		(format!("{secret}/../../escape"), "1"),
	] {
		assert!(source.access(&resource, version).await.is_err());
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), before);
}
#[tokio::test]
async fn disabled_secret_versions_are_permanent_while_store_outages_are_retryable() {
	let s = server().await;
	let mut source = SecretManagerKeyMaterialSource::new(
		"1234",
		"aidash-test-cred-",
		Arc::new(Tokens::default()),
	)
	.unwrap();
	source.base = s.base.clone();
	let secret = format!(
		"projects/1234/secrets/aidash-test-cred-{}",
		uuid::Uuid::from_u128(100)
	);
	for (mode, unavailable) in [("disabled", true), ("outage", false)] {
		*s.api.mode.lock().await = mode.into();
		let error = source.access(&secret, "1").await.unwrap_err();
		assert_eq!(matches!(error, KeyMaterialError::Unavailable), unavailable);
		assert!(!error.to_string().contains(CANARY));
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn worker_audience_fits_the_bootstrap_service_account_name() {
	let mut configuration = issuer::WorkerConfiguration {
		endpoint: "https://broker.example/api/v1".into(),
		issuer: "worker".into(),
		audience: "a".repeat(16),
		kid: KID.into(),
	};
	configuration.validate().unwrap();
	configuration.audience.push('a');
	assert!(configuration.validate().is_err());
}

#[test]
fn worker_endpoint_requires_https_outside_literal_loopback() {
	let configuration = |endpoint: &str| issuer::WorkerConfiguration {
		endpoint: endpoint.into(),
		issuer: "worker".into(),
		audience: "test".into(),
		kid: KID.into(),
	};
	for endpoint in [
		"https://broker.example/api/v1",
		"http://127.0.0.1:8080/api/v1",
		"http://[::1]:8080/api/v1",
	] {
		configuration(endpoint).validate().unwrap();
	}
	for endpoint in [
		"http://broker.example/api/v1",
		"http://localhost:8080/api/v1",
		"http://10.0.0.5/api/v1",
	] {
		assert!(configuration(endpoint).validate().is_err(), "{endpoint}");
	}
}

#[tokio::test]
async fn metadata_token_is_cached_and_requires_google_response_header() {
	let s = server().await;
	let mut tokens = MetadataTokenSource::new().unwrap();
	tokens.url = format!("{}/token", s.base);
	assert_eq!(
		tokens.token().await.unwrap().expose_secret(),
		"metadata-oauth"
	);
	tokens.token().await.unwrap();
	assert_eq!(s.api.calls.load(Ordering::SeqCst), 1);
}
#[test]
fn production_constructors_reject_resource_traversal_and_latest_versions() {
	for kid in [
		"https://attacker.invalid",
		"projects/app/locations/us-central1/keyRings/broker/cryptoKeys/capability/cryptoKeyVersions/latest",
		"projects/../locations/us-central1/keyRings/broker/cryptoKeys/capability/cryptoKeyVersions/1",
	] {
		assert!(KmsTokenSigner::new(kid.into(), Arc::new(Tokens::default())).is_err());
	}
	assert!(
		SecretManagerKeyMaterialSource::new(
			"project-id",
			"aidash-test-cred-",
			Arc::new(Tokens::default())
		)
		.is_err()
	);
}

#[rstest::rstest]
#[case::requested(true)]
#[case::not_requested(false)]
#[tokio::test]
async fn issuer_copies_the_cache_breakpoint_request_into_the_signed_claims(
	#[case] requested: bool,
) {
	use aidash_application::provider_access::{Context, Inference, Operation, TokenIssuer};
	use aidash_domain::provider_credentials::{Provider, ProviderCredential, State};
	// Arrange
	let id = uuid::Uuid::from_u128(100);
	let resource = format!("projects/app/secrets/aidash-test-cred-{id}");
	let credential = ProviderCredential {
		id,
		tenant: "tenant-a".into(),
		provider: Provider::Openrouter,
		base_url: Provider::Openrouter.base_url().into(),
		secret_resource: resource.clone(),
		pinned_version: Some(format!("{resource}/versions/3")),
		fingerprint: String::new(),
		last4: String::new(),
		key_digest: None,
		key_origin: Default::default(),
		state: State::Active,
		created_at: chrono::Utc::now(),
		rotated_at: None,
		revoked_at: None,
		revision: 1,
	};
	let context = Context {
		tenant: "tenant-a".into(),
		run: Some(uuid::Uuid::from_u128(7)),
		inference: Some(Inference {
			provider_tools: vec![],
			model: "anthropic/claude-fixture".into(),
			operations: vec![Operation::Chat],
			max_output_tokens: Some(64),
			cache_breakpoints: requested,
			extended_cache_ttl: false,
			call: None,
			hosts: vec![],
		}),
		..Default::default()
	};
	let signer = Arc::new(InMemorySigner::new(KID.into(), [7; 32]));
	let issuer = issuer::CapabilityIssuer::new(
		issuer::WorkerConfiguration {
			endpoint: "https://broker.example/api/v1".into(),
			issuer: "worker".into(),
			audience: "test".into(),
			kid: KID.into(),
		},
		"app".into(),
		signer.clone(),
	)
	.unwrap();
	// Act
	let access =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| issuer.mint(outside, &context, &credential).await,
		))
		.await
		.unwrap();
	// Assert
	let mut keys = aidash_capability::PublicKeys::default();
	keys.insert(KID.into(), signer.public_key());
	let now = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs();
	let claims = keys
		.verify(access.bearer.expose_secret(), "worker", "test", now)
		.unwrap();
	assert_eq!(claims.cache_breakpoints, requested);
	let payload = access.bearer.expose_secret().split('.').nth(1).unwrap();
	let payload: serde_json::Value = serde_json::from_slice(
		&base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(payload)
			.unwrap(),
	)
	.unwrap();
	assert_eq!(payload.get("cache_breakpoints").is_some(), requested);
}

#[tokio::test]
async fn capability_issuer_signs_extended_cache_ttl_only_on_anthropic_routes() {
	let credential = ProviderCredential {
		id: uuid::Uuid::from_u128(1),
		tenant: "tenant-a".into(),
		provider: aidash_domain::provider_credentials::Provider::Openrouter,
		secret_resource: "projects/p/secrets/aidash-test-cred-00000000-0000-0000-0000-000000000001"
			.into(),
		version:
			"projects/p/secrets/aidash-test-cred-00000000-0000-0000-0000-000000000001/versions/1"
				.into(),
		fingerprint: String::new(),
		last4: String::new(),
		key_digest: None,
		key_origin: Default::default(),
		state: State::Active,
		created_at: chrono::Utc::now(),
		rotated_at: None,
		revoked_at: None,
		revision: 1,
	};
	let signer = Arc::new(InMemorySigner::new(KID.into(), [7; 32]));
	let issuer = issuer::CapabilityIssuer::new(
		issuer::WorkerConfiguration {
			endpoint: "https://broker.example/api/v1".into(),
			issuer: "worker".into(),
			audience: "test".into(),
			kid: KID.into(),
		},
		"app".into(),
		signer.clone(),
	)
	.unwrap();

	let anthropic = Context {
		tenant: "tenant-a".into(),
		run: Some(uuid::Uuid::from_u128(7)),
		inference: Some(Inference {
			provider_tools: vec![],
			model: "anthropic/claude-fixture".into(),
			operations: vec![Operation::Chat],
			max_output_tokens: Some(64),
			cache_breakpoints: true,
			extended_cache_ttl: true,
			call: None,
			hosts: vec![],
		}),
		..Default::default()
	};
	let access =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| issuer.mint(outside, &anthropic, &credential).await,
		))
		.await
		.unwrap();
	let mut keys = aidash_capability::PublicKeys::default();
	keys.insert(KID.into(), signer.public_key());
	let now = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs();
	let claims = keys
		.verify(access.bearer.expose_secret(), "worker", "test", now)
		.unwrap();
	assert!(claims.extended_cache_ttl);

	let mut non_anthropic = anthropic;
	non_anthropic.inference.as_mut().unwrap().model = "openai/gpt-6".into();
	let err = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| issuer.mint(outside, &non_anthropic, &credential).await,
	))
	.await
	.unwrap_err();
	assert!(
		matches!(err, aidash_application::Error::Invalid(_)),
		"{err:?}"
	);
}
