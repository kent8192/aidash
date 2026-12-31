use super::*;
use crate::external_agent::{ExternalAgentSnapshot, Harness};
use crate::projection::CacheScope;
use crate::provider::{InputFormat, ToolCall, ToolSpec};
use crate::registry::EntityRef;
use crate::registry::bindings::{
	BindingOrigin, BindingSnapshot, Narrowing, QualifiedRef, ResolvedBinding, ResolvedDefinition,
};
use crate::standing_instructions::StandingInstructions;
use crate::tool::provider_tools;
use rstest::rstest;
use uuid::Uuid;

#[test]
fn volatile_pressure_never_changes_the_stable_prefix_or_truncates_identifiers() {
	let stable = json!({
		"identity":{"id":"agent","version":"1.2.3"},
		"task":{"task_id":"t-17","content":[{"text":"観測".repeat(500)}]}
	});
	let mut light = stable.clone();
	let mut busy = stable;
	busy["url_intents"] = json!(["old".repeat(250), "recent"]);
	let quota = stable_snapshot_quota(2048);
	bound_native_snapshot(&mut light, quota, 96).unwrap();
	bound_native_snapshot(&mut busy, quota, 96).unwrap();

	assert_eq!(light["task"], busy["task"]);
	assert_eq!(busy["task"]["task_id"], "t-17");
	assert_eq!(busy["identity"], json!({"id":"agent","version":"1.2.3"}));
	assert!(
		busy["task"]["content"][0]["text"]
			.as_str()
			.unwrap()
			.ends_with("… [truncated]")
	);
	assert_eq!(busy["snapshot_truncated"], true);
	assert_eq!(busy["url_intents"], json!(["recent"]));
	assert!(light.to_string().len() <= quota);

	let identity = json!({"id":"x".repeat(300),"version":"1".repeat(300)});
	let mut impossible = json!({"identity":identity,"clock":"noon"});
	assert!(matches!(
		bound_native_snapshot(&mut impossible, 128, 64),
		Err(Error::Invalid(_))
	));
	assert_eq!(impossible["identity"], identity);
	assert_eq!(impossible["clock"], "noon");
}

#[test]
fn summary_omits_personal_documents_without_mutating_the_pinned_request() {
	let mut pinned = json!({"task":{"state":{"a":"A".repeat(160),"b":"B".repeat(160)}}});
	bound_snapshot(&mut pinned, 240).unwrap();
	assert_eq!(pinned["task"]["state"], json!({"b":"B".repeat(160)}));
	pinned["reference_documents"] = json!([{"text":"private attachment"}]);
	let summary = compaction_snapshot(&pinned);
	assert_eq!(summary["task"], pinned["task"]);
	assert!(summary.get("reference_documents").is_none());
	assert_eq!(
		pinned["reference_documents"][0]["text"],
		"private attachment"
	);
}

#[rstest]
#[case(InputFormat::Chat)]
#[case(InputFormat::Responses)]
fn optional_context_quota_accounts_for_complete_request_framing(#[case] format: InputFormat) {
	let projection = RequestProjection::Native(CacheScope {
		workspace_id: Uuid::from_u128(1).into(),
		key_version: 1,
	});
	let tools = [spec("read")];
	let pinned = json!({"identity":{"id":"a"},"task":{"title":"測定"}});
	let mut context = Context::default();
	let budget = RequestBudget {
		window: 32768,
		input_format: format,
		instructions: "Measure",
		tools: &tools,
		projection: &projection,
	};
	let request = budget.request(&context, &pinned);
	let fixed = request.projection_bytes();
	assert!(
		fixed >= request.input_body().to_string().len(),
		"the quota never undercounts what is sent"
	);
	let quota = |window| {
		request_context_budget(window, "Measure", &tools, &pinned, &projection, format).unwrap()
	};
	assert_eq!(quota(32768), 32768 - fixed);
	assert_eq!(quota(fixed - 1), 0);
	context.push(ContextEvent::tool(
		ToolCall {
			id: "1".into(),
			name: "read".into(),
			arguments: json!({}),
		},
		json!({"value":42}),
	));
	let remaining = budget.remaining(&context, &pinned);
	assert_eq!(
		remaining,
		32768 - budget.request(&context, &pinned).projection_bytes()
	);
	assert!(remaining < quota(32768));
}

fn spec(alias: &str) -> ToolSpec {
	ToolSpec {
		name: alias.into(),
		description: alias.into(),
		parameters: json!({"type":"object"}),
	}
}

