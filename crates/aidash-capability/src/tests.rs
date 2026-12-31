use super::*;
use crate::jws::{Header, encode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::ExposeSecret;

pub(crate) const TENANT: TenantId = TenantId::new(Uuid::from_u128(9));

pub(crate) fn run_subject() -> RunSubject {
	RunSubject {
		tenant_id: TENANT,
		workspace_id: Uuid::from_u128(10),
		task_id: Uuid::from_u128(11),
		run_id: Uuid::from_u128(12),
		execution_generation: 1,
		call: Uuid::from_u128(13),
	}
}

fn claims() -> Claims {
	Claims {
		provider_tools: vec![],
		data_protection: Default::default(),
		iss: "worker".into(),
		aud: "environment".into(),
		iat: 100,
		exp: 160,
		jti: Uuid::new_v4(),
		kid: "kms/versions/1".into(),
		tenant_id: TENANT,
		workspace_id: Some(Uuid::from_u128(10)),
		provider: "openrouter".into(),
		credential: Uuid::new_v4(),
		version: "1".into(),
		sub: TokenSubject::Run(run_subject()),
		ops: vec![Operation::Chat],
		model: "author/model".into(),
		output_limit: None,
		max_output_tokens: Some(100),
		cache_breakpoints: false,
		extended_cache_ttl: false,
	}
}
#[tokio::test]
async fn verifies_and_rejects_each_claim_failure() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let token = mint(&claims(), &signer).await.unwrap();
	assert_eq!(
		keys.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap()
			.model,
		"author/model"
	);
	assert_eq!(
		keys.verify(token.expose_secret(), "worker", "other", 100)
			.unwrap_err(),
		Failure::Audience
	);
	assert_eq!(
		keys.verify(token.expose_secret(), "worker", "environment", 160)
			.unwrap_err(),
		Failure::Expired
	);
	assert_eq!(
		PublicKeys::default()
			.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap_err(),
		Failure::UnknownKid
	);
	let mut wrong_keys = PublicKeys::default();
	wrong_keys.insert(
		signer.kid().into(),
		InMemorySigner::new(signer.kid().into(), [8; 32]).public_key(),
	);
	assert_eq!(
		wrong_keys
			.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap_err(),
		Failure::InvalidSignature
	);
	for (change, expected) in [
		(0, Failure::Workspace),
		(1, Failure::Credential),
		(2, Failure::Operation),
		(3, Failure::Model),
		(4, Failure::ClaimViolation),
		(5, Failure::Workspace),
		(6, Failure::Credential),
		(7, Failure::ClaimViolation),
		(8, Failure::Tenant),
		(9, Failure::Tenant),
	] {
		let mut value = claims();
		match change {
			0 => value.workspace_id = Some(Uuid::nil()),
			1 => value.credential = Uuid::nil(),
			2 => value.ops.clear(),
			3 => value.model = "author/../model".into(),
			4 => value.exp = 161,
			5 => {
				value.sub = TokenSubject::Maintenance {
					maintenance: Maintenance::MemoryIndexing,
					workspace_id: Uuid::from_u128(11),
				}
			}
			6 => value.version = "latest".into(),
			7 => value.iat = 101,
			8 => value.tenant_id = Uuid::nil().into(),
			9 => value.tenant_id = Uuid::from_u128(8).into(),
			_ => unreachable!(),
		}
		let token = mint(&value, &signer).await.unwrap();
		assert_eq!(
			keys.verify(token.expose_secret(), "worker", "environment", 100)
				.unwrap_err(),
			expected
		);
	}
}

#[tokio::test]
async fn cache_breakpoint_authority_round_trips_and_is_omitted_when_unset() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let mut granted = claims();
	granted.cache_breakpoints = true;
	for (value, wire) in [(claims(), None), (granted, Some(true))] {
		assert_eq!(
			serde_json::to_value(&value)
				.unwrap()
				.get("cache_breakpoints"),
			wire.map(serde_json::Value::Bool).as_ref(),
			"tokens without the authority keep today's wire shape"
		);
		let token = mint(&value, &signer).await.unwrap();
		let verified = keys
			.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap();
		assert_eq!(verified.cache_breakpoints, wire.is_some());
	}
}

