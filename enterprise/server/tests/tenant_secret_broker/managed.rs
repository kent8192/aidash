// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use aidash_application::{
	ports::WorkspaceRepository as _,
	registry::{ConnectionDraft, ConnectionState, TenantConnection},
	sign_in::Repository as _,
	tenants::{NewTenant, NewWorkspace, accept_invitation, change_tenant, create_shared},
	test_support::keyless_model,
};
use aidash_capability::connection::ConnectionOperation;
use aidash_domain::{
	AgentEngine, ConnectionScope, ForbiddenReason, WorkspaceAccessMode, WorkspaceId,
	identity::dashboard::SignIn,
	ids::IdentityId,
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
	tenant::InvitedRole,
};
use aidash_enterprise_server::provider_credentials::{TenantBroker, TenantCalls};
use aidash_gcp::capability::connections::ConnectionCallsAdapter;
use aidash_server::{
	database::scope::DatabaseScope,
	http::Request as ServerRequest,
	identity::ConnectionBroker,
	models::{CredentialStoreResources as Resource, TenantConnections as Connection},
};
use chrono::Utc;
use std::collections::BTreeSet;

fn request(method: &str, body: Value) -> ServerRequest {
	ServerRequest {
		method: method.into(),
		body: serde_json::to_vec(&body).unwrap().into(),
		path: String::new(),
		headers: Default::default(),
		query: Default::default(),
	}
}

async fn person(store: &aidash_server::Store, outside: &mut OutsideTx) -> IdentityId {
	let at = Utc::now();
	store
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
		.into()
}

struct Managed {
	owner: IdentityId,
	tenant: TenantId,
	workspace: WorkspaceId,
	manager: Arc<FakeStore>,
	broker: TenantBroker,
}

