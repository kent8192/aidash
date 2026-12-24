//! Registry definition rules through the HTTP API: every refusal names the rule
//! it enforces and stores nothing, and a later approved version reports which
//! part of its consent surface changed before its approval carries (ADR 0033,
//! ADR 0103, ADR 0128).
#![allow(clippy::disallowed_methods)] // Fixtures read rows outside a tenancy scope.
#[path = "../../execution/tests/support/native_database.rs"]
mod native_database;
#[path = "../../execution/tests/support/endpoint.rs"]
mod support;

use aidash_server::apps::registry::models::Definition;
use reinhardt::db::orm::Model;
use reinhardt::test::APIClient;
use rstest::rstest;
use serde_json::{Value, json};
use support::{EndpointFixture, assert_json, endpoint, tenant_subject};

const NODE: &str = "aidash://endpoint-test";

fn definition(kind: &str, id: &str, version: &str, config: Value) -> Value {
	json!({
		"id": id, "version": version, "kind": kind,
		"name": {"en": id}, "description": {"en": "Domain definition validation"},
		"schema": {}, "config": config
	})
}

/// An Agent with `bindings` and valid instructions.
fn agent_bindings_config(bindings: Vec<Value>, remove_default: Value) -> Value {
	json!({
		"model": {"id": "domain-model", "version": "1.0.0"},
		"instructions": "Help", "bindings": bindings, "remove_default": remove_default
	})
}

/// An Agent whose only Binding is `binding`, with valid instructions.
fn agent_config(binding: Option<Value>, remove_default: Value) -> Value {
	agent_bindings_config(binding.into_iter().collect(), remove_default)
}

fn tool_binding(id: &str, version: &str) -> Value {
	json!({
		"kind": "tool",
		"target": {"registry_deployment": NODE, "id": id, "version": version}
	})
}

fn skill_binding() -> Value {
	json!({
		"kind": "skill",
		"target": {"registry_deployment": NODE, "id": "domain-skill", "version": "1.0.0"}
	})
}

fn http_transport(endpoint: &str, replay: &str) -> Value {
	json!({"transport": "http", "endpoint": endpoint, "replay": replay})
}

/// A Provider descriptor for the integration surface; `transport` is omitted when
/// `None`, so the contract reports the missing transport instead.
fn tool_config(provider: &str, tier: &str, transport: Option<Value>, narrow: Value) -> Value {
	let mut config = json!({
		"registry_deployment": NODE,
		"provider": provider,
		"operation": "invoke",
		"default_alias": "call",
		"tier": tier,
		"narrow": narrow
	});
	if let Some(transport) = transport {
		config["transport"] = transport;
	}
	config
}

fn native_source(schema_version: u8, source: Value) -> Value {
	json!({"schema_version": schema_version, "source": source})
}

async fn refused(client: &APIClient, entry: &Value, reason: &str) {
	let body = assert_json(
		client.post("/api/registry", entry, "json").await.unwrap(),
		400,
	);
	let error = body["error"].as_str().unwrap_or_default();
	assert!(error.contains(reason), "{reason:?} not in {body}");
}

fn digest() -> String {
	"a".repeat(64)
}