#[tokio::test]
async fn an_omitted_cache_claim_confers_no_authority() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	// No `cache_breakpoints` key.
	let mut payload = serde_json::to_value(claims()).unwrap();
	assert!(
		payload
			.as_object_mut()
			.unwrap()
			.remove("cache_breakpoints")
			.is_none()
	);
	let header = Header {
		alg: "EdDSA".into(),
		typ: TOKEN_TYPE.into(),
		kid: signer.kid().into(),
	};
	let input = format!("{}.{}", encode(&header).unwrap(), encode(&payload).unwrap());
	let signature = signer.sign(input.as_bytes()).await.unwrap();
	let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature));
	let verified = keys.verify(&token, "worker", "environment", 100).unwrap();
	assert!(!verified.cache_breakpoints);
}

#[tokio::test]
async fn signed_output_authority_is_explicit_unambiguous_and_operation_specific() {
	use serde_json::json;
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let mut initial = serde_json::to_value(claims()).unwrap();
	initial.as_object_mut().unwrap().remove("max_output_tokens");
	for (fields, expected) in [
		(
			json!({"max_output_tokens":42}),
			Some(OutputLimit::Capped(42)),
		),
		(
			json!({"output_limit":{"capped":42}}),
			Some(OutputLimit::Capped(42)),
		),
		(
			json!({"output_limit":"model_default"}),
			Some(OutputLimit::ModelDefault),
		),
		(json!({}), None),
		(json!({"max_output_tokens":0}), None),
		(json!({"max_output_tokens":null}), None),
		(json!({"output_limit":null}), None),
		(json!({"output_limit":{"model_default":null}}), None),
		(json!({"output_limit":"unknown"}), None),
		(json!({"output_limit":{"capped":0}}), None),
		(json!({"output_limit":{"capped":10,"other":1}}), None),
		(
			json!({"output_limit":"model_default","max_output_tokens":42}),
			None,
		),
		(
			json!({"output_limit":"model_default","max_output_tokens":null}),
			None,
		),
		(
			json!({"output_limit":{"capped":42},"max_output_tokens":42}),
			None,
		),
		(
			json!({"ops":["discovery"],"output_limit":"model_default"}),
			None,
		),
		(
			json!({"ops":["embeddings"],"output_limit":{"capped":1}}),
			None,
		),
		(
			json!({"ops":["decision"],"output_limit":"model_default"}),
			None,
		),
	] {
		let mut payload = initial.clone();
		payload
			.as_object_mut()
			.unwrap()
			.extend(fields.as_object().unwrap().clone());
		let token = jws::mint(&payload, TOKEN_TYPE, signer.kid(), &signer)
			.await
			.unwrap();
		let verified = keys.verify(token.expose_secret(), "worker", "environment", 100);
		if let Some(expected) = expected {
			assert_eq!(
				verified.unwrap().generative_limit(),
				Some(expected),
				"{fields}"
			);
		} else {
			assert!(verified.is_err(), "{fields}");
		}
	}
}

#[tokio::test]
async fn script_tool_subject_round_trips_only_single_question_or_discovery_scope() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let subject =
		serde_json::json!({"maintenance":"script_tool","workspace_id":Uuid::from_u128(10)});
	let subject: TokenSubject = serde_json::from_value(subject).unwrap();
	for (operation, max_output_tokens) in [(Operation::Chat, 100), (Operation::Discovery, 1)] {
		let mut value = claims();
		value.sub = subject.clone();
		value.ops = vec![operation];
		value.max_output_tokens = Some(max_output_tokens);
		let token = mint(&value, &signer).await.unwrap();
		let verified = keys
			.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap();
		assert_eq!(verified.sub, subject);
		assert_eq!(verified.ops, vec![operation]);
		assert_eq!(
			serde_json::to_value(verified.sub).unwrap(),
			serde_json::json!({"maintenance":"script_tool","workspace_id":Uuid::from_u128(10)})
		);
	}
	for operations in [
		vec![Operation::Embeddings],
		vec![Operation::Chat, Operation::Discovery],
	] {
		let mut value = claims();
		value.sub = subject.clone();
		value.ops = operations;
		let token = mint(&value, &signer).await.unwrap();
		assert_eq!(
			keys.verify(token.expose_secret(), "worker", "environment", 100)
				.unwrap_err(),
			Failure::Operation,
		);
	}
	for (change, expected) in [
		(0, Failure::Workspace),
		(1, Failure::ClaimViolation),
		(2, Failure::ClaimViolation),
		(3, Failure::ClaimViolation),
		(4, Failure::ClaimViolation),
	] {
		let mut value = claims();
		value.sub = subject.clone();
		match change {
			0 => value.workspace_id = Some(Uuid::from_u128(11)),
			1 => value.provider_tools.push(ProviderTool {
				tool_type: "openrouter:web_search".into(),
				parameters_digest: format!("sha256:{}", "0".repeat(64)),
				max_tool_calls: 1,
			}),
			2 => {
				value.max_output_tokens = None;
				value.output_limit = Some(OutputLimit::ModelDefault);
			}
			3 => {
				value.ops = vec![Operation::Discovery];
				value.max_output_tokens = Some(2);
			}
			4 => value.cache_breakpoints = true,
			_ => unreachable!(),
		}
		let token = mint(&value, &signer).await.unwrap();
		assert_eq!(
			keys.verify(token.expose_secret(), "worker", "environment", 100)
				.unwrap_err(),
			expected,
		);
	}
}

