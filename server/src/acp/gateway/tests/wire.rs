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
		"connection_id": Uuid::new_v4(), "destination": "proxy.test", "expires_at": Utc::now(),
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
