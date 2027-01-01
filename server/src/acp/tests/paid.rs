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
	let pod = runner.next(&store, &[]).await;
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
	let pod = runner.next(&store, &[]).await;
	let header = aidash_domain::external_agent::GATEWAY_HEADER;
	let token = pod.job.job.gateway.clone().unwrap().headers[header].clone();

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

	// One process is the server and the gateway, and no other origin is configured.
	let mut single = store.clone();
	single.runner = Some(Runner::without_external_agents());
	let gateway = gateway::authority(single.clone()).await.unwrap();
	let attempt = AttemptId::from(Uuid::new_v4());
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
