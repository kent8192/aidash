//! Provider tools (ADR 0103) through registration and Catalog Approval: an Agent Binding must
//! pin every spending cap within Aidash limits on an eligible OpenRouter model, and a risky tool
//! is approved only with its recorded disclosure acknowledged.
use crate::support::{EndpointFixture, assert_json, endpoint};
use crate::{post, refused, tenant};
use aidash_server::database::test_root;

use aidash_domain::tool::provider_tools::warning_acknowledgment;
use reinhardt::test::APIClient;
use rstest::rstest;
use serde_json::{Value, json};

const NODE: &str = "aidash://endpoint-test";

fn model(id: &str, config: Value) -> Value {
	json!({"id":id,"version":"1.0.0","kind":"model","name":{"en":id},"description":{"en":"Provider tools"},"schema":{},"config":config})
}

/// An OpenRouter route with the Tenant's Provider Credential, over `wire_api`.
fn openrouter(wire_api: &str) -> Value {
	json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"openai/gpt-4.1",
		"endpoint":"https://openrouter.ai/api/v1","wire_api":wire_api,"context_window":128000,
		"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}})
}

/// An Agent on `model` whose only Binding is the Provider tool `tool` with `narrow`.
fn agent(id: &str, model: &str, tool: &str, narrow: Option<Value>) -> Value {
	let mut binding = json!({"kind":"tool","target":{"registry_deployment":NODE,"id":format!("provider.openrouter.{tool}"),"version":"1.0.0"}});
	if let Some(narrow) = narrow {
		binding["narrow"] = json!({"provider_tool":narrow});
	}
	json!({"id":id,"version":"1.0.0","kind":"agent","name":{"en":id},"description":{"en":"Provider tools"},"schema":{},
		"config":{"model":{"id":model,"version":"1.0.0"},"instructions":"Help","bindings":[binding],"remove_default":[]}})
}

fn search(max_tool_calls: u32, parameters: Value) -> Value {
	json!({"max_tool_calls":max_tool_calls,"parameters":parameters})
}

async fn register(client: &APIClient, entry: Value) -> (u16, Value) {
	post(client, "/api/registry", entry).await
}

/// A credential-backed model requires a configured Secret Store.
async fn with_provider_credentials(mut fixture: EndpointFixture) -> EndpointFixture {
	let key = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(key.path(), "11".repeat(32)).unwrap();
	test_root(async |outside| {
		aidash_server::bootstrap::configure_provider_credentials(
			outside,
			&mut fixture.runtime.store,
			&serde_json::from_value(json!({
				"store":{"kind":"postgres","master_key":{"file":key.path()}},
				"fingerprint_key":{"file":key.path()}
			}))
			.unwrap(),
		)
		.await
	})
	.await
	.unwrap();
	fixture.runtime.registry = fixture
		.runtime
		.registry
		.clone()
		.with_provider_credentials(true);
	fixture.context.set_singleton(fixture.runtime.clone());
	fixture
}

