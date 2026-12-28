//! Which Duties a document may hold (#1659, ADR 0266).
use super::*;
use crate::topology::{ALL_PARTICIPANTS, Support, Violation, decode, validate};
use serde_json::{Value, json};

fn seat(id: &str) -> Value {
	json!({
		"kind": "seat",
		"id": id,
		"why": "The release appears while the team works.",
		"duty": {
			"title": "Watch the release",
			"mission": "Report the published archive.",
			"watcher": {
				"script": {"language": "shell", "source": "echo '[]'"},
				"every_seconds": 300
			},
			"agent": {"id": "release-checker", "version": "1.0.0"}
		},
		"wait": {"condition": "The archive is published.", "matches": {"state": "published"}}
	})
}

fn standing(id: &str) -> Value {
	json!({
		"kind": "standing",
		"id": id,
		"why": "The person already watches the inbox.",
		"duty": "6f6f5b0e-5a37-4a4b-9a55-0d2f5a1f6a11",
		"wait": {"condition": "A mail from the publisher arrives."}
	})
}

fn document(duties: Value) -> Value {
	json!({
		"participants": [{"id": "a", "agent": "worker@1", "why": "standard"}],
		"threads": [],
		"duties": duties,
		"entry_points": ["a"],
		"exit_points": ["a"],
		"why_entry_exit": "standard"
	})
}

fn check(duty: Value, host: &Support<'_>) -> Vec<Violation> {
	validate(&decode(&document(json!([duty])).to_string()).unwrap(), host)
}

#[track_caller]
fn refused(duty: Value, code: &str, path: &str) {
	let found = check(duty, &ALL_PARTICIPANTS);
	assert!(
		found
			.iter()
			.any(|violation| violation.code == code && violation.path == path),
		"{found:#?}"
	);
}

#[test]
fn a_document_holds_seats_and_standing_duties() {
	let value = document(json!([seat("release"), standing("inbox")]));
	let doc = decode(&value.to_string()).unwrap();
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	assert_eq!(doc.duties.len(), 2);
	let again: Topology = serde_json::from_value(serde_json::to_value(&doc).unwrap()).unwrap();
	assert_eq!(again.duties, doc.duties);
}

#[test]
fn a_document_without_duties_keeps_its_bytes() {
	let mut value = document(json!([]));
	value.as_object_mut().unwrap().remove("duties");
	let doc = decode(&value.to_string()).unwrap();
	assert!(serde_json::to_value(&doc).unwrap().get("duties").is_none());
}

#[test]
fn a_duty_shares_the_ids_of_the_document() {
	refused(seat("a"), "duplicate_id", "/duties/0/id");
}

#[test]
fn a_wait_needs_a_condition_and_an_object_to_match() {
	let mut duty = seat("release");
	duty["wait"]["matches"] = json!(["published"]);
	refused(duty, "invalid_duty_wait", "/duties/0/wait");
	let mut duty = seat("release");
	duty["wait"]["condition"] = json!(" ");
	refused(duty, "invalid_duty_wait", "/duties/0/wait");
}

#[test]
fn a_seat_takes_only_the_triggers_aidash_can_set_up() {
	for kind in ["webhook", "duty_completed", "node_event"] {
		let mut duty = seat("release");
		duty["duty"]["triggers"] = json!([{"kind": kind, "instruction": "Set it up."}]);
		refused(duty, "duty_seat_trigger", "/duties/0/duty/triggers/0");
	}
	let mut duty = seat("release");
	duty["duty"]["triggers"] =
		json!([{"kind": "interval", "every_seconds": 3600, "instruction": "Every hour."}]);
	assert!(check(duty, &ALL_PARTICIPANTS).is_empty());
}

#[test]
fn a_seat_needs_someone_to_carry_it_out() {
	let mut duty = seat("release");
	duty["duty"].as_object_mut().unwrap().remove("agent");
	refused(duty.clone(), "duty_seat_unstaffed", "/duties/0/duty/agent");
	duty["model"] = json!("some-model");
	refused(duty, "model_not_applicable", "/duties/0/model");
}

#[test]
fn a_seat_that_is_waited_for_needs_a_watcher() {
	let mut duty = seat("release");
	duty["duty"].as_object_mut().unwrap().remove("watcher");
	duty["duty"]["triggers"] =
		json!([{"kind": "interval", "every_seconds": 3600, "instruction": "Every hour."}]);
	refused(duty, "duty_seat_without_events", "/duties/0/wait");
}

#[test]
fn a_seat_carries_no_credential() {
	let mut duty = seat("release");
	duty["duty"]["watcher"]["script"]["source"] =
		json!(format!("curl -H 'Authorization: ghp_{}'", "a".repeat(36)));
	refused(duty, "invalid_duty_seat", "/duties/0/duty");
}

#[test]
fn a_standing_duty_is_named_and_used() {
	let mut open = standing("inbox");
	open.as_object_mut().unwrap().remove("duty");
	refused(open.clone(), "standing_duty_open", "/duties/0/duty");

	let playbook = Support {
		open_duties: true,
		..ALL_PARTICIPANTS
	};
	let found = check(open.clone(), &playbook);
	assert_eq!(
		found.iter().map(|v| v.code).collect::<Vec<_>>(),
		["standing_duty_description"]
	);
	open["description"] = json!("Watches the publisher's inbox.");
	assert!(check(open, &playbook).is_empty());

	let mut unused = standing("inbox");
	unused.as_object_mut().unwrap().remove("wait");
	refused(unused.clone(), "standing_duty_unused", "/duties/0");
	unused["send_result"] = json!(true);
	assert!(check(unused, &ALL_PARTICIPANTS).is_empty());
}

#[test]
fn only_a_change_to_the_duty_itself_replaces_it() {
	let read = |value: Value| serde_json::from_value::<DocumentDuty>(value).unwrap();
	let kept = read(seat("release"));
	let mut next = seat("release");
	next["why"] = json!("Another reason.");
	next["wait"]["condition"] = json!("Another condition.");
	assert!(kept.same_duty(&read(next)));
	let mut next = seat("release");
	next["duty"]["watcher"]["every_seconds"] = json!(600);
	assert!(!kept.same_duty(&read(next)));
	assert!(!kept.same_duty(&read(seat("other"))));
	assert!(!kept.same_duty(&read(standing("release"))));
}
