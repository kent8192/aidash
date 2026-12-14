//! The person-owned meta controls of ADR 0193: a Thread's writing rights and
//! a Back Pass's rounds.
use super::*;
use serde_json::json;

fn cap(max_rounds: u64) -> Support<'static> {
	Support {
		max_rounds,
		..ALL_PARTICIPANTS
	}
}

fn ring(rounds: u64) -> String {
	json!({
		"participants":[
			{"id":"a","agent":"worker@1","why":"standard"},
			{"id":"b","agent":"worker@1","why":"standard"}
		],

		"threads":[
			{"id":"link-ab","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["a","b"]],"why":"standard"},
			{"id":"link-ba","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["b","a"]],"back":[{"pair":["b","a"],"rounds":rounds}],"why":"standard"}
		],
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"
	})
	.to_string()
}

fn looping(rounds: u64) -> String {
	json!({
		"participants":[
			{"id":"a","agent":"worker@1","why":"standard"},
			{"id":"b","agent":"worker@1","why":"standard"}
		],

		"threads":[
			{"id":"link-ab","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["a","b"]],"why":"standard"},
			{"id":"link-ba","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["b","a"]],"back":[{"pair":["b","a"],"rounds":rounds}],"why":"standard"}
		],
		"entry_points":["a"],"exit_points":["b"],"why_entry_exit":"standard"
	})
	.to_string()
}

fn link(writers: &[&str]) -> String {
	json!({
		"participants":[
			{"id":"a","agent":"worker@1","why":"standard"},
			{"id":"b","agent":"worker@1","why":"standard"}
		],

		"threads":[{
			"id":"link-ab","participants":["a","b"],"writers":writers,
			"ask":[],"pass":[["a","b"]],"why":"standard"
		}],
		"entry_points":["a"],"exit_points":["b"],"why_entry_exit":"standard"
	})
	.to_string()
}

#[test]
fn a_ring_or_loop_at_the_persons_cap_is_accepted() {
	parse(&ring(3), &cap(3)).expect("rounds at the cap are allowed");
	parse(&looping(3), &cap(3)).expect("loop rounds at the cap are allowed");
	parse(&ring(2), &cap(3)).expect("rounds below the cap are allowed");
}

#[test]
fn rounds_above_the_persons_cap_are_refused_with_the_rule() {
	for (document, path) in [
		(ring(4), "/threads/1/back/0/rounds"),
		(looping(4), "/threads/1/back/0/rounds"),
	] {
		let errors = parse(&document, &cap(3)).expect_err("rounds above the cap must be refused");
		assert!(
			errors.iter().any(|error| {
				error.rule == Rule::Rounds
					&& error.code == "rounds_above_cap"
					&& error.path == path
					&& error.message
						== "A person sets the maximum rounds; lower rounds to 3 or ask them to raise the cap."
			}),
			"{errors:#?}"
		);
	}
}

#[test]
fn the_default_cap_is_thirty_two_rounds() {
	parse(&ring(32), &ALL_PARTICIPANTS).expect("the default cap allows 32 rounds");
	let errors =
		parse(&ring(33), &ALL_PARTICIPANTS).expect_err("the default cap refuses 33 rounds");
	assert!(
		errors
			.iter()
			.any(|error| error.message.contains("lower rounds to 32")),
		"{errors:#?}"
	);
}

#[test]
fn a_writer_must_be_a_declared_participant_of_the_thread() {
	let errors =
		parse(&link(&["a", "ghost"]), &ALL_PARTICIPANTS).expect_err("an unknown writer is refused");
	assert!(
		errors.iter().any(|error| {
			error.code == "unknown_participant" && error.path == "/threads/0/writers/1"
		}),
		"{errors:#?}"
	);
	let outside =
		parse(&link(&["a", "c"]), &ALL_PARTICIPANTS).expect_err("a non-member writer is refused");
	assert!(
		outside.iter().any(|error| {
			error.code == "outside_thread" && error.path == "/threads/0/writers/1"
		}),
		"{outside:#?}"
	);
}

#[test]
fn widened_writers_compare_against_the_saved_document() {
	let saved = parse(&link(&["a", "b"]), &ALL_PARTICIPANTS).unwrap();
	let kept = saved.clone();
	let mut narrower = saved.clone();
	narrower.threads[0].writers = vec!["a".into()];
	let mut wider = saved.clone();
	wider.threads[0].writers = vec!["a".into(), "b".into(), "c".into()];
	assert!(team::widened_writers(&saved, &kept).is_empty());
	assert!(team::widened_writers(&saved, &narrower).is_empty());
	assert_eq!(team::widened_writers(&saved, &wider), ["link-ab"]);
	let mut added = saved.clone();
	added.threads.push(Thread {
		id: "bc".into(),
		participants: vec!["a".into(), "b".into()],
		writers: vec!["b".into()],
		ask: vec![],
		pass: vec![],
		back: vec![],
		wake: None,
		why: "standard".into(),
	});
	assert_eq!(team::widened_writers(&saved, &added), ["bc"]);
}
