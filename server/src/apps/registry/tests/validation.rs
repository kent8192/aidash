//! Validate typed request contracts before definitions, packages or events persist.
use crate::endpoint::{EndpointFixture, assert_json, assert_json_rejection, endpoint};
use crate::registry::skill;
use aidash_server::apps::execution::models::Event;
use reinhardt::db::orm::Model;
use rstest::{fixture, rstest};
use serde_json::{Value, json};

#[fixture]
fn model_entry() -> Value {
	json!({"id":"validation-model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Validation fixture"},"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://localhost:9/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}})
}

#[rstest]
#[tokio::test]
async fn keyless_models_use_compatible_registration_and_require_catalog_approval(
	#[future] endpoint: EndpointFixture,
	mut model_entry: Value,
) {
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	let node = aidash_domain::nodes::NodeName::derived("endpoint");
	let catalog = "/api/authorization/endpoint/catalog/review";
	let review_path = format!("{catalog}?node={node}&entry=model/validation-model@1.0.0");
	let mut mismatched = model_entry.clone();
	mismatched["config"]["provider"] = json!("openrouter");
	let refused = assert_json(
		registrar
			.post("/api/registry", &mismatched, "json")
			.await
			.unwrap(),
		400,
	);
	assert!(
		refused["error"].as_str().unwrap().contains(
			"requires provider_credential; a Keyless endpoint names provider openai_compatible"
		),
		"{refused}"
	);
	assert_json(registrar.get(&review_path).await.unwrap(), 404);

	model_entry["config"]["endpoint"] = json!("https://compatible.example/v1");
	let entry = assert_json(
		registrar
			.post("/api/registry", &model_entry, "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(entry["config"]["provider"], "openai_compatible");
	assert!(entry["config"]["provider_credential"].is_null());
	let before = assert_json(registrar.get(&review_path).await.unwrap(), 200);
	assert_eq!(before["ready"], false);
	let item = &before["items"][0];
	assert_eq!(item["reference"]["id"], "validation-model");
	assert_eq!(item["status"], "approvable");
	assert_eq!(item["expected_revision"], 0);
	let reviewed = json!({
		"node":node,"root":item["reference"],"closure_digest":before["closure_digest"],
		"items":[{"reference":item["reference"],"digest":item["digest"],"expected_revision":0}]
	});
	let decision = assert_json(
		registrar.post(catalog, &reviewed, "json").await.unwrap(),
		200,
	);
	assert_eq!(decision["bindings"][0]["entry_id"], "validation-model");
	let after = assert_json(registrar.get(&review_path).await.unwrap(), 200);
	assert_eq!(after["ready"], true);
	assert_eq!(after["items"][0]["status"], "approved");
	assert_eq!(after["items"][0]["expected_revision"], 1);
}

#[rstest]
#[tokio::test]
async fn malformed_registry_contracts_leave_no_definitions_or_events(
	#[future] endpoint: EndpointFixture,
	skill: Value,
) {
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
	let mut invalid = vec![];
	for schema in [
		json!({"type":7}),
		json!({"items":7}),
		json!({"properties":{"count":{"required":"name"}}}),
	] {
		let mut entry = skill.clone();
		entry["schema"] = schema;
		invalid.push((entry, 400));
	}
	for field in ["capabilities", "tags", "languages"] {
		for value in [
			json!(7),
			Value::Null,
			json!(true),
			json!({}),
			json!([]),
			json!(["nested"]),
		] {
			let mut entry = skill.clone();
			entry[field] = json!(["valid", value]);
			invalid.push((entry, 422));
		}
	}
	for field in ["name", "description"] {
		for value in [json!(7), Value::Null, json!(true), json!({}), json!([])] {
			let mut entry = skill.clone();
			entry[field] = json!({"en":"Valid", "ja":value});
			invalid.push((entry, 422));
		}
	}
	let mut unknown = skill.clone();
	unknown["unexpected"] = json!(true);
	invalid.push((unknown, 422));
	for (entry, status) in invalid {
		let response = registrar
			.post("/api/registry", &entry, "json")
			.await
			.unwrap();
		if status == 422 {
			assert_json_rejection(response, 422);
		} else {
			assert_json(response, 400);
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("endpoint").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap(),
		seeded_definitions
	);
	assert!(
		Event::objects()
			.filter(Event::field_kind().eq("registry.registered".to_owned()))
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.is_empty()
	);
	let mut valid = skill;
	for field in ["capabilities", "tags", "languages"] {
		valid[field] = json!(["one", "two"]);
	}
	let stored = assert_json(
		registrar
			.post("/api/registry", &valid, "json")
			.await
			.unwrap(),
		200,
	);
	let mut definition = stored.clone();
	definition.as_object_mut().unwrap().remove("carry_results");
	let _: aidash_server::registry::Entry = serde_json::from_value(definition.clone()).unwrap();
	crate::endpoint::approve(&app, "endpoint", "endpoint-skill", "1.0.0").await;
	assert_eq!(
		assert_json(
			registrar
				.get("/api/registry/endpoint-skill/1.0.0")
				.await
				.unwrap(),
			200
		),
		definition
	);
}

#[rstest]
#[tokio::test]
async fn registry_nonblank_fields_follow_rust_unicode_whitespace(
	#[future] endpoint: EndpointFixture,
	model_entry: Value,
	skill: Value,
) {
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
	let whitespace: Vec<_> = (0..=0x10ffff)
		.filter_map(char::from_u32)
		.filter(|c| c.is_whitespace())
		.collect();
	let mut blanks: Vec<String> = whitespace.iter().map(char::to_string).collect();
	blanks.extend([whitespace.iter().collect(), String::new()]);
	for blank in blanks {
		for (base, field) in [
			(&model_entry, "model_id"),
			(&model_entry, "endpoint"),
			(&skill, "instructions"),
		] {
			let mut entry = base.clone();
			entry["config"][field] = json!(blank);
			let response = registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap();
			assert_eq!(
				response.status_code(),
				400,
				"{field}={blank:?}: {}",
				response.text()
			);
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("endpoint").unwrap(),
				&Default::default()
			)
			.await)
		.await
		.unwrap(),
		seeded_definitions
	);
	for (index, content) in ["\t\u{a0}content\u{3000}\n", "\u{200b}"]
		.into_iter()
		.enumerate()
	{
		for (base, field) in [(&model_entry, "model_id"), (&skill, "instructions")] {
			let mut entry = base.clone();
			entry["id"] = json!(format!("{field}-{index}"));
			entry["config"][field] = json!(content);
			assert_eq!(
				assert_json(
					registrar
						.post("/api/registry", &entry, "json")
						.await
						.unwrap(),
					200
				)["config"][field],
				content
			);
		}
	}
}

#[rstest]
#[tokio::test]
async fn model_registration_reports_the_incompatible_setting_and_allows_a_corrected_retry(
	#[future] endpoint: EndpointFixture,
	model_entry: Value,
) {
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	for (fields, reason) in [
		(
			json!({"provider":"openrouter"}),
			"requires provider_credential",
		),
		(
			json!({"request_timeout_secs":0}),
			"request_timeout_secs must be greater than zero",
		),
		(
			json!({"stream_stall_timeout_secs":0}),
			"stream_stall_timeout_secs must be greater than zero",
		),
		(
			json!({"cache_mode":"explicit"}),
			"cannot declare explicit prompt caching",
		),
		(
			json!({"wire_api":"responses"}),
			"declares wire_api without an OpenRouter Provider Credential",
		),
		(
			json!({"provider":"chatgpt","plan_connection":"chatgpt","model_id":"gpt-fixture","streaming":false}),
			"it must stream",
		),
		(
			json!({"provider":"chatgpt","plan_connection":"chatgpt","model_id":"gpt-fixture","modalities":["text","audio"]}),
			"it cannot accept audio input",
		),
		(
			json!({"provider":"openrouter","provider_credential":"openrouter","request_timeout_secs":3601}),
			"must be at most 3600",
		),
		(
			json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"vendor/reasoner:nitro","endpoint":"https://openrouter.ai/api/v1"}),
			"only :free is accepted",
		),
		(
			json!({"estimate_diagnostics":{"calibrations":{"native":{"ratio_ppm":0,"samples":10}}}}),
			"estimate_diagnostics",
		),
		(
			json!({"provider":"openrouter","provider_credential":"openrouter","provider_route":{"tag":"vendor/../route","source":"catalog","verified_at":"2020-01-01T00:00:00Z","expires_at":"2099-01-01T00:00:00Z"}}),
			"exact leaf-tag approval evidence",
		),
		(
			json!({"provider":"openrouter","provider_credential":"openrouter","provider_route":{"tag":"vendor/route","source":"catalog","verified_at":"2020-01-01T00:00:00Z","expires_at":"2021-01-01T00:00:00Z"}}),
			"exact leaf-tag approval evidence",
		),
	] {
		let mut entry = model_entry.clone();
		entry["config"]
			.as_object_mut()
			.unwrap()
			.extend(fields.as_object().unwrap().clone());
		let refused = assert_json(
			registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap(),
			400,
		);
		assert!(
			refused["error"].as_str().unwrap().contains(reason),
			"{fields}: {refused}"
		);
	}
	let accepted = assert_json(
		registrar
			.post("/api/registry", &model_entry, "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(accepted["id"], model_entry["id"]);
	assert_eq!(accepted["version"], model_entry["version"]);
	assert_eq!(accepted["config"]["provider"], "openai_compatible");
}

#[rstest]
#[tokio::test]
async fn model_registration_validates_and_round_trips_compaction_threshold(
	#[future] endpoint: EndpointFixture,
	model_entry: Value,
) {
	let app = endpoint.await;
	let registrar = crate::endpoint::tenant_subject(&app, "registrar").await;
	for (suffix, context_window, threshold, expected_resolved) in [
		("auto", 872_000, None, 400_000),
		("max", 872_000, Some(json!("maximum")), 872_000),
		("custom", 272_000, Some(json!(272_000)), 272_000),
	] {
		let mut entry = model_entry.clone();
		let id = format!("compaction-{suffix}");
		entry["id"] = json!(id);
		entry["config"]["context_window"] = json!(context_window);
		if let Some(threshold) = &threshold {
			entry["config"]["compaction_threshold"] = threshold.clone();
		}
		let created = assert_json(
			registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap(),
			200,
		);
		let config: aidash_server::registry::ModelConfig =
			serde_json::from_value(created["config"].clone()).unwrap();
		assert_eq!(config.compaction_threshold(), expected_resolved);
		crate::endpoint::approve(&app, "endpoint", &id, "1.0.0").await;
		let stored = assert_json(
			registrar
				.get(&format!("/api/registry/{id}/1.0.0"))
				.await
				.unwrap(),
			200,
		);
		assert_eq!(stored["config"], created["config"]);
	}
	// The Registry accepts JSON config and validates it against the model
	// definition. Both wire and range errors here are registry rejections.
	for invalid in [json!(0), json!(272_001), json!("automatic")] {
		let mut entry = model_entry.clone();
		entry["id"] = json!("compaction-invalid");
		entry["config"]["context_window"] = json!(272_000);
		entry["config"]["compaction_threshold"] = invalid;
		let refused = assert_json(
			registrar
				.post("/api/registry", &entry, "json")
				.await
				.unwrap(),
			400,
		);
		assert!(
			refused["error"]
				.as_str()
				.is_some_and(|message| !message.is_empty()),
			"{refused}"
		);
	}
}
