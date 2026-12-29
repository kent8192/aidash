// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_application::{
	ports::WorkspaceRepository, sign_in::Repository as _, workspaces::create_shared,
};
use aidash_capability::connection::ConnectionOperation;
use aidash_domain::{
	ConnectionScope, identity::dashboard::SignIn, ids::IdentityId, workspace::WorkspaceSlug,
};
use aidash_enterprise_server::provider_credentials::{WorkspaceBroker, WorkspaceCalls};
use aidash_gcp::capability::connections::ConnectionCallsAdapter;
use aidash_server::{
	database::scope::DatabaseScope,
	http::Request as ServerRequest,
	identity::ConnectionBroker,
	models::{CredentialStoreResources as Resource, WorkspaceConnections as Connection},
};
use chrono::Utc;

fn request(method: &str, body: Value) -> ServerRequest {
	ServerRequest {
		method: method.into(),
		body: serde_json::to_vec(&body).unwrap().into(),
		path: String::new(),
		headers: Default::default(),
		query: Default::default(),
	}
}

async fn setup(
	store: &aidash_server::Store,
	outside: &mut OutsideTx,
	h: &Harness,
	endpoint: &str,
) -> (IdentityId, WorkspaceId, Arc<FakeStore>, WorkspaceBroker) {
	let at = Utc::now();
	let owner = store
		.identify(
			outside,
			&SignIn {
				issuer: "https://issuer.test".into(),
				subject: Uuid::new_v4().to_string(),
				auth_time: at,
				verified_email: None,
				display_name: None,
			},
			at,
		)
		.await
		.unwrap()
		.id
		.into();
	let ws = create_shared(
		outside,
		store,
		owner,
		WorkspaceSlug::parse(Uuid::new_v4().to_string()).unwrap(),
		"Shared".into(),
		at,
	)
	.await
	.unwrap()
	.id;
	let manager = Arc::new(FakeStore {
		workspace_id: ws,
		..h.store.clone()
	});
	let oauth = ConnectionCallsAdapter::with_signer(
		endpoint,
		SecretIssuerConfiguration {
			issuer: "aidash-server".into(),
			audience: AUDIENCE.into(),
			kid: KID.into(),
		},
		h.signer.clone(),
	)
	.unwrap();
	let broker = WorkspaceBroker::new(
		store,
		manager.clone(),
		Some(WorkspaceCalls {
			secrets: h.adapter.clone(),
			oauth: Arc::new(oauth),
		}),
		Some("workspace-fingerprint-key-of-at-least-32-bytes".into()),
	)
	.unwrap();

	(owner, ws, manager, broker)
}

#[tokio::test]
async fn managed_connections_bind_the_owners_secret_and_never_return_its_value() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	test_root(async |outside| {
		let (owner, ws, manager, broker) = setup(store, outside, &h, &h.broker_base).await;
		let put = request(
			"PUT",
			json!({"value":VALUE,"expected_revision":0,"hosts":[HTTP_HOST]}),
		);
		let path = ["secrets", "tool"];
		assert!(
			broker
				.manage(outside, Uuid::new_v4().into(), ws, &path, &put)
				.await
				.is_err()
		);
		let response = broker
			.manage(outside, owner, ws, &path, &put)
			.await
			.unwrap();
		let metadata: Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(metadata["revision"], 1);
		assert!(!metadata.to_string().contains(VALUE));
		assert!(
			broker
				.manage(outside, owner, ws, &path, &put)
				.await
				.is_err()
		);
		let create = request(
			"POST",
			json!({"name":"search","provider":"http","secret":"tool",
			"operations":["POST"],"destinations":[format!("{HTTP_HOST}:443")]}),
		);
		let response = broker
			.manage(outside, owner, ws, &["connections"], &create)
			.await
			.unwrap();
		let connection: Value = serde_json::from_slice(&response.body).unwrap();
		let id = serde_json::from_value(connection["id"].clone()).unwrap();
		assert!(!connection.to_string().contains(VALUE));
		assert!(broker.credential(outside, ws, id, HTTP_HOST).await.is_err());
		let call = SecretCall {
			destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
			methods: vec!["POST".into()],
			attach: Attach::Bearer,
			subject: SecretSubject::Workbench {
				workspace_id: ws.get(),
				call: Uuid::new_v4(),
			},
			max_response_bytes: Some(65536),
		};
		let route = broker.forward(outside, ws, id, call.clone()).await.unwrap();
		let mut keys = PublicKeys::default();
		keys.insert(KID.into(), h.signer.public_key());
		let claims = keys
			.verify_secret(
				route.token.expose_secret(),
				&BTreeMap::from([(KID.into(), "aidash-server".into())]),
				AUDIENCE,
				now(),
			)
			.unwrap();
		assert_eq!(claims.workspace_id, ws.get());
		assert_eq!(json!(claims.secret_id), metadata["id"]);
		assert_eq!(claims.version, "1");
		assert_eq!(claims.destination, call.destination);
		assert_eq!(manager.reads(), 0);
		let bad = SecretCall {
			destination: endpoint_destination(IMAGE_ENDPOINT).unwrap(),
			..call.clone()
		};
		assert!(broker.forward(outside, ws, id, bad).await.is_err());
		let inline = request(
			"POST",
			json!({"name":"other-port","provider":"http","credential":VALUE,
			"operations":["POST"],"destinations":[format!("{HTTP_HOST}:8443")]}),
		);
		let response = broker
			.manage(outside, owner, ws, &["connections"], &inline)
			.await
			.unwrap();
		let inline: Value = serde_json::from_slice(&response.body).unwrap();
		let inline_id = serde_json::from_value(inline["id"].clone()).unwrap();
		let other_port = SecretCall {
			destination: endpoint_destination(&format!("https://{HTTP_HOST}:8443/v1/tools/invoke"))
				.unwrap(),
			..call.clone()
		};
		assert!(
			broker
				.forward(outside, ws, id, other_port.clone())
				.await
				.is_err()
		);
		assert!(
			broker
				.forward(outside, ws, inline_id, call.clone())
				.await
				.is_err()
		);
		broker
			.forward(outside, ws, inline_id, other_port)
			.await
			.unwrap();
		let rebind = request("PUT", json!({"expected_revision":1,"hosts":[IMAGE_HOST]}));
		assert!(
			broker
				.manage(outside, owner, ws, &path, &rebind)
				.await
				.is_err()
		);
		broker.retire(outside, ws, owner).await.unwrap();
		assert!(broker.forward(outside, ws, id, call).await.is_err());
		let response = broker
			.manage(outside, owner, ws, &["secrets"], &request("GET", json!({})))
			.await
			.unwrap();
		assert_eq!(
			serde_json::from_slice::<Value>(&response.body).unwrap(),
			json!([])
		);
		assert!(manager.versions.lock().unwrap().is_empty());
	})
	.await;
}