#[tokio::test]
async fn maintenance_subject_records_purpose_separately_from_operation() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	for (purpose, wire) in [
		(Maintenance::ReferenceIndexing, "reference_indexing"),
		(Maintenance::MemoryIndexing, "memory_indexing"),
		(Maintenance::MemoryRetrieval, "memory_retrieval"),
	] {
		let mut value = claims();
		value.sub = TokenSubject::Maintenance {
			maintenance: purpose,
			workspace_id: Uuid::from_u128(10),
		};
		value.ops = vec![Operation::Embeddings];
		let token = mint(&value, &signer).await.unwrap();
		let verified = keys
			.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap();
		assert_eq!(verified.sub, value.sub);
		assert_eq!(verified.ops, vec![Operation::Embeddings]);
		assert_eq!(
			serde_json::to_value(&verified.sub).unwrap(),
			serde_json::json!({"maintenance": wire, "workspace_id": Uuid::from_u128(10)})
		);
		// Paid model work such as Dreaming must be attributed to a Run.
		value.ops = vec![Operation::Chat];
		let token = mint(&value, &signer).await.unwrap();
		assert!(matches!(
			keys.verify(token.expose_secret(), "worker", "environment", 100),
			Err(Failure::Operation)
		));
	}
	// Even a correctly signed token cannot use the obsolete call-kind subjects.
	for obsolete in [
		"memory_embedding",
		"memory_model",
		"memory_retention",
		"memory_reflection",
	] {
		let mut value = serde_json::to_value(claims()).unwrap();
		value["sub"] =
			serde_json::json!({"maintenance": obsolete, "workspace_id": Uuid::from_u128(10)});
		let header = Header {
			alg: "EdDSA".into(),
			typ: TOKEN_TYPE.into(),
			kid: signer.kid().into(),
		};
		let input = format!("{}.{}", encode(&header).unwrap(), encode(&value).unwrap());
		let signature = signer.sign(input.as_bytes()).await.unwrap();
		let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature));
		assert_eq!(
			keys.verify(&token, "worker", "environment", 100)
				.unwrap_err(),
			Failure::InvalidSignature
		);
	}
}
#[tokio::test]
async fn enforces_jws_format_and_key_binding() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut value = claims();
	value.kid = "other".into();
	assert!(mint(&value, &signer).await.is_err());
	let keys = PublicKeys::default();
	for token in ["", "a.b.c.d", "eyJhbGciOiJub25lIn0.e30."] {
		assert_eq!(
			keys.verify(token, "worker", "environment", 100)
				.unwrap_err(),
			Failure::InvalidSignature
		);
	}
}

#[test]
fn a_public_key_pem_yields_its_raw_bytes_and_nothing_else_does() {
	use ed25519_dalek::pkcs8::{EncodePublicKey, spki::der::pem::LineEnding};
	let key = InMemorySigner::new("kid".into(), [9; 32]).public_key();
	let pem = key.to_public_key_pem(LineEnding::LF).unwrap();
	assert_eq!(public_key_bytes(&pem).unwrap(), key.to_bytes());
	assert!(public_key_bytes("not a key").is_err());
	assert!(
		public_key_bytes("-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n").is_err()
	);
}

#[tokio::test]
async fn a_run_grant_requires_its_tenant_workspace_task_and_positive_generation() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let original = run_subject();
	for (subject, expected) in [
		(
			RunSubject {
				tenant_id: Uuid::new_v4().into(),
				..original
			},
			Failure::Tenant,
		),
		(
			RunSubject {
				workspace_id: Uuid::new_v4(),
				..original
			},
			Failure::Workspace,
		),
		(
			RunSubject {
				task_id: Uuid::nil(),
				..original
			},
			Failure::ClaimViolation,
		),
		(
			RunSubject {
				execution_generation: 0,
				..original
			},
			Failure::ClaimViolation,
		),
		(
			RunSubject {
				execution_generation: -1,
				..original
			},
			Failure::ClaimViolation,
		),
	] {
		let mut value = claims();
		value.sub = TokenSubject::Run(subject);
		let token = mint(&value, &signer).await.unwrap();
		assert_eq!(
			keys.verify(token.expose_secret(), "worker", "environment", 100)
				.unwrap_err(),
			expected
		);
	}
}