async fn setup(
	store: &aidash_server::Store,
	outside: &mut OutsideTx,
	h: &Harness,
	endpoint: &str,
) -> Managed {
	let owner = person(store, outside).await;
	let new = NewTenant {
		label: "Shared".into(),
		slug: None,
		monthly_budget_nanocredits: None,
	};
	let (tenant, first) = create_shared(outside, store, owner, new, Utc::now())
		.await
		.unwrap();
	let manager = Arc::new(FakeStore {
		tenant_id: tenant.id,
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
	let broker = TenantBroker::new(
		store,
		manager.clone(),
		Some(TenantCalls {
			secrets: h.adapter.clone(),
			oauth: Arc::new(oauth),
		}),
		Some("tenant-fingerprint-key-of-the-at-least-32-bytes".into()),
	)
	.unwrap();

	Managed {
		owner,
		tenant: tenant.id,
		workspace: first.id,
		manager,
		broker,
	}
}

#[tokio::test]
async fn managed_connections_bind_the_tenants_secret_and_never_return_its_value() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	test_root(async |outside| {
		let Managed {
			owner,
			tenant,
			manager,
			broker,
			..
		} = setup(store, outside, &h, &h.broker_base).await;
		let put = request(
			"PUT",
			json!({"value":VALUE,"expected_revision":0,"hosts":[HTTP_HOST]}),
		);
		let path = ["secrets", "tool"];
		assert!(
			broker
				.manage(outside, Uuid::new_v4().into(), tenant, &path, &put)
				.await
				.is_err()
		);
		let response = broker
			.manage(outside, owner, tenant, &path, &put)
			.await
			.unwrap();
		let metadata: Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(metadata["revision"], 1);
		assert!(!metadata.to_string().contains(VALUE));
		assert!(
			broker
				.manage(outside, owner, tenant, &path, &put)
				.await
				.is_err()
		);
		let create = request(
			"POST",
			json!({"name":"search","provider":"http","secret":"tool",
			"operations":["POST"],"destinations":[format!("{HTTP_HOST}:443")]}),
		);
		let response = broker
			.manage(outside, owner, tenant, &["connections"], &create)
			.await
			.unwrap();
		let connection: Value = serde_json::from_slice(&response.body).unwrap();
		let id = serde_json::from_value(connection["id"].clone()).unwrap();
		assert!(!connection.to_string().contains(VALUE));
		assert!(
			broker
				.credential(outside, tenant, id, HTTP_HOST)
				.await
				.is_err()
		);
		let call = SecretCall {
			destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
			methods: vec!["POST".into()],
			attach: Attach::Bearer,
			subject: SecretSubject::Workbench {
				tenant_id: tenant,
				call: Uuid::new_v4(),
			},
			max_response_bytes: Some(65536),
		};
		let route = broker
			.forward(outside, tenant, id, call.clone())
			.await
			.unwrap();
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
		assert_eq!(claims.tenant_id, tenant);
		assert_eq!(json!(claims.secret_id), metadata["id"]);
		assert_eq!(claims.version, "1");
		assert_eq!(claims.destination, call.destination);
		assert_eq!(manager.reads(), 0);
		let bad = SecretCall {
			destination: endpoint_destination(IMAGE_ENDPOINT).unwrap(),
			..call.clone()
		};
		assert!(broker.forward(outside, tenant, id, bad).await.is_err());
		let inline = request(
			"POST",
			json!({"name":"other-port","provider":"http","credential":VALUE,
			"operations":["POST"],"destinations":[format!("{HTTP_HOST}:8443")]}),
		);
		let response = broker
			.manage(outside, owner, tenant, &["connections"], &inline)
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
				.forward(outside, tenant, id, other_port.clone())
				.await
				.is_err()
		);
		assert!(
			broker
				.forward(outside, tenant, inline_id, call.clone())
				.await
				.is_err()
		);
		broker
			.forward(outside, tenant, inline_id, other_port)
			.await
			.unwrap();
		let rebind = request("PUT", json!({"expected_revision":1,"hosts":[IMAGE_HOST]}));
		assert!(
			broker
				.manage(outside, owner, tenant, &path, &rebind)
				.await
				.is_err()
		);
		broker.retire(outside, tenant, owner).await.unwrap();
		assert!(broker.forward(outside, tenant, id, call).await.is_err());
		let response = broker
			.manage(
				outside,
				owner,
				tenant,
				&["secrets"],
				&request("GET", json!({})),
			)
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
		let Managed {
			owner,
			tenant,
			manager,
			broker,
			..
		} = setup(store, outside, &h, &endpoint).await;
		let id = Uuid::now_v7();
		let client = Uuid::now_v7();
		let resource = manager.connection_resource(id);
		manager.put_payload(&resource, "1", vec![1]);
		// The provider rotated the grant but the response was lost before pinning.
		manager.put_payload(&resource, "2", vec![2]);
		manager.put_payload(&manager.oauth_client_resource(client), "1", vec![3]);
		change_tenant(outside, store, tenant, |state, now| {
			state.add_connection(
				owner,
				TenantConnection {
					scope: ConnectionScope {
						tenant_id: tenant,
						connection_id: id.into(),
						workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
						destinations: [HTTP_HOST.to_owned()].into(),
						operations: ["POST".to_owned()].into(),
						revoked_at: None,
					},
					name: "search".into(),
					provider: "mcp".into(),
					account: None,
					state: ConnectionState::Active,
					created_by: Some(owner),
					created_at: now,
					updated_at: now,
				},
			)
		})
		.await
		.unwrap();
		let scope = DatabaseScope::Tenant(tenant.get());
		store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				let now = aidash_server::lock_tenant(tx, tenant).await?;
				Resource {
					resource: resource.clone(),
					tenant_id: tenant.get(),
					current_version: Some(1),
					secret_id: None,
					name: None,
					hosts: None,
					fingerprint: None,
					last4: None,
					pinned_version: Some(1),
					revision: 1,
					created_at: now,
					updated_at: now,
					retired_at: None,
				}
				.add(tx)
				.await?;
				let mut row = Connection::rows(tx, tenant.get()).await?.pop().unwrap();
				row.settings = json!({"oauth":true,"dynamic_client":client});
				row.credential_resource = Some(resource.clone());
				row.put(tx).await
			})
			.await
			.unwrap();
		let path = ["connections", &id.to_string()];
		let delete = request("DELETE", json!({}));
		assert!(
			matches!(broker.manage(outside,owner,tenant,&path,&delete).await,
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
				assert_eq!(claims.tenant_id, tenant);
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
				let row = Connection::rows(tx, tenant.get()).await?.pop().unwrap();
				assert!(row.revoked_at.is_some());
				assert!(row.credential_resource.is_none());
				assert_eq!(row.settings, json!({}));
				assert!(Resource::rows(tx, tenant.get()).await?.is_empty());
				Ok(())
			})
			.await
			.unwrap();
		broker
			.manage(outside, owner, tenant, &path, &delete)
			.await
			.unwrap();
		assert_eq!(tokens.lock().unwrap().len(), 2);
	})
	.await;
	server.abort();
}

/// A Run of a new Task in `workspace`, for the Agent `reader@1.0`, with a lease.
async fn run_in(
	store: &aidash_server::Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	workspace: WorkspaceId,
	requester: IdentityId,
) -> SecretSubject {
	let held = store
		.transact(outside, workspace, |state, now| {
			let task = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: workspace,
				requester,
				title: "Read the report".into(),
				goal: GoalText::parse("List the missing pages")?,
				limits: TaskLimits {
					initial_participants: 1,
					..Default::default()
				},
				duty_event_id: None,
			};
			let task = state.start_task(task, &[reader()], now)?;
			let run = *state.tasks[&task].runs.keys().next().unwrap();
			state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
		})
		.await
		.unwrap();
	SecretSubject::Run(RunSubject {
		tenant_id: tenant,
		workspace_id: workspace.get(),
		task_id: held.task_id.get(),
		run_id: held.run_id.get(),
		execution_generation: held.generation.get(),
		call: Uuid::new_v4(),
	})
}

