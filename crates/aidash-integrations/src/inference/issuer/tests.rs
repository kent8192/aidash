use super::*;
use crate::inference::{call_context, discovery_context, run_context};
use aidash_capability::{InMemorySigner, PublicKeys, RunSubject, SignError};
use aidash_domain::provider_credentials::{Provider, State};
use secrecy::ExposeSecret;

fn issuer(signer: Arc<dyn TokenSigner>) -> CapabilityIssuer {
	CapabilityIssuer::new(
		"https://broker.example/api/v1".into(),
		"worker".into(),
		"test".into(),
		"byok".into(),
		signer,
	)
	.unwrap()
}

fn request(call: Uuid) -> (Context, ProviderCredential) {
	let id = Uuid::new_v4();
	let tenant_id = Uuid::new_v4().into();
	let resource = format!("projects/byok/secrets/aidash-test-cred-{id}");
	let config = serde_json::from_value(serde_json::json!({
		"provider":"openrouter","model_id":"anthropic/model","provider_credential":"openrouter",
		"endpoint":"https://openrouter.ai/api/v1","context_window":32768,
		"provider_max_output_tokens":1024,"modalities":["text"],"cost":{},"cache_mode":"explicit"
	}))
	.unwrap();
	let run = aidash_domain::RunAuthority {
		workspace_id: Uuid::new_v4().into(),
		task_id: Uuid::new_v4().into(),
		run_id: Uuid::new_v4().into(),
		generation: aidash_domain::ExecutionGeneration::try_from(17).unwrap(),
	};
	let bound = run_context(
		tenant_id,
		run,
		call.into(),
		Some(id),
		Context::default().data_protection,
		"anthropic/model",
	)
	.unwrap();
	let request = aidash_domain::provider::ModelRequest {
		routing_run: Some(run.run_id.get()),
		max_output_tokens: Some(512),
		cache_breakpoints: true,
		cache_ttl: Some(aidash_domain::provider::cache::ResolvedCacheTtl::OneHour),
		..Default::default()
	};
	let context = call_context(&bound, &config, &request).unwrap();
	let credential = ProviderCredential {
		id,
		tenant_id,
		provider: Provider::Openrouter,
		base_url: Provider::Openrouter.base_url().into(),
		pinned_version: Some(format!("{resource}/versions/19")),
		secret_resource: resource,
		fingerprint: "fixture".into(),
		last4: "1234".into(),
		key_digest: None,
		key_origin: Default::default(),
		state: State::Active,
		created_at: chrono::Utc::now(),
		rotated_at: None,
		revoked_at: None,
		revision: 1,
	};
	(context, credential)
}

#[tokio::test]
async fn broker_authenticates_the_same_run_attempt_for_discovery_and_chat() {
	let signer = Arc::new(InMemorySigner::new("fixture".into(), [7; 32]));
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let issuer = issuer(signer);
	let call = Uuid::new_v4();
	let (context, credential) = request(call);
	let run = context.run.unwrap();
	let expected = TokenSubject::Run(RunSubject {
		tenant_id: credential.tenant_id,
		workspace_id: run.workspace_id.get(),
		task_id: run.task_id.get(),
		run_id: run.run_id.get(),
		execution_generation: 17,
		call,
	});
	let discovery = discovery_context(&context, "anthropic/model").unwrap();
	let mut tokens = vec![];
	for scope in [&discovery, &context] {
		let access =
			OutsideTx::test_root(async |outside| issuer.mint(outside, scope, &credential).await)
				.await
				.unwrap();
		assert_eq!(access.endpoint, "https://broker.example/api/v1");
		assert!(access.keyless.is_none());
		let claims = keys
			.verify(
				access.bearer.expose_secret(),
				"worker",
				"test",
				chrono::Utc::now().timestamp() as u64,
			)
			.unwrap();
		assert_eq!(claims.sub, expected);
		assert_eq!(claims.tenant_id, credential.tenant_id);
		assert_eq!(claims.workspace_id, run.workspace_id.get());
		assert_eq!(claims.credential, credential.id);
		assert_eq!(claims.version, "19");
		assert_eq!(claims.data_protection, DataProtectionRequirement::Zdr);
		tokens.push(claims);
	}
	assert_ne!(tokens[0].jti, tokens[1].jti);
	assert_eq!(tokens[0].ops, [Operation::Discovery]);
	assert_eq!(tokens[0].max_output_tokens, Some(1));
	assert!(!tokens[0].cache_breakpoints);
	assert_eq!(tokens[1].ops, [Operation::Chat]);
	assert_eq!(tokens[1].generative_limit(), Some(OutputLimit::Capped(512)));
	assert!(tokens[1].extended_cache_ttl);
}

struct Unavailable;
#[async_trait::async_trait]
impl TokenSigner for Unavailable {
	fn kid(&self) -> &str {
		"offline"
	}
	async fn sign(&self, _: &[u8]) -> std::result::Result<[u8; 64], SignError> {
		Err(SignError)
	}
}

#[tokio::test]
async fn mismatched_grants_are_refused_before_signing_and_signer_failure_returns_no_access() {
	let issuer = issuer(Arc::new(Unavailable));
	let (valid, credential) = request(Uuid::new_v4());
	let mut wrong_run = valid.clone();
	wrong_run.run.as_mut().unwrap().workspace_id = Uuid::new_v4().into();
	let mut missing_call = valid.clone();
	missing_call.inference.as_mut().unwrap().call = None;
	assert!(discovery_context(&missing_call, "anthropic/model").is_err());
	assert!(discovery_context(&valid, "anthropic/other").is_err());
	let mut wrong_pin = credential.clone();
	wrong_pin.pinned_version = Some(format!("{}/versions/latest", credential.secret_resource));
	let mut other_tenant = credential.clone();
	other_tenant.tenant_id = Uuid::new_v4().into();
	// A Configurator's turn has no Workspace that a token could name.
	let mut no_workspace = valid.clone();
	no_workspace.workspace_id = None;
	no_workspace.run = None;
	OutsideTx::test_root(async |outside| {
		for (context, row) in [
			(&wrong_run, &credential),
			(&missing_call, &credential),
			(&valid, &wrong_pin),
			(&valid, &other_tenant),
			(&no_workspace, &credential),
		] {
			assert!(matches!(
				issuer.mint(outside, context, row).await,
				Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
			));
		}
		assert!(matches!(
			issuer.mint(outside, &valid, &credential).await,
			Err(Error::Unavailable(_))
		));
	})
	.await;
}
