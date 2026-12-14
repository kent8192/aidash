use super::*;
use serde_json::json;
use uuid::Uuid;

fn task(id: &str) -> Value {
	json!({
		"id":id,"deliverable":"This Thread's report","completion_criteria":"Its specific figures",
		"required_byproducts":["private-report.pdf"],
		"topology":{
			"participants":[{"id":"worker","agent":"research@1.0.0","why":"Old seat text"}],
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
		"queue":"review", "members":["worker"], "source":{"items":["Private queue item"]},
		"completion_criteria":"Private queue criteria", "why":"Private queue reason"
	}]);
	first["topology"]["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","person":"alice","why":"A private reviewer."}));
	first["topology"]["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"partner","node":"deployment/private-node","agent":"private-agent@1.0.0","why":"A private Node."}));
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
		"private-agent",
		"private-model",
		"private-report.pdf",
		"Private queue",
		"Old seat text",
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
	let structure = draft_structure(&plan).unwrap();
	assert!(
		structure
			.copied_fields("A different name", [&copied])
			.is_empty()
	);
	let fixed = structure.copied_fields(&copied, [&copied]);
	assert_eq!(fixed.len(), 1);
	assert_eq!(fixed[0].path, "/name");
	let playbook = merge_draft(structure, texts).unwrap();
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

#[test]
fn playbook_draft_ignores_retired_tasks_before_counting_and_checks_links() {
	let mut plan: ActivePlan = serde_json::from_value(
		json!({"revision":2,"entries":{"current":{"task":task("current")}}}),
	)
	.unwrap();
	for n in 0..32 {
		let id = format!("old{n}");
		plan.entries.insert(
			id.clone(),
			serde_json::from_value(json!({"task":task(&id),"retired":"Replaced"})).unwrap(),
		);
	}
	let structure = draft_structure(&plan).unwrap();
	assert_eq!(structure.tasks.len(), 1);
	assert_eq!(structure.tasks[0].id, "current");
	plan.entries.get_mut("current").unwrap().task.parent = Some("old1".into());
	assert!(
		draft_structure(&plan)
			.unwrap_err()
			.iter()
			.any(|v| v.code == "unknown_task_parent")
	);
}

#[test]
fn playbook_one_team_save_removes_personal_references_and_execution_text() {
	let mut team = task("main")["topology"].clone();
	let quote = "私".repeat(80);
	team["why_entry_exit"] = json!(quote);
	team["participants"] = json!([
	{"id":"worker","agent":"research@1.0.0","why":quote},
	{"id":"partner","external_agent":"writer@2","why":quote},
	{"id":"owner","person":"alice","why":quote},
	{"id":"remote","node":"other/private","why":quote}
	]);
	let draft = draft_team(&serde_json::from_value(team).unwrap(), "Reusable workflow");
	let seats = draft.tasks[0].seats();
	assert_eq!(seats[0].r#ref.as_deref(), Some("research"));
	assert_eq!(seats[1].r#ref.as_deref(), Some("writer"));
	for seat in &seats[2..] {
		assert!(seat.is_open() && seat.description.is_some());
	}
	assert!(copied_text(&draft, [quote]).is_empty());
	let json = serde_json::to_string(&draft).unwrap();
	assert!(!json.contains("alice") && !json.contains("other/private"));
}

#[test]
fn playbook_draft_preserves_reusable_evidence_and_strips_concrete_inputs_and_items() {
	let plan: ActivePlan = serde_json::from_value(json!({
		"revision": 1,
		"entries": {
			"ocr": {
				"task": {
					"id": "ocr",
					"deliverable": "Private 2026 ledger transcription",
					"completion_criteria": "Verify private-ledger.pdf pages.",
					"topology": {
						"participants": [
							{"id": "feeder", "agent": "feeder@1.0.0", "why": "Private feeder note"},
							{"id": "reader", "agent": "reader@1.0.0", "why": "Private reader note"},
							{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Private reviewer note"},
							{"id": "collector", "agent": "collector@1.0.0", "why": "Private collector note"}
						],
						"threads": [
							{
								"id":"feed","participants":["feeder","reader"],"writers":["feeder","reader"],"ask":[],"pass":[["feeder","reader"]],"why":"Feed pages."},
                            {"id":"collect","participants":["reviewer","collector"],"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],"why":"Release results."},
                            {"id": "review",
								"participants": ["reader", "reviewer"],
								"writers": ["reader", "reviewer"],
								"ask": [["reader", "reviewer"]],
								"pass": [["reader","reviewer"]],
								"why": "Private ask note"
							}
						],
						"entry_points": ["feeder"],
						"exit_points": ["collector"],
						"why_entry_exit": "Private entry exit",
						"load_balancing": [{
							"queue": "pages",
							"members": ["reader", "reviewer"],
							"source": {
								"items": [{
									"item_id": "secret-item-1",
									"instruction": "Read private-secret-input.pdf page 1",
									"inputs": ["private-secret-input.pdf"],
									"evidence_requirements": [
										{"kind": "file", "path": "secret-item-output.txt"}
									]
								}]
							},
							"completion_criteria": "Private queue criteria",
							"why": "Private queue reason",
							"evidence_requirements": [
								{"kind": "file", "path": "page.txt", "participant": "reader"},
								{"kind": "command", "command": "check-page", "participant": "reviewer"},
								{"kind": "handoff", "from": "reader", "to": "reviewer", "operation": "ask"},
								{"kind": "page_image", "source": "private-secret-input.pdf", "page": 1, "participant": "reader"},
								{"kind": "independent_reading", "source": "private-secret-input.pdf", "page": 1, "participants": ["reader", "reviewer"]}
							]
						}]
					}
				}
			}
		}
	}))
	.unwrap();

	let structure = draft_structure(&plan).unwrap();
	let encoded = serde_json::to_value(&structure).unwrap();
	let encoded_str = encoded.to_string();
	for concrete in [
		"private-secret-input.pdf",
		"secret-item-1",
		"secret-item-output.txt",
	] {
		assert!(
			!encoded_str.contains(concrete),
			"{concrete} escaped into draft: {encoded_str}"
		);
	}
	let kept = encoded["tasks"][0]["topology"]["load_balancing"][0]["evidence_requirements"]
		.as_array()
		.unwrap();
	assert_eq!(kept.len(), 5, "{kept:#?}");
	assert_eq!(kept[3]["source"], "$input");
	assert_eq!(kept[4]["source"], "$input");
	assert_eq!(kept[4]["participants"], json!(["reader", "reviewer"]));
	assert_eq!(kept[0]["kind"], "file");
	assert_eq!(kept[1]["kind"], "command");
	assert_eq!(kept[2]["kind"], "handoff");

	let team_only = draft_team(
		plan.entries["ocr"].task.topology.as_ref().unwrap(),
		"Reusable OCR pipeline.",
	);
	assert!(
		team_only.violations().is_empty(),
		"{:#?}",
		team_only.violations()
	);
	let team_json = serde_json::to_string(&team_only).unwrap();
	assert!(!team_json.contains("private-secret-input.pdf"));
	assert!(team_json.contains("check-page"));
}