#[test]
fn only_exposed_read_only_provider_tools_are_delegated_to_the_model() {
	let workspace_id = Uuid::from_u128(1).into();
	let mut snapshot = BindingSnapshot {
		workspace_id,
		schema_version: 1,
		agent: QualifiedRef {
			id: "assistant".into(),
			version: "1.0.0".into(),
		},
		bindings: vec![],
		definitions: vec![],
		agent_plugins: vec![],
	};
	for (alias, tool_type, excluded) in [
		("search", "openrouter:web_search", false),
		("advisor", "openrouter:advisor", false),
		("clock", "openrouter:datetime", false),
		("fetch", "openrouter:web_fetch", true),
	] {
		let declaration = provider_tools::declaration(tool_type).unwrap();
		let identity = QualifiedRef {
			id: alias.into(),
			version: "1.0.0".into(),
		};
		let definition = ResolvedDefinition::new(
			identity.clone(),
			serde_json::from_value(json!({
				"id":alias, "version":"1.0.0", "kind":"tool","name":{"en":alias},"description":{"en":alias},
				"config":{"provider":declaration.id}
			}))
			.unwrap(),
		)
		.unwrap();
		snapshot.bindings.push(ResolvedBinding {
			identity,
			definition: definition.definition.clone(),
			digest: definition.digest.clone(),
			alias: Some(alias.into()),
			origin: BindingOrigin::Explicit,
			narrow: Narrowing {
				provider_tool: Some(declaration.defaults()),
				..Default::default()
			},
			excluded_reason: excluded.then(|| "unavailable".into()),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
		});
		snapshot.definitions.push(definition);
	}
	assert!(is_provider_owned(&snapshot, "clock"));
	assert!(!is_provider_owned(&snapshot, "fetch"));
	assert!(!is_provider_owned(&snapshot, "read"));
	let context = Context::admitted(snapshot, Default::default());
	let tools = [spec("search"), spec("advisor"), spec("read")];
	let request = RequestBudget {
		window: 8192,
		instructions: "Inspect",
		input_format: InputFormat::Responses,
		tools: &tools,
		projection: &RequestProjection::Native(CacheScope {
			workspace_id,
			key_version: 1,
		}),
	}
	.request(&context, &json!({}));
	assert_eq!(request.tools, [spec("read")]);
	assert_eq!(request.provider_tools.len(), 1);
	assert_eq!(request.provider_tools[0].tool_type, "openrouter:web_search");
	assert_eq!(
		request.provider_tools[0].binding.parameters["max_results"],
		5
	);
}

#[test]
fn inspection_preserves_journal_content_without_disclosing_external_agent_settings() {
	#[derive(Serialize)]
	struct Inspection(#[serde(serialize_with = "serialize_inspection_context")] Option<Context>);

	let agent = ExternalAgentSnapshot {
		entry: EntityRef::parse_short("editor@1.0.0").unwrap(),
		harness: Harness::Codex,
		model: None,
		connection_id: None,
		guidance: Some("private guidance".into()),
	};
	let mut ctx = Context::admitted_external_agent(
		agent.clone(),
		StandingInstructions {
			workspace: "Check units".into(),
		},
	);
	ctx.push(ContextEvent::tool(
		ToolCall {
			id: "c".into(),
			name: "read".into(),
			arguments: json!({}),
		},
		json!({"label":"東京"}),
	));
	let saved: Context = serde_json::from_str(&ctx.to_string()).unwrap();
	assert!(saved.is_external_agent());
	assert_eq!(saved.external_agent(), Some(&agent));
	assert!(saved.binding_snapshot.is_none());
	let entry = &saved.history[0];
	let wire = entry.event.to_string();
	assert_eq!(entry.event.encoded_len(), wire.len());
	let event = entry.durable_event();
	assert_eq!(event, serde_json::from_str::<Value>(&wire).unwrap());
	let inspected = serde_json::to_value(Inspection(Some(saved))).unwrap();
	assert_eq!(inspected["history"][0]["event"], event);
	assert_eq!(
		inspected["standing_instructions"]["workspace"],
		"Check units"
	);
	assert!(inspected.get("external_agent").is_none());
	assert!(!inspected.to_string().contains("private guidance"));
	assert_eq!(serde_json::to_value(Inspection(None)).unwrap(), Value::Null);
}
