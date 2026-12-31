use super::*;
use crate::inference::{call_context, discovery_context, run_context};
use aidash_application::provider_access::ConfiguratorTurn;
use aidash_capability::{InMemorySigner, PublicKeys, RunSubject, SignError, TurnSubject};
use aidash_domain::provider_credentials::{Provider, State};
use secrecy::ExposeSecret;

/// The answer of the Configurator that `run` would be, with everything else as it was.
fn as_turn(run: &Context) -> Context {
	Context {
		workspace_id: None,
		run: None,
		turn: Some(ConfiguratorTurn {
			session: Uuid::new_v4(),
			message: Uuid::new_v4(),
		}),
		..run.clone()
	}
}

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
		assert_eq!(claims.workspace_id, Some(run.workspace_id.get()));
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

#[tokio::test]
async fn the_server_signs_for_the_configurator_and_for_nothing_else() {
	let signer = Arc::new(InMemorySigner::new("server".into(), [9; 32]));
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let worker = issuer(signer.clone());
	let server = issuer(signer).for_configurator();
	let call = Uuid::new_v4();
	let (run, credential) = request(call);
	let chat = as_turn(&run);
	let turn = chat.turn.unwrap();
	let discovery = discovery_context(&chat, "anthropic/model").unwrap();
	OutsideTx::test_root(async |outside| {
		for (scope, operation) in [(&discovery, Operation::Discovery), (&chat, Operation::Chat)] {
			let access = server.mint(outside, scope, &credential).await.unwrap();
			let now = chrono::Utc::now().timestamp() as u64;
			let token = access.bearer.expose_secret();
			let claims = keys
				.verify_configurator(token, "worker", "test", now)
				.unwrap();
			assert_eq!(
				claims.sub,
				TokenSubject::Configurator(TurnSubject {
					tenant_id: credential.tenant_id,
					session: turn.session,
					turn: turn.message,
					call,
				})
			);
			assert_eq!(claims.workspace_id, None);
			assert_eq!(claims.credential, credential.id);
			assert_eq!(claims.ops, [operation]);
			// Nobody can take it for a call of a Run.
			assert!(keys.verify(token, "worker", "test", now).is_err());
		}

		let maintenance = Context {
			run: None,
			maintenance: Some(Maintenance::ScriptTool),
			inference: run.inference.clone().map(|scope| Inference {
				cache_breakpoints: false,
				extended_cache_ttl: false,
				..scope
			}),
			..run.clone()
		};
		assert!(
			worker
				.mint(outside, &maintenance, &credential)
				.await
				.is_ok()
		);
		let mut unbounded = chat.clone();
		unbounded.inference.as_mut().unwrap().max_output_tokens = None;
		let mut embedding = chat.clone();
		let scope = embedding.inference.as_mut().unwrap();
		scope.operations = vec![Operation::Embeddings];
		(scope.cache_breakpoints, scope.extended_cache_ttl) = (false, false);
		let in_a_workspace = Context {
			workspace_id: run.workspace_id,
			..chat.clone()
		};
		let of_a_run = Context {
			turn: chat.turn,
			..run.clone()
		};
		let unpinned = Context {
			provider_credential_id: None,
			..chat.clone()
		};
		for (issuer, context) in [
			(&server, &run),
			(&server, &maintenance),
			(&server, &unbounded),
			(&server, &embedding),
			(&server, &in_a_workspace),
			(&server, &of_a_run),
			(&server, &unpinned),
			(&worker, &chat),
			(&worker, &of_a_run),
		] {
			assert!(matches!(
				issuer.mint(outside, context, &credential).await,
				Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
			));
		}
	})
	.await;
}

/// The admitted model and the reservation of an answer hold for each of its calls.
#[test]
fn an_answer_keeps_its_model_and_its_call() {
	let (run, _) = request(Uuid::new_v4());
	let turn = as_turn(&run);
	assert!(discovery_context(&turn, "anthropic/other").is_err());
	let mut uncounted = turn.clone();
	uncounted.inference.as_mut().unwrap().call = None;
	assert!(discovery_context(&uncounted, "anthropic/model").is_err());
	let scope = discovery_context(&turn, "anthropic/model").unwrap();
	assert_eq!(scope.inference.unwrap().call, run.inference.unwrap().call);
}
