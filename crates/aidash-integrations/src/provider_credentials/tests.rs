use super::*;
use serde_json::json;
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}
async fn serve(app: axum::Router) -> (String, Server) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	(
		url,
		Server(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		})),
	)
}
#[rstest::rstest]
#[case(200, Some(10), false, false)]
#[case(200, None, false, true)]
#[case(401, None, true, false)]
#[case(403, None, true, false)]
#[case(503, None, true, false)]
#[case(429, None, true, false)]
#[tokio::test]
async fn validation_classifies_rejections_and_never_returns_upstream_key_material(
	#[case] status: u16,
	#[case] limit: Option<u64>,
	#[case] rejected: bool,
	#[case] warned: bool,
) {
	use axum::{
		Json, Router,
		http::{HeaderMap, StatusCode},
		routing::get,
	};
	let app = Router::new().route(
		"/key",
		get(move |headers: HeaderMap| async move {
			assert_eq!(headers["authorization"], "Bearer canary-key-for-validation");
			(
				StatusCode::from_u16(status).unwrap(),
				Json(json!({"data":{"limit":limit},"error":"canary-key-for-validation"})),
			)
		}),
	);
	let (url, _server) = serve(app).await;
	let validator = OpenRouterKeyValidator {
		client: reqwest::Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.build()
			.unwrap(),
	};
	let result = validator
		.validate_at(
			&format!("{url}/key"),
			&SecretString::from("canary-key-for-validation"),
		)
		.await;
	assert_eq!(result.is_err(), rejected);
	match result {
		Ok(v) => assert_eq!(!v.warnings.is_empty(), warned),
		Err(e) => {
			assert!(!e.to_string().contains("canary-key-for-validation"));
			if status == 503 || status == 429 {
				assert!(matches!(e, Error::ProviderRejected { status: 503, .. }));
			} else {
				assert!(matches!(e, Error::Invalid(_)));
			}
		}
	}
}

#[test]
fn v1_store_reads_independent_key_check_and_plan_ciphertexts_only_under_the_original_pin() {
	use aidash_application::provider_credentials::KeyCheck;
	use aidash_domain::WorkspaceId;
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use uuid::Uuid;

	// Interoperability fixture sealed independently with the Node.js crypto module.
	let key = CredentialKey::parse(&SecretString::from("42".repeat(32))).unwrap();
	let mut row = KeyCheck {
		key_id: "9f4644f9e080a4d761a67a032026dedd".into(),
		check_nonce: [1; 12],
		check_ciphertext: STANDARD
			.decode(
				"3uD/h6MzugpQsnAsCejdvf+WCwPqbzKc/atekGaMqOoM4hb0r6/eYlxZhZmQLDRzfJY+PIGwD9BwvkGZ3g==",
			)
			.unwrap(),
		created_at: chrono::Utc::now(),
	};
	key.verify(&row).unwrap();
	row.check_ciphertext[0] ^= 1;
	assert!(key.verify(&row).is_err());
	let workspace = WorkspaceId::new(Uuid::from_u128(1));
	let resource = "aidash-store/plan-connections/00000000-0000-0000-0000-000000000002";
	let sealed = SealedVersion {
		nonce: [2; 12],
		ciphertext: STANDARD
			.decode("oUT0pN6jYQvnIIDGnHafI68iCD5v+26wrFvpoyk=")
			.unwrap(),
	};
	let token = key.open_version(workspace, resource, 42, &sealed).unwrap();
	let mut fresh = key.seal_version(workspace, resource, 42, &token).unwrap();
	for version in [&sealed, &fresh] {
		assert_eq!(
			key.open_version(workspace, resource, 42, version)
				.unwrap()
				.expose_secret(),
			"fixture-token"
		);
		assert!(
			key.open_version(Uuid::from_u128(3).into(), resource, 42, version)
				.is_err()
		);
		assert!(key.open_version(workspace, "another", 42, version).is_err());
		assert!(key.open_version(workspace, resource, 43, version).is_err());
	}
	fresh.ciphertext[0] ^= 1;
	assert!(key.open_version(workspace, resource, 42, &fresh).is_err());
}
