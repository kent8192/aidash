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