#[rstest]
#[tokio::test]
async fn definition_rules_name_their_refusal_and_store_nothing(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let registrar = tenant_subject(&app, "registrar").await;
	let tenant = aidash_domain::tenancy::TenantName::new("endpoint").unwrap();
	let seeded = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.list(outside, &tenant, &Default::default())
			.await
	})
	.await
	.unwrap();

	// Act + Assert: metadata is checked before any kind-specific rule.
	let mut unsupported = definition("widget", "domain-widget", "1.0.0", json!({}));
	refused(&registrar, &unsupported, "unsupported Registry kind widget").await;
	unsupported["kind"] = json!("skill");
	unsupported["config"] = json!({"instructions": "Help"});
	unsupported["version"] = json!("1");
	refused(
		&registrar,
		&unsupported,
		"version must be semantic versioning",
	)
	.await;
	let mut bad_locale = unsupported.clone();
	bad_locale["version"] = json!("1.0.0");
	bad_locale["name"] = json!({"en_US": "Widget"});
	refused(
		&registrar,
		&bad_locale,
		"metadata locales must be BCP 47 language tags",
	)
	.await;
	let mut bad_schema = unsupported.clone();
	bad_schema["version"] = json!("1.0.0");
	bad_schema["schema"] = json!({"type": "not-a-json-schema-type"});
	refused(&registrar, &bad_schema, "invalid entity schema").await;
	let mut installed = unsupported.clone();
	installed["version"] = json!("1.0.0");
	installed["installation"] =
		json!({"contract": 1, "tenant": "endpoint", "installation": "pkg", "revision": 0});
	refused(
		&registrar,
		&installed,
		"installed definitions require the Marketplace revision API",
	)
	.await;
	let mut pinned_model = definition(
		"model",
		"domain-pinned-model",
		"1.0.0",
		json!({"provider": "openai_compatible", "model_id": "fixture",
			"endpoint": "https://compatible.example/v1", "context_window": 65536,
			"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {},
			"projection_versions": ["native"]}),
	);
	pinned_model["kind"] = json!("model");
	refused(
		&registrar,
		&pinned_model,
		"model field projection_versions has been removed",
	)
	.await;

	// Agent Bindings may narrow tools, never widen what an approval covered.
	for (config, reason) in [
		(
			json!({
				"model": {"id": "domain-model", "version": "1.0.0"},
				"instructions": "  ", "bindings": [], "remove_default": []
			}),
			"Provide nonempty Agent instructions",
		),
		(
			agent_config(None, json!(["not_a_default"])),
			"remove_default accepts unique built-in Skill IDs or Tool names",
		),
		(
			agent_config(None, json!(["file_read", "file_read"])),
			"remove_default accepts unique built-in Skill IDs or Tool names",
		),
		(
			agent_config(
				Some(
					json!({"kind": "memory", "target": {"registry_deployment": NODE, "id": "aidash.memory", "version": "1.0.0"}}),
				),
				json!([]),
			),
			"memory and approval judging are built in",
		),
		(
			agent_bindings_config(
				vec![
					tool_binding("aidash.workspace_read", "1.1.0"),
					tool_binding("aidash.workspace_read", "1.1.0"),
				],
				json!([]),
			),
			"duplicate Binding target",
		),
		(
			agent_config(
				Some({
					let mut binding = tool_binding("aidash.workspace_read", "1.1.0");
					binding["exposure"] = json!("eager");
					binding
				}),
				json!([]),
			),
			"Binding exposure requires the deferred@1 policy",
		),
		(
			agent_config(Some(skill_binding()), json!(["skill_read"])),
			"bound Skills require Skill support tools",
		),
		(
			agent_config(
				Some({
					let mut binding = tool_binding("aidash.workspace_read", "1.1.0");
					binding["alias"] = json!("bad alias");
					binding
				}),
				json!([]),
			),
			"tool alias must contain",
		),
		(
			agent_config(
				Some({
					let mut binding = skill_binding();
					binding["alias"] = json!("valid");
					binding
				}),
				json!([]),
			),
			"Only Tool Bindings accept an alias",
		),
		(
			agent_config(
				Some({
					let mut binding = tool_binding("aidash.workspace_read", "1.1.0");
					binding["members"] = json!(["member"]);
					binding
				}),
				json!([]),
			),
			"Only Bundle Bindings accept members",
		),
		(
			agent_config(
				Some({
					let mut binding = skill_binding();
					binding["narrow"] = json!({
						"provider_tool": {"max_tool_calls": 1, "parameters": {}}
					});
					binding
				}),
				json!([]),
			),
			"Provider tool parameters require a Tool or Bundle Binding",
		),
		(
			agent_config(
				Some({
					let mut binding = tool_binding("aidash.workspace_read", "1.1.0");
					binding["narrow"] = json!({
						"decision": {
							"threshold": "3fe0000000000000",
							"preserve_recent": 6,
							"forbid_apply": false
						}
					});
					binding
				}),
				json!([]),
			),
			"decision restrictions require a Decider Binding",
		),
		(
			agent_config(
				Some({
					let mut binding = skill_binding();
					binding["narrow"] = json!({"concurrency": "shared_read"});
					binding
				}),
				json!([]),
			),
			"concurrency restrictions require a Tool or Bundle Binding",
		),
		(
			agent_config(
				Some(json!({
					"kind": "tool",
					"target": {"registry_deployment": NODE, "id": "", "version": "1.0.0"}
				})),
				json!([]),
			),
			"A Binding target requires",
		),
	] {
		refused(
			&registrar,
			&definition("agent", "domain-agent-invalid", "1.0.0", config),
			reason,
		)
		.await;
	}
	let mut too_many = agent_config(None, json!([]));
	too_many["bindings"] = json!(
		(0..129)
			.map(|index| {
				json!({
					"kind": "tool",
					"target": {"registry_deployment": NODE, "id": format!("tool-{index}"), "version": "1.0.0"}
				})
			})
			.collect::<Vec<_>>()
	);
	refused(
		&registrar,
		&definition("agent", "domain-agent-invalid", "1.0.0", too_many),
		"accepts at most 128 entries",
	)
	.await;
	let mut budgets = agent_config(None, json!([]));
	budgets["exposure"] = json!({"version": "deferred@1", "metadata_bytes": 1});
	refused(
		&registrar,
		&definition("agent", "domain-agent-invalid", "1.0.0", budgets),
		"deferred exposure budgets are out of range",
	)
	.await;

	// A bundle names 1..128 unique Tools or bundles of this Node.
	for config in [
		json!({"members": []}),
		json!({"members": [
			{"registry_deployment": NODE, "id": "aidash.workspace_read", "version": "1.0.0"},
			{"registry_deployment": NODE, "id": "aidash.workspace_read", "version": "1.0.0"}
		]}),
	] {
		refused(
			&registrar,
			&definition("bundle", "domain-bundle-invalid", "1.0.0", config),
			"bundle requires 1..128 members with unique IDs",
		)
		.await;
	}
	refused(
		&registrar,
		&definition(
			"bundle",
			"domain-bundle-invalid",
			"1.0.0",
			json!({"members": [{"registry_deployment": NODE, "id": "aidash.workspace_read", "version": "1.invalid.0"}]}),
		),
		"A Binding target requires",
	)
	.await;

	// Native context Sources admit only their own kind and well-formed evidence.
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(2, json!({"adapter": "workspace_retrieval"})),
		),
		"unsupported native context Binding adapter or schema",
	)
	.await;
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(1, json!({"adapter": "conversation_memory"})),
		),
		"unsupported native context Binding adapter or schema",
	)
	.await;
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(
				1,
				json!({"adapter": "private_references", "digest": "short"}),
			),
		),
		"private references require an immutable content digest",
	)
	.await;
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(
				1,
				json!({"adapter": "reference_attachments", "references": []}),
			),
		),
		"invalid reference context attachments",
	)
	.await;
	let reference = json!({
		"reference_id": "01920000-0000-7000-8000-000000000001",
		"digest": digest(),
		"path": "docs/a.txt"
	});
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(
				1,
				json!({"adapter": "reference_attachments", "references": [reference.clone(), reference]}),
			),
		),
		"invalid reference context attachments",
	)
	.await;
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(
				1,
				json!({"adapter": "skill_attachments", "attachments": []}),
			),
		),
		"invalid Skill context attachments",
	)
	.await;
	for roots in [json!([]), json!([".agents/skills", ".agents/skills"])] {
		refused(
			&registrar,
			&definition(
				"source",
				"domain-source-invalid",
				"1.0.0",
				native_source(1, json!({"adapter": "skill_roots", "roots": roots})),
			),
			"invalid Skill context roots",
		)
		.await;
	}
	refused(
		&registrar,
		&definition(
			"source",
			"domain-source-invalid",
			"1.0.0",
			native_source(1, json!({"adapter": "skill_roots", "roots": ["skills"]})),
		),
		"Skill roots must address a mounted .agents/skills directory",
	)
	.await;
	for source in [
		json!({"scope": "thread", "memory": {"id": "aidash.memory", "version": "1.0.0"}, "max_tokens": 0}),
		json!({"scope": "thread", "memory": {"id": "aidash.memory", "version": "1.invalid.0"}, "max_tokens": 1000}),
	] {
		refused(
			&registrar,
			&definition("source", "domain-source-invalid", "1.0.0", source),
			"memory source requires a versioned provider and positive context cap",
		)
		.await;
	}
	for version in ["1.0.0", "latest"] {
		refused(
			&registrar,
			&definition(
				"source",
				"domain-source-invalid",
				"1.0.0",
				json!({"scope": "thread", "memory": {"id": "aidash.memory", "version": version}, "max_tokens": 1000}),
			),
			"memory role aidash.memory requires an immutable local memory definition",
		)
		.await;
	}

	// A Tool is a versioned Provider descriptor, and its transport repeats the
	// provider's own admission rules.
	let tool = |id: &str, config: Value| definition("tool", id, "1.0.0", config);
	refused(
		&registrar,
		&tool(
			"domain-tool-invalid",
			json!({"transport": "http", "endpoint": "https://example.com", "replay": "read_only"}),
		),
		"Tool registration requires a versioned Provider descriptor",
	)
	.await;
	for (config, reason) in [
		(
			tool_config(
				"",
				"integration",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({}),
			),
			"descriptor requires a versioned provider and operation",
		),
		(
			{
				let mut config = tool_config(
					"integration.http@1",
					"integration",
					Some(http_transport("https://example.com/api", "read_only")),
					json!({}),
				);
				config["default_alias"] = json!("bad alias");
				config
			},
			"tool alias must contain",
		),
		(
			{
				let mut config = tool_config(
					"integration.http@1",
					"integration",
					Some(http_transport("https://example.com/api", "read_only")),
					json!({}),
				);
				let reference =
					json!({"registry_deployment": NODE, "id": "domain-poll", "version": "1.0.0"});
				config["lifecycle"] = json!({"poll": reference, "cancel": reference});
				config
			},
			"invalid operation lifecycle identities",
		),
		(
			tool_config(
				"integration.http@1",
				"builtin",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({}),
			),
			"integration descriptor cannot declare system tier or lifecycle",
		),
		(
			tool_config("integration.http@1", "integration", None, json!({})),
			"integration requires transport configuration",
		),
		(
			tool_config(
				"integration.mcp@1",
				"integration",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({}),
			),
			"unknown or incompatible integration provider",
		),
		(
			tool_config(
				"integration.http@1",
				"integration",
				Some(http_transport("https://example.com/api", "sometimes")),
				json!({}),
			),
			"replay must be read_only, idempotent or unsafe",
		),
		(
			tool_config(
				"integration.mcp@1",
				"integration",
				Some(json!({
					"transport": "mcp", "endpoint": "https://example.com/mcp",
					"tool_name": "search", "replay": "idempotent"
				})),
				json!({}),
			),
			"idempotent MCP tools require an idempotency_argument",
		),
		(
			tool_config(
				"integration.http@1",
				"integration",
				Some(json!({
					"transport": "http", "endpoint": "https://example.com/api",
					"replay": "read_only", "secret": "domain-tenant-secret"
				})),
				json!({}),
			),
			"Tenant Secrets are not available on this Deployment",
		),
		(
			tool_config(
				"integration.http@1",
				"integration",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({"allowed_hosts": ["example.com"]}),
			),
			"provider does not support the submitted restriction",
		),
		(
			tool_config(
				"integration.http@1",
				"integration",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({"concurrency": "shared_read"}),
			),
			"claims more concurrency safety than its provider",
		),
	] {
		refused(&registrar, &tool("domain-tool-invalid", config), reason).await;
	}

	// An External service gets one HTTPS base URL, unique methods and bounded limits.
	for (config, reason) in [
		(
			json!({"base_url": "http://example.com/api", "methods": ["GET"]}),
			"requires one HTTPS base URL",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": []}),
			"methods must be unique HTTP methods",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": ["GET", "GET"]}),
			"methods must be unique HTTP methods",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": ["TRACE"]}),
			"methods must be unique HTTP methods",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": ["GET"],
				"limits": {"sent_bytes": 0, "received_bytes": 1, "requests": 1}}),
			"External service limits must be positive signed integers",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": ["GET"],
				"limits": {"sent_bytes": 1073741825, "received_bytes": 1, "requests": 1}}),
			"External service limits exceed Deployment ceilings",
		),
		(
			json!({"base_url": "https://example.com/api", "methods": ["GET"], "secret": "domain-secret"}),
			"Tenant Secrets are unavailable",
		),
	] {
		refused(
			&registrar,
			&definition(
				"external_service",
				"domain-service-invalid",
				"1.0.0",
				config,
			),
			reason,
		)
		.await;
	}

	// Assert: every refusal above left the Registry and its events untouched.
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.registry
			.list(outside, &tenant, &Default::default())
			.await)
		.await
		.unwrap(),
		seeded
	);
	let definitions = Definition::objects()
		.all()
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(definitions.len(), seeded.len());

	// A corrected definition of each kind registers.
	for entry in [
		definition(
			"model",
			"domain-model",
			"1.0.0",
			json!({"provider": "openai_compatible", "model_id": "fixture",
				"endpoint": "https://compatible.example/v1", "context_window": 65536,
				"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {}}),
		),
		definition(
			"agent",
			"domain-agent-valid",
			"1.0.0",
			agent_config(None, json!([])),
		),
		definition(
			"bundle",
			"domain-bundle-valid",
			"1.0.0",
			json!({"members": [{"registry_deployment": NODE, "id": "aidash.workspace_read", "version": "1.0.0"}]}),
		),
		definition(
			"source",
			"domain-source-valid",
			"1.0.0",
			native_source(1, json!({"adapter": "workspace_retrieval"})),
		),
		definition(
			"tool",
			"domain-tool-valid",
			"1.0.0",
			tool_config(
				"integration.http@1",
				"integration",
				Some(http_transport("https://example.com/api", "read_only")),
				json!({}),
			),
		),
		definition(
			"external_service",
			"domain-service-valid",
			"1.0.0",
			json!({"base_url": "https://example.com/api", "methods": ["GET", "POST"]}),
		),
	] {
		let created = assert_json(
			registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap(),
			200,
		);
		assert_eq!(created["id"], entry["id"]);
		assert_eq!(created["kind"], entry["kind"]);
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.registry
			.list(outside, &tenant, &Default::default())
			.await)
		.await
		.unwrap()
		.len(),
		seeded.len() + 6
	);
}