#[tokio::test]
async fn the_same_resource_and_version_are_private_to_the_tenant() {
	let source = InMemoryKeyMaterialSource::default();
	source.insert(TENANT, "service".into(), "2".into(), "first".into());
	let other = TenantId::new(Uuid::new_v4());
	assert!(matches!(
		source.access(other, "service", "2").await,
		Err(KeyMaterialError::Unavailable)
	));
	source.insert(other, "service".into(), "2".into(), "second".into());
	for (id, expected) in [(TENANT, "first"), (other, "second")] {
		let secret = source.access(id, "service", "2").await.unwrap();
		assert_eq!(secret.expose_secret(), expected);
	}
}

#[tokio::test]
async fn extended_cache_ttl_requires_breakpoints_and_is_omitted_when_false() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());

	let base = claims();
	let encoded = serde_json::to_value(&base).unwrap();
	assert!(encoded.get("extended_cache_ttl").is_none());

	let mut without_breakpoints = claims();
	without_breakpoints.extended_cache_ttl = true;
	let invalid_token = mint(&without_breakpoints, &signer).await.unwrap();
	assert_eq!(
		keys.verify(invalid_token.expose_secret(), "worker", "environment", 100)
			.unwrap_err(),
		Failure::ClaimViolation
	);

	let mut valid = claims();
	valid.cache_breakpoints = true;
	valid.extended_cache_ttl = true;
	let valid_token = mint(&valid, &signer).await.unwrap();
	let verified = keys
		.verify(valid_token.expose_secret(), "worker", "environment", 100)
		.unwrap();
	assert!(verified.extended_cache_ttl);
}

#[tokio::test]
async fn provider_tools_authority_is_bound_to_one_run_inference_operation() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let mut value = claims();
	value.ops = vec![Operation::Chat];
	value.provider_tools.push(ProviderTool {
		tool_type: "openrouter:web_search".into(),
		parameters_digest: format!("sha256:{}", "a".repeat(64)),
		max_tool_calls: 3,
	});
	let token = mint(&value, &signer).await.unwrap();
	let verified = keys
		.verify(token.expose_secret(), "worker", "environment", 100)
		.unwrap();
	assert_eq!(
		verified.provider_tools[0].parameters_digest,
		value.provider_tools[0].parameters_digest
	);
	value.ops.push(Operation::Discovery);
	let token = mint(&value, &signer).await.unwrap();
	assert!(
		keys.verify(token.expose_secret(), "worker", "environment", 100)
			.is_err()
	);
	value.ops = vec![Operation::Chat];
	value.sub = TokenSubject::Maintenance {
		maintenance: Maintenance::ScriptTool,
		workspace_id: Uuid::from_u128(10),
	};
	let token = mint(&value, &signer).await.unwrap();
	assert!(
		keys.verify(token.expose_secret(), "worker", "environment", 100)
			.is_err()
	);
}

fn turn_subject() -> TurnSubject {
	TurnSubject {
		tenant_id: TENANT,
		session: Uuid::from_u128(20),
		turn: Uuid::from_u128(21),
		call: Uuid::from_u128(22),
	}
}

/// What the server signs for an answer of the Tenant Configurator.
fn turn_claims() -> Claims {
	Claims {
		iss: "server".into(),
		workspace_id: None,
		sub: TokenSubject::Configurator(turn_subject()),
		cache_breakpoints: true,
		..claims()
	}
}

