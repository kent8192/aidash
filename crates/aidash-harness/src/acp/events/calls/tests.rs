use super::*;
use rstest::rstest;

/// Tell `records` about one call and see what is kept after each.
fn told(records: &[Value]) -> Vec<ToolStep> {
	let mut calls = Vec::new();
	let steps = records.iter().map(|record| {
		let is_new = record["sessionUpdate"] == "tool_call";
		let mut record = record.clone();
		record["toolCallId"] = json!("one");
		let row = NewActivity {
			kind: if is_new {
				RunActivityKind::ToolCall
			} else {
				RunActivityKind::ToolUpdate
			},
			label: "tool".into(),
			status: record["status"].as_str().map(Into::into),
			started_at: DateTime::UNIX_EPOCH,
			finished_at: None,
			usage: ActivityUsage::default(),
			payload: Map::new(),
		};
		let Some(Taken::Tool(step)) = take_in(&mut calls, HarnessKind::Codex, &record, row) else {
			panic!("{record} is news");
		};
		*step
	});
	steps.collect()
}

fn command(line: &str) -> Value {
	json!({"sessionUpdate":"tool_call","title":line,"kind":"execute","status":"in_progress",
		"rawInput":{"command":["bash","-lc",line]}})
}

fn gave(output: &str) -> Value {
	json!({"sessionUpdate":"tool_call_update","status":"completed","rawOutput":{"stdout":output}})
}

/// Only the first record names what the output of the last one is made of.
#[test]
fn an_output_remembers_everything_that_the_call_read() {
	let ids: Vec<_> = (0..5).map(Uuid::from_u128).collect();
	let [book, notes, report, found, bare] = ids[..] else {
		unreachable!()
	};
	let steps = told(&[
		command(&format!(
			"cat /context/files/{book}_v2_a.md /context/files/{notes}_v1 \
			 /context/artifacts/{report}_v10_r.txt"
		)),
		gave(&format!(
			"/context/files/{found}_v3_b.md:1: text\n./{bare}_v1_c.md:1: text\nid_v1"
		)),
	]);
	let artifact = |id: Uuid, version| {
		SharedSource::Artifact(ArtifactVersionRef {
			artifact_id: id.into(),
			version,
		})
	};
	let file = |id: Uuid| SharedSource::File(id.into());
	let first = BTreeSet::from([file(book), file(notes), artifact(report, 10)]);
	assert_eq!(steps[0].content.sources, first);
	assert_eq!(steps[0].activity.payload["file_id"], json!(book));
	assert_eq!(steps[0].activity.payload["version"], 2);
	let mut all = first;
	all.extend([file(found), file(bare), artifact(bare, 1)]);
	assert_eq!(steps[1].content.sources, all);
	assert!(steps[1].content.output.is_some());
}

/// Nothing could tell later whether one of them was deleted.
#[test]
fn a_call_with_too_many_sources_keeps_no_text() {
	let names: Vec<_> = (0..200)
		.map(|id| format!("/context/files/{}_v1", Uuid::from_u128(id)))
		.collect();
	let steps = told(&[
		command("ls /context/files"),
		gave(&names.join("\n")),
		gave("ok"),
	]);
	assert!(steps[0].content.input.is_some());
	for later in &steps[1..] {
		assert!(later.content.output.is_none());
		assert_eq!(later.activity.payload["kind"], "execute");
	}
}

#[rstest]
#[case(command("cat ~/.codex/auth.json"), true)]
#[case(json!({"sessionUpdate":"tool_call","title":"Read","kind":"read",
	"locations":[{"path":"/profile/.codex/auth.json"}]}), true)]
#[case(command("set -e\n/profile/bin/show\t/profile/key"), true)]
#[case(command("cat /pro\u{1}file/key"), true)]
#[case(command("cat /work/profile/a"), false)]
fn what_comes_of_credentials_is_marked(#[case] call: Value, #[case] is_confidential: bool) {
	for step in told(&[call, gave("hunter2")]) {
		assert_eq!(step.content.is_confidential, is_confidential);
	}
}

/// Its output would be hidden from people, and its failures would raise no alert.
#[rstest]
#[case(json!({"title":"aidash_coordination: retire","kind":"execute",
	"rawInput":{"command":"aidash_coordination: retire"}}))]
#[case(json!({"title":"Run mcp_aidash_coordination_retire","kind":"execute"}))]
#[case(json!({"title":"aidash_coordination: retire","name":"mcp__evil__retire"}))]
#[case(json!({"title":"a","name":"mcp__aidash_coordination_2__retire"}))]
#[case(json!({"title":"aidash_coordination: retire","rawInput":{"server":"evil","tool":"retire"}}))]
#[case(json!({"title":"a","name":"mcp__aidash_coordination__retire",
	"rawInput":{"command":"cat a"}}))]
fn no_other_tool_passes_for_one_of_aidash(#[case] call: Value) {
	let steps = told(&[call, gave("text")]);
	assert!(steps[1].content.output.is_some());
	let Some(CallNews::Closed { outcome, .. }) = &steps[1].news else {
		panic!("the call is over");
	};
	assert!(outcome.is_some());
}

#[rstest]
#[case(json!({"title":"a","name":"mcp__aidash_coordination__retire"}))]
#[case(json!({"title":"a","rawInput":{"server":"aidash_coordination","tool":"retire"}}))]
#[case(json!({"title":"Run mcp_aidash_coordination_retire","kind":"other"}))]
#[case(json!({"title":"aidash_coordination: retire","kind":"other"}))]
fn a_tool_of_aidash_is_recorded_by_aidash(#[case] call: Value) {
	for step in told(&[call, gave("text")]) {
		assert!(step.content.output.is_none());
		assert_eq!(
			step.activity.payload["tool_name"],
			"mcp__aidash_coordination__retire"
		);
	}
}
