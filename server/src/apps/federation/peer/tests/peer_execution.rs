//! Receiver-side execution inspection remains read-only under live policy changes.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::endpoint;
#[path = "../../../execution/tests/support/execution.rs"]
mod execution_fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::federation as peering;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
// This suite needs the successful provider fixture; adapter tests use the other modes.
#[allow(dead_code)]
#[path = "../../../execution/tests/provider_fixtures.rs"]
mod provider_fixtures;
use aidash_server::database::test_root;
use aidash_server::{apps::execution::models::Run, registry::digest};
use endpoint::EndpointFixture;
use execution_fixtures::{ExecutionFixture, execution};
use peering::{Bearer, Remote};
use reinhardt::db::orm::Model;
use reinhardt::test::TestResponse;
use serde_json::{Value, json};

const SOURCE: &str = "aidash://source";

fn sender() -> String {
	aidash_domain::nodes::NodeName::derived("source").to_string()
}

fn decoded(response: TestResponse) -> (u16, Value) {
	assert_eq!(
		response.content_type(),
		Some("application/json"),
		"{}",
		response.text()
	);
	(response.status_code(), response.json_value().unwrap())
}
async fn deployment_administrator(app: &EndpointFixture, path: &str, input: Value) -> (u16, Value) {
	if path == "/api/registry" {
		let entry = test_root(async |outside| {
			app.runtime
				.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					serde_json::from_value(input).unwrap(),
				)
				.await
		})
		.await
		.unwrap();
		return (200, serde_json::to_value(entry).unwrap());
	}
	if let Some(tenant) = path
		.strip_prefix("/api/authorization/")
		.and_then(|rest| rest.strip_suffix("/catalog"))
	{
		let binding = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				aidash_server::authorization::Authorization {
					pool: app.runtime.store.pool.clone(),
				}
				.set_catalog(
					outside,
					tenant,
					&aidash_domain::nodes::NodeName::derived(tenant),
					&serde_json::from_value(input["entry"].clone()).unwrap(),
					input["expected_revision"].as_i64().unwrap(),
					input["enabled"].as_bool().unwrap(),
					"deployment_administrator",
				)
				.await
			},
		))
		.await
		.unwrap();
		return (200, serde_json::to_value(binding).unwrap());
	}
	let tenant = path
		.strip_prefix("/api/authorization/")
		.map(|rest| rest.split('/').next().unwrap());
	let Some(tenant) = tenant.filter(|_| path.matches('/').count() > 3) else {
		// The whole-policy replace stays with the Deployment Administrator.
		return decoded(
			app.deployment_administrator
				.post(path, &input, "json")
				.await
				.unwrap(),
		);
	};
	// Peer Mappings and revocations are administered through a Tenant
	// Administrator Mapping, never by a Deployment Administrator (#484).
	if path.ends_with("/credentials") {
		let subject = input["subject"].as_str().unwrap();
		return (
			200,
			endpoint::issued_credential(&app.runtime.store, tenant, subject).await,
		);
	}
	if path.ends_with("/peer-mappings") {
		return host_peer_mapping(app, tenant, input).await;
	}
	endpoint::browser_mapping(app, tenant, "alice")
		.await
		.send("POST", path, input)
		.await
}

/// Writes a Peer Mapping as the host would: a Tenant's HTTP route binds only
/// credentials of service and agent subjects, and a Deployment Administrator
/// has no route to it (#484).
async fn host_peer_mapping(app: &EndpointFixture, tenant: &str, body: Value) -> (u16, Value) {
	let input = serde_json::from_value(body).expect("the Peer Mapping input is well formed");
	match aidash_server::apps::identity::services::peer::write(&app.runtime, tenant, input).await {
		Ok(mapping) => (200, serde_json::to_value(mapping).unwrap()),
		Err(error) => (
			error.http_response().status.as_u16(),
			json!({"error": "refused"}),
		),
	}
}

async fn inspect(
	app: &EndpointFixture,
	bearer: Bearer<'_>,
	subject: &str,
	input: Value,
) -> (u16, Value) {
	let receiver = endpoint::default_node(&app.runtime.store, "acme").await;
	decoded(
		peering::post_as(
			&app.anonymous,
			&receiver.to_string(),
			bearer,
			subject,
			"/federation/v0.1/scoped/execution/inspect",
			&input,
		)
		.await,
	)
}

