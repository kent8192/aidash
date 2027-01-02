//! Turns that a Connection pays for: who gets its key, and what a refused key does.
use super::*;
use crate::{
	http::{Actor, Request},
	identity::TestBroker,
};
use aidash_application::registry::ConnectionState;
use aidash_capability::workspace_secret::SecretSubject;
use aidash_domain::{ForbiddenReason, ids::ConnectionId};
use secrecy::ExposeSecret;

/// The one Connection of the Tenant, with its state.
async fn connection(store: &Store, ws: WorkspaceId) -> (ConnectionId, ConnectionState) {
	state(store, ws, |state, _| {
		let connection = state.registry.connections.values().next().unwrap();
		Ok((connection.id(), connection.state))
	})
	.await
}

/// Only the vendor's word about the key takes it out of use.
#[rstest]
#[case::rejected("api_key_rejected", ConnectionState::NeedsReconnection)]
#[case::signed_out("authentication_required", ConnectionState::NeedsReconnection)]
#[case::overloaded("service_unavailable", ConnectionState::Active)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_the_vendor_refuses_waits_for_an_administrator(
	#[case] reason: &str,
	#[case] expected: ConnectionState,
) {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next_turn(&store, &[]).await;
	assert_eq!(connection(&store, ws).await.1, ConnectionState::Active);

	let failed = json!({
		"reply": {"status": "failed", "reason": reason, "prompt_queued": false},
		"write_back_failed": [],
	});
	let (status, answer) = pod.post("complete", failed).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
	assert_eq!(connection(&store, ws).await.1, expected);
	runner.end(&pod);
	let (_, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::WaitingForOperation);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gateway_gets_the_key_or_the_way_to_the_broker_that_has_it() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next_turn(&store, &[]).await;
	let header = aidash_domain::external_agent::GATEWAY_HEADER;
	let token = pod.gateway().headers[header].clone();

	let tenant = test_root(async |outside| tenant_of(&store, outside, ws).await).await;
	let (connection, _) = connection(&store, ws).await;
	let id = connection.to_string();
	let actor = Actor {
		person,
		subject: "owner".into(),
		email: None,
		run: None,
		script: None,
	};
	let request = Request {
		method: "POST".into(),
		path: String::new(),
		headers: Default::default(),
		body: json!({"credential": "the-vendor-key"}).to_string().into(),
		query: Default::default(),
	};
	test_root(async |outside| {
		let path = ["connections", id.as_str(), "secret"];
		crate::identity::handle(&store, outside, &actor, tenant, &path, &request)
			.await
			.unwrap();
	})
	.await;

	// Without an Egress gateway / ACP enabled, gateway authority is disabled (`None`) so
	// ordinary Egress starts without transit keys and refuses all ACP gateway routes closed
	// (ADR 0295 OA7, M-R2-09).
	let mut no_gateway = store.clone();
	no_gateway.runner = Some(Runner::without_external_agents());
	assert!(gateway::authority(no_gateway).await.unwrap().is_none());
	let attempt = AttemptId::from(Uuid::new_v4());

	// One process is the server and the gateway with an active gateway profile.
	let single = store.clone();
	let gateway = gateway::local(single.clone());
	let admitted = gateway
		.admit_external_agent_gateway(
			pod.operation,
			ModelApi::Anthropic,
			&token,
			ModelCall::Inference(attempt),
		)
		.await
		.unwrap();
	let key = admitted
		.credential
		.as_ref()
		.map(ExposeSecret::expose_secret);
	assert_eq!(key, Some("the-vendor-key"));
	assert!(admitted.route.is_none());
	assert_eq!(
		(admitted.tenant_id, admitted.authority.workspace_id),
		(tenant, ws)
	);
	let authority = admitted.authority;
	gateway
		.external_agent_gateway_active(pod.operation, &authority)
		.await
		.unwrap();
	// The answer of the vendor got lost.
	gateway
		.settle_external_agent_gateway(pod.operation, &authority, attempt, &UsageOutcome::Unknown)
		.await
		.unwrap();
	let charge = state(&store, ws, move |state, _| {
		Ok(state.reservations[&attempt].charge())
	})
	.await;
	assert_eq!(charge, Charge::Unknown);

	// Where a broker keeps the keys, the gateway learns only how to reach it.
	let mut single = single;
	let base = "https://broker.test/v1/forward";
	let broker = TestBroker::install(&mut single, tenant, base);
	let admitted = gateway::local(single)
		.admit_external_agent_gateway(
			pod.operation,
			ModelApi::Anthropic,
			&token,
			ModelCall::Lookup,
		)
		.await
		.unwrap();
	assert!(admitted.credential.is_none());
	assert_eq!(admitted.route.unwrap().base.as_str(), base);
	{
		let calls = broker.calls.lock().unwrap();
		let [(of, paid_by, call)] = &calls[..] else {
			panic!("{} calls", calls.len());
		};
		assert_eq!((*of, *paid_by), (tenant, connection));
		assert_eq!(call.destination.origin, "https://api.anthropic.com");
		assert_eq!(call.destination.path_prefix, "/");
		assert_eq!(call.methods, ["GET", "POST"]);
		assert_eq!(call.attach.header(), "x-api-key");
		assert!(matches!(
			&call.subject,
			SecretSubject::Run(run) if run.run_id == authority.run_id.get()
		));
	}

	state(&store, ws, move |state, now| {
		state.stop_task(task, person, now)
	})
	.await;
	let refused = gateway
		.external_agent_gateway_active(pod.operation, &authority)
		.await;
	assert!(matches!(
		refused,
		Err(app::Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
	runner.end(&pod);
	tokio::time::timeout(PATIENCE, worker)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap();
}

/// H-R2-04: Full end-to-end SelfHosted PostgreSQL Store Connection test across real `server`
/// (with `master_key` + `fingerprint_key`) and real standalone `egress-gateway` (with ONLY
/// `fingerprint_key`, NO `master_key`, NO `connection_broker`). Proves `server` resolves the DB
/// secret inside `Ask::Admit` and seals it with `gateway_transit`, while standalone `egress`
/// cannot decrypt the DB secret directly yet succeeds on `admit_external_agent_gateway`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_selfhosted_gateway_admits_real_connection_without_master_key() {
	let (_db, base, ws, person) = workspace().await;
	let fingerprint =
		secrecy::SecretString::from("shared-selfhosted-fingerprint-key-at-least-32-bytes");
	let master_file = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(master_file.path(), "55".repeat(32)).unwrap();

	let mut server_store = base.clone();
	crate::identity::configure_store_for_test(
		&mut server_store,
		Some(&json!({
			"store": {"kind": "postgres", "master_key": {"file": master_file.path()}},
		})),
		Some(fingerprint.clone()),
	)
	.unwrap();
	let runner = FakeRunner::start().await;
	server_store.runner = Some(runner.runner.clone());

	let mut gateway_store = base.clone();
	crate::identity::configure_store_for_test(&mut gateway_store, None, Some(fingerprint)).unwrap();
	assert!(gateway_store.connection_broker.is_none());

	let _task = visited(&server_store, ws, person).await;
	let worker = work(&server_store, ws);
	let pod = runner.next_turn(&server_store, &[]).await;
	let header = aidash_domain::external_agent::GATEWAY_HEADER;
	let token = pod.gateway().headers[header].clone();

	let tenant = test_root(async |outside| tenant_of(&server_store, outside, ws).await).await;
	let (conn_id, _) = connection(&server_store, ws).await;
	let actor = Actor {
		person,
		subject: "owner".into(),
		email: None,
		run: None,
		script: None,
	};
	let secret_req = Request {
		method: "POST".into(),
		path: String::new(),
		headers: Default::default(),
		body: json!({"credential": "selfhosted-real-api-key"})
			.to_string()
			.into(),
		query: Default::default(),
	};
	test_root(async |outside| {
		let id_str = conn_id.to_string();
		let path = ["connections", id_str.as_str(), "secret"];
		crate::identity::handle(&server_store, outside, &actor, tenant, &path, &secret_req)
			.await
			.unwrap();
		// Standalone gateway MUST NOT be able to decrypt the Connection directly from PostgreSQL.
		assert!(
			crate::identity::credential(
				&gateway_store,
				outside,
				tenant,
				conn_id,
				"api.anthropic.com",
			)
			.await
			.is_err()
		);
	})
	.await;

	// Serve `/internal/acp/v1/gateway/{op}` using `server_store` on a real local HTTP server.
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let serve_store = server_store.clone();
	let server_task = tokio::spawn(async move {
		let (stream, _) = listener.accept().await.unwrap();
		let io = hyper_util::rt::TokioIo::new(stream);
		let service =
			hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
				let store = serve_store.clone();
				async move {
					let (parts, body) = req.into_parts();
					let op_str = parts.uri.path().rsplit('/').next().unwrap();
					let op: OperationId = op_str.parse().unwrap();
					let resp = crate::acp::gateway::serve(store, &parts, op, &[], body)
						.await
						.unwrap();
					Ok::<_, std::convert::Infallible>(resp)
				}
			});
		let _ = hyper::server::conn::http1::Builder::new()
			.serve_connection(io, service)
			.await;
	});

	// Standalone gateway admits the Connection over HTTP using ONLY `fingerprint_key`.
	let gateway = gateway::remote(gateway_store, format!("http://{addr}"));
	let admitted = gateway
		.admit_external_agent_gateway(
			pod.operation,
			ModelApi::Anthropic,
			&token,
			ModelCall::Lookup,
		)
		.await
		.unwrap();
	assert_eq!(
		admitted.credential.as_ref().unwrap().expose_secret(),
		"selfhosted-real-api-key"
	);
	assert!(!admitted.is_subscription);
	assert_eq!(admitted.attach, ModelApi::Anthropic.attach());
	drop(gateway);
	server_task.abort();
	runner.end(&pod);
	let _ = tokio::time::timeout(PATIENCE, worker).await;
}
