//! Registration pins the versioned policies a definition omits (ADR 0249).
use super::*;

const NODE: &str = "aidash://test";

fn source(refresh: Option<Value>) -> Entry {
	declared("source", refresh, None)
}

fn declared(kind: &str, refresh: Option<Value>, query: Option<Value>) -> Entry {
	let mut declaration = json!({"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null}});
	if let Some(refresh) = refresh {
		declaration["refresh"] = refresh;
	}
	if let Some(query) = query {
		declaration["query"] = query;
	}
	let config = match kind {
		"source" => json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}}),
		_ => {
			aidash_domain::registry::bindings::memory_defaults::definitions()
				.unwrap()
				.into_iter()
				.find(|entry| entry.kind == kind)
				.unwrap()
				.config
		}
	};
	let mut entry = definition("source", kind, config);
	entry.config["context_source"] = declaration;
	entry
}

#[rstest]
#[case::omitted(None)]
#[case::explicit(Some(json!("revision-bound@1")))]
#[tokio::test]
async fn a_declared_source_pins_its_refresh_policy(
	validation: DefinitionValidation,
	#[case] refresh: Option<Value>,
) {
	let mut scope = Scope::default();
	let returned = register(&mut scope, &validation, source(refresh), None, true, NODE)
		.await
		.unwrap();
	assert_eq!(
		returned.config["context_source"]["refresh"],
		json!("revision-bound@1")
	);
	assert_eq!(
		returned.config["context_source"]["query"],
		json!("accepted-inputs-first@1")
	);
	assert_eq!(returned, scope.entries["source@1.0.0"]);
}

/// A new definition cannot name a Query Policy that no longer exists.
#[rstest]
#[tokio::test]
async fn a_retired_or_unknown_query_policy_is_refused_and_named(
	validation: DefinitionValidation,
	#[values("source", "memory")] kind: &str,
	#[values("task-inputs@1", "task-inputs@2")] query: &str,
) {
	let mut scope = Scope::default();
	let entry = declared(kind, None, Some(json!(query)));
	let error = register_definition(&mut scope, &validation, &entry, NODE)
		.await
		.unwrap_err()
		.to_string();
	assert!(
		error.contains(query) && error.contains("accepted-inputs-first@1"),
		"{error}"
	);
	assert!(scope.entries.is_empty());
}

/// Pinning never repairs a declaration that validation refuses.
#[rstest]
#[tokio::test]
async fn an_unreadable_source_declaration_is_still_refused(validation: DefinitionValidation) {
	let mut scope = Scope::default();
	let entry = source(Some(Value::Null));
	let result = register_definition(&mut scope, &validation, &entry, NODE).await;
	assert!(result.is_err(), "{result:?}");
	assert!(scope.entries.is_empty());
}

/// Serde reads a declaration from an array of its fields too; pinning by name
/// has nowhere to write there, so the definition is refused, not stored.
#[rstest]
#[tokio::test]
async fn a_source_declaration_that_is_not_an_object_is_refused(
	validation: DefinitionValidation,
	#[values("source", "memory")] kind: &str,
	#[values(
		json!(["aidash.native-context/1","workspace_retrieval",{"read":[],"write":[],"detail":null}]),
		json!("aidash.native-context/1")
	)]
	declaration: Value,
) {
	let mut scope = Scope::default();
	let mut entry = declared(kind, None, None);
	entry.config["context_source"] = declaration;
	let result = register(&mut scope, &validation, entry, None, true, NODE).await;
	assert!(
		matches!(&result, Err(Error::Invalid(message)) if message.contains("context_source must be an object")),
		"{result:?}"
	);
	assert!(scope.entries.is_empty());
}

/// A Source stored before these defaults omits both fields. Replaying that
/// registration neither conflicts with it nor gives it a newer policy.
#[rstest]
#[tokio::test]
async fn replaying_a_source_stored_without_its_policies_is_idempotent(
	validation: DefinitionValidation,
) {
	let mut scope = Scope::default();
	let stored = source(None);
	scope.put(stored.clone());
	let inserted = register_definition(&mut scope, &validation, &stored, NODE)
		.await
		.unwrap();
	assert!(!inserted);
	assert_eq!(scope.entries["source@1.0.0"], stored);
}

/// A Marketplace copy has no stored counterpart, so it takes every default, and
/// the Model it was bound to decides its caching.
#[test]
fn a_new_copy_of_an_agent_takes_every_default() {
	let model = definition(
		"installed-model",
		"model",
		json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"anthropic/claude-haiku-5.5","endpoint":"https://openrouter.ai/api/v1","context_window":200_000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{},"cache_mode":"explicit"}),
	);
	let mut agent = definition(
		"agent",
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"instructions":"execute"}),
	);
	apply_new_definition_defaults(&mut agent, Some(&model));
	assert_eq!(agent.config["projection_version"], json!("native"));
	assert_eq!(agent.config["harness_contract"], json!("structured@4"));
	assert_eq!(agent.config["prompt_cache"], json!("explicit"));
}

/// `null` means the policy is omitted, so it is pinned like an absent one.
#[rstest]
#[tokio::test]
async fn an_agent_that_nulls_its_policies_still_pins_them(validation: DefinitionValidation) {
	let mut scope = Scope::default();
	scope.put_builtins(NODE);
	let agent = definition(
		"agent",
		"agent",
		json!({"model":null,"instructions":"execute","projection_version":null,"harness_contract":null}),
	);
	register_definition(&mut scope, &validation, &agent, NODE)
		.await
		.unwrap();
	let stored = &scope.entries["agent@1.0.0"].config;
	assert_eq!(stored["projection_version"], json!("native"));
	assert_eq!(stored["harness_contract"], json!("structured@4"));
}