fn reader() -> AgentRef {
	AgentRef {
		agent_id: "reader".into(),
		agent_version: "1.0".into(),
	}
}

fn answered(response: aidash_server::http::Reply) -> Value {
	serde_json::from_slice(&response.body).unwrap()
}

#[tokio::test]
async fn a_run_in_a_sibling_workspace_cannot_use_a_connection_for_selected_workspaces() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	test_root(async |outside| {
		let Managed {
			owner,
			tenant,
			workspace,
			broker,
			..
		} = setup(store, outside, &h, &h.broker_base).await;
		let sibling = change_tenant(outside, store, tenant, |state, now| {
			let model = state.register_model(owner, "Local".into(), keyless_model(), None, now)?;
			let definition = NewSpecialist {
				agent: reader(),
				name: "Reader".into(),
				instructions: "Check the pages.".into(),
				engine: AgentEngine::InternalModel { model_id: model.id },
				uses: Default::default(),
			};
			state.register_agent(owner, definition, now)?;
			let second = NewWorkspace {
				label: "Second".into(),
				slug: None,
				access_mode: WorkspaceAccessMode::Open,
				dreaming_enabled: None,
				monthly_budget_nanocredits: None,
				member_ids: BTreeSet::new(),
				history_disclosure_accepted: true,
			};
			state.create_workspace(owner, second, now)
		})
		.await
		.unwrap()
		.id;
		let own_run = run_in(store, outside, tenant, workspace, owner).await;
		let sibling_run = run_in(store, outside, tenant, sibling, owner).await;
		let only =
			|id: WorkspaceId| json!(ConnectionWorkspaceScope::SelectedWorkspaces([id].into()));
		let create = request(
			"POST",
			json!({"name":"search","provider":"http","credential":VALUE,"operations":["POST"],
				"destinations":[HTTP_HOST],"workspace_scope":only(workspace)}),
		);
		let created = broker
			.manage(outside, owner, tenant, &["connections"], &create)
			.await
			.unwrap();
		let created = answered(created);
		assert_eq!(created["workspace_scope"], only(workspace));
		let path = ["connections", created["id"].as_str().unwrap()];
		let id = serde_json::from_value(created["id"].clone()).unwrap();
		let call = |subject| SecretCall {
			destination: endpoint_destination(HTTP_ENDPOINT).unwrap(),
			methods: vec!["POST".into()],
			attach: Attach::Bearer,
			subject,
			max_response_bytes: Some(65536),
		};
		let widened = json!(ConnectionWorkspaceScope::AllWorkspaces);
		for (scope, own, other) in [
			(only(workspace), true, false),
			(widened, true, true),
			(only(sibling), false, true),
		] {
			let patch = request("PATCH", json!({"workspace_scope":scope}));
			broker
				.manage(outside, owner, tenant, &path, &patch)
				.await
				.unwrap();
			for (subject, permitted) in [(&own_run, own), (&sibling_run, other)] {
				let answer = broker
					.forward(outside, tenant, id, call(subject.clone()))
					.await;
				assert_eq!(answer.is_ok(), permitted, "{scope}");
				if !permitted {
					assert!(matches!(
						answer,
						Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
					));
				}
			}
		}
		// A Run that names another Tenant gets nothing in either.
		let SecretSubject::Run(run) = sibling_run else {
			unreachable!()
		};
		let foreign = SecretSubject::Run(RunSubject {
			tenant_id: Uuid::new_v4().into(),
			..run
		});
		assert!(
			broker
				.forward(outside, tenant, id, call(foreign))
				.await
				.is_err()
		);
		// A Connection names only Workspaces of its own Tenant.
		let unknown = request(
			"PATCH",
			json!({"workspace_scope":only(Uuid::new_v4().into())}),
		);
		assert!(
			broker
				.manage(outside, owner, tenant, &path, &unknown)
				.await
				.is_err()
		);
	})
	.await;
}

