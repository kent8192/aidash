//! One stdio MCP session per Run, from discovery through teardown (ADR 0073).
use super::*;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_plugin::{
	self, AgentPluginRef, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile, PluginName, ServerName,
	model_alias,
};
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt_test::msw::MockResponse;

const PLUGIN: &str = "pod-tools";
const SERVER: &str = "notes";
const VERSION: &str = "2.0.0";
const SOURCE: &str = "https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567";

async fn attach_plugin(p: &mut Pod) {
	let file = |path: &str, value: Value| PluginFile {
		path: path.to_owned(),
		bytes: value.to_string().into_bytes(),
	};
	let files = [
		file(
			"plugin.json",
			json!({"$schema":PLUGIN_SCHEMA,"name":PLUGIN,"version":"1.0.0"}),
		),
		file(
			"mcp.json",
			json!({"$schema":MCP_SCHEMA,"mcpServers":{SERVER:{"type":"stdio","command":"./notes.sh"}}}),
		),
		PluginFile {
			path: "notes.sh".into(),
			bytes: b"#!/bin/sh\nexit 0\n".to_vec(),
		},
	];
	let loaded = agent_plugin::load(&files).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut tx =
		p.f.store
			.pool
			.begin(&TenancyScope::Tenant(tenant.clone()))
			.await
			.unwrap();
	aidash_server::apps::registry::repositories::agent_plugins::insert(
		&mut *tx,
		SOURCE,
		&loaded,
		&files,
		&[],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let node = aidash_domain::nodes::NodeName::derived("acme");
	p.policy["subjects"][aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme"),
		"research",
		VERSION,
	)] = json!({"kind":"agent", "node":node});
	common::replace_policy(&p.f.store, "acme", p.policy.clone()).await;

	let mut entry = aidash_server::database::test_root(async |outside| {
		p.f.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	entry.version = VERSION.into();
	entry.binding_normalization = None;
	entry.config["agent_plugins"] = json!([AgentPluginRef::of(&loaded, SOURCE)]);
	let (status, result) = p.post("/api/registry", json!(entry)).await;
	assert_eq!(status, 200, "{result}");
	let (status, result) = p
		.post(
			"/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":"research","version":VERSION},
				"expected_revision":0,"enabled":true,"scope":"node"}),
		)
		.await;
	assert_eq!(status, 200, "{result}");
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_reuses_its_stdio_session_and_stops_it_at_completion(#[future] pod: Pod) {
	let mut p = pod.await;
	attach_plugin(&mut p).await;
	let run = p.admit_version(VERSION).await;
	let _worker = CapabilityWorker::start(&p);
	let space = p.scratch_space(&run).await;
	p.runner.route("/v2/mcp/start", |_, body| {
		MockResponse::json(json!({"operation_id":body["operation_id"]}))
	});
	p.runner.route("/v2/mcp/call", |_, body| {
		let message = &body["message"];
		let result = match message["method"].as_str() {
			Some("initialize") => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
			Some("notifications/initialized") => return MockResponse::json(json!({"message":{}})),
			Some("tools/list") => {
				json!({"tools":[{"name":"lookup","inputSchema":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}]})
			}
			Some("tools/call") => json!({"content":[{"type":"text","text":message["params"]["arguments"]["q"]}]}),
			other => panic!("unexpected MCP method {other:?}"),
		};
		MockResponse::json(json!({"message":{"jsonrpc":"2.0","id":message["id"],"result":result}}))
	});
	p.runner.route("/v2/mcp/stop", |_, body| {
		MockResponse::json(json!({"operation_id":body["operation_id"],"status":"stopped"}))
	});

	let alias = model_alias(
		&PluginName::try_from(PLUGIN.to_owned()).unwrap(),
		&ServerName::try_from(SERVER.to_owned()).unwrap(),
		"lookup",
	);
	p.runner.script([
		call(&alias, json!({"q":"first note"})),
		call(&alias, json!({"q":"second note"})),
	]);

	let current = p.drive(run.id).await;

	assert_eq!(current.phase(), aidash_server::domain::RunPhase::Completed);
	let outputs: Vec<_> = tool_results(&current)
		.into_iter()
		.filter_map(|(name, result)| (name == alias).then_some(result))
		.collect();
	assert_eq!(outputs.len(), 2, "{outputs:?}");
	for (output, expected) in outputs.iter().zip(["first note", "second note"]) {
		assert!(output.to_string().contains(expected), "{output}");
	}
	let starts = p.runner.bodies("/v2/mcp/start");
	assert_eq!(starts.len(), 1, "{starts:?}");
	let start = &starts[0];
	assert_eq!(start["run_id"], run.id.to_string());
	assert_eq!(start["scratch_space_id"], space.to_string());
	assert!(
		start["proxy_credential"]
			.as_str()
			.is_some_and(|value| !value.is_empty())
	);
	assert!(
		start["plugin_data"]
			.as_str()
			.unwrap()
			.contains(&run.id.to_string())
	);
	assert!(p.runner.bodies("/v2/files/write").iter().any(|write| {
		write["path"].as_str().unwrap().ends_with("/notes.sh") && write["mode"] == 0o755
	}));
	let calls = p.runner.bodies("/v2/mcp/call");
	assert!(
		calls
			.iter()
			.all(|body| body["operation_id"] == start["operation_id"])
	);
	let methods: Vec<_> = calls
		.iter()
		.map(|body| body["message"]["method"].as_str().unwrap())
		.collect();
	assert_eq!(
		methods,
		[
			"initialize",
			"notifications/initialized",
			"tools/list",
			"tools/call",
			"tools/call"
		]
	);
	let stops = p.runner.bodies("/v2/mcp/stop");
	assert_eq!(stops.len(), 1);
	assert_eq!(stops[0]["operation_id"], start["operation_id"]);
	assert_eq!(stops[0]["placement"]["task_id"], run.task_id.to_string());
	p.close().await;
}