#[rstest::rstest]
#[case::label(Some(("/label", json!("Default"))))]
#[case::default(Some(("/default", json!(true))))]
#[case::denied(None)]
#[tokio::test]
async fn receiver_preflight_uses_the_selected_nodes_policy_resource(
	#[future] execution: ExecutionFixture,
	#[case] condition: Option<(&str, Value)>,
) {
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let remote = Remote::start(SOURCE).await;
	let f = &peering::enable(&app.runtime, &app.context);
	peering::permit(f, &remote.endpoint);
	let receiving = endpoint::default_node(&f.store, "acme").await.node;
	assert_eq!(
		endpoint::browser_mapping(app, "acme", "alice")
			.await
			.send(
				"POST",
				&peering::registration_path("acme", receiving.as_str()),
				remote.registration(&sender()),
			)
			.await
			.0,
		200,
	);
	let (_, issued) = deployment_administrator(
		app,
		"/api/authorization/acme/credentials",
		json!({"subject":"alice"}),
	)
	.await;
	assert_eq!(
		deployment_administrator(
			app,
			"/api/authorization/acme/peer-mappings",
			json!({
				"node":receiving,"source_node":remote.node(&sender()),"source_subject":"bob",
				"credential_id":issued["credential"]["id"],"enabled":true,"expected_revision":0,
			})
		)
		.await
		.0,
		200
	);
	let mut policy = execution.policy.clone();
	let expected = if let Some((path, value)) = condition {
		policy["policies"] = json!([
			{"id":"definitions","effect":"allow","subjects":{"any":true},
			 "actions":["registry.read","agent.execute","model.infer","tool.invoke","skill.use","cluster.execute","decision.invoke"],"resources":{"kinds":["*"]}},
			{"id":"receiver","effect":"allow","subjects":{"any":true},"actions":["federation.execute"],
			 "resources":{"kinds":["node"],"ids":[receiving]},
			 "condition":{"op":"eq","left":{"source":"resource","path":path},"right":{"source":"literal","value":value}}},
		]);
		200
	} else {
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id":"deny-receiver","effect":"deny","subjects":{"any":true},"actions":["federation.execute"],
			"resources":{"kinds":["node"],"ids":[receiving]},
		}));
		403
	};
	assert_eq!(
		deployment_administrator(
			app,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let (status, result) = inspect(
		app,
		Bearer::Signed(&remote, sender()),
		"bob",
		json!({"agent":{"id":"research","version":"1.0.0"},"requirements":{}}),
	)
	.await;
	assert_eq!(status, expected, "{result}");
	if expected == 200 {
		assert_eq!(
			result["node_id"],
			f.config.deployment.node(receiving).to_string()
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn receiver_preflight_intersects_executor_and_mapping_without_admitting_a_run(
	#[future] execution: ExecutionFixture,
) {
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let policy = execution.policy;
	let remote = Remote::start(SOURCE).await;
	let f = &peering::enable(&app.runtime, &app.context);
	peering::permit(f, &remote.endpoint);
	let receiving = endpoint::default_node(&f.store, "acme").await.node;
	let registered = endpoint::browser_mapping(app, "acme", "alice")
		.await
		.send(
			"POST",
			&peering::registration_path("acme", receiving.as_str()),
			remote.registration(&sender()),
		)
		.await;
	assert_eq!(registered.0, 200, "{}", registered.1);
	let signed = || Bearer::Signed(&remote, sender());
	let input = json!({"agent":{"id":"research","version":"1.0.0"},"requirements":{}});
	assert_eq!(inspect(app, signed(), "bob", input.clone()).await.0, 403);
	let (_, issued) = deployment_administrator(
		app,
		"/api/authorization/acme/credentials",
		json!({"subject":"alice"}),
	)
	.await;
	let credential = &issued["credential"]["id"];
	assert_eq!(deployment_administrator(app,"/api/authorization/acme/peer-mappings",json!({"node":receiving,"source_node":remote.node(&sender()),"source_subject":"bob","credential_id":credential,"enabled":true,"expected_revision":0})).await.0,200);
	for rejected in [
		issued["token"].as_str().unwrap(),
		crate::endpoint::administrator_token(&f.store.pool)
			.await
			.as_str(),
	] {
		assert_eq!(
			inspect(app, Bearer::Raw(rejected), "bob", input.clone())
				.await
				.0,
			401
		);
	}
	let (status, result) = inspect(app, signed(), "bob", input.clone()).await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(
		result["node_id"],
		f.config.deployment.node(receiving.clone()).to_string()
	);
	assert_eq!(result["agent"]["id"], "research");
	let definitions = result["definitions"].as_array().unwrap();
	let exposure = aidash_domain::exposure::ExposurePolicy::latest();
	assert_eq!(
		definitions.len(),
		// Agent, model and HTTP Tool, plus the required thread Source and
		// the default Built-in Memory provider (#852), its lookup tools and
		// `memory_amend`, the Exposure policy's required and default tools and
		// the twelve built-in Skills (#1355).
		5 + aidash_domain::tool::preinstalled::MEMORY_LOOKUP.len()
			+ 1 + exposure.required_tools().len()
			+ exposure.default_tools().len()
			+ aidash_domain::registry::bindings::builtin_skills::IDS.len()
	);
	for definition in definitions {
		let (id, version) = (
			definition["entry"]["id"].as_str().unwrap(),
			definition["entry"]["version"].as_str().unwrap(),
		);
		// Built-in Memory resolves without the Tenant Registry (decision 31).
		let entry =
			match aidash_domain::registry::bindings::memory_defaults::definition(id, version)
				.unwrap()
			{
				Some(entry) => entry,
				None => aidash_server::database::test_root(async |outside| {
					f.registry
						.get(
							outside,
							&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
							id,
							version,
						)
						.await
				})
				.await
				.unwrap(),
			};
		assert_eq!(
			definition["digest"],
			digest(&serde_json::to_value(entry).unwrap())
		);
		assert_eq!(definition["metadata"]["id"], definition["entry"]["id"]);
	}
	let mut mismatch = input.clone();
	mismatch["requirements"] = json!({"capability":"missing-capability"});
	assert_eq!(inspect(app, signed(), "bob", mismatch).await.0, 400);
	let executor = aidash_domain::agent_subject(
		&f.config.deployment.node(receiving.clone()).to_string(),
		"research",
		"1.0.0",
	);
	// Every denied action is tested for both the mapped root and the receiver's
	// executor. An allow on one must never override the other's explicit deny.
	let mut revision = 1;
	for subject in ["alice", executor.as_str()] {
		for (action, kind) in [
			("federation.execute", "node"),
			("agent.execute", "agent"),
			("registry.read", "agent"),
			("registry.read", "model"),
			("model.infer", "model"),
			("tool.invoke", "tool"),
		] {
			let mut denied = policy.clone();
			denied["policies"].as_array_mut().unwrap().push(json!({"id":"deny","effect":"deny","subjects":{"ids":[subject]},"actions":[action],"resources":{"kinds":[kind]}}));
			assert_eq!(
				deployment_administrator(
					app,
					"/api/authorization/acme",
					json!({"expected_revision":revision,"bundle":denied})
				)
				.await
				.0,
				200
			);
			revision += 1;
			assert_eq!(
				inspect(app, signed(), "bob", input.clone()).await.0,
				403,
				"{subject} {action} {kind}"
			);
		}
	}
	assert_eq!(
		deployment_administrator(
			app,
			"/api/authorization/acme",
			json!({"expected_revision":revision,"bundle":policy})
		)
		.await
		.0,
		200
	);
	for id in ["model", "http", "research"] {
		assert_eq!(
			deployment_administrator(
				app,
				"/api/authorization/acme/catalog",
				json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":1,"enabled":false})
			)
			.await
			.0,
			200
		);
		assert_eq!(inspect(app, signed(), "bob", input.clone()).await.0, 403);
		assert_eq!(
			deployment_administrator(
				app,
				"/api/authorization/acme/catalog",
				json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":2,"enabled":true})
			)
			.await
			.0,
			200
		);
	}
	assert_eq!(inspect(app, signed(), "bob", input.clone()).await.0, 200);
	assert_eq!(
		deployment_administrator(
			app,
			&format!(
				"/api/authorization/acme/credentials/{}/revoke",
				credential.as_str().unwrap()
			),
			json!({})
		)
		.await
		.0,
		200
	);
	assert_eq!(inspect(app, signed(), "bob", input).await.0, 403);
	assert!(
		Run::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.is_empty(),
		"inspection must not create an executable run"
	);
}

#[rstest::rstest]
#[tokio::test]
/// An Agent bound to an Agent on another Node is refused like any other
/// reference to another Node's definition (#373).
async fn an_agent_bound_to_an_agent_on_another_node_is_refused_like_any_foreign_reference(
	#[from(endpoint::endpoint)]
	#[with("aidash://inspection-home")]
	home: endpoint::EndpointFuture,
	#[future]
	#[from(endpoint::endpoint)]
	#[with("aidash://inspection-child")]
	child: EndpointFixture,
) {
	let home = home.await;
	let child = child.await;
	endpoint::register_fixture_agent(&home, "parent").await;
	endpoint::register_fixture_agent(&child, "public-child").await;
	let home_runtime = peering::enable(&home.runtime, &home.context);
	let child_runtime = peering::enable(&child.runtime, &child.context);
	for (owner, runtime, peer, peer_runtime) in [
		(&home, &home_runtime, &child, &child_runtime),
		(&child, &child_runtime, &home, &home_runtime),
	] {
		peering::permit(runtime, &peer.server.url);
		endpoint::tenant_scope(&runtime.store, "acme").await;
		let node = endpoint::default_node(&runtime.store, "acme").await;
		let remote = endpoint::default_node(&peer_runtime.store, "acme").await;
		let registered = endpoint::browser_mapping(owner, "acme", "alice")
			.await
			.send(
				"POST",
				&peering::registration_path("acme", node.node.as_str()),
				peering::registration(
					&remote.to_string(),
					Some((&peer.server.url, &peering::key_id(peer_runtime))),
				),
			)
			.await;
		assert_eq!(registered.0, 200, "{}", registered.1);
	}
	let tool = json!({"id":"foreign-tool","version":"1.0.0","kind":"tool","name":{"en":"Foreign child"},"description":{"en":"Pinned public child"},"config":{"registry_deployment":home.runtime.config.deployment,"provider":"integration.agent@1","operation":"invoke","default_alias":"foreign_child","tier":"integration","transport":{"transport":"agent","node_id":child.runtime.config.deployment,"agent":{"id":"public-child","version":"1.0.0"}}}});
	let registered = deployment_administrator(&home, "/api/registry", tool).await;
	assert_eq!(registered.0, 200, "{}", registered.1);
	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut parent = aidash_server::database::test_root(async |outside| {
		home.runtime
			.registry
			.get(outside, &acme, "parent", "1.0.0")
			.await
	})
	.await
	.unwrap();
	parent.version = "1.0.1".into();
	parent.binding_normalization = None;
	let foreign_reference = |bindings: Value| {
		let mut parent = parent.clone();
		parent.config["bindings"] = bindings;
		parent
	};
	let through_agent = foreign_reference(
		json!([{"kind":"tool","target":{"registry_deployment":home.runtime.config.deployment,"id":"foreign-tool","version":"1.0.0"},"narrow":{}}]),
	);
	let direct = foreign_reference(
		json!([{"kind":"tool","target":{"registry_deployment":child.runtime.config.deployment,"id":"foreign-tool","version":"1.0.0"},"narrow":{}}]),
	);
	let refusal = |result: aidash_server::Result<_>| match result {
		Err(aidash_server::Error::Invalid(message)) => message,
		other => panic!("expected Invalid, got {other:?}"),
	};
	let through_agent = refusal(
		test_root(async |outside| {
			home.runtime
				.registry
				.register(outside, &acme, through_agent)
				.await
		})
		.await,
	);
	let direct = refusal(
		test_root(async |outside| home.runtime.registry.register(outside, &acme, direct).await)
			.await,
	);
	assert_eq!(through_agent, "Binding origin is unavailable on this Node");
	assert_eq!(through_agent, direct);
	assert!(
		aidash_server::database::test_root(async |outside| home
			.runtime
			.registry
			.get(outside, &acme, "parent", "1.0.1")
			.await)
		.await
		.is_err()
	);
}