#[tokio::test]
async fn an_administrator_manages_connections_and_a_member_only_sees_them() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	test_root(async |outside| {
		let Managed {
			owner,
			tenant,
			manager,
			broker,
			..
		} = setup(store, outside, &h, &h.broker_base).await;
		let mut people = Vec::new();
		for role in [InvitedRole::Administrator, InvitedRole::Member] {
			let invited = person(store, outside).await;
			let (_, token) = change_tenant(outside, store, tenant, |state, now| {
				state.invite(owner, role, &BTreeSet::new(), true, now)
			})
			.await
			.unwrap();
			accept_invitation(outside, store, store, invited, &token, true)
				.await
				.unwrap();
			people.push(invited);
		}
		let [administrator, member] = people[..] else {
			unreachable!()
		};
		let create = request(
			"POST",
			json!({"name":"search","provider":"http","credential":VALUE,"operations":["POST"],
				"destinations":[HTTP_HOST]}),
		);
		let list = ["connections"];
		assert!(
			broker
				.manage(outside, member, tenant, &list, &create)
				.await
				.err()
				.unwrap()
				.is_forbidden()
		);
		assert!(manager.versions.lock().unwrap().is_empty());
		let created = answered(
			broker
				.manage(outside, administrator, tenant, &list, &create)
				.await
				.unwrap(),
		);
		let id = created["id"].as_str().unwrap();
		let path = ["connections", id];
		let secret = ["connections", id, "secret"];
		let read = request("GET", json!({}));
		let seen = answered(
			broker
				.manage(outside, member, tenant, &list, &read)
				.await
				.unwrap(),
		);
		assert_eq!(seen[0]["id"], created["id"]);
		assert!(!seen.to_string().contains(VALUE));

		// The credential stays with its hosts: moving one needs the other again.
		let moved = json!([IMAGE_HOST]);
		let rename = request("PATCH", json!({"name":"lookup"}));
		let steer = request("PATCH", json!({"destinations":moved}));
		let replace = request("POST", json!({"credential":"another","destinations":moved}));
		for (path, change) in [
			(&path[..], &rename),
			(&secret[..], &replace),
			(&path[..], &request("DELETE", json!({}))),
		] {
			assert!(
				broker
					.manage(outside, member, tenant, path, change)
					.await
					.err()
					.unwrap()
					.is_forbidden()
			);
		}
		let renamed = broker
			.manage(outside, administrator, tenant, &path, &rename)
			.await
			.unwrap();
		assert_eq!(answered(renamed)["name"], "lookup");
		assert!(
			broker
				.manage(outside, administrator, tenant, &path, &steer)
				.await
				.is_err()
		);
		let replaced = answered(
			broker
				.manage(outside, administrator, tenant, &secret, &replace)
				.await
				.unwrap(),
		);
		assert_eq!(replaced["destinations"], moved);
		assert!(!replaced.to_string().contains("another"));
		let resource = manager.secret_resource(id.parse().unwrap());
		{
			let versions = manager.versions.lock().unwrap();
			let stored = &versions[&resource];
			assert!(stored[&format!("{resource}/versions/1")].payload.is_empty());
			assert!(stored[&format!("{resource}/versions/2")].enabled);
		}

		// Only an Owner ends everything the Tenant shares.
		assert!(
			broker
				.retire(outside, tenant, administrator)
				.await
				.err()
				.unwrap()
				.is_forbidden()
		);
		broker.retire(outside, tenant, owner).await.unwrap();
		assert!(manager.versions.lock().unwrap().is_empty());
	})
	.await;
}

#[tokio::test]
async fn the_credential_of_a_draft_does_not_open_it_to_more_workspaces() {
	let fixture = support::database().await;
	let store = &fixture.store;
	let h = Harness::new().await;
	test_root(async |outside| {
		let Managed {
			owner,
			tenant,
			workspace,
			broker,
			..
		} = setup(store, outside, &h, &h.broker_base).await;
		let narrow = ConnectionWorkspaceScope::SelectedWorkspaces([workspace].into());
		let wide = ConnectionWorkspaceScope::AllWorkspaces;
		for (name, given, expected) in [("kept", None, &narrow), ("widened", Some(&wide), &wide)] {
			let draft = ConnectionDraft {
				name: name.into(),
				provider: "http".into(),
				destinations: Some([HTTP_HOST.to_owned()].into()),
				operations: Some(["POST".to_owned()].into()),
				workspace_scope: Some(narrow.clone()),
			};
			let (id, _) = change_tenant(outside, store, tenant, |state, now| {
				state.draft_connection(owner, draft, now)
			})
			.await
			.unwrap();
			let mut body = json!({"name":name,"provider":"http","credential":VALUE,
				"operations":["POST"],"destinations":[HTTP_HOST]});
			if let Some(scope) = given {
				body["workspace_scope"] = json!(scope);
			}
			let created = answered(
				broker
					.manage(
						outside,
						owner,
						tenant,
						&["connections"],
						&request("POST", body),
					)
					.await
					.unwrap(),
			);
			assert_eq!(created["id"], json!(id));
			assert_eq!(created["state"], "active");
			assert_eq!(created["workspace_scope"], json!(expected));
		}
	})
	.await;
}
