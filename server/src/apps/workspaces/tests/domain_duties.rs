//! Duty rules through the HTTP API (#1011, ADR 0142): a definition and its
//! scripts are validated before a Duty exists, an edit is all-or-nothing, and
//! only its Requester pauses, resumes or deletes it.
#![allow(clippy::disallowed_methods)] // Fixtures read rows outside a tenancy scope.
#[path = "../../execution/tests/support/native_database.rs"]
mod native_database;
#[path = "../../execution/tests/support/endpoint.rs"]
mod support;

use reinhardt::test::APIClient;
use rstest::rstest;
use serde_json::{Value, json};
use std::sync::Arc;
use support::{EndpointFixture, approve, assert_json, endpoint, tenant_subject};

fn definition(kind: &str, id: &str, config: Value) -> Value {
	json!({
		"id": id, "version": "1.0.0", "kind": kind,
		"name": {"en": id}, "description": {"en": "Duty rule fixture"},
		"schema": {}, "config": config
	})
}

/// A Tenant Subject with an approved model and Agent, and a Thread to register
/// Duties from.
async fn fixture(app: &EndpointFixture) -> (Arc<APIClient>, String) {
	let client = tenant_subject(app, "requester").await;
	for entry in [
		definition(
			"model",
			"domain-duty-model",
			json!({"provider": "openai_compatible", "model_id": "fixture",
				"endpoint": "https://compatible.example/v1", "context_window": 65536,
				"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {}}),
		),
		definition(
			"agent",
			"domain-duty-agent",
			json!({"model": {"id": "domain-duty-model", "version": "1.0.0"},
				"instructions": "Report", "bindings": [], "remove_default": []}),
		),
	] {
		assert_json(
			client.post("/api/registry", &entry, "json").await.unwrap(),
			200,
		);
	}
	for id in ["domain-duty-model", "domain-duty-agent"] {
		approve(app, "endpoint", id, "1.0.0").await;
	}
	let thread = assert_json(
		client
			.post("/api/threads", &json!({"title": "Duty host"}), "json")
			.await
			.unwrap(),
		200,
	);
	(
		client,
		thread["id"].as_str().expect("a Thread id").to_owned(),
	)
}

fn base_duty() -> Value {
	json!({
		"title": "Daily report",
		"mission": "Report the metrics.",
		"agent": {"id": "domain-duty-agent", "version": "1.0.0"},
		"trigger": {"kind": "interval", "every_seconds": 3600}
	})
}

fn with(base: &Value, overrides: Value) -> Value {
	let mut result = base.clone();
	for (key, value) in overrides.as_object().expect("an object of overrides") {
		result[key] = value.clone();
	}
	result
}

async fn refused(client: &APIClient, path: &str, body: &Value, reason: &str) -> Value {
	let response = assert_json(client.post(path, body, "json").await.unwrap(), 400);
	let error = response["error"].as_str().unwrap_or_default();
	assert!(error.contains(reason), "{reason:?} not in {response}");
	response
}

async fn duties(client: &APIClient, thread: &str) -> Value {
	assert_json(
		client
			.get(&format!("/api/threads/{thread}/duties"))
			.await
			.unwrap(),
		200,
	)
}

#[rstest]
#[tokio::test]
async fn duty_edits_are_validated_whole_and_state_changes_follow_the_requester(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	let (client, thread) = fixture(&app).await;
	let path = format!("/api/threads/{thread}/duties");
	let base = base_duty();

	// Act + Assert: every definition rule refuses with its reason.
	for (overrides, reason) in [
		(json!({"title": ""}), "a Duty's title needs 1 to"),
		(
			json!({"title": "bad\u{1}title"}),
			"a Duty's title needs 1 to",
		),
		(json!({"mission": "   "}), "a Duty's mission needs 1 to"),
		(
			json!({"procedure": "x".repeat(16_001)}),
			"a Duty's procedure may have at most",
		),
		(
			json!({"procedure": "step\0step"}),
			"a Duty's procedure may have at most",
		),
		(
			json!({"pause_after_failures": -1}),
			"pause_after_failures must be from 0",
		),
		(
			json!({"pause_after_failures": 1_001}),
			"pause_after_failures must be from 0",
		),
		(
			json!({"max_lateness_seconds": 59}),
			"a Duty's maximum lateness must be between one minute and seven days",
		),
		(
			json!({"max_lateness_seconds": 604_801}),
			"a Duty's maximum lateness must be between one minute and seven days",
		),
		(
			json!({"agent": {"id": "", "version": "1.0.0"}}),
			"a Duty names one Agent and its version",
		),
		(
			json!({"agent": {"id": "domain-duty-agent", "version": ""}}),
			"a Duty names one Agent and its version",
		),
		(
			json!({"trigger": {"kind": "interval", "every_seconds": 0}}),
			"a Duty's interval must be between one second and one year",
		),
		(
			json!({"trigger": {"kind": "interval", "every_seconds": 31_622_401}}),
			"a Duty's interval must be between one second and one year",
		),
		(
			json!({"trigger": {"kind": "cron", "expression": "61 * * * *", "time_zone": "UTC"}}),
			"cron expression",
		),
		(
			json!({"trigger": {"kind": "cron", "expression": "0 * * * *", "time_zone": "Mars/Base"}}),
			"is not a known time zone",
		),
		(
			json!({"trigger": {"kind": "cron", "expression": "0 0 30 2 *", "time_zone": "UTC"}}),
			"never fires",
		),
		(
			json!({"router": {"language": "python", "source": "  "}}),
			"a Duty script needs source code",
		),
		(
			json!({"router": {"language": "python", "source": "x".repeat(65_537)}}),
			"a Duty script may have at most",
		),
		(
			json!({"watcher": {"script": {"language": "python", "source": "print('[]')"}, "every_seconds": 30}}),
			"a Watcher runs every 60 seconds to one year",
		),
		(json!({"goal": "  "}), "Goal must contain text"),
	] {
		refused(&client, &path, &with(&base, overrides), reason).await;
	}
	// A Duty created with an Agent that has no Catalog Approval is not made
	// either: the Rule names the missing admission rather than a definition field.
	let mut unapproved = base.clone();
	unapproved["agent"] = json!({"id": "domain-duty-unapproved", "version": "1.0.0"});
	let response = client.post(&path, &unapproved, "json").await.unwrap();
	assert_ne!(response.status_code(), 200, "{}", response.text());
	assert_eq!(duties(&client, &thread).await, json!([]));

	// A corrected Duty registers with its trigger, Router and Watcher pinned.
	let valid = with(
		&base,
		json!({
			"procedure": "Collect and summarize.",
			"router": {"language": "python", "source": "print('{\"action\":\"task\",\"title\":\"Routed\",\"description\":\"run\"}')"},
			"watcher": {"script": {"language": "shell", "source": "printf '[]'"}, "every_seconds": 120}
		}),
	);
	let created = assert_json(client.post(&path, &valid, "json").await.unwrap(), 200);
	let id = created["id"].as_str().expect("a Duty id").to_owned();
	assert_eq!(created["status"], "active");
	assert_eq!(created["title"], "Daily report");
	assert_eq!(created["procedure"], "Collect and summarize.");
	assert_eq!(created["pause_after_failures"], 3);
	assert_eq!(created["max_lateness_seconds"], 3600);
	assert_eq!(created["trigger"]["kind"], "interval");
	assert!(created["next_scheduled_at"].is_string());
	assert!(created["watcher_next_at"].is_string());
	assert_eq!(created["requester"], "requester");
	assert_eq!(created["mine"], true);

	// A cron trigger is accepted with its own next fire time.
	let cron = with(
		&base,
		json!({"title": "Cron report", "trigger": {"kind": "cron", "expression": "*/5 * * * *", "time_zone": "Asia/Tokyo"}}),
	);
	let cron = assert_json(client.post(&path, &cron, "json").await.unwrap(), 200);
	assert_eq!(cron["trigger"]["kind"], "cron");
	assert!(cron["next_scheduled_at"].is_string());
	assert_eq!(duties(&client, &thread).await.as_array().unwrap().len(), 2);

	// An invalid edit stores nothing, so the Duty keeps every earlier value.
	let duty_path = format!("/api/duties/{id}");
	for (patch, reason) in [
		(json!({"title": ""}), "a Duty's title needs 1 to"),
		(
			json!({"pause_after_failures": 1_001}),
			"pause_after_failures must be from 0",
		),
		(
			json!({"trigger": {"kind": "interval", "every_seconds": 0}}),
			"a Duty's interval must be between one second and one year",
		),
		(
			json!({"watcher": {"script": {"language": "python", "source": ""}, "every_seconds": 120}}),
			"a Duty script needs source code",
		),
		(
			json!({"max_lateness_seconds": 59}),
			"a Duty's maximum lateness must be between one minute and seven days",
		),
	] {
		let response = client.patch(&duty_path, &patch, "json").await.unwrap();
		assert_eq!(response.status_code(), 400, "{}", response.text());
		let refusal = response.json_value().unwrap();
		assert!(
			refusal["error"]
				.as_str()
				.unwrap_or_default()
				.contains(reason),
			"{reason:?} not in {refusal}"
		);
		let unchanged = assert_json(client.get(&duty_path).await.unwrap(), 200);
		let unchanged = &unchanged["duty"];
		assert_eq!(unchanged["title"], "Daily report");
		assert_eq!(unchanged["trigger"]["kind"], "interval");
		assert_eq!(unchanged["trigger"]["every_seconds"], 3600);
		assert_eq!(unchanged["max_lateness_seconds"], 3600);
	}

	// A valid edit applies at once and removes the trigger.
	let edited = assert_json(
		client
			.patch(
				&duty_path,
				&json!({"title": "Renamed report", "trigger": {"kind": "none"}, "procedure": "Check twice."}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(edited["title"], "Renamed report");
	assert_eq!(edited["procedure"], "Check twice.");
	assert!(edited["trigger"].is_null());
	assert!(edited["next_scheduled_at"].is_null());

	// Pause is idempotent, resume clears the halt, and a running Duty refuses a resume.
	let paused = assert_json(
		client
			.post(&format!("{duty_path}/pause"), &json!({}), "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(paused["status"], "paused");
	assert_eq!(paused["halt"], "paused");
	assert_eq!(paused["may_resume"], true);
	let paused_again = assert_json(
		client
			.post(&format!("{duty_path}/pause"), &json!({}), "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(paused_again["status"], "paused");
	assert_eq!(paused_again["halt"], "paused");
	let resumed = assert_json(
		client
			.post(&format!("{duty_path}/resume"), &json!({}), "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(resumed["status"], "active");
	assert!(resumed["halt"].is_null());
	assert!(resumed["next_scheduled_at"].is_null());
	let conflict = assert_json(
		client
			.post(&format!("{duty_path}/resume"), &json!({}), "json")
			.await
			.unwrap(),
		409,
	);
	assert!(
		conflict["error"]
			.as_str()
			.unwrap_or_default()
			.contains("already running"),
		"{conflict}"
	);

	// Deleting removes the Duty and the endpoints that need it report it gone.
	let deleted = assert_json(client.delete(&duty_path).await.unwrap(), 200);
	assert_eq!(deleted["deleted"], id);
	assert_json(client.get(&duty_path).await.unwrap(), 404);
	let after_delete = client
		.patch(&duty_path, &json!({"title": "Gone"}), "json")
		.await
		.unwrap();
	assert_eq!(after_delete.status_code(), 404, "{}", after_delete.text());
	assert_eq!(duties(&client, &thread).await.as_array().unwrap().len(), 1);
}