#[tokio::test]
async fn an_outage_during_revoke_still_erases_pinned_and_unconfirmed_grants_and_the_client() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	let tokens = Arc::new(Mutex::new(Vec::new()));
	let captured = tokens.clone();
	let router = Router::new().route(
		"/v1/connections/revoke",
		axum::routing::post(move |headers: HeaderMap| {
			let captured = captured.clone();
			async move {
				captured
					.lock()
					.unwrap()
					.push(headers["x-aidash-secret-call"].to_str().unwrap().to_owned());
				StatusCode::SERVICE_UNAVAILABLE
			}
		}),
	);
	let (endpoint, server) = serve(router).await;
	test_root(async |outside| {
		let (owner, ws, manager, broker) = setup(store, outside, &h, &endpoint).await;
		let id = Uuid::now_v7();
		let client = Uuid::now_v7();
		let resource = manager.connection_resource(id);
		manager.put_payload(&resource, "1", vec![1]);
		// The provider rotated the grant but the response was lost before pinning.
		manager.put_payload(&resource, "2", vec![2]);
		manager.put_payload(&manager.oauth_client_resource(client), "1", vec![3]);
		store
			.transact(outside, ws, |state, _| {
				state.add_connection(
					owner,
					ConnectionScope {
						workspace_id: ws,
						connection_id: id.into(),
						destinations: [HTTP_HOST.to_owned()].into(),
						operations: ["POST".to_owned()].into(),
						revoked_at: None,
					},
				)
			})
			.await
			.unwrap();
		let scope = DatabaseScope::of(ws);
		store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				let now = aidash_server::lock_workspace(tx, ws).await?;
				Resource {
					resource: resource.clone(),
					workspace_id: ws.get(),
					next_version: 1,
					secret_id: None,
					name: None,
					hosts: None,
					fingerprint: None,
					last4: None,
					pinned_version: None,
					revision: 1,
					created_at: now,
					updated_at: now,
					retired_at: None,
				}
				.add(tx)
				.await?;
				let mut row = Connection::rows(tx, ws.get()).await?.pop().unwrap();
				row.settings = json!({"oauth":true,"dynamic_client":client});
				row.secret_resource = Some(resource.clone());
				row.pinned_version = Some(format!("{resource}/versions/1"));
				row.put(tx).await
			})
			.await
			.unwrap();
		let path = ["connections", &id.to_string()];
		let delete = request("DELETE", json!({}));
		assert!(
			matches!(broker.manage(outside,owner,ws,&path,&delete).await,
			Err(aidash_server::Error::Application(err)) if matches!(*err,Error::BrokerUnavailable{..}))
		);
		let mut keys = PublicKeys::default();
		keys.insert(KID.into(), h.signer.public_key());
		let versions = tokens
			.lock()
			.unwrap()
			.iter()
			.map(|token| {
				let claims = keys
					.verify_connection(
						token,
						&BTreeMap::from([(KID.into(), "aidash-server".into())]),
						AUDIENCE,
						now(),
					)
					.unwrap();
				assert_eq!(claims.workspace_id, ws.get());
				assert_eq!(claims.connection_id, id);
				let ConnectionOperation::Revoke { version } = claims.operation else {
					panic!("expected a revoke token")
				};
				version
			})
			.collect::<Vec<_>>();
		assert_eq!(versions, ["1", "2"]);
		assert!(manager.versions.lock().unwrap().is_empty());
		store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				let row = Connection::rows(tx, ws.get()).await?.pop().unwrap();
				assert!(row.revoked_at.is_some());
				assert!(row.secret_resource.is_none() && row.pinned_version.is_none());
				assert_eq!(row.settings, json!({}));
				assert!(Resource::rows(tx, ws.get()).await?.is_empty());
				Ok(())
			})
			.await
			.unwrap();
		broker
			.manage(outside, owner, ws, &path, &delete)
			.await
			.unwrap();
		assert_eq!(tokens.lock().unwrap().len(), 2);
	})
	.await;
	server.abort();
}
