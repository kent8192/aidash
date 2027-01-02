//! The gateway as a process of its own, which asks the server over HTTP, and the models whose
//! price it knows.
use super::*;
use crate::testing::workspace;
use aidash_domain::ExecutionGeneration;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;

/// A server that gives these answers one after the other, and the gateway that asks it.
async fn facing(store: &Store, answers: Vec<(u16, Value)>) -> (MockServiceWorker, Authority) {
	let server = MockServiceWorker::new();
	let answers = std::sync::Mutex::new(answers.into_iter());
	let route = regex::Regex::new("^/internal/acp/v1/gateway/[0-9a-f-]+$").unwrap();
	server.handle(rest::post(route).respond_with(move |_| {
		let (status, body) = answers.lock().unwrap().next().expect("a planned answer");
		MockResponse::json(body).with_status(status)
	}));
	server.start().await;
	let authority = Authority {
		store: store.clone(),
		server: Some(server.url()),
		client: reqwest::Client::new(),
	};
	(server, authority)
}

/// What the server was asked about `operation`. It takes only a request that proves its sender.
fn asked(server: &MockServiceWorker, store: &Store, operation: OperationId) -> Vec<Value> {
	server
		.all_calls()
		.iter()
		.map(|call| {
			let path = format!("{ROUTES}gateway/{operation}");
			assert_eq!(call.url, path);
			let body = call.body.as_deref().unwrap();
			tokens::verify_service(store, &call.headers[PROOF], &path, body.as_bytes()).unwrap();
			serde_json::from_str(body).unwrap()
		})
		.collect()
}

fn of_a_run(ws: WorkspaceId) -> RunAuthority {
	RunAuthority {
		workspace_id: ws,
		task_id: Uuid::new_v4().into(),
		run_id: Uuid::new_v4().into(),
		generation: ExecutionGeneration::FIRST,
	}
}

#[rstest]
#[case::goes_on(200, json!({"answer": "done"}), "goes on")]
#[case::unauthorized(200, json!({"answer": "unauthorized"}), "unauthorized")]
#[case::forbidden(200, json!({"answer": "forbidden"}), "forbidden")]
#[case::out_of_order(503, json!({"error": "temporarily unavailable"}), "no answer")]
#[tokio::test]
async fn the_gateway_tells_a_refusal_of_the_server_from_its_failure(
	#[case] status: u16,
	#[case] answer: Value,
	#[case] expected: &str,
) {
	let (_db, store, ws, _) = workspace().await;
	let (server, gateway) = facing(&store, vec![(status, answer)]).await;
	let (operation, authority) = (OperationId::from(Uuid::new_v4()), of_a_run(ws));
	let result = gateway
		.external_agent_gateway_active(operation, &authority)
		.await;
	let result = match result {
		Ok(()) => "goes on",
		Err(app::Error::Unauthorized) => "unauthorized",
		Err(app::Error::ForbiddenBecause(ForbiddenReason::NotGranted)) => "forbidden",
		Err(app::Error::Port(_)) => "no answer",
		Err(error) => panic!("{error}"),
	};
	assert_eq!(result, expected);
	assert_eq!(
		asked(&server, &store, operation),
		[json!({"ask": "active", "authority": authority})]
	);
}

#[tokio::test]
async fn no_key_goes_to_another_host_than_the_vendors_and_the_request_costs_nothing() {
	let (_db, store, ws, _) = workspace().await;
	let authority = of_a_run(ws);
	let admitted = json!({
		"answer": "admitted", "tenant_id": Uuid::new_v4(), "authority": authority,
		"payer": {"kind": "connection", "connection_id": Uuid::new_v4()},
		"destination": "proxy.test", "expires_at": Utc::now(),
	});
	let answers = vec![
		(200, admitted.clone()),
		(200, json!({"answer": "done"})),
		(200, admitted),
		(200, json!({"answer": "done"})),
	];
	let (server, gateway) = facing(&store, answers).await;
	let operation = OperationId::from(Uuid::new_v4());
	let attempt = AttemptId::from(Uuid::new_v4());
	let admit = async |call: ModelCall| {
		gateway
			.admit_external_agent_gateway(operation, ModelApi::Anthropic, "the token", call)
			.await
	};
	for call in [ModelCall::Inference(attempt), ModelCall::Lookup] {
		let refused = admit(call).await;
		assert!(matches!(refused, Err(app::Error::Invalid(why)) if why == "secret_unavailable"));
	}
	// An answer to another question admits nothing.
	let confused = admit(ModelCall::Lookup).await;
	assert!(matches!(confused, Err(app::Error::Internal(_))));

	let admission = |attempt: Option<AttemptId>| json!({"ask": "admit", "api": "anthropic", "token": "the token", "attempt": attempt});
	let settlement = json!({
		"ask": "settle", "authority": authority, "attempt": attempt,
		"outcome": {"state": "rejected", "class": "not_dispatched"},
	});
	assert_eq!(
		asked(&server, &store, operation),
		[
			admission(Some(attempt)),
			settlement,
			admission(None),
			admission(None)
		]
	);
}