/// Registering an OpenRouter model over HTTP without a Wire API or Cache Mode
/// stores the ones its family passed the live probe on (ADR 0251), and the
/// public read returns them. A format Responses refuses is a 400 at once.
#[rstest]
#[tokio::test]
async fn registration_pins_the_wire_api_and_cache_mode_of_the_model_family(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = with_provider_credentials(endpoint.await).await;
	let (owner, _) = tenant(&fixture).await;
	let config = |model_id: &str, modalities: &[&str]| {
		let mut config = openrouter("chat");
		config.as_object_mut().unwrap().remove("wire_api");
		config["model_id"] = json!(model_id);
		config["modalities"] = json!(modalities);
		config
	};
	let audio = &["text", "image", "audio"];
	for (id, model_id, modalities, wire_api, cache_mode) in [
		(
			"claude",
			"anthropic/claude-haiku-5.5",
			&["text"][..],
			"responses",
			json!("explicit"),
		),
		(
			"claude-unestablished",
			"anthropic/claude-sonnet-5.6",
			&["text"],
			"chat",
			json!("explicit"),
		),
		(
			"gpt-audio",
			"openai/gpt-6.3-astra",
			audio,
			"responses",
			json!("explicit"),
		),
		(
			"gemini",
			"google/gemini-3.8-flash",
			&["text"],
			"responses",
			Value::Null,
		),
		(
			"gemini-audio",
			"google/gemini-3.8-flash",
			audio,
			"chat",
			Value::Null,
		),
		(
			"unprobed",
			"deepseek/deepseek-v4",
			&["text"],
			"chat",
			Value::Null,
		),
	] {
		// Act
		let (status, created) = register(&owner, model(id, config(model_id, modalities))).await;
		// Assert
		assert_eq!(status, 200, "{created}");
		crate::support::approve(&fixture, "acme", id, "1.0.0").await;
		let stored = assert_json(
			owner
				.get(&format!("/api/registry/{id}/1.0.0"))
				.await
				.unwrap(),
			200,
		);
		assert_eq!(stored["config"]["wire_api"], wire_api, "{id}");
		assert_eq!(stored["config"]["cache_mode"], cache_mode, "{id}");
		assert_eq!(stored["config"], created["config"], "{id}");
	}
	let mut flac = config("openai/gpt-6.3-astra", audio);
	flac["wire_api"] = json!("responses");
	flac["media_routes"] = json!([{"tag":"openai","formats":["wav","flac"],"source":"approval",
		"verified_at":"2026-12-22T00:00:00Z","expires_at":"2027-12-22T00:00:00Z"}]);
	refused(
		register(&owner, model("refused-format", flac)).await,
		"a flac media route",
	);
}

