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

const TENANT: TenantId = TenantId::new(Uuid::from_u128(17));
const WORKSPACE: Uuid = Uuid::from_u128(18);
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
	assert!(name.ends_with(&format!("-{TENANT}/versions/1")));
	let bytes = if mode == "sealed" {
		aidash_capability::workspace_secret::sealed::seal(&["api.example.com".into()], CANARY)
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
		source
			.access(TENANT, &secret, "1")
			.await
			.unwrap()
			.expose_secret(),
		CANARY
	);
	for mode in ["name", "checksum", "denied", "oversize"] {
		*s.api.mode.lock().await = mode.into();
		let error = source.access(TENANT, &secret, "1").await.unwrap_err();
		assert!(!error.to_string().contains(CANARY));
	}
	let before = s.api.calls.load(Ordering::SeqCst);
	assert!(
		source
			.access(Uuid::nil().into(), &secret, "1")
			.await
			.is_err()
	);
	for (resource, version) in [
		(secret.replace("test", "other"), "1"),
		(secret.clone(), "latest"),
		(format!("{secret}/../../escape"), "1"),
	] {
		assert!(source.access(TENANT, &resource, version).await.is_err());
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), before);
}
#[tokio::test]
async fn workspace_secret_source_reads_only_sealed_tsec_resources() {
	use aidash_capability::workspace_secret::{SealedSecretSource, sealed};
	let s = server().await;
	*s.api.mode.lock().await = "sealed".into();
	let mut source = SecretManagerWorkspaceSecretSource::new(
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
	let bytes = source.access(TENANT, &secret, "1").await.unwrap();
	let opened = sealed::open(&bytes).unwrap();
	let destination = aidash_capability::workspace_secret::Destination {
		origin: "https://api.example.com".into(),
		path_prefix: "/".into(),
	};
	assert_eq!(
		opened.value_for(&destination).unwrap().expose_secret(),
		CANARY
	);
	assert_eq!(opened.hosts(), ["api.example.com"]);
	let webhook = format!(
		"projects/1234/secrets/aidash-test-tsec-webhook-{}",
		Uuid::new_v4()
	);
	assert!(source.access(TENANT, &webhook, "1").await.is_ok());
	for mode in ["name", "checksum", "denied", "disabled", "outage"] {
		*s.api.mode.lock().await = mode.into();
		let error = source.access(TENANT, &secret, "1").await.unwrap_err();
		assert!(!error.to_string().contains(CANARY));
	}
	let before = s.api.calls.load(Ordering::SeqCst);
	assert!(
		source
			.access(Uuid::nil().into(), &secret, "1")
			.await
			.is_err()
	);
	for (resource, version) in [
		(secret.replace("test", "other"), "1"),
		(secret.clone(), "latest"),
		(format!("{secret}/../../escape"), "1"),
	] {
		assert!(source.access(TENANT, &resource, version).await.is_err());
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
		let error = source.access(TENANT, &secret, "1").await.unwrap_err();
		assert_eq!(matches!(error, KeyMaterialError::Unavailable), unavailable);
		assert!(!error.to_string().contains(CANARY));
	}
	assert_eq!(s.api.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn worker_audience_fits_the_bootstrap_service_account_name() {
	let configuration = |audience: String| {
		aidash_integrations::inference::CapabilityIssuer::new(
			"https://broker.example/api/v1".into(),
			"worker".into(),
			audience,
			"app".into(),
			Arc::new(InMemorySigner::new(KID.into(), [7; 32])),
		)
	};
	assert!(configuration("a".repeat(16)).is_ok());
	assert!(configuration("a".repeat(17)).is_err());
}

#[test]
fn worker_endpoint_requires_https_outside_literal_loopback() {
	let configuration = |endpoint: &str| {
		aidash_integrations::inference::CapabilityIssuer::new(
			endpoint.into(),
			"worker".into(),
			"test".into(),
			"app".into(),
			Arc::new(InMemorySigner::new(KID.into(), [7; 32])),
		)
	};
	for endpoint in [
		"https://broker.example/api/v1",
		"http://127.0.0.1:8080/api/v1",
		"http://[::1]:8080/api/v1",
	] {
		configuration(endpoint).unwrap();
	}
	for endpoint in [
		"http://broker.example/api/v1",
		"http://localhost:8080/api/v1",
		"http://10.0.0.5/api/v1",
	] {
		assert!(configuration(endpoint).is_err(), "{endpoint}");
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
#[case::requested("anthropic/claude-fixture", true, false, true)]
#[case::not_requested("anthropic/claude-fixture", false, false, true)]
#[case::extended("anthropic/claude-fixture", true, true, true)]
#[case::unsupported("openai/gpt-6", true, true, false)]
#[case::without_markers("anthropic/claude-fixture", false, true, false)]
#[tokio::test]
async fn issuer_copies_the_cache_breakpoint_request_into_the_signed_claims(
	#[case] model: &str,
	#[case] requested: bool,
	#[case] extended: bool,
	#[case] allowed: bool,
) {
	use aidash_application::provider_access::{Context, Inference, Operation, TokenIssuer};
	use aidash_domain::provider_credentials::{Provider, ProviderCredential, State};
	// Arrange
	let id = uuid::Uuid::from_u128(100);
	let resource = format!("projects/app/secrets/aidash-test-cred-{id}");
	let credential = ProviderCredential {
		id,
		tenant_id: TENANT,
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
		tenant_id: TENANT,
		workspace_id: Some(WORKSPACE.into()),
		run: Some(aidash_domain::RunAuthority {
			workspace_id: WORKSPACE.into(),
			task_id: Uuid::from_u128(6).into(),
			run_id: Uuid::from_u128(7).into(),
			generation: aidash_domain::ExecutionGeneration::try_from(2).unwrap(),
		}),
		provider_credential_id: Some(id),
		inference: Some(Inference {
			provider_tools: vec![],
			model: model.into(),
			operations: vec![Operation::Chat],
			max_output_tokens: Some(64),
			cache_breakpoints: requested,
			extended_cache_ttl: extended,
			call: Some(Uuid::from_u128(8)),
		}),
		..Default::default()
	};
	let s = server().await;
	let mut signer = KmsTokenSigner::new(KID.into(), Arc::new(Tokens::default())).unwrap();
	signer.base = s.base.clone();
	let issuer = aidash_integrations::inference::CapabilityIssuer::new(
		"https://broker.example/api/v1".into(),
		"worker".into(),
		"test".into(),
		"app".into(),
		Arc::new(AuditedSigner(Arc::new(signer))),
	)
	.unwrap();
	// Act
	let access = aidash_application::OutsideTx::test_root(async |outside| {
		issuer.mint(outside, &context, &credential).await
	})
	.await;
	// Assert
	if !allowed {
		let err = access.unwrap_err();
		assert!(
			matches!(
				err,
				aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope
				)
			),
			"{err:?}"
		);
		return;
	}
	let access = access.unwrap();
	let mut keys = aidash_capability::PublicKeys::default();
	keys.insert(
		KID.into(),
		InMemorySigner::new(KID.into(), [7; 32]).public_key(),
	);
	let now = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap()
		.as_secs();
	let claims = keys
		.verify(access.bearer.expose_secret(), "worker", "test", now)
		.unwrap();
	assert_eq!(
		claims.sub,
		aidash_capability::TokenSubject::Run(aidash_capability::RunSubject {
			tenant_id: TENANT,
			workspace_id: WORKSPACE,
			task_id: Uuid::from_u128(6),
			run_id: Uuid::from_u128(7),
			execution_generation: 2,
			call: Uuid::from_u128(8),
		})
	);
	assert_eq!(claims.cache_breakpoints, requested);
	assert_eq!(claims.extended_cache_ttl, extended);
	let payload = access.bearer.expose_secret().split('.').nth(1).unwrap();
	let payload: serde_json::Value = serde_json::from_slice(
		&base64::engine::general_purpose::URL_SAFE_NO_PAD
			.decode(payload)
			.unwrap(),
	)
	.unwrap();
	assert_eq!(payload.get("cache_breakpoints").is_some(), requested);
	assert_eq!(payload.get("extended_cache_ttl").is_some(), extended);
}