/// Their price is not that of the vendor's own API.
#[rstest]
#[case::own("openai/gpt-5.5", true)]
#[case::variant("openai/gpt-5.5:free", false)]
#[case::other_vendor("meta-llama/llama-4", false)]
fn only_a_plain_model_of_a_known_vendor_has_a_price(#[case] id: &str, #[case] is_known: bool) {
	let listed: CatalogModel = serde_json::from_value(json!({
		"id": id, "name": "Model", "context_length": 200_000,
		"pricing": {"prompt": "0.000003", "completion": "0.000015"},
		"architecture": {"input_modalities": ["text"], "output_modalities": ["text"]},
	}))
	.unwrap();
	let known = is_known.then(|| Price {
		model: "gpt-5-5".into(),
		input: 3_000_000_000,
		output: 15_000_000_000,
	});
	assert_eq!(price(&listed), known);
}

/// H1: A standalone SelfHosted `egress-gateway` configured with ONLY `AIDASH_PROVIDER_FINGERPRINT_KEY`
/// (and NO `AIDASH_PROVIDER_STORE_MASTER_KEY`) can sign `service_proof` and open per-request
/// `Paid::Subscription` transit tokens sealed by the server, while remaining unable to decrypt any
/// database secret sealed by the server's master key.
#[tokio::test]
async fn standalone_egress_with_fingerprint_key_opens_subscription_transit_without_master_key() {
	use crate::database::test_root;
	use aidash_application::tenants::TenantDirectory as _;
	let (_db, base, ws, _) = workspace().await;
	let fingerprint = SecretString::from("shared-selfhosted-fingerprint-key-at-least-32-bytes");
	let master_file = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(master_file.path(), "33".repeat(32)).unwrap();

	let mut server_store = base.clone();
	crate::identity::configure_store_for_test(
		&mut server_store,
		Some(&json!({
			"store": {"kind": "postgres", "master_key": {"file": master_file.path()}},
		})),
		Some(fingerprint.clone()),
	)
	.unwrap();

	// Standalone egress-gateway has NO `master_key` (`keys` is empty) and ONLY `fingerprint_key`.
	let mut gateway_store = base.clone();
	crate::identity::configure_store_for_test(&mut gateway_store, None, Some(fingerprint)).unwrap();

	let tenant = test_root(async |outside| {
		server_store
			.workspace_tenant(outside, ws)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	// Egress CANNOT seal or open any database credential sealed with the server's master key.
	let db_secret = crypto::seal(
		&server_store,
		tenant,
		"external-agent-login/db-row",
		1,
		&SecretString::from("db-refresh-secret"),
	)
	.unwrap();
	assert!(crypto::open(&gateway_store, &db_secret).is_err());
	assert!(
		crypto::seal(
			&gateway_store,
			tenant,
			"external-agent-login/db-row",
			1,
			&SecretString::from("cannot-seal"),
		)
		.is_err()
	);

	// Server seals an ephemeral subscription bearer in transit; standalone gateway verifies
	// `service_proof` and opens the bearer end-to-end through `Authority::admit_external_agent_gateway`.
	let authority = of_a_run(ws);
	let operation = OperationId::from(Uuid::new_v4());
	let sealed = crypto::seal_gateway_transit(
		&server_store,
		tenant,
		operation,
		&SecretString::from("live-oauth-bearer"),
	)
	.unwrap();
	let admitted = json!({
		"answer": "admitted",
		"tenant_id": tenant,
		"authority": authority,
		"payer": {"kind": "subscription", "access": sealed},
		"destination": "api.anthropic.com",
		"expires_at": Utc::now() + chrono::Duration::minutes(5),
	});
	let (mock_server, gateway) = facing(&gateway_store, vec![(200, admitted)]).await;
	let admission = gateway
		.admit_external_agent_gateway(
			operation,
			ModelApi::Anthropic,
			"op-token",
			ModelCall::Lookup,
		)
		.await
		.unwrap();
	assert_eq!(
		admission.credential.as_ref().unwrap().expose_secret(),
		"live-oauth-bearer"
	);
	assert!(admission.is_subscription);
	assert_eq!(admission.attach, Attach::Bearer);
	// Server verifies the gateway's `service_proof` using the shared derived signing key.
	let _ = asked(&mock_server, &server_store, operation);

	// Wrong operation cannot open another operation's transit envelope.
	let other_op = OperationId::from(Uuid::new_v4());
	assert!(crypto::open_gateway_transit(&gateway_store, other_op, &sealed).is_err());

	// An unkeyed standalone gateway fails startup validation loudly.
	let mut unkeyed = base.clone();
	crate::identity::configure_store_for_test(&mut unkeyed, None, None).unwrap();
	assert!(crypto::require_gateway_transit(&unkeyed).is_err());
}

/// H-R2-04: On SelfHosted PostgreSQL Store, standalone `egress-gateway` (holding ONLY
/// `AIDASH_PROVIDER_FINGERPRINT_KEY`, NO `AIDASH_PROVIDER_STORE_MASTER_KEY`, and NO
/// `connection_broker`) completes `Paid::Connection` admission (Claude/Codex/Antigravity API key)
/// when `server` resolves the key in `answer(Ask::Admit)` and seals it with `gateway_transit`.
#[tokio::test]
async fn standalone_egress_with_fingerprint_key_opens_connection_key_without_master_key() {
	use crate::database::test_root;
	use aidash_application::tenants::TenantDirectory as _;
	let (_db, base, ws, _) = workspace().await;
	let fingerprint = SecretString::from("shared-selfhosted-fingerprint-key-at-least-32-bytes");
	let master_file = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(master_file.path(), "44".repeat(32)).unwrap();

	let mut server_store = base.clone();
	crate::identity::configure_store_for_test(
		&mut server_store,
		Some(&json!({
			"store": {"kind": "postgres", "master_key": {"file": master_file.path()}},
		})),
		Some(fingerprint.clone()),
	)
	.unwrap();

	// Standalone egress-gateway has NO `master_key` and NO `connection_broker`.
	let mut gateway_store = base.clone();
	crate::identity::configure_store_for_test(&mut gateway_store, None, Some(fingerprint)).unwrap();
	assert!(gateway_store.connection_broker.is_none());

	let tenant = test_root(async |outside| {
		server_store
			.workspace_tenant(outside, ws)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let authority = of_a_run(ws);
	let operation = OperationId::from(Uuid::new_v4());
	let connection_id = ConnectionId::from(Uuid::new_v4());
	let sealed = crypto::seal_gateway_transit(
		&server_store,
		tenant,
		operation,
		&SecretString::from("live-google-api-key"),
	)
	.unwrap();
	let admitted = json!({
		"answer": "admitted",
		"tenant_id": tenant,
		"authority": authority,
		"payer": {"kind": "connection", "connection_id": connection_id, "access": sealed},
		"destination": "generativelanguage.googleapis.com",
		"expires_at": Utc::now() + chrono::Duration::minutes(5),
	});
	let (mock_server, gateway) = facing(
		&gateway_store,
		vec![
			(200, admitted),
			(200, json!({"answer": "secret_unavailable"})),
		],
	)
	.await;
	let admission = gateway
		.admit_external_agent_gateway(operation, ModelApi::Google, "op-token", ModelCall::Lookup)
		.await
		.unwrap();
	assert_eq!(admission.authority, authority);
	assert_eq!(
		admission.credential.as_ref().unwrap().expose_secret(),
		"live-google-api-key"
	);
	assert!(!admission.is_subscription);
	assert_eq!(admission.attach, ModelApi::Google.attach());
	// Wire `secret_unavailable` preserves its typed error across HTTP instead of turning into 503.
	let unavailable = gateway
		.admit_external_agent_gateway(operation, ModelApi::Google, "op-token", ModelCall::Lookup)
		.await;
	assert!(matches!(
		unavailable,
		Err(app::Error::Invalid(code)) if code == "secret_unavailable"
	));
	let _ = asked(&mock_server, &server_store, operation);
}
