use crate::endpoint::{EndpointFixture, assert_json, endpoint};
use aidash_application::registry::system::{conductor, configurator};
use aidash_server::apps::execution::models::Event;
use aidash_server::apps::registry::models::{
	AgentKnowledge, AgentKnowledgeText, Definition, RegistryRequest,
};
use reinhardt::db::orm::Model;
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[fixture]
pub fn skill() -> Value {
	json!({"id":"endpoint-skill","version":"1.0.0","kind":"skill","name":{"en":"Endpoint skill"},"description":{"en":"Reusable instructions"},"languages":["en"],"schema":{"type":"object"},"config":{"instructions":"Perform the requested task"}})
}

#[rstest]
#[tokio::test]
async fn registry_validation_and_query_filters_are_applied_before_persistence(
	#[future] endpoint: EndpointFixture,
	skill: Value,
) {
	// Arrange
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	let seeded_definitions = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("endpoint").unwrap(),
				&Default::default(),
			)
			.await
	})
	.await
	.unwrap();
	let mut invalid = skill.clone();
	invalid["schema"] = json!({"type":"unknown-json-schema-type"});
	// Act
	let rejected = registrar
		.post("/api/registry", &invalid, "json")
		.await
		.unwrap();
	// ADR 0033 reserves these namespaces even when no built-in owns the
	// requested ID yet. The valid unprefixed entry below uses the same actor.
	for id in ["aidash.endpoint-skill", "core.endpoint-skill"] {
		let mut reserved = skill.clone();
		reserved["id"] = json!(id);
		assert_json(
			registrar
				.post("/api/registry", &reserved, "json")
				.await
				.unwrap(),
			403,
		);
	}
	let removed_hook = json!({"id":"old-compaction","version":"1.0.0","kind":"decider","name":{"en":"Old compaction"},"description":{"en":"Removed hook"},"schema":{},"config":{"hook":"compaction","answer_type":"noul","description":"old","provider_credential":"openrouter","routes":[],"builder":"aidash.compaction/3","option_source":"history_event/1","rule":"compaction.keep/1","mode":"enforce","max_calls_per_run":20}});
	let removed_hook_response = registrar
		.post("/api/registry", &removed_hook, "json")
		.await
		.unwrap();
	let created = registrar
		.post("/api/registry", &skill, "json")
		.await
		.unwrap();
	crate::endpoint::approve(&app, "endpoint", "endpoint-skill", "1.0.0").await;
	let found = registrar
		.get("/api/registry/endpoint-skill/1.0.0")
		.await
		.unwrap();
	let excluded = registrar.get("/api/registry?kind=agent").await.unwrap();
	// Assert
	assert_json(rejected, 400);
	assert_json(removed_hook_response, 400);
	assert_eq!(assert_json(created, 200)["id"], skill["id"]);
	assert_eq!(assert_json(found, 200)["config"], skill["config"]);
	// The kind filter leaves only the built-in Agents: the Conductor, the
	// Configurator and the eight release-pinned built-in Agents (#1356).
	let agents = assert_json(excluded, 200);
	let agent_ids: BTreeSet<_> = agents
		.as_array()
		.unwrap()
		.iter()
		.map(|agent| {
			assert_eq!(agent["kind"], "agent");
			agent["id"].as_str().unwrap()
		})
		.collect();
	let mut expected = BTreeSet::from([
		conductor::ID,
		configurator::ID,
		aidash_domain::registry::bindings::builtin_agents::SCRIPT_RUNNER_ID,
	]);
	expected.extend(
		aidash_domain::registry::bindings::builtin_agents::IDS
			.iter()
			.copied(),
	);
	assert_eq!(agent_ids, expected, "{agents}");
	let records = Definition::objects()
		.all()
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(records.len(), seeded_definitions.len() + 1);
}