fn carry_result(body: &Value) -> &Value {
	body["carry_results"]
		.as_array()
		.unwrap_or_else(|| panic!("carry_results: {body}"))
		.first()
		.unwrap_or_else(|| panic!("one live Node: {body}"))
}

fn changed(body: &Value) -> Vec<String> {
	carry_result(body)["changed"]
		.as_array()
		.unwrap_or_else(|| panic!("changed: {body}"))
		.iter()
		.map(|value| value.as_str().unwrap().to_owned())
		.collect()
}

#[rstest]
#[tokio::test]
async fn catalog_carry_over_reports_each_changed_consent_surface(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: register one version of each kind and approve it for carrying.
	let app = endpoint.await;
	let registrar = tenant_subject(&app, "registrar").await;
	let model = |endpoint: &str, version: &str| {
		definition(
			"model",
			"domain-carry-model",
			version,
			json!({"provider": "openai_compatible", "model_id": "fixture",
				"endpoint": endpoint, "context_window": 65536,
				"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {}}),
		)
	};
	let tool = |endpoint: &str, replay: &str, secret_owner: Option<&str>, version: &str| {
		let mut transport = json!({
			"transport": "http", "endpoint": endpoint, "replay": replay
		});
		if let Some(owner) = secret_owner {
			transport["secret_owner"] = json!(owner);
		}
		definition(
			"tool",
			"domain-carry-tool",
			version,
			tool_config(
				"integration.http@1",
				"integration",
				Some(transport),
				json!({}),
			),
		)
	};
	let service = |base_url: &str, version: &str| {
		definition(
			"external_service",
			"domain-carry-service",
			version,
			json!({"base_url": base_url, "methods": ["GET"]}),
		)
	};
	for entry in [
		model("https://compatible.example/v1", "1.0.0"),
		tool("https://example.com/a", "unsafe", Some("personal"), "1.0.0"),
		service("https://example.com/api", "1.0.0"),
	] {
		assert_json(
			registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap(),
			200,
		);
	}
	for (id, version) in [
		("domain-carry-model", "1.0.0"),
		("domain-carry-tool", "1.0.0"),
		("domain-carry-service", "1.0.0"),
	] {
		// A Catalog Approval carries by default; the direct service helper used
		// elsewhere does not set that option, so approve through the API here.
		assert_json(
			registrar
				.post(
					"/api/authorization/endpoint/catalog",
					&json!({
						"node": aidash_domain::nodes::NodeName::derived("endpoint"),
						"entry": {"id": id, "version": version},
						"expected_revision": 0,
						"enabled": true,
						"carry_over": true
					}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
	}

	// Act + Assert: a changed endpoint host, secret owner, read-only claim or
	// configuration blocks the carry and names what changed.
	let changed_model = assert_json(
		registrar
			.post(
				"/api/registry",
				&model("https://other.example/v1", "1.0.1"),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(carry_result(&changed_model)["carried"], false);
	assert!(
		changed(&changed_model)
			.iter()
			.any(|change| change == "endpoint host"),
		"{changed_model}"
	);
	let same_model = assert_json(
		registrar
			.post(
				"/api/registry",
				&model("https://compatible.example/v1", "1.0.2"),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(carry_result(&same_model)["carried"], true, "{same_model}");
	assert!(changed(&same_model).is_empty(), "{same_model}");

	let other_host = assert_json(
		registrar
			.post(
				"/api/registry",
				&tool(
					"https://other.example/a",
					"unsafe",
					Some("personal"),
					"1.0.1",
				),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(
		changed(&other_host)
			.iter()
			.any(|change| change == "endpoint host"),
		"{other_host}"
	);
	let wider_owner = assert_json(
		registrar
			.post(
				"/api/registry",
				&tool("https://example.com/a", "unsafe", None, "1.0.2"),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(
		changed(&wider_owner)
			.iter()
			.any(|change| change == "secret owner"),
		"{wider_owner}"
	);
	let read_only = assert_json(
		registrar
			.post(
				"/api/registry",
				&tool(
					"https://example.com/a",
					"read_only",
					Some("personal"),
					"1.0.3",
				),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(
		changed(&read_only)
			.iter()
			.any(|change| change == "read-only operation"),
		"{read_only}"
	);
	let same_tool = assert_json(
		registrar
			.post(
				"/api/registry",
				&tool("https://example.com/a", "unsafe", Some("personal"), "1.0.4"),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(carry_result(&same_tool)["carried"], true, "{same_tool}");

	let other_path = assert_json(
		registrar
			.post(
				"/api/registry",
				&service("https://example.com/other", "1.0.1"),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(
		changed(&other_path)
			.iter()
			.any(|change| change == "configuration"),
		"{other_path}"
	);
}

/// A person who names no policy version gets the current one written into the
/// definition, so a later release cannot change what it means (ADR 0249).
#[rstest]
#[tokio::test]
async fn minimal_definitions_are_registered_with_the_latest_policies(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let registrar = tenant_subject(&app, "registrar").await;
	let mut source = native_source(1, json!({"adapter": "workspace_retrieval"}));
	source["context_source"] = json!({
		"provider": "aidash.native-context/1", "operation": "workspace_retrieval",
		"tools": {"read": [], "write": [], "detail": null}
	});
	let entries = [
		definition(
			"model",
			"domain-model",
			"1.0.0",
			json!({
				"provider": "openai_compatible", "model_id": "fixture",
				"endpoint": "http://127.0.0.1:9/v1", "context_window": 128_000,
				"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {}
			}),
		),
		definition(
			"agent",
			"domain-agent",
			"1.0.0",
			json!({
				"model": {"id": "domain-model", "version": "1.0.0"}, "instructions": "Help"
			}),
		),
		definition("source", "domain-source", "1.0.0", source),
	];

	// Act: registering twice is a replay of the same definition.
	let mut stored = Vec::new();
	for entry in &entries {
		for _ in 0..2 {
			assert_json(
				registrar
					.post("/api/registry", entry, "json")
					.await
					.unwrap(),
				200,
			);
		}
		let id = &entry["id"];
		let approval = json!({
			"node": aidash_domain::nodes::NodeName::derived("endpoint"),
			"entry": {"id": id, "version": "1.0.0"}, "expected_revision": 0, "enabled": true
		});
		assert_json(
			registrar
				.post("/api/authorization/endpoint/catalog", &approval, "json")
				.await
				.unwrap(),
			200,
		);
		let path = format!("/api/registry/{}/1.0.0", id.as_str().unwrap());
		stored.push(assert_json(registrar.get(&path).await.unwrap(), 200));
	}

	// Assert
	assert_eq!(stored[1]["config"]["projection_version"], "native");
	assert_eq!(stored[1]["config"]["harness_contract"], "structured@4");
	assert_eq!(
		stored[2]["config"]["context_source"]["refresh"],
		"revision-bound@1"
	);
	assert_eq!(
		stored[2]["config"]["context_source"]["query"],
		"accepted-inputs-first@1"
	);

	// A new version may name the current Query Policy, never the retired one.
	for (version, query, status) in [
		("1.0.1", "accepted-inputs-first@1", 200),
		("1.0.2", "task-inputs@1", 400),
	] {
		let mut entry = entries[2].clone();
		entry["version"] = json!(version);
		entry["config"]["context_source"]["query"] = json!(query);
		let response = registrar
			.post("/api/registry", &entry, "json")
			.await
			.unwrap();
		let body = assert_json(response, status);
		if status != 200 {
			assert!(body.to_string().contains("task-inputs@1"), "{body}");
		}
	}

	// Serde would read this declaration by position. It is a client error.
	let mut positional = entries[2].clone();
	positional["version"] = json!("1.0.3");
	positional["config"]["context_source"] = json!(["aidash.native-context/1", "workspace_retrieval", {"read":[],"write":[],"detail":null}]);
	let response = registrar
		.post("/api/registry", &positional, "json")
		.await
		.unwrap();
	let body = assert_json(response, 400);
	assert!(
		body.to_string()
			.contains("context_source must be an object"),
		"{body}"
	);
}