#[rstest]
#[tokio::test]
async fn a_provider_tool_binding_pins_caps_within_limits_on_an_eligible_openrouter_model(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = with_provider_credentials(endpoint.await).await;
	let (owner, _) = tenant(&fixture).await;
	for (id, config) in [
		("router-chat", openrouter("chat")),
		("router-responses", openrouter("responses")),
	] {
		let (status, body) = register(&owner, model(id, config)).await;
		assert_eq!(status, 200, "{body}");
	}
	let mut keyless = openrouter("chat");
	keyless
		.as_object_mut()
		.unwrap()
		.remove("provider_credential");
	keyless.as_object_mut().unwrap().remove("wire_api");
	// A Keyless endpoint is an OpenAI-compatible route, never an OpenRouter one (#1169).
	keyless["provider"] = json!("openai_compatible");
	let (status, body) = register(&owner, model("router-keyless", keyless)).await;
	assert_eq!(status, 200, "{body}");
	let valid = json!({"engine":"exa","max_results":5,"max_total_results":15});
	// Act + Assert: each refusal names why, and nothing is stored for it.
	refused(
		register(&owner, agent("no-caps", "router-chat", "web_search", None)).await,
		"PROVIDER_TOOL_PARAMETERS: openrouter:web_search: missing provider_tool object",
	);
	for (id, narrow) in [
		("too-many-calls", search(9, valid.clone())),
		("no-calls", search(0, valid.clone())),
		(
			"unknown-engine",
			search(
				3,
				json!({"engine":"google","max_results":5,"max_total_results":15}),
			),
		),
		(
			"inverted-totals",
			search(
				3,
				json!({"engine":"exa","max_results":10,"max_total_results":5}),
			),
		),
		(
			"both-domain-lists",
			search(
				3,
				json!({"engine":"exa","max_results":5,"max_total_results":15,
					"allowed_domains":["docs.example.com"],"excluded_domains":["ads.example.com"]}),
			),
		),
		(
			"unknown-field",
			search(
				3,
				json!({"engine":"exa","max_results":5,"max_total_results":15,"country":"jp"}),
			),
		),
	] {
		refused(
			register(&owner, agent(id, "router-chat", "web_search", Some(narrow))).await,
			"PROVIDER_TOOL_PARAMETERS",
		);
	}
	refused(
		register(
			&owner,
			agent(
				"inherits",
				"router-responses",
				"subagent",
				Some(search(
					2,
					json!({"model":"openai/gpt-4.1-mini","max_completion_tokens":1024,"max_tool_calls":2,
						"tools":[],"inherit_functions":true}),
				)),
			),
		)
		.await,
		"PROVIDER_TOOL_PARAMETERS",
	);
	refused(
		register(
			&owner,
			agent(
				"keyless",
				"router-keyless",
				"web_search",
				Some(search(3, valid.clone())),
			),
		)
		.await,
		"PROVIDER_TOOL_MODEL",
	);
	let advisor = search(
		2,
		json!({"model":"openai/gpt-4.1-mini","max_completion_tokens":1024,"forward_transcript":false,"stream":false}),
	);
	refused(
		register(
			&owner,
			agent(
				"advisor-chat",
				"router-chat",
				"advisor",
				Some(advisor.clone()),
			),
		)
		.await,
		"PROVIDER_TOOL_MODEL",
	);
	let mut online = openrouter("chat");
	online["model_id"] = json!("openai/gpt-4.1:online");
	refused(
		register(&owner, model("router-online", online)).await,
		"IMPLICIT_PROVIDER_TOOL",
	);
	let (status, searcher) = register(
		&owner,
		agent(
			"searcher",
			"router-chat",
			"web_search",
			Some(search(3, valid.clone())),
		),
	)
	.await;
	let (advisor_status, advised) = register(
		&owner,
		agent("advised", "router-responses", "advisor", Some(advisor)),
	)
	.await;
	assert_eq!(status, 200, "{searcher}");
	assert_eq!(advisor_status, 200, "{advised}");
	// The readable Catalog needs the model and Tool approved before the Agent.
	for id in ["router-chat", "provider.openrouter.web_search", "searcher"] {
		assert_json(
			owner
				.post(
					"/api/authorization/acme/catalog",
					&json!({"node":aidash_domain::nodes::NodeName::derived("acme"),
						"entry":{"id":id,"version":"1.0.0"},"enabled":true,"expected_revision":0}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
	}
	let stored = assert_json(
		owner.get("/api/registry/searcher/1.0.0").await.unwrap(),
		200,
	);
	assert_eq!(
		stored["config"]["bindings"][0]["narrow"]["provider_tool"],
		search(3, valid),
		"the Binding keeps exactly the caps its author pinned"
	);
}

#[rstest]
#[tokio::test]
async fn a_risky_provider_tool_is_approved_only_with_its_disclosure_acknowledged(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	let (owner, reader) = tenant(&fixture).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let approval = |id: &str, acknowledged: Option<bool>| {
		let mut body = json!({"node":node,"entry":{"id":format!("provider.openrouter.{id}"),"version":"1.0.0"},"enabled":true,"expected_revision":0});
		if let Some(acknowledged) = acknowledged {
			body["provider_warning_acknowledged"] = json!(acknowledged);
		}
		body
	};
	// Act
	let mut unacknowledged = Vec::new();
	for id in ["advisor", "subagent", "tool_search", "shell"] {
		unacknowledged.push((
			id,
			post(
				&owner,
				"/api/authorization/acme/catalog",
				approval(id, Some(false)),
			)
			.await,
		));
	}
	let (search_status, search_body) = post(
		&owner,
		"/api/authorization/acme/catalog",
		approval("web_search", None),
	)
	.await;
	let (advisor_status, advisor_body) = post(
		&owner,
		"/api/authorization/acme/catalog",
		approval("advisor", Some(true)),
	)
	.await;
	let (reader_status, _) = post(
		&reader,
		"/api/authorization/acme/catalog",
		approval("subagent", Some(true)),
	)
	.await;
	// Assert
	for (id, (status, body)) in unacknowledged {
		assert_eq!(status, 400, "{id}: {body}");
		assert!(
			body.to_string()
				.contains("PROVIDER_TOOL_ACKNOWLEDGMENT_REQUIRED"),
			"{id}: {body}"
		);
	}
	assert_eq!(
		search_status, 200,
		"a tool without a warning needs no acknowledgment: {search_body}"
	);
	assert_eq!(advisor_status, 200, "{advisor_body}");
	assert_eq!(reader_status, 403, "approving needs catalog authority");
	let mut versions = Vec::new();
	let mut offset = 0;
	loop {
		let page = assert_json(
			owner
				.get(&format!(
					"/api/registry/versions?node={node}&offset={offset}"
				))
				.await
				.unwrap(),
			200,
		);
		versions.extend(page["versions"].as_array().unwrap().iter().cloned());
		let Some(next) = page["next_offset"].as_u64() else {
			break;
		};
		assert!(next > offset, "the versions cursor advances");
		offset = next;
	}
	let version = |id: &str| {
		versions
			.iter()
			.find(|row| row["entry"]["id"] == format!("provider.openrouter.{id}"))
			.unwrap_or_else(|| panic!("missing Provider tool {id}"))
	};
	let disclosure = warning_acknowledgment("provider.openrouter.advisor", "1.0.0").unwrap();
	let advisor = version("advisor");
	assert_eq!(advisor["approval"]["enabled"], true);
	assert_eq!(advisor["history"].as_array().unwrap().len(), 1);
	assert_eq!(
		advisor["history"][0]["provider_warning_acknowledgment"], disclosure,
		"the approval records the exact disclosure that was acknowledged"
	);
	let shell = version("shell");
	assert_eq!(
		shell["provider_warning"],
		warning_acknowledgment("provider.openrouter.shell", "1.0.0").unwrap(),
		"the warning is visible before approval"
	);
	for id in ["subagent", "tool_search", "shell"] {
		let row = version(id);
		assert!(
			row["approval"].is_null(),
			"the refused {id} approval recorded nothing"
		);
		assert!(
			row["history"].as_array().unwrap().is_empty(),
			"the refused {id} approval has no history"
		);
	}
}

/// Configure the fixture's Secret Store so an OpenRouter Provider Credential model is admissible.
async fn provider_credentials(fixture: &mut EndpointFixture) {
	let key = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(key.path(), "11".repeat(32)).unwrap();
	test_root(async |outside| {
		aidash_server::bootstrap::configure_provider_credentials(
			outside,
			&mut fixture.runtime.store,
			&serde_json::from_value(json!({
				"store":{"kind":"postgres","master_key":{"file":key.path()}},
				"fingerprint_key":{"file":key.path()}
			}))
			.unwrap(),
		)
		.await
	})
	.await
	.unwrap();
	fixture.runtime.registry = fixture
		.runtime
		.registry
		.clone()
		.with_provider_credentials(true);
	fixture.context.set_singleton(fixture.runtime.clone());
}

#[rstest]
#[tokio::test]
async fn every_provider_tool_accepts_only_its_own_bounded_parameters(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: an OpenRouter Provider Credential model of each wire API.
	let mut fixture = endpoint.await;
	provider_credentials(&mut fixture).await;
	let (owner, _) = tenant(&fixture).await;
	for (id, config) in [
		("router-chat", openrouter("chat")),
		("router-responses", openrouter("responses")),
	] {
		let (status, body) = register(&owner, model(id, config)).await;
		assert_eq!(status, 200, "{body}");
	}

	// Act + Assert: one valid Binding per Provider tool.
	let valid = [
		(
			"web_fetch",
			"router-chat",
			search(
				3,
				json!({"engine":"exa","max_content_tokens":8192,"allowed_domains":["docs.example.com"]}),
			),
		),
		(
			"datetime",
			"router-chat",
			search(3, json!({"timezone":"Asia/Tokyo"})),
		),
		(
			"fusion",
			"router-chat",
			search(
				3,
				json!({"analysis_models":["openai/gpt-4.1-mini"],"model":"openai/gpt-4.1",
					"max_tool_calls":2,"max_completion_tokens":4096}),
			),
		),
		(
			"tool_search",
			"router-responses",
			search(3, json!({"max_results":5})),
		),
		// `experimental__search_models` is not seeded until OpenRouter
		// documents it (9e7a277dec), so it has no Binding to register.
		(
			"subagent",
			"router-responses",
			search(
				2,
				json!({"model":"openai/gpt-4.1-mini","max_completion_tokens":1024,
					"max_tool_calls":2,"tools":[],"inherit_functions":false}),
			),
		),
		(
			"shell",
			"router-responses",
			search(
				3,
				json!({"engine":"openrouter","environment":{"type":"container_reference",
					"network_policy":{"type":"allowlist","allowed_domains":["example.com"]}}}),
			),
		),
	];
	for (tool, model, narrow) in valid {
		let id = format!("valid-{tool}");
		let (status, body) = register(&owner, agent(&id, model, tool, Some(narrow))).await;
		assert_eq!(status, 200, "{tool}: {body}");
	}

	// Each tool refuses fields and bounds it does not declare.
	for (index, (tool, model, narrow)) in [
		(
			"web_fetch",
			"router-chat",
			search(3, json!({"engine":"exa"})),
		),
		(
			"web_fetch",
			"router-chat",
			search(3, json!({"engine":"google","max_content_tokens":8192})),
		),
		(
			"web_fetch",
			"router-chat",
			search(3, json!({"engine":"exa","max_content_tokens":16385})),
		),
		(
			"web_fetch",
			"router-chat",
			search(
				3,
				json!({"engine":"exa","max_content_tokens":8192,"allowed_domains":[]}),
			),
		),
		(
			"web_fetch",
			"router-chat",
			search(
				3,
				json!({"engine":"exa","max_content_tokens":8192,"blocked_domains":["bad/domain"]}),
			),
		),
		(
			"datetime",
			"router-chat",
			search(3, json!({"timezone":"bad timezone"})),
		),
		("datetime", "router-chat", search(3, json!({"timezone":""}))),
		(
			"fusion",
			"router-chat",
			search(
				3,
				json!({"analysis_models":[],"model":"openai/gpt-4.1",
					"max_tool_calls":2,"max_completion_tokens":4096}),
			),
		),
		(
			"fusion",
			"router-chat",
			search(
				3,
				json!({"analysis_models":["openai/gpt-4.1-mini"],"model":"openrouter/gpt-4.1",
					"max_tool_calls":2,"max_completion_tokens":4096}),
			),
		),
		(
			"fusion",
			"router-chat",
			search(
				3,
				json!({"analysis_models":["openai/gpt-4.1-mini"],"model":"openai/gpt-4.1",
					"max_tool_calls":0,"max_completion_tokens":4096}),
			),
		),
		(
			"tool_search",
			"router-responses",
			search(3, json!({"max_results":11})),
		),
		(
			"advisor",
			"router-responses",
			search(
				2,
				json!({"model":"openai/gpt-4.1-mini","max_completion_tokens":1024,
					"forward_transcript":false,"stream":true}),
			),
		),
		(
			"subagent",
			"router-responses",
			search(
				2,
				json!({"model":"openai/gpt-4.1-mini","max_completion_tokens":1024,
					"max_tool_calls":2,"tools":["web_search"],"inherit_functions":false}),
			),
		),
		(
			"shell",
			"router-responses",
			search(
				3,
				json!({"engine":"anthropic","environment":{"type":"container_reference",
					"network_policy":{"type":"disabled"}}}),
			),
		),
		(
			"shell",
			"router-responses",
			search(
				3,
				json!({"engine":"openrouter","environment":{"type":"container",
					"network_policy":{"type":"disabled"}}}),
			),
		),
	]
	.into_iter()
	.enumerate()
	{
		let id = format!("invalid-{index}");
		refused(
			register(&owner, agent(&id, model, tool, Some(narrow))).await,
			"PROVIDER_TOOL_PARAMETERS",
		);
	}
	// The network policy has its own closed shape and exact lowercase hostnames.
	for (index, policy) in [
		json!({"type":"disabled","extra":true}),
		json!({"type":"allowlist","allowed_domains":[]}),
		json!({"type":"allowlist","allowed_domains":["EXAMPLE.com"]}),
		json!({"type":"allowlist","allowed_domains":["-bad.example"]}),
		json!({"type":"allowlist","allowed_domains":(0..33)
			.map(|index| format!("host{index}.example"))
			.collect::<Vec<_>>()}),
	]
	.into_iter()
	.enumerate()
	{
		let id = format!("invalid-network-{index}");
		refused(
			register(
				&owner,
				agent(
					&id,
					"router-responses",
					"shell",
					Some(search(
						3,
						json!({"engine":"openrouter","environment":{"type":"container_reference",
							"network_policy":policy}}),
					)),
				),
			)
			.await,
			"PROVIDER_TOOL_NETWORK",
		);
	}
}