#[rstest]
#[tokio::test]
async fn decider_registration_is_refused_because_the_kind_was_removed(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	// `decider` is a retired Registry kind (#1019): the refusal precedes any
	// validation of the old route and state-retention fields.
	let entry = json!({
		"id":"route-validation", "version":"1.0.0", "kind":"decider",
		"name":{"en":"Route validation"}, "description":{"en":"Judge approval requests"},
		"schema":{}, "config":{
			"hook":"approval", "answer_type":"noul", "description":"Judge approval requests",
			"provider_credential":"openrouter", "builder":"aidash.approval/1",
			"option_source":"approval_call/1", "rule":"approval.block/1",
			"mode":"enforce", "max_calls_per_run":10,
			"state_retention":{"enabled":false,"days":7},
			"routes":[
				{"provider_contract":"typesafe.jev/1","model":"typesafe/jev-1.13","threshold":0.3},
				{"provider_contract":"openrouter.decisions/1","model":"cloudflare/clef",
					"hosts":["cloudflare","deepinfra"],"threshold":0.3}
			]
		}
	});
	let rejected = registrar
		.post("/api/registry", &entry, "json")
		.await
		.unwrap();
	let body = assert_json(rejected, 400);
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("unsupported Registry kind decider"),
		"{body}"
	);
	let mut db = app.database.lease.handle();
	assert!(
		Definition::objects()
			.filter(Definition::field_id().eq("route-validation"))
			.all_with_db(&mut db)
			.await
			.unwrap()
			.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn registration_rolls_back_invalid_requests_and_replays_concurrent_retries(
	#[future] endpoint: EndpointFixture,
	mut skill: Value,
) {
	// Arrange: one key survives a failed attempt, then two concurrent retries.
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	let seeded_definitions = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("endpoint").unwrap(),
				&Default::default(),
			)
			.await
	})
	.await
	.unwrap();
	let key = Uuid::new_v4();
	registrar
		.set_header("Idempotency-Key", &key.to_string())
		.await
		.unwrap();
	skill["id"] = json!("");
	let mut invalid = skill.clone();
	invalid["schema"] = json!({"type":"invalid-schema-type"});
	assert_json(
		registrar
			.post("/api/registry", &invalid, "json")
			.await
			.unwrap(),
		400,
	);
	assert!(
		RegistryRequest::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.is_empty()
	);
	// Act
	let (first, second) = tokio::join!(
		registrar.post("/api/registry", &skill, "json"),
		registrar.post("/api/registry", &skill, "json"),
	);
	let first = assert_json(first.unwrap(), 200);
	let second = assert_json(second.unwrap(), 200);
	let mut conflict = skill;
	conflict["config"]["instructions"] = json!("Different instructions");
	let rejected = registrar
		.post("/api/registry", &conflict, "json")
		.await
		.unwrap();
	// Assert: identity, definition and event commit exactly once. Carry
	// outcomes describe only the request that registered (#873).
	let without_carry = |mut response: serde_json::Value| {
		response.as_object_mut().unwrap().remove("carry_results");
		response
	};
	assert_eq!(without_carry(first.clone()), without_carry(second));
	Uuid::parse_str(first["id"].as_str().unwrap()).unwrap();
	assert_json(rejected, 409);
	assert_eq!(
		Definition::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		seeded_definitions.len() + 1
	);
	let events = Event::objects()
		.filter(Event::field_kind().eq("registry.registered".to_owned()))
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(events.len(), 1);
	assert_eq!(events[0].data["id"], first["id"]);
}

#[fixture]
fn model() -> Value {
	// The default tools, including the Schedule tools (#557), outgrow 32,768.
	json!({"id":"personal-model","version":"1.0.0","kind":"model","name":{"en":"Fixture model"},"description":{"en":"No provider request is made"},"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://localhost","context_window":65536,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}})
}

#[rstest]
#[tokio::test]
async fn personal_documents_commit_once_and_remain_private_on_public_registry_reads(
	#[future] endpoint: EndpointFixture,
	model: Value,
) {
	// Arrange
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	assert_json(
		registrar
			.post("/api/registry", &model, "json")
			.await
			.unwrap(),
		200,
	);
	registrar
		.set_header("Idempotency-Key", &Uuid::new_v4().to_string())
		.await
		.unwrap();
	let input = json!({"entry":{"id":"","version":"1.0.0","kind":"agent","name":{"en":"Personal"},"description":{"en":"Private reference test"},"config":{"model":{"id":"personal-model","version":"1.0.0"},"instructions":"Use the attached reference documents.","exposure":{"version":"deferred@1"},"bindings":[],"remove_default":[]}},"documents":[{"name":"private.txt","media_type":"text/plain","text":"PRIVATE-REFERENCE-ONLY"}]});
	// Act
	let created = assert_json(
		registrar
			.post("/api/agents/personal", &input, "json")
			.await
			.unwrap(),
		200,
	);
	let repeated = assert_json(
		registrar
			.post("/api/agents/personal", &input, "json")
			.await
			.unwrap(),
		200,
	);
	let source = created["config"]["bindings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|binding| binding["kind"] == "source")
		.unwrap()["target"]
		.clone();
	for (id, version) in [
		("personal-model", "1.0.0"),
		(
			source["id"].as_str().unwrap(),
			source["version"].as_str().unwrap(),
		),
		(created["id"].as_str().unwrap(), "1.0.0"),
	] {
		crate::endpoint::approve(&app, "endpoint", id, version).await;
	}
	let found = assert_json(
		registrar
			.get(&format!(
				"/api/registry/{}/1.0.0",
				created["id"].as_str().unwrap()
			))
			.await
			.unwrap(),
		200,
	);
	let mut changed = input;
	changed["documents"][0]["text"] = json!("Changed private reference");
	let conflict = registrar
		.post("/api/agents/personal", &changed, "json")
		.await
		.unwrap();
	// Assert: carry outcomes describe only the request that registered (#873).
	let without_carry = |mut response: serde_json::Value| {
		response.as_object_mut().unwrap().remove("carry_results");
		response
	};
	assert_eq!(without_carry(created.clone()), without_carry(repeated));
	assert_eq!(without_carry(created.clone()), found);
	assert!(!found.to_string().contains("PRIVATE-REFERENCE-ONLY"));
	assert!(!found.to_string().contains("private.txt"));
	assert_json(conflict, 409);
	let documents = AgentKnowledge::objects()
		.all()
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(documents.len(), 1);
	// The record keeps the text's size and digest; the text is stored apart (#624).
	assert_eq!(documents[0].documents[0]["text"], "");
	assert_eq!(
		documents[0].documents[0]["text_size"],
		"PRIVATE-REFERENCE-ONLY".len()
	);
	let texts = AgentKnowledgeText::objects()
		.all()
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(texts.len(), 1);
	assert_eq!(texts[0].bytes, b"PRIVATE-REFERENCE-ONLY");
	let events = Event::objects()
		.filter(Event::field_kind().eq("registry.registered".to_owned()))
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(events.len(), 2);
}
