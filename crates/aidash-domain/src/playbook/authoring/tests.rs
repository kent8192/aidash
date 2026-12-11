use super::*;
use serde_json::json;
use uuid::Uuid;

fn task(id: &str) -> Value {
	json!({
		"id":id,"deliverable":"This Thread's report","completion_criteria":"Its specific figures",
		"required_byproducts":["private-report.pdf"],
		"topology":{
			"participants":[{"id":"worker","agent":"research@1.0.0","why":"Old seat text"}],
			"shape":{"one":"worker","why":"Old shape text"},
			"threads":[],"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"Old handoff text"
		}
	})
}

fn texts(ids: &[&str]) -> DraftTexts {
	serde_json::from_value(json!({
		"description":"Review recurring work.",
		"tasks":ids.iter().map(|id| json!({"id":id,"deliverable":"A checked report.","completion_criteria":"Flag each discrepancy."})).collect::<Vec<_>>(),
		"seats":ids.iter().map(|id| json!({"task":id,"seat":"worker","why":"Checks the report."})).collect::<Vec<_>>(),
	})).unwrap()
}

#[test]
fn playbook_draft_structure_keeps_the_graph_and_drops_private_execution_data() {
	let mut first = task("a");
	first["topology"]["participants"][0]["model"] = json!("private-model@1.0.0");
	first["topology"]["load_balancing"] = json!([{
		"queue":"review", "source":{"items":["Private queue item"]},
		"completion_criteria":"Private queue criteria", "why":"Private queue reason"
	}]);
	first["topology"]["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","person":"alice","why":"A private reviewer."}));
	first["topology"]["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"partner","node":"deployment/private-node","why":"A private Node."}));
	let mut second = task("b");
	second["parent"] = json!("a");
	second["dependencies"] = json!([{
		"producer":"a","result":"report","confirmed_by":{"exit_point":"worker"},"version":Uuid::new_v4()
	}]);
	let plan = serde_json::from_value(
		json!({"revision":1,"entries":{"a":{"task":first},"b":{"task":second}}}),
	)
	.unwrap();
	let structure = draft_structure(&plan).unwrap();
	let encoded = serde_json::to_value(&structure).unwrap();
	assert_eq!(encoded["tasks"][1]["parent"], "a");
	assert_eq!(
		encoded["tasks"][1]["dependencies"][0],
		json!({"producer":"a","result":"report","confirmed_by":{"exit_point":"worker"}})
	);
	let seats = &encoded["tasks"][0]["topology"]["participants"];
	assert_eq!(seats[0]["ref"], "research");
	assert_eq!(seats[1]["kind"], "person");
	assert_eq!(seats[2]["kind"], "node");
	let queue = &encoded["tasks"][0]["topology"]["load_balancing"][0];
	assert_eq!(queue["queue"], "review");
	assert!(queue.get("source").is_none());
	let encoded = encoded.to_string();
	for private in [
		"alice",
		"private-node",
		"private-model",
		"private-report.pdf",
		"Private queue",
		"Old seat text",
		"Old shape text",
		"Old handoff text",
		"specific figures",
	] {
		assert!(
			!encoded.contains(private),
			"{private} escaped into {encoded}"
		);
	}
}

#[test]
fn playbook_draft_merges_only_known_tasks_and_seats() {
	let plan =
		serde_json::from_value(json!({"revision":1,"entries":{"a":{"task":task("a")}}})).unwrap();
	let structure = draft_structure(&plan).unwrap();
	let playbook = merge_draft(structure.clone(), texts(&["a"])).unwrap();
	assert_eq!(playbook.tasks[0].deliverable, "A checked report.");
	assert_eq!(playbook.tasks[0].seats()[0].why, "Checks the report.");
	let mut invalid = texts(&["unlisted"]);
	invalid.tasks.push(texts(&["a"]).tasks.pop().unwrap());
	let violations = merge_draft(structure, invalid).unwrap_err();
	assert!(
		violations
			.iter()
			.any(|v| v.code == "unknown_draft_task" && v.path == "/tasks/unlisted")
	);
	assert!(violations.iter().any(|v| v.code == "unknown_draft_seat"
		&& v.path == "/tasks/unlisted/topology/participants/worker"));
	assert!(
		violations
			.iter()
			.any(|v| v.path == "/tasks/a/topology/participants/worker/why")
	);
}

#[test]
fn playbook_draft_matches_exactly_eighty_characters_in_each_field() {
	let plan =
		serde_json::from_value(json!({"revision":1,"entries":{"a":{"task":task("a")}}})).unwrap();
	let mut texts = texts(&["a"]);
	let copied = "あ".repeat(80);
	texts.description = format!("Before {copied} after");
	texts.seats[0].instruction = Some(copied.clone());
	let playbook = merge_draft(draft_structure(&plan).unwrap(), texts).unwrap();
	assert!(copied_text(&playbook, ["あ".repeat(79), "あ".repeat(40)]).is_empty());
	let violations = copied_text(&playbook, [format!("前{copied}後"), copied]);
	assert_eq!(
		violations
			.iter()
			.map(|v| (v.code, v.path.as_str()))
			.collect::<Vec<_>>(),
		[
			("copied_text", "/description"),
			(
				"copied_text",
				"/tasks/a/topology/participants/worker/instruction"
			)
		]
	);
}