#[tokio::test]
async fn the_configurator_asks_in_no_workspace_and_one_bounded_question_at_a_time() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let mut discovery = turn_claims();
	discovery.ops = vec![Operation::Discovery];
	discovery.max_output_tokens = Some(1);
	for value in [turn_claims(), discovery] {
		assert!(
			serde_json::to_value(&value)
				.unwrap()
				.get("workspace_id")
				.is_none()
		);
		let token = mint(&value, &signer).await.unwrap();
		let verified = keys
			.verify_configurator(token.expose_secret(), "server", "environment", 100)
			.unwrap();
		assert_eq!(verified.sub, value.sub);
		assert_eq!(verified.workspace_id, None);
	}
	type Change = fn(&mut Claims);
	let of = |subject| TokenSubject::Configurator(subject);
	let subjects = [
		(
			TurnSubject {
				tenant_id: Uuid::new_v4().into(),
				..turn_subject()
			},
			Failure::Tenant,
		),
		(
			TurnSubject {
				session: Uuid::nil(),
				..turn_subject()
			},
			Failure::ClaimViolation,
		),
		(
			TurnSubject {
				turn: Uuid::nil(),
				..turn_subject()
			},
			Failure::ClaimViolation,
		),
		(
			TurnSubject {
				call: Uuid::nil(),
				..turn_subject()
			},
			Failure::ClaimViolation,
		),
	]
	.map(|(subject, expected)| {
		(
			Claims {
				sub: of(subject),
				..turn_claims()
			},
			expected,
		)
	});
	let changes: [(Change, Failure); 6] = [
		(
			|value| value.workspace_id = Some(Uuid::from_u128(10)),
			Failure::Workspace,
		),
		(
			|value| value.ops = vec![Operation::Embeddings],
			Failure::Operation,
		),
		(
			|value| value.ops = vec![Operation::Chat, Operation::Discovery],
			Failure::Operation,
		),
		(
			|value| {
				value.max_output_tokens = None;
				value.output_limit = Some(OutputLimit::ModelDefault);
			},
			Failure::ClaimViolation,
		),
		(
			|value| value.ops = vec![Operation::Discovery],
			Failure::ClaimViolation,
		),
		(
			|value| {
				value.provider_tools = vec![ProviderTool {
					tool_type: "openrouter:web_search".into(),
					parameters_digest: format!("sha256:{}", "a".repeat(64)),
					max_tool_calls: 1,
				}];
			},
			Failure::ClaimViolation,
		),
	];
	let changed = changes.map(|(change, expected)| {
		let mut value = turn_claims();
		change(&mut value);
		(value, expected)
	});
	for (value, expected) in subjects.into_iter().chain(changed) {
		let token = mint(&value, &signer).await.unwrap();
		assert_eq!(
			keys.verify_configurator(token.expose_secret(), "server", "environment", 100)
				.unwrap_err(),
			expected
		);
	}
}

#[tokio::test]
async fn neither_process_can_sign_what_only_the_other_may() {
	let signer = InMemorySigner::new("kms/versions/1".into(), [7; 32]);
	let mut keys = PublicKeys::default();
	keys.insert(signer.kid().into(), signer.public_key());
	let maintenance = Claims {
		sub: TokenSubject::Maintenance {
			maintenance: Maintenance::MemoryIndexing,
			workspace_id: Uuid::from_u128(10),
		},
		ops: vec![Operation::Embeddings],
		..claims()
	};
	for of_the_worker in [claims(), maintenance] {
		let token = mint(&of_the_worker, &signer).await.unwrap();
		let token = token.expose_secret();
		assert!(keys.verify(token, "worker", "environment", 100).is_ok());
		assert_eq!(
			keys.verify_configurator(token, "worker", "environment", 100)
				.unwrap_err(),
			Failure::ClaimViolation
		);
	}
	let token = mint(&turn_claims(), &signer).await.unwrap();
	assert_eq!(
		keys.verify(token.expose_secret(), "server", "environment", 100)
			.unwrap_err(),
		Failure::ClaimViolation
	);
	// Without a Workspace, a Run is no better.
	let nowhere = Claims {
		workspace_id: None,
		..claims()
	};
	let token = mint(&nowhere, &signer).await.unwrap();
	assert_eq!(
		keys.verify(token.expose_secret(), "worker", "environment", 100)
			.unwrap_err(),
		Failure::Workspace
	);
}

#[test]
fn one_key_never_speaks_for_two_processes() {
	let key = |seed| InMemorySigner::new("unused".into(), [seed; 32]).public_key();
	let keys = |named: &[(&str, u8)]| {
		let mut keys = PublicKeys::default();
		for (kid, seed) in named {
			keys.insert((*kid).into(), key(*seed));
		}
		keys
	};
	let worker = keys(&[("worker/1", 1), ("worker/2", 2)]);
	assert!(worker.is_disjoint(&keys(&[("server/1", 3)])));
	assert!(!worker.is_disjoint(&keys(&[("worker/2", 3)])));
	assert!(!worker.is_disjoint(&keys(&[("server/1", 3), ("server/2", 2)])));
}
