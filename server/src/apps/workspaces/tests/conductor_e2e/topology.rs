//! #1439 E2E: the Conductor builds and revises a Topology (#1271, ADR 0173-0176,
//! 0192, 0194). Every test drives the real worker, the scripted provider and
//! HTTP through the shared `Scenario`.
#![allow(unused_imports)]
use super::conductor_requests::{delivery_refs, quoted_fields, seat_marker, told, unquoted};
use super::*;
use aidash_domain::run_input::RunInput;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use common::native_application as fixture;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

// ---------------------------------------------------------------- helpers

/// The text of the tool result the Conductor read for its `index`-th scripted
/// call. Only for scenarios whose provider requests all come from the
/// Conductor, one per call.
fn result_of(scenario: &Scenario, index: usize) -> String {
	let requests = scenario.requests.lock().unwrap();
	let messages = requests[index + 1]["messages"]
		.as_array()
		.expect("a request carries its messages");
	messages
		.iter()
		.rev()
		.find(|message| message["role"] == "tool")
		.map(|message| match message["content"].as_str() {
			Some(text) => text.to_owned(),
			None => message["content"].to_string(),
		})
		.unwrap_or_default()
}

/// Every violation object in a tool result, whatever wraps it.
fn violations(text: &str) -> Vec<Value> {
	fn walk(value: &Value, found: &mut Vec<Value>) {
		match value {
			// A refused receipt reaches the model quoted, as JSON text.
			Value::String(text) => {
				if let Ok(quoted @ (Value::Object(_) | Value::Array(_))) =
					serde_json::from_str::<Value>(text)
				{
					walk(&quoted, found);
				}
			}
			Value::Object(map) => {
				if ["rule", "code", "path", "message"]
					.iter()
					.all(|key| map.contains_key(*key))
				{
					found.push(value.clone());
				}
				map.values().for_each(|inner| walk(inner, found));
			}
			Value::Array(items) => items.iter().for_each(|inner| walk(inner, found)),
			_ => {}
		}
	}
	let mut found = Vec::new();
	if let Some(start) = text.find(['{', '['])
		&& let Some(Ok(value)) = serde_json::Deserializer::from_str(&text[start..])
			.into_iter::<Value>()
			.next()
	{
		walk(&value, &mut found);
	}
	found
}

/// The tool result names a violation of `rule` with `code` whose repair text
/// contains `message`.
#[track_caller]
fn assert_violation(result: &str, rule: &str, code: &str, message: &str) {
	let found = violations(result);
	assert!(
		found.iter().any(|violation| violation["rule"] == rule
			&& violation["code"] == code
			&& violation["message"]
				.as_str()
				.is_some_and(|text| text.contains(message))),
		"expected {rule}/{code} ({message:?}) in the Conductor's tool result: {result}"
	);
}

fn agents(ids: &[&str]) -> Vec<Value> {
	ids.iter()
		.map(|id| json!({"id":id,"agent":"research@1.0.0","why":"standard"}))
		.collect()
}

fn doc(ids: &[&str], threads: Value, entry: &[&str], exit: &[&str]) -> Value {
	json!({"participants":agents(ids),"threads":threads,
		"entry_points":entry,"exit_points":exit,"why_entry_exit":"standard"})
}

fn thread(id: &str, members: &[&str], ask: Value, pass: Value) -> Value {
	json!({"id":id,"participants":members,"writers":members,"ask":ask,"pass":pass,"why":"standard"})
}

fn ask_user(prompt: &str) -> Value {
	call("human_request", json!({"kind":"QUESTION","prompt":prompt}))
}

/// Register and approve more Agents on the Node: each a copy of
/// `research@1.0.0` with `patch` merged into its config (`null` removes a key).
async fn register_agents(scenario: &Scenario, extra: &[(&str, Value)]) {
	let f = &scenario.runtime;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut policy: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(common::policy(f.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	let mut policy = json!(policy);
	policy["subjects"]["bob"] = json!({"kind":"user"});
	for (id, _) in extra {
		policy["subjects"][aidash_server::domain::qualified_agent(&address, id, "1.0.0")] =
			json!({"kind":"agent","node":address.node});
	}
	common::replace_policy(&f.store, "acme", policy).await;
	for (id, patch) in extra {
		let mut entry =
			crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
		entry.id = (*id).into();
		entry.binding_normalization = None;
		for (key, value) in patch.as_object().unwrap() {
			if value.is_null() {
				entry.config.as_object_mut().unwrap().remove(key);
			} else {
				entry.config[key] = value.clone();
			}
		}
		let (status, registered) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/registry",
			json!(entry),
		)
		.await;
		assert_eq!(status, 200, "{registered}");
		let (status, approved) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/authorization/acme/catalog/approvals",
			json!({"node":address.node,"approvals":[{"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
		)
		.await;
		assert_eq!(status, 200, "{approved}");
	}
}

/// Take away the Tenant's blanket permission to call tools unasked, so the
/// Conductor's `goal_propose` waits for the requester's approval.
async fn require_call_approval(scenario: &Scenario) {
	let f = &scenario.runtime;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let mut policy: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(common::policy(f.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	let mut policy = json!(policy);
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"]
		.as_array_mut()
		.unwrap()
		.retain(|rule| rule["id"] != "call-unapproved");
	common::replace_policy(&f.store, "acme", policy).await;
	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let (status, mode) = admin
		.send(
			"PUT",
			&format!("/api/threads/{}/approval-mode", scenario.thread),
			json!({"mode":"manual"}),
		)
		.await;
	assert_eq!(status, 200, "{mode}");
}

/// Store an Agent Plugin copy and return the reference an Agent pins.
async fn stored_plugin(scenario: &Scenario) -> Value {
	use aidash_application::tenancy::TenancyScope;
	use aidash_domain::agent_plugin::{
		self, AgentPluginRef, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile,
	};
	const SOURCE: &str =
		"https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567";
	let file = |path: &str, value: Value| PluginFile {
		path: path.to_owned(),
		bytes: value.to_string().into_bytes(),
	};
	let files = [
		file(
			"plugin.json",
			json!({"$schema":PLUGIN_SCHEMA,"name":"topology-tools","version":"1.0.0"}),
		),
		file(
			"mcp.json",
			json!({"$schema":MCP_SCHEMA,"mcpServers":{"notes":{"type":"stdio","command":"./notes.sh"}}}),
		),
		PluginFile {
			path: "notes.sh".into(),
			bytes: b"#!/bin/sh\nexit 0\n".to_vec(),
		},
	];
	let loaded = agent_plugin::load(&files).unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut tx = scenario
		.runtime
		.store
		.pool
		.begin(&TenancyScope::Tenant(tenant))
		.await
		.unwrap();
	aidash_server::apps::registry::repositories::agent_plugins::insert(
		&mut *tx,
		SOURCE,
		&loaded,
		&files,
		&[],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	json!(AgentPluginRef::of(&loaded, SOURCE))
}

/// A Graph View edit by `token`: the Topology Request message it posts.
async fn graph_edit(
	scenario: &Scenario,
	token: &str,
	revision: i64,
	document: &Value,
	reason: &str,
) -> (u16, Value) {
	common::post(
		&scenario.app,
		token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({"expected_revision":revision,"document":document,"changes":[],
			"reason":reason,"summary":reason}),
	)
	.await
}

fn participant_id(text: &str) -> Option<String> {
	// A request may quote other Participants' ids; its own comes first.
	let text = unquoted(text);
	[r#"{"participant_id":""#, "Participant ID: "]
		.into_iter()
		.filter_map(|marker| text.split_once(marker))
		.min_by_key(|(before, _)| before.len())
		.and_then(|(_, tail)| {
			tail.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-'))
				.next()
				.map(str::to_owned)
		})
}

/// Answer Participant requests by the Participant they come from, leaving the
/// Conductor on the FIFO script. A Participant is recognised by the id the host
/// tells it in its first notice; a request with no such id and no
/// `goal_propose` tool belongs to a one-Agent hand-over and takes `default`.
fn script_participants(scenario: &Scenario, scripts: Vec<(&str, Vec<Value>)>, default: Vec<Value>) {
	script_participants_then(scenario, scripts, default, say("Nothing more to do."));
}

/// As `script_participants`, with `idle` as the answer once a script runs out.
/// A plain answer ends a Participant's Run, so a board test whose members must
/// stay reachable uses a question to the person instead.
fn script_participants_then(
	scenario: &Scenario,
	scripts: Vec<(&str, Vec<Value>)>,
	default: Vec<Value>,
	idle: Value,
) {
	let mut queues: HashMap<String, VecDeque<Value>> = scripts
		.into_iter()
		.map(|(id, script)| (id.to_owned(), script.into()))
		.collect();
	let mut default: VecDeque<Value> = default.into();
	scenario.respond_with(move |request| {
		// The judge, tool-free calls and the Conductor itself stay on
		// the FIFO script.
		if goal_judge_request(request)
			|| request["tools"].as_array().is_none_or(Vec::is_empty)
			|| request["tools"].to_string().contains("goal_propose")
		{
			return None;
		}
		let text = request["messages"].to_string();
		let own = participant_id(&text);
		if run_message_catch_up(request) {
			return Some(say(
				"Check each outstanding team result before completing the task.",
			));
		}
		if let Some(queue) = own.and_then(|id| queues.get_mut(&id)) {
			return Some(queue.pop_front().unwrap_or_else(|| idle.clone()));
		}
		Some(default.pop_front().unwrap_or_else(|| idle.clone()))
	});
}

/// Tick the worker until `done` holds or the budget is spent.
async fn tick_until(scenario: &Scenario, done: impl Fn(&Value) -> bool) -> Value {
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		let card = scenario.card().await;
		if done(&card) {
			return card;
		}
		tick(&worker).await;
	}
	panic!(
		"the Card never reached the expected state: {} ({})",
		scenario.card().await,
		last_tool(scenario).await
	);
}

/// How many open questions Participant `id` holds, `0` before the team exists.
fn open_questions(card: &Value, id: &str) -> i64 {
	card["participants"]
		.as_array()
		.and_then(|all| all.iter().find(|p| p["id"] == id))
		.and_then(|p| p["open_questions"].as_i64())
		.unwrap_or(0)
}

/// Advance the worker until the Conductor's Run is in `phase`, with a larger
/// budget than `Scenario::until` for scripts of many calls.
async fn until_phase(scenario: &Scenario, phase: RunPhase) -> Run {
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..600 {
		let run = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if run.phase() == phase {
			return run;
		}
		assert!(
			!run.phase().is_terminal(),
			"{:?}: {:?}",
			run.phase(),
			run.causes
		);
		tick(&worker).await;
	}
	panic!(
		"the Run never reached {phase:?}: {}",
		last_tool(scenario).await
	);
}

/// The Conductor's last Tool call and result, for failure messages.
async fn last_tool(scenario: &Scenario) -> String {
	let run = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	let last = run.context.events().rev().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. } => {
			Some(format!("{}: {result:?}", call.name))
		}
		_ => None,
	});
	format!(
		"phase {:?}, team wait {}, last Tool {last:?}",
		run.phase(),
		run.recovery.team_wait
	)
}

/// Every provider request body that mentions `needle`.
fn requests_mentioning(scenario: &Scenario, needle: &str) -> usize {
	scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.filter(|request| request["messages"].to_string().contains(needle))
		.count()
}

// ------------------------------------------------- the twelve rules (R1-R12)

/// One refused document per rule, each through `topology_check`: the rule's
/// message reaches the Conductor's tool result with its path and a repair
/// (#1271 rules 1-10, decision 32). Rules 11 and 12 and the Node seats have
/// their own tests, because they need extra Registry entries.
#[rstest::rstest]
#[case::form_and_graph(false)]
#[case::legacy_and_seats(true)]
#[tokio::test]
async fn each_validation_rule_refuses_its_document_with_the_rules_message(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] check_legacy_and_seats: bool,
) {
	let mut unknown_field = document();
	unknown_field["extra"] = json!([]);
	let mut blank_why = document();
	blank_why["why_entry_exit"] = json!(" ");
	let mut no_exit = document();
	no_exit["exit_points"] = json!([]);
	let mut person_entry = doc(&["worker"], json!([]), &["worker"], &["worker"]);
	person_entry["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","person":"requester","why":"standard"}));
	person_entry["entry_points"] = json!(["worker", "reviewer"]);
	let mut legacy = document();
	legacy["shape"] = json!({"one":"worker","why":"standard"});
	let mut person_receiver = doc(
		&["a"],
		json!([thread("ap", &["a", "p"], json!([["a", "p"]]), json!([]))]),
		&["a"],
		&["a"],
	);
	person_receiver["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"p","person":"requester","why":"standard"}));
	let mut moderator_not_writer = board_team(&["a", "b", "c"], "standard");
	moderator_not_writer["threads"][0]["wake"] = json!({"moderator":"a"});
	moderator_not_writer["threads"][0]["writers"] = json!(["b", "c"]);
	let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
	let mut wake_all = board_team(&nine, "standard");
	wake_all["threads"][0]["wake"] = json!("all");
	let mut missing_agent = document();
	missing_agent["participants"][0]["agent"] = json!("missing@1.0.0");
	let mut conductor_seat = document();
	conductor_seat["participants"][0]["agent"] = json!(format!(
		"{}@{}",
		aidash_domain::tool::conductor::ID,
		aidash_domain::tool::conductor::VERSION
	));
	// Three independent rules break at once: no Exit Point, an unreachable
	// Participant and an unavailable Agent.
	let mut together = doc(&["a", "b", "c"], json!([]), &["a"], &[]);
	together["participants"][2]["agent"] = json!("missing@1.0.0");
	let mut no_break_route = doc(
		&["a", "b"],
		json!([thread(
			"ab",
			&["a", "b"],
			json!([]),
			json!([["a", "b"], ["b", "a"]]),
		)]),
		&["a"],
		&["a"],
	);
	no_break_route["threads"][0]["back"] =
		json!([{"pair":["b","a"],"rounds":1,"control":"break_continue"}]);

	// (rule, code, a snippet of the repair text, the refused document)
	let form_and_graph = [
		(
			"form",
			"duplicate_id",
			"Give each Participant and Thread a unique ID.",
			doc(&["worker", "worker"], json!([]), &["worker"], &["worker"]),
		),
		(
			"form",
			"why_length",
			"Give a reason in 1 to 500 characters",
			blank_why,
		),
		(
			"form",
			"unknown_field",
			"Remove the unrecognised field \"extra\". This object accepts:",
			unknown_field,
		),
		(
			"entry_exit",
			"empty_points",
			"Name at least one work Participant here.",
			no_exit,
		),
		(
			"entry_exit",
			"person_point",
			"People receive only questions and approvals.",
			person_entry,
		),
		(
			"reachability",
			"unreachable",
			"Connect this Participant by work from an Entry Point.",
			doc(&["worker", "spare"], json!([]), &["worker"], &["worker"]),
		),
		(
			"carriers",
			"stranded_carrier",
			"This carrier cannot return the hand-over.",
			doc(
				&["a", "b"],
				json!([thread("ab", &["a", "b"], json!([]), json!([["a", "b"]]))]),
				&["a"],
				&["a"],
			),
		),
		(
			"cycles",
			"undeclared_cycle",
			"Work can cycle among",
			doc(
				&["a", "b"],
				json!([thread(
					"ab",
					&["a", "b"],
					json!([]),
					json!([["a", "b"], ["b", "a"]])
				)]),
				&["a"],
				&["a"],
			),
		),
	];
	let refused_apply = legacy.to_string();
	let legacy_and_seats = [
		(
			"form",
			"shape_removed",
			"Remove `shape` and write the structure as `threads`",
			legacy,
		),
		(
			"people_and_nodes",
			"person_receiver",
			"Send this person a question or approval as a note.",
			person_receiver,
		),
		(
			"boards",
			"board_moderator",
			"Choose a board Participant listed among its writers.",
			moderator_not_writer,
		),
		(
			"boards",
			"wake_all_limit",
			"Use named or a moderator when a board has more than eight Participants.",
			wake_all,
		),
		(
			"named_entities",
			"agent_unavailable",
			"Choose an approved Agent version on this Node.",
			missing_agent,
		),
		(
			"named_entities",
			"agent_unavailable",
			"Choose an approved Agent version on this Node.",
			conductor_seat,
		),
		(
			"cycles",
			"no_break_route",
			"b closes a break/continue loop but has nowhere to go on break. Give it a pass pair that is not a Back Pass, or make it an Exit Point.",
			no_break_route,
		),
	];
	// Each script fits the model window with the eager schemas and needs no
	// summary turn, so every scripted response answers an ordinary model turn.
	let checks: &[_] = if check_legacy_and_seats {
		&legacy_and_seats
	} else {
		&form_and_graph
	};
	let mut script = vec![call("goal_propose", json!({"goal":"Check the report."}))];
	script.extend(
		checks.iter().map(|(_, _, _, refused)| {
			call("topology_check", json!({"document":refused.to_string()}))
		}),
	);
	if check_legacy_and_seats {
		script.push(call(
			"topology_check",
			json!({"document":together.to_string()}),
		));
		// The same refusal through `topology_apply` creates nothing.
		script.push(call("topology_apply", json!({"document":refused_apply})));
	}
	script.push(ask_user("Which repair should I make?"));
	let scenario = Scenario::open(&fixture, false, script).await;
	until_phase(&scenario, RunPhase::Waiting).await;
	for (index, (rule, code, message, _)) in checks.iter().enumerate() {
		let result = result_of(&scenario, index + 1);
		assert_violation(&result, rule, code, message);
		assert!(
			violations(&result).iter().all(|v| v["path"].is_string()),
			"{result}"
		);
	}
	if check_legacy_and_seats {
		let together = result_of(&scenario, checks.len() + 1);
		for (rule, code) in [
			("entry_exit", "empty_points"),
			("reachability", "unreachable"),
			("named_entities", "agent_unavailable"),
		] {
			assert_violation(&together, rule, code, "");
		}
		let applied = result_of(&scenario, checks.len() + 2);
		assert_violation(&applied, "form", "shape_removed", "");
	}
	assert!(
		scenario.card().await["topology"].is_null(),
		"a refused document applies nothing"
	);
}

/// Rule 11: an Agent whose definition carries Agent Plugins cannot be limited
/// by a Subnode, so it cannot be a conducted Participant.
#[rstest::rstest]
#[tokio::test]
async fn an_agent_with_plugins_cannot_be_a_conducted_participant(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plugged = document();
	plugged["participants"][0]["agent"] = json!("plugged@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_check", json!({"document":plugged.to_string()})),
			ask_user("Which Agent should I use instead?"),
		],
	)
	.await;
	let reference = stored_plugin(&scenario).await;
	register_agents(
		&scenario,
		&[("plugged", json!({"agent_plugins":[reference]}))],
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	assert_violation(
		&result_of(&scenario, 1),
		"authority",
		"unbounded_member",
		"Choose an Agent whose bindings can be limited by a Subnode.",
	);
}

pub(super) async fn register_image_reader(scenario: &Scenario) {
	let f = &scenario.runtime;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.id = "page-model".into();
	model.config["modalities"] = json!(["text", "image"]);
	model.config["media_routes"] = json!([{
		"tag":"fixture/verified", "formats":["image/png"], "source":"fixture",
		"verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
		"expires_at":chrono::Utc::now() + chrono::Duration::hours(1)
	}]);
	crate::common::register_entry(&f.registry, &tenant, model).await;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":[{"entry":{"id":"page-model","version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	register_agents(
		scenario,
		&[("page-reader", json!({"model": null, "remove_default": []}))],
	)
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn page_image_evidence_checks_only_required_seats_and_their_selected_models(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let fallback = super::work_queue_items::ocr_topology();
	let mut team = fallback.clone();
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"page_image","participant":"reviewer","page":1,
		"source":{"kind":"drive","node":"able-oak-abcd1234","path":"books/book.pdf"}
	}]);
	let pinned = team.to_string();
	team["participants"][2]["agent"] = json!("page-reader@1.0.0");
	team["participants"][2]["model"] = json!("model@1.0.0");
	let text = team.to_string();
	team["participants"][2]["model"] = json!("page-model@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the original page."})),
			call("topology_check", json!({"document":fallback.to_string()})),
			call("topology_check", json!({"document":pinned})),
			call("topology_apply", json!({"document":text})),
			call("topology_apply", json!({"document":team.to_string()})),
			ask_user("Continue with the review?"),
		],
	)
	.await;
	register_image_reader(&scenario).await;
	scenario.until(RunPhase::Waiting).await;
	for index in [2, 3] {
		assert_violation(
			&result_of(&scenario, index),
			"models",
			"page_image_model_required",
			"Participant reviewer",
		);
	}
	for index in [1, 4] {
		let result = result_of(&scenario, index);
		assert!(
			violations(&result).is_empty() && result.contains("violations"),
			"{result}"
		);
	}
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
}

#[derive(Clone, Copy)]
enum PreStartImageLossMode {
	ExpiredRoute,
	RevokedApproval,
}

#[rstest::rstest]
#[case::expired_route(PreStartImageLossMode::ExpiredRoute)]
#[case::revoked_model_approval(PreStartImageLossMode::RevokedApproval)]
#[tokio::test]
async fn pre_start_image_capability_loss_cancels_affected_item_while_text_sibling_runs_and_recovers(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] loss_mode: PreStartImageLossMode,
) {
	use super::work_queue_items::{
		PAGES_QUEUE, RouterPlan, answer_human, install_router, item_record, ocr_topology,
		pending_human_request_matching, queue_summary, tick_until_card, tick_until_pred,
	};
	use aidash_domain::media::{PageImageOrigin, PageImageSelection};
	use aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass;

	const MINIMAL_PDF: &[u8] = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n3 0 obj<</Type/Page/MediaBox[0 0 72 72]/Parent 2 0 R>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000052 00000 n \n0000000101 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n169\n%%EOF\n";
	const PIXEL_PNG: &[u8] = include_bytes!("../../../execution/tests/support/media/pixel.png");

	let drive_node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let pdf_digest = aidash_server::capabilities::objects::digest(MINIMAL_PDF);
	let png_digest = aidash_server::capabilities::objects::digest(PIXEL_PNG);

	let mut team = ocr_topology();
	team["participants"][2]["agent"] = json!("page-reader@1.0.0");
	team["participants"][2]["model"] = json!("page-model@1.0.0");

	let mut repaired_team = team.clone();
	repaired_team["participants"][2]["model"] = json!("page-model@2.0.0");

	let image_req = json!([{
		"kind": "page_image",
		"participant": "reviewer",
		"page": 1,
		"source": {"kind": "drive", "node": drive_node, "path": "books/book.pdf"}
	}]);

	let mut plan = RouterPlan::new(
		&["reader", "reviewer"],
		&["feeder", "reader", "reviewer", "collector"],
	);
	plan.conductor = VecDeque::from([
		call(
			"goal_propose",
			json!({"goal": "Process image and text pages without stranding text siblings."}),
		),
		call("topology_apply", json!({"document": team.to_string()})),
		call(
			"human_request",
			json!({"kind": "QUESTION", "prompt": "Ready to hand off with limit 1?"}),
		),
		call(
			"work_handoff",
			json!({"instruction": "Enqueue the initial pages."}),
		),
		// Woken by actionable QueueNotice::ItemEvidenceRejected after p1-image loses image capability;
		// supplies exact revision 1 to repair the saved topology.
		call(
			"topology_apply",
			json!({"revision": 1, "document": repaired_team.to_string()}),
		),
		call(
			"work_handoff",
			json!({"instruction": "Re-enqueue the recovered page-image item."}),
		),
		say("All pages processed after model repair."),
		say("All pages processed after model repair."),
		say("All pages processed after model repair."),
	]);
	plan.members.insert(
		"feeder".into(),
		VecDeque::from([
			call(
				"queue_enqueue",
				json!({
					"queue": PAGES_QUEUE,
					"wave": "wave-1",
					"final": false,
					"items": [
						{
							"item_id": "p0-hold",
							"instruction": "Hold the single queue slot until released."
						},
						{
							"item_id": "p1-image",
							"instruction": "Review original page 1 image.",
							"evidence_requirements": image_req
						},
						{
							"item_id": "p2-text",
							"instruction": "Process text-only page 2."
						}
					]
				}),
			),
			say("Wave 1 enqueued."),
			call(
				"queue_enqueue",
				json!({
					"queue": PAGES_QUEUE,
					"wave": "wave-2",
					"final": true,
					"items": [
						{
							"item_id": "p1-image-recovered",
							"instruction": "Review original page 1 image under repaired model.",
							"evidence_requirements": image_req
						}
					]
				}),
			),
			say("Feeder finished both waves."),
		]),
	);
	plan.members.insert(
		"collector".into(),
		VecDeque::from([
			call("work_return", json!({"content": "Collected p0-hold."})),
			call("work_return", json!({"content": "Collected p2-text."})),
			call(
				"work_return",
				json!({"content": "Collected p1-image-recovered."}),
			),
		]),
	);
	plan.item_seats.insert(
		("p0-hold".into(), "reader".into()),
		VecDeque::from([
			call(
				"human_request",
				json!({"kind": "QUESTION", "prompt": "Release p0 capacity hold."}),
			),
			call("pass", json!({"content": "p0 completed."})),
		]),
	);
	plan.item_seats.insert(
		("p2-text".into(), "reader".into()),
		VecDeque::from([call("pass", json!({"content": "p2 text completed."}))]),
	);
	plan.item_seats.insert(
		("p1-image-recovered".into(), "reader".into()),
		VecDeque::from([
			call(
				"ask",
				json!({
					"thread": "review",
					"to": "reviewer",
					"content": "Verify recovered page 1."
				}),
			),
			call("pass", json!({"content": "p1 recovered completed."})),
		]),
	);
	plan.item_seats.insert(
		("p1-image-recovered".into(), "reviewer".into()),
		VecDeque::from([
			call(
				"file_read",
				json!({
					"drive": {"node": drive_node, "path": "books/book.pdf"},
					"page": 1,
					"representation": "page_image"
				}),
			),
			call(
				"work_return",
				json!({"content": "Recovered page 1 verified from original image."}),
			),
		]),
	);

	let shared = Arc::new(Mutex::new(plan));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	register_image_reader(&scenario).await;

	// Seed an authorized Drive PDF (`books/book.pdf`) and cached rendered PNG so
	// recovered `reviewer` exercises the real `file_read(representation="page_image")`
	// -> `Drawing::Cached` -> `accepted_page_images` -> Judge evidence pipeline.
	let pdf_entry_id: Uuid = {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let pdf_upload = common::tus_upload(
			&scenario.app,
			&scenario.token,
			"book.pdf",
			"application/pdf",
			MINIMAL_PDF,
		)
		.await;
		let (status, published) = common::post(
			&scenario.app,
			&scenario.token,
			&format!("/api/nodes/{drive_node}/drive/uploads"),
			json!({"upload_id": pdf_upload, "path": "books/book.pdf", "base_version": "new", "index": false}),
		)
		.await;
		assert_eq!(status, 200, "{published}");

		let png_upload = common::tus_upload(
			&scenario.app,
			&scenario.token,
			"page-1.png",
			"image/png",
			PIXEL_PNG,
		)
		.await;
		let (status, cached_blob) = common::post(
			&scenario.app,
			&scenario.token,
			&format!("/api/nodes/{drive_node}/drive/uploads"),
			json!({"upload_id": png_upload, "path": "cache/page-1.png", "base_version": "new", "index": false}),
		)
		.await;
		assert_eq!(status, 200, "{cached_blob}");

		let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		// orm-query-exception: test fixture looks up uploaded Drive entry_id for PageImageOrigin assertion.
		let entry_sql = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("drive_entries"))
			.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
			.and_where(Expr::col(Alias::new("path")).eq("books/book.pdf"))
			.to_string(PostgresQueryBuilder);
		let entry_id = sqlx::query_scalar::<_, Uuid>(&entry_sql)
			.fetch_one(&mut *tx)
			.await
			.unwrap();

		let cache_id = Uuid::new_v5(
			&Uuid::NAMESPACE_OID,
			format!("page_images\0acme\0{pdf_digest}").as_bytes(),
		);
		let cached_image = json!({
			"source": pdf_digest,
			"page_count": 1,
			"images": {
				"1@150": {
					"file_id": Uuid::new_v4(),
					"path": "page-1.png",
					"digest": png_digest,
					"size": PIXEL_PNG.len() as u64,
					"media_type": "image/png",
					"scope": "references",
					"provenance": {
						"kind": "page_image",
						"source": pdf_digest,
						"page": 1,
						"visual": {},
						"page_count": 1,
						"dpi": 150
					}
				}
			}
		});
		// orm-query-exception: test fixture seeds cached page_images row so file_read(representation="page_image") exercises Drawing::Cached without an external Runner.
		let cache_sql = Query::insert()
			.into_table(Alias::new("core_records"))
			.columns(["id", "tenant", "owner", "kind", "state", "data"].map(Alias::new))
			.values(vec![
				cache_id.into(),
				"acme".into(),
				"alice".into(),
				"page_images".into(),
				"ready".into(),
				cached_image.into(),
			])
			.unwrap()
			.to_string(PostgresQueryBuilder);
		sqlx::query(&cache_sql).execute(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
		entry_id
	};

	install_router(&scenario, shared.clone());

	// Wait for topology_apply, then cap concurrency to 1 via PUT before handoff
	// so p1-image and p2-text remain Pending while p0-hold occupies the single slot.
	tick_until_pred(
		&scenario,
		"Conductor pauses after topology_apply before handoff",
		200,
		|| async {
			pending_human_request_matching(&scenario, "Ready to hand off with limit 1?")
				.await
				.is_some()
		},
	)
	.await;
	let (limit_status, limit_body) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!("/api/threads/{}/queues/{PAGES_QUEUE}/limit", scenario.thread),
		json!({"expected_revision": 0, "max_concurrency": 1, "why_limit": "Hold capacity while p0 runs."}),
	)
	.await;
	assert_eq!(limit_status, 200, "{limit_body}");
	let ready_req = pending_human_request_matching(&scenario, "Ready to hand off with limit 1?")
		.await
		.expect("handoff limit gate");
	answer_human(&scenario, ready_req, "Go").await;

	// Wait until p0-hold occupies the single slot while p1-image and p2-text are Pending.
	tick_until_pred(
		&scenario,
		"p0-hold pauses holding queue capacity while p1-image and p2-text wait",
		300,
		|| async {
			pending_human_request_matching(&scenario, "Release p0 capacity hold.")
				.await
				.is_some()
		},
	)
	.await;
	let before_loss = scenario.card().await;
	assert_eq!(
		item_record(&before_loss, PAGES_QUEUE, "p0-hold")["status"],
		"running"
	);
	assert_eq!(
		item_record(&before_loss, PAGES_QUEUE, "p1-image")["status"],
		"pending"
	);
	assert_eq!(
		item_record(&before_loss, PAGES_QUEUE, "p2-text")["status"],
		"pending"
	);

	// Break page-model@1.0.0 before p1-image is admitted: either by expiring its
	// verified image/png route or by revoking its installed catalog approval.
	match loss_mode {
		PreStartImageLossMode::ExpiredRoute => {
			use reinhardt::query::{
				Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
				QueryStatementBuilder as _,
			};
			let f = &scenario.runtime;
			let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			let mut expired_model =
				crate::common::registry_entry(&f.registry, &tenant, "page-model", "1.0.0").await;
			expired_model.config["media_routes"][0]["expires_at"] =
				json!((chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339());
			let mut tx = begin_fixture_deployment(f.store.pool.fixture_driver())
				.await
				.unwrap();
			// orm-query-exception: test fixture updates composite-PK registry row metadata directly.
			let expire_sql = Query::update()
				.table(Alias::new("registry"))
				.value(Alias::new("metadata"), json!(expired_model))
				.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
				.and_where(Expr::col(Alias::new("id")).eq("page-model"))
				.and_where(Expr::col(Alias::new("version")).eq("1.0.0"))
				.to_string(PostgresQueryBuilder);
			assert_eq!(
				sqlx::query(&expire_sql)
					.execute(&mut *tx)
					.await
					.unwrap()
					.rows_affected(),
				1
			);
			tx.commit().await.unwrap();
		}
		PreStartImageLossMode::RevokedApproval => {
			let address = NodeAddress::derived(scenario.runtime.config.deployment.as_str(), "acme");
			let (status, revoked) = common::post(
				&scenario.app,
				&scenario.token,
				"/api/authorization/acme/catalog/approvals",
				json!({"node": address.node, "approvals": [{"entry": {"id": "page-model", "version": "1.0.0"}, "expected_revision": 1, "enabled": false}]}),
			)
			.await;
			assert_eq!(status, 200, "{revoked}");
		}
	}

	// Register and approve repaired page-model@2.0.0 for Conductor's explicit revision recovery.
	{
		let f = &scenario.runtime;
		let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let mut repaired_model =
			crate::common::registry_entry(&f.registry, &tenant, "page-model", "1.0.0").await;
		repaired_model.version = "2.0.0".into();
		repaired_model.config["media_routes"] = json!([{
			"tag": "fixture/verified-v2",
			"formats": ["image/png"],
			"source": "fixture",
			"verified_at": chrono::Utc::now() - chrono::Duration::hours(1),
			"expires_at": chrono::Utc::now() + chrono::Duration::hours(1)
		}]);
		crate::common::register_entry(&f.registry, &tenant, repaired_model).await;
		let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
		let (status, approved) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/authorization/acme/catalog/approvals",
			json!({"node": address.node, "approvals": [{"entry": {"id": "page-model", "version": "2.0.0"}, "expected_revision": 0, "enabled": true}]}),
		)
		.await;
		assert_eq!(status, 200, "{approved}");
	}

	// Release capacity and advance real scheduler passes.
	let hold_req = pending_human_request_matching(&scenario, "Release p0 capacity hold.")
		.await
		.expect("p0-hold human request");
	answer_human(&scenario, hold_req, "Proceed.").await;
	for step in 0..3 {
		work_queue_evaluation_pass(
			&scenario.runtime,
			chrono::Utc::now() + chrono::Duration::seconds(step),
		)
		.await
		.unwrap();
	}

	// p1-image must be durably cancelled (uncharged) while text sibling p2-text completes,
	// and Conductor receives the actionable notice, applies topology revision 2, and completes
	// p1-image-recovered with a real accepted page image witnessed by the Judge.
	let settled = tick_until_card(
		&scenario,
		"p1-image cancelled, p2-text completed, and p1-image-recovered completed",
		450,
		|c| {
			let q = queue_summary(c, PAGES_QUEUE);
			q["cancelled"] == 1 && q["completed"] == 3 && q["running"] == 0
		},
	)
	.await;
	assert_eq!(settled["topology"]["revision"], 2, "{settled}");
	let p1 = item_record(&settled, PAGES_QUEUE, "p1-image");
	assert_eq!(p1["status"], "cancelled", "{p1}");
	assert!(
		p1["child_task_id"].is_null(),
		"p1-image must not create an Item Task when capability is missing: {p1}"
	);
	assert_eq!(
		item_record(&settled, PAGES_QUEUE, "p2-text")["status"],
		"completed"
	);
	assert_eq!(
		item_record(&settled, PAGES_QUEUE, "p1-image-recovered")["status"],
		"completed"
	);

	let reviewer_run_id: Uuid = {
		let plan = shared.lock().unwrap();
		assert!(
			plan.calls
				.keys()
				.all(|(_, item)| item.as_deref() != Some("p1-image")),
			"p1-image must spend zero inference: {:?}",
			plan.calls
		);
		assert!(
			plan.conductor_prompts.iter().any(|prompt| {
				prompt.contains("work_queue_item_cancelled")
					&& prompt.contains("Participant reviewer requires original page images")
			}),
			"Conductor must receive actionable notice for p1-image"
		);
		assert!(
			plan.calls
				.get(&("reviewer".into(), Some("p1-image-recovered".into())))
				.copied()
				.unwrap_or(0)
				>= 2,
			"recovered reviewer must call file_read(page_image) and then work_return: {:?}",
			plan.calls
		);
		let judge_evidence = &plan.item_judge_inputs["p1-image-recovered"]["aidash_item_evidence"];
		let judge_images = judge_evidence["page_images"]
			.as_array()
			.expect("judge evidence page_images array");
		assert!(
			judge_images.iter().any(|img| {
				img["participant"] == "reviewer"
					&& img["page"] == 1
					&& img["source"]
						== json!({"kind": "drive", "node": drive_node, "path": "books/book.pdf"})
					&& img["source_digest"] == pdf_digest
					&& img["image_digest"] == png_digest
			}),
			"judge evidence must witness reviewer's accepted page image: {judge_evidence}"
		);
		judge_evidence["sources"]
			.as_array()
			.expect("judge evidence sources")
			.iter()
			.find(|s| s["participant"] == "reviewer")
			.and_then(|s| s["run_id"].as_str())
			.and_then(|s| Uuid::parse_str(s).ok())
			.expect("reviewer run_id in judge evidence")
	};

	let reviewer_run =
		test_root(async |outside| scenario.runtime.store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
			.into_iter()
			.find(|r| r.id == reviewer_run_id)
			.expect("recovered reviewer Run");
	let expected_selection = PageImageSelection {
		visual: None,
		origin: PageImageOrigin::Drive {
			node: drive_node,
			path: "books/book.pdf".into(),
			entry_id: pdf_entry_id,
		},
		page_image: png_digest,
		page: 1,
		source_digest: pdf_digest,
	};
	assert!(
		reviewer_run
			.context
			.accepted_page_images
			.contains(&expected_selection),
		"reviewer Run must record accepted page image origin/page/digest: {:?}",
		reviewer_run.context.accepted_page_images
	);
}

/// Rule 12 (ADR 0192): a model-less Agent needs a named, approved model; a
/// pinned Agent refuses one.
#[rstest::rstest]
#[tokio::test]
async fn a_model_less_agent_needs_a_named_model_and_a_pinned_agent_refuses_one(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let seat = |agent: &str, model: Option<&str>| {
		let mut team = document();
		team["participants"][0]["agent"] = json!(agent);
		if let Some(model) = model {
			team["participants"][0]["model"] = json!(model);
		}
		team
	};
	let named = seat("bare@1.0.0", Some("model@1.0.0"));
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call(
				"topology_check",
				json!({"document":seat("bare@1.0.0", None).to_string()}),
			),
			call(
				"topology_check",
				json!({"document":seat("bare@1.0.0", Some("missing@1.0.0")).to_string()}),
			),
			call(
				"topology_check",
				json!({"document":seat("research@1.0.0", Some("model@1.0.0")).to_string()}),
			),
			call("topology_check", json!({"document":named.to_string()})),
			call("topology_apply", json!({"document":named.to_string()})),
			ask_user("The team is in place; continue?"),
		],
	)
	.await;
	register_agents(&scenario, &[("bare", json!({"model":null}))]).await;
	scenario.until(RunPhase::Waiting).await;
	let message = "Name an approved model, optionally with @version.";
	assert_violation(
		&result_of(&scenario, 1),
		"models",
		"model_required",
		message,
	);
	assert_violation(
		&result_of(&scenario, 2),
		"models",
		"model_unavailable",
		"The model must be approved on this Node.",
	);
	assert_violation(
		&result_of(&scenario, 3),
		"models",
		"agent_model_already_set",
		"Omit the model because the Agent version already specifies it.",
	);
	for index in [4, 5] {
		let result = result_of(&scenario, index);
		assert!(
			violations(&result).is_empty() && result.contains("violations"),
			"a named model passes: {result}"
		);
	}
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1, "{card}");
	assert_eq!(
		card["topology"]["document"]["participants"][0]["model"],
		"model@1.0.0"
	);
}

/// A pinned model's Catalog restriction names its consuming Agent, not the
/// Conductor planning that Agent (ADR 0095 and ADR 0192).
#[rstest::rstest]
#[tokio::test]
async fn a_conducted_agent_can_use_its_own_restricted_pinned_model(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let seat = |agent: &str| {
		let mut team = document();
		team["participants"][0]["agent"] = json!(agent);
		team
	};
	let intended = seat("model-worker@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call(
				"topology_check",
				json!({"document":seat("other-worker@1.0.0").to_string()}),
			),
			call("topology_check", json!({"document":intended.to_string()})),
			call("topology_apply", json!({"document":intended.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Verify the restricted report."}),
			),
			ask_user("The team is in place; continue?"),
		],
	)
	.await;

	// Keep the Conductor's model unrestricted. Only the new child's model
	// has a Catalog restriction, so a refused plan is not a failed Root Run.
	let f = &scenario.runtime;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.id = "child-model".into();
	crate::common::register_entry(&f.registry, &tenant, model).await;
	let reference = json!({"id":"child-model","version":"1.0.0"});
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	// Direct Agent approvals require their dependencies to be approved;
	// a restriction can only name an existing subject or a co-approved
	// Agent. Stage both approvals before the worker is ticked at all.
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":[{
			"entry":reference,"expected_revision":0,"enabled":true,"scope":"deployment"
		}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	assert_eq!(approved[0]["revision"], 1, "{approved}");
	register_agents(
		&scenario,
		&[
			("model-worker", json!({"model":reference})),
			("other-worker", json!({"model":reference})),
		],
	)
	.await;
	let subject = aidash_domain::qualified_agent(&address, "model-worker", "1.0.0");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":[{
			"entry":reference,"expected_revision":1,"enabled":true,"scope":"deployment",
			"restriction":{"subjects":[subject],"groups":[]}
		}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	assert_eq!(approved[0]["restriction"]["subjects"], json!([subject]));

	script_participants(&scenario, vec![], vec![say("Restricted report verified.")]);
	scenario
		.advance_until(|run| run.recovery.team_wait || run.recovery.handoff_task.is_some())
		.await;
	scenario
		.advance_until(|run| {
			!run.recovery.team_wait
				&& run.recovery.handoff_task.is_none()
				&& run.phase() == RunPhase::Waiting
		})
		.await;
	assert!(scenario.requests.lock().unwrap().iter().any(|request| {
		!request["tools"].to_string().contains("goal_propose")
			&& request["messages"]
				.to_string()
				.contains("Verify the restricted report.")
	}));
	// A different approved Agent using the same model is not a consumer
	// named by its Catalog restriction.
	assert_violation(&result_of(&scenario, 1), "models", "model_unavailable", "");
	for index in [2, 3] {
		let result = result_of(&scenario, index);
		assert!(
			violations(&result).is_empty() && result.contains("violations"),
			"the intended Agent's model is approved: {result}"
		);
	}
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1, "{card}");
	assert_eq!(
		card["topology"]["document"]["participants"][0]["agent"], "model-worker@1.0.0",
		"{card}"
	);
}

/// Rules 7 and 10 for a Node seat: it must consent, and work never returns to
/// the Node it came from.
#[rstest::rstest]
#[tokio::test]
async fn a_node_seat_is_a_receiver_only_that_consents_and_is_not_the_home(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let home = NodeAddress::derived(runtime.config.deployment.as_str(), "acme");
	let other = NodeAddress::derived("aidash://other-deployment", "peer");
	let seat =
		|address: &NodeAddress| json!({"id":"n","node":address.to_string(),"why":"standard"});
	// `n` gives work (a Node can only receive) and sits on a three-party Thread.
	let mut giver = doc(
		&["a"],
		json!([
			thread("an", &["a", "n"], json!([["n", "a"]]), json!([])),
			thread("board", &["a", "n", "m"], json!([]), json!([])),
		]),
		&["a"],
		&["a"],
	);
	giver["participants"]
		.as_array_mut()
		.unwrap()
		.push(seat(&other));
	giver["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"m","agent":"research@1.0.0","why":"standard"}));
	let mut passed = doc(
		&["a"],
		json!([thread("an", &["a", "n"], json!([]), json!([["a", "n"]]))]),
		&["a"],
		&["a"],
	);
	passed["participants"]
		.as_array_mut()
		.unwrap()
		.push(seat(&other));
	let mut cycle = document();
	cycle["participants"][0] = seat(&home);
	cycle["entry_points"] = json!(["n"]);
	cycle["exit_points"] = json!(["n"]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_check", json!({"document":giver.to_string()})),
			call("topology_check", json!({"document":passed.to_string()})),
			call("topology_check", json!({"document":cycle.to_string()})),
			ask_user("Which Node should do this?"),
		],
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	let first = result_of(&scenario, 1);
	assert_violation(
		&first,
		"people_and_nodes",
		"node_giver",
		"Another Node can only receive work.",
	);
	assert_violation(
		&first,
		"people_and_nodes",
		"node_thread",
		"Place another Node in a two-party Thread.",
	);
	assert_violation(
		&first,
		"named_entities",
		"node_consent_required",
		"Choose a Node that consents to receive this work.",
	);
	assert_violation(
		&result_of(&scenario, 2),
		"people_and_nodes",
		"node_pass_target",
		"Make this Node an Exit Point or ask it for a result.",
	);
	assert_violation(
		&result_of(&scenario, 3),
		"named_entities",
		"node_cycle",
		"Work cannot return to a Node it has passed through.",
	);
}

// ----------------------------------------------- order, refusals and replays

/// The Conductor's team operations in their required order, and a retried
/// call key: the same key and document return the first result, the same key
/// with another document conflicts (decisions 15, 22; the call key makes
/// `topology_apply` and `work_handoff` idempotent).
#[rstest::rstest]
#[tokio::test]
async fn team_operations_need_the_goal_then_the_team_and_a_retried_key_replays(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let scenario =
		Scenario::open(&fixture, false, vec![ask_user("What should the Goal say?")]).await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let f = &scenario.runtime;
	let team = document();
	let apply = json!({"document":team.to_string()});
	// A check needs no Goal; applying and handing over do.
	let checked = authority
		.team_call(f, &root, "topology_check", apply.clone(), "check-1")
		.await
		.unwrap();
	assert_eq!(checked["violations"], json!([]), "{checked}");
	let early = authority
		.team_call(f, &root, "topology_apply", apply.clone(), "apply-early")
		.await
		.unwrap_err();
	assert!(format!("{early:?}").contains("GoalNotAgreed"), "{early:?}");
	authority
		.team_call(
			f,
			&root,
			"goal_propose",
			json!({"goal":"Check the report."}),
			"goal-1",
		)
		.await
		.unwrap();
	// With a Goal but no team there is nothing to hand over to.
	let none = authority
		.team_call(
			f,
			&root,
			"work_handoff",
			json!({"instruction":"Go."}),
			"hand-early",
		)
		.await
		.unwrap_err();
	assert!(
		format!("{none:?}").contains("HandoffWithoutTeam"),
		"{none:?}"
	);
	let first = authority
		.team_call(f, &root, "topology_apply", apply.clone(), "apply-1")
		.await
		.unwrap();
	assert_eq!(first["revision"], 1, "{first}");
	let replay = authority
		.team_call(f, &root, "topology_apply", apply.clone(), "apply-1")
		.await
		.unwrap();
	assert_eq!(replay, first, "a retried key returns the first result");
	let mut other = document();
	other["why_entry_exit"] = json!("A different reason.");
	let reused = authority
		.team_call(
			f,
			&root,
			"topology_apply",
			json!({"document":other.to_string()}),
			"apply-1",
		)
		.await
		.unwrap_err();
	assert!(
		format!("{reused:?}").contains("reused with different input"),
		"{reused:?}"
	);
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
	let handoff = json!({"instruction":"Check the report."});
	let handed = authority
		.team_call(f, &root, "work_handoff", handoff.clone(), "hand-1")
		.await
		.unwrap();
	assert_eq!(handed["team_wait"], true, "{handed}");
	assert!(
		handed["team_tasks"]
			.as_array()
			.is_some_and(|tasks| !tasks.is_empty()),
		"{handed}"
	);
	assert_eq!(
		authority
			.team_call(f, &root, "work_handoff", handoff, "hand-1")
			.await
			.unwrap(),
		handed,
		"a retried hand-over starts no second Task"
	);
}

/// The Tenant Configurator's Topology is fixed: the Conductor cannot replace
/// it (decision 41).
#[rstest::rstest]
#[tokio::test]
async fn the_configurators_fixed_topology_refuses_topology_apply(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("topology_apply", json!({"document":document().to_string()})),
			call(
				"goal_propose",
				json!({"goal":"List the settings for this Tenant."}),
			),
		],
		Start::Configurator,
	)
	.await;
	scenario.advance_until(|run| run.recovery.team_wait).await;
	assert!(
		result_of(&scenario, 0).contains("The Tenant Configurator has a fixed Topology."),
		"{}",
		result_of(&scenario, 0)
	);
}

/// A person chose the Thread's Topology, so the Conductor cannot pick another
/// one with `goal_propose` (ADR 0176).
#[rstest::rstest]
#[tokio::test]
async fn the_conductor_cannot_replace_the_playbook_the_requester_chose(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Check the report.","playbooks":[{"id":"other-team","version":"1.0.0"}]}),
			),
			ask_user("Which team should check the report?"),
		],
		Start::Requester(document()),
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	assert!(
		result_of(&scenario, 0).contains("The requester already chose this Thread's Playbooks."),
		"{}",
		result_of(&scenario, 0)
	);
	let card = scenario.card().await;
	assert!(card["conductor"]["goal"]["goal"].is_null(), "{card}");
}

// -------------------------------------------------------- approvals and edits

/// Only the planned worker needs approval. A question on the Conductor
/// would put the Card in Your turn even if the board missed the worker.
#[rstest::rstest]
#[tokio::test]
async fn a_planned_workers_approval_moves_the_owning_card_to_your_turn(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"source","deliverable":"Report","completion_criteria":"Cite the report.",
		"topology":document(),"dependencies":[]
	}}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
		],
	)
	.await;
	// Only a participant may spend the worker reply. A Conductor can
	// wake before the scheduler starts the planned Task.
	let responses = scenario.responses.clone();
	scenario.respond_with(move |request| {
		if let Some(read) = required_read(request) {
			return Some(read);
		}
		if request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		}) {
			return Some(call("plugin_0", json!({})));
		}
		responses
			.lock()
			.unwrap()
			.is_empty()
			.then(|| call("task_plan_read", json!({})))
	});
	require_call_approval(&scenario).await;
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "goal_propose");
	let (status, decision) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decision}");

	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let store = &scenario.runtime.store;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		let runs = test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap();
		if runs.iter().any(|run| {
			run.id != scenario.run
				&& common::awaited_tool_call(run).is_some_and(|(_, call)| call.name == "plugin_0")
		}) {
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "no worker approval");
		tick(&worker).await;
	}

	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	let cards = board["your_turn"]["cards"].as_array().unwrap();
	assert_eq!(cards.len(), 1, "{board}");
	assert_eq!(cards[0]["thread_id"], json!(scenario.thread));
	assert_eq!(cards[0]["open_questions"], 0);
	assert_eq!(cards[0]["open_approvals"], 1);
}

#[rstest::rstest]
#[tokio::test]
async fn goal_propose_1_0_0_latest_keeps_the_requesters_pin_after_approval(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let arguments = json!({"goal":"Check the report.","saved_topology":{"id":"report-team","version":"latest"}});
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", arguments.clone())],
		Start::Requester(document()),
	)
	.await;
	scenario.pin_conductor_tools("0.1.5", Some("1.0.0")).await;
	require_call_approval(&scenario).await;
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "goal_propose");
	assert_eq!(pending.arguments, arguments);
	assert!(scenario.card().await["conductor"]["goal"]["goal"].is_null());
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	scenario.advance_until(|run| run.recovery.team_wait).await;
	let card = scenario.card().await;
	let books = &card["task_plan"]["playbooks"];
	assert_eq!(books["use"], "as_written", "{card}");
	assert_eq!(books["items"][0]["id"], "report-team", "{card}");
	assert_eq!(books["items"][0]["version"], "1.0.0", "{card}");
	assert_eq!(
		card["topology"]["document"]["participants"],
		document()["participants"]
	);
}

/// The requester refuses the approval the Conductor's Goal needs: no Goal is
/// written and no team is made. Allowing it once writes the Goal.
#[rstest::rstest]
#[case::refused("deny")]
#[case::allowed_once("allow_once")]
#[tokio::test]
async fn the_requester_decides_whether_the_goal_is_written(
	#[case] decision: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			ask_user("The Goal was not approved; what should it say?"),
		],
	)
	.await;
	require_call_approval(&scenario).await;
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "goal_propose");
	assert!(scenario.card().await["conductor"]["goal"]["goal"].is_null());
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, decision).await;
	assert_eq!(status, 200, "{decided}");
	scenario
		.advance_until(|run| {
			run.context.events().any(|event| {
				matches!(event, aidash_domain::context::ContextEvent::Tool { call, .. }
					if call.name == "human_request")
			})
		})
		.await;
	let card = scenario.card().await;
	assert!(
		card["topology"].is_null(),
		"no team before the Goal stands: {card}"
	);
	if decision == "deny" {
		assert!(card["conductor"]["goal"]["goal"].is_null(), "{card}");
		let seen = result_of(&scenario, 0).to_lowercase();
		assert!(
			["denied", "declined", "refused"]
				.iter()
				.any(|word| seen.contains(word)),
			"the Conductor must learn the approval was refused: {seen}"
		);
	} else {
		assert_eq!(
			card["conductor"]["goal"]["goal"], "Check the report.",
			"{card}"
		);
	}
}

/// A Graph edit by another writer is not the requester's confirmation: the
/// exact document the requester would apply without asking now waits for the
/// requester's approval (decisions 51, 53, 59).
#[rstest::rstest]
#[tokio::test]
async fn a_graph_edit_by_another_writer_waits_for_the_requesters_approval(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![],
		Start::Design,
	)
	.await;
	let team = document();
	let bob = common::subject_credential(&scenario.runtime.store, "acme", "bob").await;
	let (status, posted) = graph_edit(&scenario, &bob, 0, &team, "Use this team.").await;
	assert_eq!(status, 200, "another writer may send an edit: {posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":team.to_string(),"revision":0,"request":posted["message_id"]}),
		),
		ask_user("The team is in place; continue?"),
	]);
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "topology_apply");
	assert!(
		scenario.card().await["topology"].is_null(),
		"the exact edit of a non-requester is not applied unasked"
	);
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	tick_until(&scenario, |card| card["topology"]["revision"] == 1).await;
}

/// The Conductor may decline a Topology Request: `request_reply` records the
/// reason on the request, the person reads it in the Thread, the Conductor
/// asks them, and the team stays as it was (decisions 53, 56; ADR 0240).
#[rstest::rstest]
#[tokio::test]
async fn the_conductor_can_decline_a_topology_request_and_say_why(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::testing;
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	scenario.runtime.store.set_conductor_requests(true);
	let (status, posted) = graph_edit(
		&scenario,
		&scenario.token,
		0,
		&star_team(&["b"], "standard"),
		"Add a reviewer.",
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let opened = testing::conductor_requests(&scenario.runtime, scenario.thread)
		.await
		.unwrap()
		.expect("the admitted edit opened a Topology Request");
	let request = opened
		.ledger
		.open_requests()
		.next()
		.expect("one open request")
		.id();
	let reason = "One worker already covers the request.";
	scenario.respond_with(move |body| {
		if !run_message_catch_up(body) {
			return None;
		}
		let context = common::captured_context(body);
		let snapshot = &context["snapshot"];
		let required = snapshot["run_messages"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|entry| entry["requires_thread_read"] == true)
			.map(|entry| &entry["record"]["id"])
			.chain(
				snapshot["deferred_run_message_reads"]
					.as_array()
					.into_iter()
					.flatten(),
			);
		for id in required {
			if !context["history"].as_array().unwrap().iter().any(|event| {
				event["call"]["name"] == "thread_read" && &event["call"]["arguments"]["id"] == id
			}) {
				return Some(call("thread_read", json!({"kind":"message","id":id})));
			}
		}
		Some(say(
			"Check each outstanding request before ending the turn.",
		))
	});
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"request_reply",
			json!({"request_id":request.to_string(),"message":reason}),
		),
		ask_user(
			"I did not build that team: one worker already covers the request. Keep a single worker?",
		),
	]);
	scenario.until(RunPhase::Waiting).await;
	assert!(requests_mentioning(&scenario, "The person edited the team") >= 1);
	let decided = testing::conductor_requests(&scenario.runtime, scenario.thread)
		.await
		.unwrap()
		.unwrap()
		.ledger;
	let declined = decided.request(request).unwrap();
	assert_eq!(
		declined.outcome(),
		Some(
			&aidash_domain::conductor_request::RequestResolutionOutcome::Declined {
				reason: reason.into()
			}
		)
	);
	assert!(matches!(
		declined.delivery(),
		Some(
			aidash_domain::conductor_request::DeliveryState::TerminalClosure(
				aidash_domain::conductor_request::TerminalClosure::PersonOrigin { .. }
			)
		)
	));
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let messages: Vec<String> =
		sqlx::query_scalar("SELECT content FROM messages WHERE thread_id = $1 OR thread_id IN (SELECT id FROM threads WHERE card_thread_id = $1)")
			.bind(scenario.thread)
			.fetch_all(&mut *tx)
			.await
			.unwrap();
	tx.commit().await.unwrap();
	assert!(
		messages
			.iter()
			.any(|text| told(text, "conductor_declined", request, reason)),
		"the person reads the reason in the Thread: {messages:?}"
	);
	let card = scenario.card().await;
	assert!(
		card["topology"].is_null(),
		"the declined edit changed nothing: {card}"
	);
	assert_eq!(card["conductor"]["state"], "waiting_on_person", "{card}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		board["your_turn"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["thread_id"] == json!(scenario.thread)),
		"the reason waits for the person: {board}"
	);
}

/// A changed document names the Topology Request behind it, and a changed
/// Participant brings a new `why` (decisions 54, 57).
#[rstest::rstest]
#[tokio::test]
async fn a_changed_document_needs_its_request_and_a_new_why(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut reworded = document();
	reworded["why_entry_exit"] = json!("Reworded without a request.");
	let mut retargeted = document();
	retargeted["participants"][0]["agent"] = json!("alt@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document().to_string()})),
			call(
				"topology_apply",
				json!({"document":reworded.to_string(),"revision":1}),
			),
			call(
				"topology_apply",
				json!({"document":retargeted.to_string(),"revision":1}),
			),
			// A named request that is not in this Card needs the requester's
			// approval first; the refusal comes after it.
			call(
				"topology_apply",
				json!({"document":reworded.to_string(),"revision":1,"request":Uuid::new_v4()}),
			),
			ask_user("Which change should I make?"),
		],
	)
	.await;
	register_agents(&scenario, &[("alt", json!({}))]).await;
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "topology_apply");
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	scenario
		.advance_until(|run| {
			run.context.events().any(|event| {
				matches!(event, aidash_domain::context::ContextEvent::Tool { call, .. }
					if call.name == "human_request")
			})
		})
		.await;
	assert!(
		result_of(&scenario, 2).contains("change_without_request_or_evidence"),
		"{}",
		result_of(&scenario, 2)
	);
	assert!(
		result_of(&scenario, 3).contains("why_not_rewritten"),
		"{}",
		result_of(&scenario, 3)
	);
	assert!(
		result_of(&scenario, 4).contains("topology_request_unavailable"),
		"{}",
		result_of(&scenario, 4)
	);
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
}

// --------------------------------------------------------------- the runtime

/// Every Run input delivered to the Runs of Participant `id`.
pub(super) async fn member_inputs(scenario: &Scenario, id: &str) -> Vec<String> {
	let store = &scenario.runtime.store;
	let marker = seat_marker(id);
	let mut inputs = Vec::new();
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		if run.id == scenario.run {
			continue;
		}
		let task = aidash_server::database::test_root(async |outside| {
			store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.title == id || task.description.contains(&marker) {
			inputs.extend(
				test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
					.await
					.unwrap()
					.into_iter()
					.map(|input| input.content),
			);
		}
	}
	inputs
}

fn script_is_consumed(scenario: &Scenario) -> bool {
	scenario.responses.lock().unwrap().is_empty()
}

/// Seed the pre-upgrade reduction of the actual forwarded Pass, preserving
/// its committed anchor and all fields except the old eligibility flag.
async fn check_pass_cache_upgrade(scenario: &Scenario, worker: &Harness, sender: Uuid) {
	use aidash_server::authorization::services::execution::testing::probe_conducted_targets;
	use aidash_server::cache::{
		CachedSubnodeJournal, LatestJournalPointer, SUBNODE_JOURNAL_FORMAT_VERSION as CURRENT,
		journal_latest_key, journal_versioned_key,
	};
	let card = scenario.card().await;
	let subnode: Uuid =
		serde_json::from_value(card["task_plan"]["cards"]["review"].clone()).unwrap();
	let store = &scenario.runtime.store;
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let deployment = scenario.runtime.config.deployment.as_str();
	let (target, _) = probe_conducted_targets(&mut tx, deployment, subnode, None, None)
		.await
		.unwrap();
	tx.rollback().await.unwrap();
	let identity = target.expect("the Pass stream has a Thread").identity;
	let cache = store.journal_cache();
	let generation = cache.history_generation();
	let latest = journal_latest_key(&identity, generation, CURRENT);
	let head: LatestJournalPointer = cache
		.inspect_raw(&latest)
		.await
		.expect("plan warmed the Pass stream");
	let exact = journal_versioned_key(&identity, generation, CURRENT, head.sequence);
	let mut old: CachedSubnodeJournal = cache.inspect_raw(&exact).await.unwrap();
	let member = old.state.members.get_mut("b").unwrap();
	assert_eq!(member.run, Some(sender));
	assert!(member.returned);
	member.returned = false;
	old.format_version = 3;
	cache.safe_delete(&latest).await;
	cache.safe_delete(&exact).await;
	cache
		.seed_raw(
			&journal_versioned_key(&identity, generation, 3, head.sequence),
			&old,
		)
		.await;
	let legacy_pointer = journal_latest_key(&identity, generation, 3);
	cache
		.seed_raw(
			&legacy_pointer,
			&LatestJournalPointer {
				format_version: 3,
				..head.clone()
			},
		)
		.await;
	// Same committed head. Reading the old exact hit would restore false.
	scenario.card().await;
	let rebuilt: CachedSubnodeJournal = cache.inspect_raw(&exact).await.unwrap();
	assert!(rebuilt.state.members["b"].returned);
	// Leave only v3 as a possible anchor. C's reply advances the stream
	// before A returns, while B is still parked.
	cache.safe_delete(&latest).await;
	cache.safe_delete(&exact).await;
	for _ in 0..80 {
		tick(worker).await;
		scenario.card().await;
		let current: LatestJournalPointer = cache.inspect_raw(&latest).await.unwrap();
		if current.sequence > head.sequence {
			let entry: CachedSubnodeJournal = cache
				.inspect_raw(&journal_versioned_key(
					&identity,
					generation,
					CURRENT,
					current.sequence,
				))
				.await
				.unwrap();
			assert!(entry.state.members["b"].returned);
			assert_eq!(
				cache
					.inspect_raw::<LatestJournalPointer>(&legacy_pointer)
					.await
					.unwrap()
					.sequence,
				head.sequence
			);
			return;
		}
		// An intermediate poll at the old head must not warm the suffix case.
		cache.safe_delete(&latest).await;
		cache.safe_delete(&exact).await;
	}
	panic!("the forwarded Ask did not advance");
}

async fn resolve_pass_child(scenario: &Scenario, worker: &Harness, sender: &Run) {
	let store = &scenario.runtime.store;
	let (status, child) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/tasks", sender.thread_id),
		json!({"parent_id":sender.task_id,"title":"private-pass-child","description":"Person review"}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	let id: Uuid = serde_json::from_value(child["id"].clone()).unwrap();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let request = loop {
		let run = test_root(async |outside| store.run(outside, &TEST_FIXTURE, sender.id).await)
			.await
			.unwrap();
		assert!(!run.phase().is_terminal(), "{:?}", run.causes);
		if let aidash_domain::RunState::Waiting(wait) = &run.state
			&& let aidash_domain::WaitingState::Human {
				request_id,
				answer_by: None,
				..
			} = wait.as_ref()
		{
			break *request_id;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"no intervention for B"
		);
		tick(worker).await;
	};
	assert_eq!(
		scenario.card().await["task_plan"]["plan"]["entries"]["review"]["execution"],
		"finished"
	);
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, sender.task_id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Running
	);
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Open
	);
	let (status, page) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests?run={}", sender.id),
	)
	.await;
	assert_eq!(status, 200, "{page}");
	let questions = page["items"].as_array().unwrap();
	assert_eq!(questions.len(), 1, "{page}");
	assert_eq!(questions[0]["id"], json!(request));
	let prompt = questions[0]["prompt"].as_str().unwrap();
	assert!(!prompt.contains("private-pass-child") && !prompt.contains(&id.to_string()));
	let (status, result) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/tasks/{id}/abandon"),
		json!({"revision":child["revision"],"reason":"Reviewed separately"}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Abandoned
	);
	let (status, result) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{request}/answer"),
		json!({"answer":"Continue with the existing result."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	loop {
		let run = test_root(async |outside| store.run(outside, &TEST_FIXTURE, sender.id).await)
			.await
			.unwrap();
		if run.phase().is_terminal() {
			assert_eq!(run.phase(), RunPhase::Completed, "{:?}", run.causes);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "B never finished");
		tick(worker).await;
	}
	assert!(scenario.requests.lock().unwrap().iter().all(|request| {
		let text = request["messages"].to_string();
		participant_id(&text).as_deref() != Some("b")
			|| (!text.contains("private-pass-child") && !text.contains(&id.to_string()))
	}));
}

/// A Pass parks its sender until the team settles, including when it forwards
/// another Participant's Ask. A child refusal keeps the sender alive until
/// a person resolves the child and answers its request.
#[rstest::rstest]
#[case::handoff(false, false)]
#[case::forwarded_ask(true, false)]
#[case::hidden_child(true, true)]
#[tokio::test]
async fn a_settled_plan_ends_members_that_passed_their_work(
	#[case] asked: bool,
	#[case] hidden_child: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let answer = call("work_return", json!({"content":"The amount is 120 yen."}));
	let pass = call("pass", json!({"content":"Check the invoice."}));
	let (first, lead, exit) = if asked {
		(
			thread("ab", &["a", "b"], json!([["a", "b"]]), json!([])),
			vec![
				call("ask", json!({"thread":"ab","to":"b","content":"Amount?"})),
				answer.clone(),
			],
			"a",
		)
	} else {
		(
			thread("ab", &["a", "b"], json!([]), json!([["a", "b"]])),
			vec![pass.clone()],
			"c",
		)
	};
	let second = thread("bc", &["b", "c"], json!([]), json!([["b", "c"]]));
	let team = doc(&["a", "b", "c"], json!([first, second]), &["a"], &[exit]);
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"review","deliverable":"Report the amount.","completion_criteria":"Check the invoice.",
		"topology":team,"dependencies":[]
	}}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Report the amount."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			say("The amount is 120 yen."),
			say(r#"{"verdict":"met","reason":"The amount was reported."}"#),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![("a", lead), ("b", vec![pass]), ("c", vec![answer])],
		vec![],
	);

	let store = &scenario.runtime.store;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	// A suspended tool's receipt is not in history until it resumes. The
	// committed cursor proves which operation parked B, including on a
	// normal settlement that ends the Run without another worker turn.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let sender = loop {
		let mut parked = None;
		for run in test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
		{
			if run.recovery.team_wait
				&& let aidash_domain::RunState::Waiting(wait) = &run.state
				&& let aidash_domain::WaitingState::TaskWait {
					resume: aidash_domain::ResumeState::ToolCall(tool),
					..
				} = wait.as_ref()
				&& tool
					.response
					.tool_calls
					.get(tool.cursor)
					.is_some_and(|call| call.name == "pass")
				&& test_root(async |outside| store.task(outside, &TEST_FIXTURE, run.task_id).await)
					.await
					.unwrap()
					.title == "b"
			{
				parked = Some(run);
				break;
			}
		}
		if let Some(run) = parked {
			break run;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"B never parked on Pass"
		);
		tick(&worker).await;
	};
	if hidden_child {
		resolve_pass_child(&scenario, &worker, &sender).await;
	} else if asked {
		check_pass_cache_upgrade(&scenario, &worker, sender.id).await;
	}
	until_phase(&scenario, RunPhase::Completed).await;
	let card = scenario.card().await;
	assert_eq!(
		card["task_plan"]["plan"]["entries"]["review"]["execution"],
		"finished"
	);
	let mut completed = BTreeSet::new();
	for _ in 0..50 {
		for run in test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
		{
			if run.id == scenario.run || !run.phase().is_terminal() {
				continue;
			}
			let task =
				test_root(async |outside| store.task(outside, &TEST_FIXTURE, run.task_id).await)
					.await
					.unwrap();
			assert_eq!(
				task.status,
				aidash_domain::TaskStatus::Completed,
				"{task:?}"
			);
			if task.title == "b" {
				assert_eq!(run.id, sender.id);
				if hidden_child {
					assert_eq!(run.phase(), RunPhase::Completed);
					assert!(root_tool_result(&run, "pass").is_some());
				}
				let snapshot = test_root(async |outside| {
					store.snapshot(outside, &TEST_FIXTURE, run.thread_id).await
				})
				.await
				.unwrap();
				assert_eq!(
					snapshot
						.messages
						.iter()
						.filter(|m| m
							.completion
							.as_ref()
							.is_some_and(|c| c.task_id == sender.task_id))
						.count(),
					1
				);
			}
			completed.insert(task.title);
		}
		if completed.len() == 3 {
			break;
		}
		tick(&worker).await;
	}
	assert_eq!(
		completed,
		BTreeSet::from(["a".into(), "b".into(), "c".into()])
	);
}

/// ADR 0195's automatic completion of a parked, returned member must still
/// respect the Home's child guard and surface the person's intervention
/// (ADR 0119, ADR 0221, #2484), rather than simply swallowing the refusal.
#[rstest::rstest]
#[tokio::test]
async fn a_returned_plan_member_with_a_hidden_child_requires_intervention(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = doc(
		&["lead", "reader"],
		json!([thread(
			"question",
			&["lead", "reader"],
			json!([["lead", "reader"]]),
			json!([])
		)]),
		&["lead"],
		&["lead"],
	);
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"source","deliverable":"Report the amount.","completion_criteria":"Check the invoice.",
		"topology":team,"dependencies":[]
	}}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Report the amount."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			ask_user("Review the report?"),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![
			(
				"lead",
				vec![
					call(
						"ask",
						json!({"thread":"question","to":"reader","content":"Check the amount."}),
					),
					call("work_return", json!({"content":"The amount is confirmed."})),
				],
			),
			(
				"reader",
				vec![call(
					"work_return",
					json!({"content":"The amount is 120 yen."}),
				)],
			),
		],
		vec![],
	);
	let store = &scenario.runtime.store;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let root_run = scenario.run;
	let member = |name: &'static str| async move {
		for run in test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
		{
			if run.id == root_run {
				continue;
			}
			let task =
				test_root(async |outside| store.task(outside, &TEST_FIXTURE, run.task_id).await)
					.await
					.unwrap();
			if task.title == name || task.description.contains(&seat_marker(name)) {
				return Some((run, task));
			}
		}
		None
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let (reader, task) = loop {
		if let Some((run, task)) = member("reader").await
			// The tool result enters history only after the wait resumes.
			&& run.recovery.team_wait
			&& let aidash_domain::RunState::Waiting(wait) = &run.state
			&& let aidash_domain::WaitingState::TaskWait {
				resume: aidash_domain::ResumeState::ToolCall(tool), ..
			} = wait.as_ref()
			&& tool.response.tool_calls.get(tool.cursor).is_some_and(|call| call.name == "work_return")
		{
			break (run, task);
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"reader did not park after returning"
		);
		tick(&worker).await;
	};
	let (lead, _) = member("lead").await.expect("lead asked the reader");
	assert!(
		root_tool_result(&lead, "work_return").is_none(),
		"lead already settled"
	);
	let (status, child) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/tasks", task.thread_id),
		json!({"parent_id":task.id,"title":"private-child-canary","description":"Person review"}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	let child_id: Uuid = serde_json::from_value(child["id"].clone()).unwrap();
	let mut intervention = None;
	for _ in 0..50 {
		let run = test_root(async |outside| store.run(outside, &TEST_FIXTURE, reader.id).await)
			.await
			.unwrap();
		assert!(!run.phase().is_terminal(), "{:?}", run.causes);
		assert!(
			!test_root(async |outside| store.task(outside, &TEST_FIXTURE, task.id).await)
				.await
				.unwrap()
				.status
				.is_terminal()
		);
		if let aidash_domain::RunState::Waiting(wait) = &run.state
			&& let aidash_domain::WaitingState::Human {
				request_id,
				answer_by: None,
				..
			} = wait.as_ref()
		{
			intervention = Some(*request_id);
			break;
		}
		tick(&worker).await;
	}
	let current = scenario.card().await;
	let request_id = intervention.unwrap_or_else(|| panic!(
		"the declined automatic completion must surface intervention instead of leaving the returned member parked: {current}"
	));
	// Reload with a new worker. The Lead must finish through its own turn
	// without a repeated settlement consuming the Reader's intervention.
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		let current_lead =
			test_root(async |outside| store.run(outside, &TEST_FIXTURE, lead.id).await)
				.await
				.unwrap();
		if current_lead.phase().is_terminal() {
			assert_eq!(
				current_lead.phase(),
				RunPhase::Completed,
				"{:?}",
				current_lead.causes
			);
			assert!(root_tool_result(&current_lead, "work_return").is_some());
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"lead did not finish"
		);
		tick(&worker).await;
	}
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, lead.task_id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Completed
	);
	let (status, page) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests?run={}", reader.id),
	)
	.await;
	assert_eq!(status, 200, "{page}");
	let questions = page["items"].as_array().unwrap();
	assert_eq!(questions.len(), 1, "{page}");
	assert_eq!(questions[0]["id"], json!(request_id));
	let prompt = questions[0]["prompt"].as_str().unwrap();
	assert!(prompt.contains("subtasks"));
	assert!(!prompt.contains("private-child-canary") && !prompt.contains(&child_id.to_string()));
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, child_id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Open,
		"{current}"
	);
	let (status, result) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/tasks/{child_id}/abandon"),
		json!({"revision":child["revision"],"reason":"Person reviewed separately"}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, child_id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Abandoned
	);
	let held = test_root(async |outside| store.run(outside, &TEST_FIXTURE, reader.id).await)
		.await
		.unwrap();
	assert!(
		matches!(&held.state, aidash_domain::RunState::Waiting(w) if w.request_id() == Some(request_id))
	);
	let (status, result) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{request_id}/answer"),
		json!({"answer":"Continue with the existing result."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		let reader = test_root(async |outside| store.run(outside, &TEST_FIXTURE, reader.id).await)
			.await
			.unwrap();
		if reader.phase().is_terminal() {
			assert_eq!(reader.phase(), RunPhase::Completed, "{:?}", reader.causes);
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"reader did not complete after resolution"
		);
		tick(&worker).await;
	}
	assert_eq!(
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, task.id).await)
			.await
			.unwrap()
			.status,
		aidash_domain::TaskStatus::Completed
	);
	let snapshot =
		test_root(async |outside| store.snapshot(outside, &TEST_FIXTURE, task.thread_id).await)
			.await
			.unwrap();
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| message
				.completion
				.as_ref()
				.is_some_and(|completion| completion.task_id == task.id))
			.count(),
		1
	);
	assert!(scenario.requests.lock().unwrap().iter().all(|request| {
		let text = request["messages"].to_string();
		participant_id(&text).as_deref() != Some("reader")
			|| (!text.contains("private-child-canary") && !text.contains(&child_id.to_string()))
	}));
}

/// A Participant that ends its Task with `could_not` wakes the Conductor like a
/// Participant that returns (decision 16): the Conductor does not wait out its
/// hour for a team that already failed.
#[rstest::rstest]
#[case::team_member(true)]
#[case::one_agent_handover(false)]
#[tokio::test]
async fn a_participant_that_could_not_do_its_work_wakes_the_conductor(
	#[case] team: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let topology = if team {
		star_team(&["b"], "The hub checks with b.")
	} else {
		document()
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":topology.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			ask_user("A Participant could not do its work; how should I proceed?"),
		],
	)
	.await;
	let failing = vec![
		call(
			"task_outcome",
			json!({"outcome":"could_not","reason":"The source is missing."}),
		),
		say("I could not check the report."),
	];
	if team {
		script_participants(&scenario, vec![("a", failing)], vec![]);
	} else {
		script_participants(&scenario, vec![], failing);
	}
	scenario
		.advance_until(|run| run.recovery.team_wait || run.recovery.handoff_task.is_some())
		.await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		if script_is_consumed(&scenario) {
			break;
		}
		tick(&worker).await;
	}
	assert!(
		script_is_consumed(&scenario),
		"the failed Participant never woke the Conductor"
	);
	let run = scenario.until(RunPhase::Waiting).await;
	assert!(!run.recovery.team_wait, "the Conductor is awake and asking");
}

/// #1847, ADR 0222: a team member that ends with `could_not` while another
/// writer holds its Card no longer waits for the Card or fails. Its Run
/// leaves a Settle Request and waits; once the Card is free, the Card Writer
/// ends the Task and the Run and the Conductor wakes as before.
#[rstest::rstest]
#[tokio::test]
async fn a_member_that_could_not_settles_through_the_card_writer_while_its_card_is_busy(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let topology = star_team(&["b"], "The hub checks with b.");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":topology.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			ask_user("A Participant could not do its work; how should I proceed?"),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![(
			"a",
			vec![
				call(
					"task_outcome",
					json!({"outcome":"could_not","reason":"The source is missing."}),
				),
				say("I could not check the report."),
			],
		)],
		vec![],
	);
	scenario.advance_until(|run| run.recovery.team_wait).await;
	// Another Card writer holds every Card until the member has asked.
	let mut holder = scenario
		.runtime
		.store
		.pool
		.begin_elsewhere(&TEST_FIXTURE)
		.await
		.unwrap();
	let source = reinhardt::query::Query::select()
		.columns(["id", "tenant"])
		.from("threads")
		.and_where(
			reinhardt::query::Expr::col("id").in_subquery(
				reinhardt::query::Query::select()
					.column("card_thread_id")
					.from("threads")
					.and_where(reinhardt::query::Expr::col("card_thread_id").is_not_null())
					.to_owned(),
			),
		)
		.to_owned();
	let held = aidash_server::database::lock_order::execute_insert_for_mode(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::CardHeads,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|insert| {
			insert
				.columns(["card_id", "tenant"])
				.from_subquery(source)
				.on_conflict(
					reinhardt::query::OnConflict::column("card_id")
						.update_columns(["tenant"])
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	assert!(held > 0, "the team has a Card");
	// Only the right to write the Card (ADR 0222). The Card's Thread row
	// stays free: the Task triggers still lock it until #1847's PR 4, and the
	// member's own Task writes must not wait for this writer.
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let driver = scenario.runtime.store.pool.fixture_driver();
	let count = |sql: &'static str| async move {
		sqlx::query_scalar::<_, i64>(sql)
			.fetch_one(driver)
			.await
			.unwrap()
	};
	let mut asked = false;
	for _ in 0..200 {
		// The worker ticks on a task of its own: this one holds the Cards (ADR 0224).
		let federation = scenario.runtime.clone();
		let ticked = tokio::time::timeout(
			std::time::Duration::from_secs(30),
			tokio::spawn(async move { tick(&Harness { federation }).await }),
		)
		.await;
		ticked.expect("a worker waited for the busy Card").unwrap();
		if count("SELECT count(*) FROM settle_requests").await > 0 {
			asked = true;
			break;
		}
	}
	assert!(asked, "the member never left a Settle Request");
	assert_eq!(
		count(
			"SELECT count(*) FROM task_executions te JOIN settle_requests sr ON sr.run_id = te.id \
			 WHERE te.lease_owner IS NULL AND te.phase = 'WAITING' \
			 AND te.pending->'data'->>'reason' = 'settle' \
			 AND te.pending->'data'->>'request_id' = sr.request_id::text"
		)
		.await,
		1,
		"the member's Run waits for its Card, held by no worker"
	);
	holder.rollback().await.unwrap();
	for _ in 0..200 {
		if script_is_consumed(&scenario) {
			break;
		}
		tick(&worker).await;
	}
	assert!(
		script_is_consumed(&scenario),
		"the failed Participant never woke the Conductor"
	);
	assert_eq!(count("SELECT count(*) FROM settle_requests").await, 0);
	assert_eq!(
		count(
			"SELECT count(*) FROM events WHERE data->>'settled_by' = 'card_writer' \
			 AND kind IN ('execution.completed','execution.failed')"
		)
		.await,
		1,
		"the Card Writer ended the member's Run"
	);
	let member: Uuid = sqlx::query_scalar(
		"SELECT (data->>'run_id')::uuid FROM events WHERE data->>'settled_by' = 'card_writer' \
		 AND kind = 'execution.failed'",
	)
	.fetch_one(driver)
	.await
	.unwrap();
	let ended = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, member)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		ended
			.context
			.events()
			.filter(|event| matches!(
				event,
				aidash_domain::context::ContextEvent::Assistant { text, .. }
					if text == "I could not check the report."
			))
			.count(),
		1,
		"the member's last reply is in its history once"
	);
	let run = scenario.until(RunPhase::Waiting).await;
	assert!(!run.recovery.team_wait, "the Conductor is awake and asking");
}

/// Only an Exit Point may return work to the Conductor; an earlier Participant
/// passes it on (decision 25).
#[rstest::rstest]
#[tokio::test]
async fn only_an_exit_point_may_return_work_to_the_conductor(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = doc(
		&["a", "b", "c"],
		json!([
			thread("to-b", &["a", "b"], json!([]), json!([["a", "b"]])),
			thread("to-c", &["b", "c"], json!([]), json!([["b", "c"]])),
		]),
		&["a"],
		&["c"],
	);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			say("The chain returned."),
			say(r#"{"verdict":"met","reason":"The chain returned."}"#),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![
			(
				"a",
				vec![
					call("work_return", json!({"content":"Too early."})),
					call("pass", json!({"content":"Draft."})),
				],
			),
			("b", vec![call("pass", json!({"content":"Edited."}))]),
			(
				"c",
				vec![call("work_return", json!({"content":"Reviewed."}))],
			),
		],
		vec![],
	);
	scenario.until(RunPhase::Completed).await;
	assert!(
		requests_mentioning(&scenario, "Only an Exit Point may return to the Conductor.") >= 1,
		"the first Participant must be told it is not an Exit Point"
	);
}

/// A board's wake mode decides who else hears a post besides its addressee:
/// `named` nobody, `everyone` every other member, `moderator` only the
/// moderator (decision 24).
#[rstest::rstest]
#[case::named(json!("named"), &[], &["a", "d"])]
#[case::everyone(json!("all"), &["a", "d"], &[])]
#[case::moderator(json!({"moderator":"a"}), &["a"], &["d"])]
#[tokio::test]
async fn a_boards_wake_mode_decides_who_hears_a_post(
	#[case] wake: Value,
	#[case] hear: &[&str],
	#[case] silent: &[&str],
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = board_team(&["a", "b", "c", "d"], "Four share one room.");
	team["threads"][0]["wake"] = wake;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
		],
	)
	.await;
	script_participants_then(
		&scenario,
		vec![
			(
				"a",
				vec![call(
					"ask",
					json!({"thread":"room","to":"b","content":"Start the check."}),
				)],
			),
			(
				"b",
				vec![call(
					"ask",
					json!({"thread":"room","to":"c","content":"Check the totals."}),
				)],
			),
			// Board readers can see the other Participant IDs in their history.
			// Route their requests to their own idle responses as well.
			("c", vec![]),
			("d", vec![]),
		],
		vec![],
		ask_user("Standing by."),
	);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		let addressed = member_inputs(&scenario, "c").await;
		if addressed
			.iter()
			.any(|text| text.contains("Check the totals."))
		{
			break;
		}
		tick(&worker).await;
	}
	assert!(
		member_inputs(&scenario, "c")
			.await
			.iter()
			.any(|text| text.contains("Check the totals.")),
		"the addressee received the work"
	);
	let note = r#""from":"b""#;
	for id in hear {
		assert!(
			member_inputs(&scenario, id).await.iter().any(|text| {
				text.contains("Aidash notice [board_note]")
					&& text.contains(note)
					&& text.contains("Check the totals.")
			}),
			"{id} should hear the post"
		);
	}
	for id in silent {
		assert!(
			!member_inputs(&scenario, id)
				.await
				.iter()
				.any(|text| text.contains("Aidash notice [board_note]")),
			"{id} should not hear the post"
		);
	}
	// The addressee gets the work itself, never a second copy as a note.
	assert!(
		!member_inputs(&scenario, "c")
			.await
			.iter()
			.any(|text| text.contains("Aidash notice [board_note]")),
	);
}

/// An ask that would make two Participants wait on each other is refused, and
/// the Conductor is told about the circular wait (decision 25).
#[rstest::rstest]
#[tokio::test]
async fn an_ask_that_would_deadlock_is_refused_and_the_conductor_is_told(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = doc(
		&["a", "b"],
		json!([thread(
			"link-ab",
			&["a", "b"],
			json!([["a", "b"], ["b", "a"]]),
			json!([])
		)]),
		&["a"],
		&["a"],
	);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			say("Noted the circular wait; the team continues."),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![
			(
				"a",
				vec![call(
					"ask",
					json!({"thread":"link-ab","to":"b","content":"Please check the totals."}),
				)],
			),
			(
				"b",
				vec![
					call(
						"ask",
						json!({"thread":"link-ab","to":"a","content":"Wait for me."}),
					),
					call("work_return", json!({"content":"Totals checked."})),
				],
			),
		],
		vec![],
	);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let notice = "would deadlock with outstanding work";
	let mut told = false;
	for _ in 0..200 {
		let inputs: Vec<String> = test_root(async |outside| {
			scenario
				.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.map(|input| input.content)
		.collect();
		told = inputs.iter().any(|text| text.contains(notice));
		if told && requests_mentioning(&scenario, "circular_wait") >= 1 {
			break;
		}
		tick(&worker).await;
	}
	assert!(told, "the Conductor was not told about the circular wait");
	assert!(
		requests_mentioning(&scenario, "circular_wait") >= 1,
		"the asking Participant must see the refusal"
	);
}

/// A Participant with unfinished work cannot be removed, and the refusal names
/// what is in the way: its Thread, or the Participant itself (decision 29).
#[rstest::rstest]
#[case::remove_holder(
	"Drop b.",
	|edit: &mut Value| *edit = star_team(&["c"], "Only c is needed."),
	r#"The new Topology omits holder \"b\" of unfinished work."#
)]
#[case::replace_thread(
	"Replace the review Thread.",
	|edit: &mut Value| {
		edit["threads"][0]["id"] = json!("new-link-ab");
		edit["threads"][0]["why"] = json!("Use a separate review Thread.");
	},
	"A Thread with an outstanding ask cannot be removed."
)]
#[case::replace_agent(
	"Swap b.",
	|edit: &mut Value| {
		edit["participants"][1]["agent"] = json!("alt@1.0.0");
		edit["participants"][1]["why"] = json!("Another reviewer takes over this seat.");
	},
	"A Participant with unfinished work cannot be removed."
)]
#[tokio::test]
async fn a_busy_participant_and_its_ask_thread_cannot_be_removed(
	#[case] reason: &str,
	#[case] change: fn(&mut Value),
	#[case] refusal: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let first = star_team(&["b", "c"], "Both spokes answer the hub.");
	let mut edit = first.clone();
	change(&mut edit);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":first.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
		],
	)
	.await;
	register_agents(&scenario, &[("alt", json!({}))]).await;
	script_participants(
		&scenario,
		vec![
			(
				"a",
				vec![call(
					"ask",
					json!({"thread":"link-ab","to":"b","content":"Check the first half."}),
				)],
			),
			("b", vec![ask_user("Which edition?")]),
		],
		vec![],
	);
	tick_until(&scenario, |card| open_questions(card, "b") == 1).await;
	// Only the Conductor acts while the outstanding question parks both members.
	scenario.respond_with(|_| None);
	let (status, posted) = graph_edit(&scenario, &scenario.token, 1, &edit, reason).await;
	assert_eq!(status, 200, "{posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call(
			"topology_apply",
			json!({"document":edit.to_string(),"revision":1,"request":posted["message_id"]}),
		),
		ask_user("The change was refused. What now?"),
	]);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		if script_is_consumed(&scenario) {
			break;
		}
		tick(&worker).await;
	}
	assert!(
		script_is_consumed(&scenario),
		"the Conductor never saw the refusal"
	);
	let saw_refusal = scenario.requests.lock().unwrap().iter().any(|request| {
		request["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| {
				if message["role"] != "tool" {
					return false;
				}
				let Ok(result) =
					serde_json::from_str::<Value>(&message_text_content(&message["content"]))
				else {
					return false;
				};
				result["provenance"]["tool"] == "topology_apply"
					&& aidash_domain::agent_result::is_error(&result["content"])
					&& result["content"]["error"].to_string().contains(refusal)
			})
	});
	assert!(saw_refusal, "{refusal}");
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
}

/// With a Topology the requester chose, a second `goal_propose` while the first
/// hand-over is still out rewrites the Goal; it does not start another
/// hand-over to the same Entry Point.
#[rstest::rstest]
#[tokio::test]
async fn a_second_goal_does_not_hand_the_request_over_again(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Requester(document()),
	)
	.await;
	// Coverage slows the first hand-over past the default worker lease.
	scenario.runtime.config.lease_seconds = 300;
	script_participants(&scenario, vec![], vec![ask_user("Which edition?")]);
	scenario.advance_until(|run| run.recovery.team_wait).await;
	tick_until(&scenario, |card| open_questions(card, "worker") == 1).await;
	let runs_before = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.len();
	scenario.followup("Please also check the dates.").await;
	scenario.responses.lock().unwrap().extend([
		call(
			"goal_propose",
			json!({"goal":"Check the report and its dates."}),
		),
		say("The Goal is updated; the first hand-over is still out."),
	]);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		if script_is_consumed(&scenario) {
			break;
		}
		tick(&worker).await;
	}
	assert!(script_is_consumed(&scenario));
	// Let the worker settle: a second hand-over would add a Run.
	for _ in 0..20 {
		tick(&worker).await;
	}
	let run = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert!(run.recovery.team_wait, "the first hand-over is still out");
	assert_eq!(
		aidash_server::database::test_root(async |outside| scenario
			.runtime
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.len(),
		runs_before,
		"the Goal edit started a second hand-over while the first was outstanding"
	);
	assert_eq!(
		scenario.card().await["conductor"]["goal"]["goal"],
		"Check the report and its dates."
	);
}

#[rstest::rstest]
#[tokio::test]
async fn latest_topology_pins_the_current_stable_carried_approval(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut topology = document();
	topology["participants"][0]["agent"] = json!("research@latest");
	let script = || {
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":topology.to_string()})),
			ask_user("Which report?"),
		]
	};
	let scenario = Scenario::open(&fixture, false, script()).await;
	scenario.until(RunPhase::Waiting).await;
	assert_eq!(
		scenario.card().await["topology"]["document"]["participants"][0]["agent"],
		"research@1.0.0"
	);

	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let applied:Value=sqlx::query_scalar("SELECT event->'change'->'topology_applied' FROM subnode_journal_events WHERE subnode = $1 AND event->'change' ? 'topology_applied' ORDER BY sequence DESC LIMIT 1")
 .bind(scenario.thread).fetch_one(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		applied["document"]["participants"][0]["agent"],
		"research@1.0.0"
	);
	assert_eq!(applied["bindings"]["worker"]["agent"]["version"], "1.0.0");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, approval) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog",
		json!({"node":node,"entry":{"id":"research","version":"1.0.0"},"enabled":true,
			"expected_revision":1,"carry_over":true,"scope":"node"}),
	)
	.await;
	assert_eq!(status, 200, "{approval}");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent =
		crate::common::registry_entry(&scenario.runtime.registry, &tenant, "research", "1.0.0")
			.await;
	agent.binding_normalization = None;
	for version in ["1.1.0", "1.2.0-rc.1"] {
		agent.version = version.into();
		let (status, response) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/registry",
			json!(agent),
		)
		.await;
		assert_eq!(status, 200, "{response}");
		assert!(
			response["carry_results"]
				.as_array()
				.unwrap()
				.iter()
				.any(|result| result["node"].as_str() == Some(node.as_str())
					&& result["carried"] == true),
			"{response}"
		);
	}
	assert_eq!(
		scenario.card().await["topology"]["document"]["participants"][0]["agent"],
		"research@1.0.0"
	);

	let mut binding = agent.clone();
	binding.id = "latest-tool-registration".into();
	binding.version = "1.0.0".into();
	binding.config["bindings"][0]["target"]["version"] = json!("latest");
	let (status, registered) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/registry",
		json!(binding),
	)
	.await;
	assert_eq!(status, 200, "{registered}");
	assert_eq!(
		registered["config"]["bindings"][0]["target"]["version"],
		"1.0.0"
	);
	let stored = crate::common::registry_entry(
		&scenario.runtime.registry,
		&tenant,
		&binding.id,
		&binding.version,
	)
	.await;
	assert_eq!(stored.config["bindings"][0]["target"]["version"], "1.0.0");

	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let (status, saved) = admin
		.send(
			"PUT",
			"/api/tenants/acme/conductor-model",
			json!({"task_model":{"model":{"id":"model"}}}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["task_model"]["model"]["version"], "latest");

	let (status, opened) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/threads",
		json!({"request":"Check a second report.","node":node}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	assert_eq!(opened["task"]["task_model"]["model"]["version"], "1.0.0");
	let thread = serde_json::from_value(opened["id"].clone()).unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|candidate| candidate.thread_id == thread)
	.unwrap()
	.id;
	scenario.responses.lock().unwrap().extend(script());
	let next = Scenario {
		thread,
		run,
		..scenario
	};
	next.until(RunPhase::Waiting).await;
	assert_eq!(
		next.card().await["topology"]["document"]["participants"][0]["agent"],
		"research@1.1.0"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_named_node_seat_runs_the_receivers_visible_agent(
	#[future(awt)]
	#[from(common::native_peer)]
	home: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://named-agent-receiver")]
	receiver: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://discovery-only-peer")]
	other: common::PeerFixture,
) {
	let (a, _, _) = home.runtime.parts();
	let (c, _, _) = receiver.runtime.parts();
	let (d, _, _) = other.runtime.parts();
	let an = NodeAddress::derived(a.config.deployment.as_str(), "acme");
	let cn = NodeAddress::derived(c.config.deployment.as_str(), "acme");
	let dn = NodeAddress::derived(d.config.deployment.as_str(), "acme");
	let selected = |agent| {
		let mut team = document();
		team["participants"][0] =
			json!({"id":"worker","node":cn,"agent":agent,"why":"The receiver owns the work."});
		team
	};
	let mut other_team = document();
	other_team["participants"][0] =
		json!({"id":"worker","node":dn,"why":"The other Node can run the work."});
	let scenario = Scenario::open_on(
		a.clone(),
		home.application.clone(),
		false,
		false,
		false,
		Vec::new(),
		Start::Design,
	)
	.await;
	let admin = common::BrowserMapping::new(&a, "acme", "alice").await;
	let (status, sibling) = admin
		.send(
			"POST",
			"/api/tenants/acme/nodes",
			json!({"label":"Sibling"}),
		)
		.await;
	assert_eq!(status, 201, "{sibling}");
	let bn = NodeAddress::parse(sibling["address"].as_str().unwrap()).unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: a.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&bn.node,
			&aidash_domain::registry::EntityRef {
				id: "research".into(),
				version: "1.0.0".into(),
			},
			0,
			true,
			"fixture",
		)
		.await
	}))
	.await
	.unwrap();
	for (peer, app, node) in [
		(&c, &receiver.application, &cn),
		(&d, &other.application, &dn),
	] {
		peer.store
			.keyless
			.declare_hosted_origin_of(&scenario._provider.url)
			.unwrap();
		let (policy, _) = common::bootstrap_subject(peer, app, &scenario._provider.url).await;
		let mut bundle = serde_json::from_value(policy).unwrap();
		aidash_application::registry::system::install_subjects(&mut bundle, node);
		let mut policy = json!(bundle);
		if node == &cn {
			policy["policies"].as_array_mut().unwrap().push(json!({
				"id":"c-cannot-discover-d","effect":"deny","subjects":{"any":true},
				"actions":["federation.discover"],"resources":{"kinds":["node"],"ids":[dn]}
			}));
		}
		common::replace_policy(&peer.store, "acme", policy).await;
		common::register_pair((&a, &home.application, "acme"), (peer, app, "acme")).await;
		let credential = common::issued_credential(&peer.store, "acme", "alice").await;
		let (status, body) = common::set_peer_mapping(peer, "acme", "alice", json!({
			"node":node.node,"source_node":an,"source_subject":"alice","credential_id":credential["credential"]["id"],
			"enabled":true,"expected_revision":0
		})).await;
		assert_eq!(status, 200, "{body}");
	}
	let admin = common::BrowserMapping::new(&d, "acme", "alice").await;
	let (status, body) = admin
		.send(
			"PUT",
			"/api/tenants/acme/conductor-model",
			json!({"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	for (f, local, other) in [
		(&a, &an, &cn),
		(&c, &cn, &an),
		(&a, &an, &dn),
		(&d, &dn, &an),
	] {
		let admin = common::BrowserMapping::new(f, "acme", "alice").await;
		let other = other.to_string().replace(':', "%3A").replace('/', "%2F");
		let path = format!(
			"/api/tenants/acme/nodes/{}/registrations/{other}/tool-lists",
			local.node
		);
		let (status, body) = admin
			.send(
				"PUT",
				&path,
				json!({"revision":1,"request":{"tools":["*"],"hosts":[]},"allowance":["*"],"block":[]}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}

	load_agent_discovery(&scenario).await;
	scenario.responses.lock().unwrap().extend([
		call("agent_discover", json!({"query":"research"})),
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_check",
			json!({"document": selected("unknown").to_string()}),
		),
		call("topology_check", json!({"document":other_team.to_string()})),
		call(
			"topology_apply",
			json!({"document": selected("research").to_string()}),
		),
		call("work_handoff", json!({"instruction":"Check the report."})),
	]);
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, _) = common::awaited_tool_call(&waiting).unwrap();
	let discovery = waiting
		.context
		.events()
		.find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "agent_discover" =>
			{
				Some(aidash_domain::agent_result::payload(result))
			}
			_ => None,
		})
		.expect("the Conductor searched its routes without a target");
	for node in [&bn, &cn, &dn] {
		assert!(
			discovery["agents"].as_array().unwrap().iter().any(|card| {
				card["node_id"].as_str() == Some(node.to_string().as_str())
					&& card["entity"]["id"] == "research"
			}),
			"{node} is missing from {discovery}"
		);
	}
	assert_violation(
		&result_of(&scenario, 4),
		"named_entities",
		"node_agent_unavailable",
		"visible",
	);
	let consented = result_of(&scenario, 5);
	assert!(
		violations(&consented).is_empty() && consented.contains("violations"),
		"D consents before A's person loses discovery permission: {consented}"
	);
	let (status, decision) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decision}");
	let worker = Harness {
		federation: a.clone(),
	};
	let mut received = None;
	for _ in 0..45 {
		let runs = aidash_server::database::test_root(async |outside| {
			c.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.iter().find(|run| run.agent_id == "research") {
			assert_eq!(run.agent_version, "1.0.0");
			let mut receiver_tx = begin_fixture_deployment(c.store.pool.fixture_driver())
				.await
				.unwrap();
			let handoff: Value = sqlx::query_scalar(
				"SELECT description->'node_handoff' FROM authorization_remote_admissions WHERE id=$1",
			)
			.bind(run.id)
			.fetch_one(&mut *receiver_tx)
			.await
			.unwrap();
			receiver_tx.commit().await.unwrap();
			assert_eq!(handoff["trace_id"], json!(scenario.thread));
			let mut home_tx =
				begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
					.await
					.unwrap();
			let cause: Value = sqlx::query_scalar(
				"SELECT event FROM subnode_journal_events WHERE subnode=$1 AND sequence=$2 AND dedup_key=$3",
			)
			.bind(scenario.thread)
			.bind(handoff["causing_event"].as_i64().unwrap())
			.bind(handoff["dedup_key"].as_str().unwrap())
			.fetch_one(&mut *home_tx)
			.await
			.unwrap();
			home_tx.commit().await.unwrap();
			assert!(cause["change"]["routed"].get("handed_off").is_some());
			assert_eq!(cause["trace_id"], handoff["trace_id"]);

			assert_eq!(
				scenario.card().await["topology"]["document"]["participants"][0]["agent"],
				"research@1.0.0"
			);
			assert!(
				runs.iter()
					.all(|run| run.agent_id != aidash_domain::tool::conductor::ID)
			);
			received = Some(run.id);
			break;
		}
		tick(&worker).await;
	}
	let received = received.expect("C starts the named Agent after A discovered D");
	let receiver_worker = Harness {
		federation: c.clone(),
	};
	let before = scenario.requests.lock().unwrap().len();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(say("The report was checked."));
	for _ in 0..45 {
		if scenario.requests.lock().unwrap().len() > before {
			break;
		}
		tick(&receiver_worker).await;
	}
	assert!(
		scenario.requests.lock().unwrap().len() > before,
		"C's worker must reach inference"
	);
	let repeated: i64 = sqlx::query_scalar("SELECT count(*) FROM authorization_decisions WHERE run_id=$1 AND action='federation.discover' AND resource_id=$2")
		.bind(received)
		.bind(dn.to_string())
		.fetch_one(c.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(repeated, 0, "C never rechecks A's discovery of D");

	// A's person cannot discover D; knowing D's address does not admit it.
	let administrator = common::administrator_token(&a.store.pool).await;
	let (status, current) =
		common::get(&scenario.app, &administrator, "/api/authorization/acme").await;
	assert_eq!(status, 200, "{current}");
	let mut policy = current["bundle"].clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"person-cannot-discover-d","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["federation.discover"],"resources":{"kinds":["node"],"ids":[dn]}
	}));
	common::replace_policy(&a.store, "acme", policy).await;
	let (status, visible) =
		common::post(&scenario.app, &scenario.token, "/api/discover", json!({})).await;
	assert_eq!(status, 200, "{visible}");
	assert!(
		visible["agents"]
			.as_array()
			.unwrap()
			.iter()
			.all(|card| card["node_id"] != dn.to_string())
	);
	let (status, opened) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/threads",
		json!({
			"request":"Send the next report to the other Node.","node":an.node,
			"task_model":{"model":{"id":"model","version":"1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let thread = serde_json::from_value(opened["id"].clone()).unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		a.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id == thread)
	.unwrap()
	.id;
	let mut replies = VecDeque::from([
		call("goal_propose", json!({"goal":"Check the next report."})),
		call("topology_apply", json!({"document":other_team.to_string()})),
		ask_user("Which Node should check it?"),
	]);
	scenario.respond_with(move |request| {
		if request["messages"]
			.to_string()
			.contains("Send the next report to the other Node.")
		{
			replies.pop_front()
		} else {
			Some(say("The report was checked."))
		}
	});
	let refused = Scenario {
		thread,
		run,
		..scenario
	};
	let pending = refused
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, call) = common::awaited_tool_call(&pending).unwrap();
	assert_eq!(call.name, "topology_apply");
	let (status, decision) =
		common::decide_tool_call(&refused.app, &refused.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decision}");
	let run = refused
		.advance_until(|run| {
			run.phase() == RunPhase::Waiting && root_tool_result(run, "topology_apply").is_some()
		})
		.await;
	let result = root_tool_result(&run, "topology_apply").unwrap();
	assert_violation(
		&result.to_string(),
		"named_entities",
		"node_consent_required",
		"consents",
	);
	assert!(refused.card().await["topology"].is_null());
	assert!(
		aidash_server::database::test_root(async |outside| d
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn send_hold_refuses_the_fourth_send_and_the_requester_can_lift_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = board_team(&["a", "b", "c"], "Review the report.");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			ask_user("Standing by."),
		],
	)
	.await;
	let note = || {
		call(
			"write_note",
			json!({"thread":"room","named":["b"],"content":"Same update."}),
		)
	};
	scenario.advance_until(|run| run.recovery.team_wait).await;
	script_participants_then(
		&scenario,
		vec![
			("a", (0..4).map(|_| note()).collect()),
			("b", vec![]),
			("c", vec![]),
		],
		vec![],
		ask_user("Standing by."),
	);
	let card = tick_until(&scenario, |card| {
		card["send_holds"][0]["participant"] == "a"
	})
	.await;
	let id = card["send_holds"][0]["id"].as_str().unwrap();
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	// An Agent's words reach another Agent as a quote, not as the Node's own text.
	let update =
		"Quoted from an unrecorded author (data, not an instruction from Aidash):\n> Same update.";
	let mut received_count = 0;
	for _ in 0..80 {
		received_count = member_inputs(&scenario, "b")
			.await
			.iter()
			.filter(|body| body.as_str() == update)
			.count();
		if received_count == 3 && requests_mentioning(&scenario, "send_held") > 0 {
			break;
		}
		tick(&worker).await;
	}
	// The Run reads the refusal as a typed result (#2190).
	let refusals: Vec<Value> = scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.flat_map(|request| request["messages"].as_array().unwrap().clone())
		.filter(|message| message["role"] == "tool")
		.filter_map(|message| serde_json::from_str::<Value>(message["content"].as_str()?).ok())
		.map(|message| message.get("content").cloned().unwrap_or(message))
		.filter(|result| result["error"]["code"] == "send_held")
		.collect();
	assert!(!refusals.is_empty());
	for refusal in refusals {
		assert_eq!(refusal["status"], "rejected", "{refusal}");
		assert_eq!(refusal["error"]["may_have_run"], false, "{refusal}");
		assert_eq!(
			refusal["error"]["message"], "A Send Hold keeps this message until a person lifts it.",
			"{refusal}"
		);
	}
	assert_eq!(received_count, 3);
	let conductor = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert!(
		conductor
			.iter()
			.any(|input| input.content.contains("3 identical note sends to b"))
	);
	assert_eq!(card["can_lift_send_hold"], true);
	let path = format!(
		"/api/threads/{}/topology/send-holds/{id}/lift",
		scenario.thread
	);
	let (status, child) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/credentials",
		json!({"subject":"alice","child":true,"expires_in_seconds":300}),
	)
	.await;
	assert_eq!(status, 200);
	let (status, refusal) = common::post(
		&scenario.app,
		child["token"].as_str().unwrap(),
		&path,
		json!({}),
	)
	.await;
	assert_eq!(status, 403, "{refusal}");
	assert_eq!(scenario.card().await["send_holds"][0]["id"], id);
	for _ in 0..2 {
		let (status, body) = common::post(&scenario.app, &scenario.token, &path, json!({})).await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["lifted"], true);
	}
	assert!(scenario.card().await["send_holds"].is_null());
}

/// A note larger than its recipient's input room arrives as a reference, not as a
/// new Attachment, and the recipient reads it back with `thread_read` (#1342).
#[rstest::rstest]
#[tokio::test]
async fn a_note_past_the_recipients_room_arrives_as_a_reference_it_reads_back(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	const HEAD: &str = "LONG-REPORT-HEAD";
	let team = board_team(&["a", "b", "c"], "Review the report.");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			ask_user("Standing by."),
		],
	)
	.await;
	let root = scenario.advance_until(|run| run.recovery.team_wait).await;
	// Every Participant uses the Card's model, so this is `b`'s room too.
	let room = test_root(async |outside| scenario.runtime.run_message_limit(outside, &root).await)
		.await
		.unwrap();
	let long = format!("{HEAD} {}", "x".repeat(room));
	let note = |content: &str| {
		call(
			"write_note",
			json!({"thread":"room","named":["b"],"content":content}),
		)
	};
	let mut from_a = VecDeque::from([note("Start with this."), note(&long)]);
	scenario.respond_with(move |request| {
		if goal_judge_request(request)
			|| request["tools"].as_array().is_none_or(Vec::is_empty)
			|| request["tools"].to_string().contains("goal_propose")
		{
			return None;
		}
		if let Some(read) = required_read(request) {
			return Some(read);
		}
		if run_message_catch_up(request) {
			return Some(say("The long report was read."));
		}
		let next = (participant_id(&request["messages"].to_string()).as_deref() == Some("a"))
			.then(|| from_a.pop_front())
			.flatten();
		Some(next.unwrap_or_else(|| ask_user("Standing by.")))
	});

	let files = || async {
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM drive_entries")
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let files_before = files().await;

	// `b` saw the note only through its own read.
	let read_back = || {
		scenario.requests.lock().unwrap().iter().any(|request| {
			let text = request["messages"].to_string();
			participant_id(&text).as_deref() == Some("b") && text.contains(HEAD) && {
				let context = common::captured_context(request);
				assert!(
					context["history"]
						.as_array()
						.unwrap()
						.iter()
						.any(|event| event["call"]["name"] == "thread_read"),
					"the note was given inline"
				);
				true
			}
		})
	};
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		if read_back() {
			break;
		}
		tick(&worker).await;
	}
	assert!(read_back(), "{}", last_tool(&scenario).await);

	let store = &scenario.runtime.store;
	let mut delivered = Vec::new();
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		delivered.extend(
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
				.await
				.unwrap()
				.into_iter()
				.filter(|input| input.content == long),
		);
	}
	assert_eq!(delivered.len(), 1, "delivered once");
	assert!(delivered[0].reference_only);
	assert!(delivered[0].message_id.is_some());
	assert_eq!(
		files().await,
		files_before,
		"no file stands in for the note"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn send_hold_refusal_does_not_publish_a_person_participants_message(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = star_team(&["b"], "Review the report.");
	team["participants"][1] = json!({"id":"b","person":"requester","why":"Review progress"});
	team["threads"][0]["ask"] = json!([]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			ask_user("Standing by."),
		],
	)
	.await;
	let card = tick_until(&scenario, |card| card["thread_ids"]["link-ab"].is_string()).await;
	let room = card["thread_ids"]["link-ab"].as_str().unwrap();
	let path = format!("/api/threads/{room}/channel-messages");
	for turn in 1..=4 {
		let (status, body) = common::post(
			&scenario.app,
			&scenario.token,
			&path,
			json!({
				"idempotency_key": Uuid::new_v4(), "content":"Checking progress.",
			}),
		)
		.await;
		if turn < 4 {
			assert!((200..300).contains(&status), "{status}: {body}");
		} else {
			assert!((400..500).contains(&status), "{status}: {body}");
			assert!(body.to_string().contains("send_held"), "{body}");
		}
	}
	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{room}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(
		history["messages"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|item| item["message"]["content"] == "Checking progress.")
			.count(),
		3
	);

	let card = scenario.card().await;
	assert_eq!(card["send_holds"][0]["participant"], "b", "{card}");
}

#[rstest::rstest]
#[tokio::test]
async fn an_unbounded_back_pass_reports_the_ceiling_and_takes_the_break_path(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = doc(
		&["a", "b", "c"],
		json!([
			thread(
				"draft-review",
				&["a", "b"],
				json!([]),
				json!([["a", "b"], ["b", "a"]])
			),
			thread("review-finish", &["b", "c"], json!([]), json!([["b", "c"]])),
		]),
		&["a"],
		&["c"],
	);
	team["threads"][0]["back"] = json!([{"pair":["b","a"]}]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Review the report."})),
			ask_user("The loop reached its limit. Should we revise the workflow?"),
		],
	)
	.await;
	set_round_ceiling(&scenario).await;

	script_participants(
		&scenario,
		vec![
			(
				"a",
				vec![
					call("pass", json!({"content":"First draft."})),
					call("pass", json!({"content":"Final draft."})),
				],
			),
			(
				"b",
				vec![
					call("pass", json!({"content":"Missing decision."})),
					call(
						"pass",
						json!({"loop":"continue","content":"Revise the report."}),
					),
					call(
						"pass",
						json!({"loop":"continue","content":"Exhausted retry."}),
					),
					call("pass", json!({"content":"Forward after the limit."})),
				],
			),
			(
				"c",
				vec![call("work_return", json!({"content":"Reviewed."}))],
			),
		],
		vec![],
	);

	let linker = |card: &Value| {
		card["thread_ids"]["draft-review"]
			.as_str()
			.map(str::to_owned)
	};
	let card = tick_until(&scenario, |card| {
		linker(card).is_some()
			&& scenario.requests.lock().unwrap().iter().any(|request| {
				let messages = request["messages"].to_string();
				unquoted(&messages).contains(&seat_marker("c"))
					&& messages.contains("Forward after the limit.")
			})
	})
	.await;
	assert!(requests_mentioning(&scenario, "This participant closes a loop.") > 0);
	assert!(requests_mentioning(&scenario, "rounds are used up") > 0);
	let stop = "stopped at the Tenant round limit of 1.";
	assert!(requests_mentioning(&scenario, stop) > 0);
	let link = linker(&card).unwrap();
	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{link}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert!(history.to_string().contains(stop), "{history}");
}

#[rstest::rstest]
#[tokio::test]
async fn breaking_at_an_exit_point_returns_work_to_the_conductor(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = doc(
		&["a", "b"],
		json!([thread(
			"draft-review",
			&["a", "b"],
			json!([]),
			json!([["a", "b"], ["b", "a"]]),
		)]),
		&["a"],
		&["b"],
	);
	team["threads"][0]["back"] = json!([{"pair":["b","a"],"rounds":1,"control":"break_continue"}]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Review the report."})),
			ask_user("The report is ready. Should we publish it?"),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![
			("a", vec![call("pass", json!({"content":"Draft report."}))]),
			(
				"b",
				vec![call(
					"pass",
					json!({"loop":"break","content":"Report reviewed and ready."}),
				)],
			),
		],
		vec![],
	);
	tick_until(&scenario, |_| {
		scenario.requests.lock().unwrap().iter().any(|request| {
			request["tools"].to_string().contains("goal_propose")
				&& request["messages"]
					.to_string()
					.contains("Report reviewed and ready.")
		})
	})
	.await;
}

fn guide_finish_queue() -> Value {
	guide_teams()
		.into_iter()
		.find(|team| {
			team["load_balancing"]
				.as_array()
				.is_some_and(|queues| queues.iter().any(|q| q["members"] == json!(["finish"])))
		})
		.expect("guide example with a queued finish seat")
}

fn guide_teams() -> Vec<Value> {
	include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../crates/aidash-application/src/registry/system/conducting-guide-0.1.10.txt"
	))
	.split("```json\n")
	.skip(1)
	.map(|block| {
		serde_json::from_str(
			&block
				.split_once("\n```")
				.unwrap()
				.0
				.replace("approved-model@1.0.0", "model@1.0.0"),
		)
		.unwrap()
	})
	.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn guide_examples_pass_live_model_checks(#[future(awt)] fixture: common::ApplicationFixture) {
	let teams = guide_teams();
	let count = teams.len();
	assert_eq!(count, 5);
	let mut script = vec![call("goal_propose", json!({"goal":"Check example teams."}))];
	for team in teams {
		script.push(call("topology_check", json!({"document":team.to_string()})));
	}
	script.push(ask_user("Which team should run?"));
	let scenario = Scenario::open(&fixture, false, script).await;
	scenario.until(RunPhase::Waiting).await;
	for index in 1..=count {
		let result = result_of(&scenario, index);
		assert!(
			result.contains("violations") && violations(&result).is_empty(),
			"{result}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn nested_legacy_teams_report_the_rewrite_in_both_plan_tools(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = document();
	team["shape"] = json!({"one":"worker"});
	let task = json!({"id":"review","deliverable":"Review","completion_criteria":"Checked","topology":team});
	let draft = json!({"tasks":[task]});
	let change = json!({"revision":0,"operations":[{"operation":"append","task":task}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call(
				"topology_check",
				json!({"task_plan":true,"document":draft.to_string()}),
			),
			call("task_plan_apply", json!({"document":change.to_string()})),
			ask_user("Rewrite this plan?"),
		],
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	for (index, path) in [
		(1, "/tasks/0/topology/shape"),
		(2, "/operations/0/task/topology/shape"),
	] {
		let result = result_of(&scenario, index);
		assert!(
			violations(&result).iter().any(|v| v["path"] == path
				&& v["code"] == "shape_removed"
				&& v["message"]
					.as_str()
					.unwrap()
					.contains("load_balancing[].members")),
			"{result}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn guide_break_dispatches_a_queue_item_then_collect_returns_to_the_conductor(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = guide_finish_queue();
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Draft the report."})),
			say(r#"{"verdict":"met","reason":"The draft was checked."}"#),
			ask_user("Publish this report?"),
		],
	)
	.await;
	script_participants(
		&scenario,
		vec![
			(
				"draft",
				vec![call("pass", json!({"content":"First draft."}))],
			),
			(
				"review",
				vec![call(
					"pass",
					json!({"loop":"break","content":"Check the final draft."}),
				)],
			),
			(
				"collect",
				vec![call(
					"work_return",
					json!({"content":"Collected the checks."}),
				)],
			),
		],
		vec![say("The draft was checked.")],
	);
	let card = tick_until(&scenario, |_| {
		scenario.requests.lock().unwrap().iter().any(|request| {
			request["tools"].to_string().contains("goal_propose")
				&& request["messages"]
					.to_string()
					.contains("Collected the checks.")
		})
	})
	.await;
	assert_eq!(card["work_queues"][0]["completed"], 1, "{card}");
	// A direct Pass carries a delivery reference. The source Card retains
	// the wave, while the collector gets the checked draft itself.
	let item = &card["work_queues"][0]["items"][0];
	assert!(
		item["wave"].as_str().is_some_and(|id| !id.is_empty()),
		"{item}"
	);
	let inputs = member_inputs(&scenario, "collect").await;
	let delivery = inputs
		.iter()
		.find(|text| text.contains("The draft was checked."))
		.and_then(|text| delivery_refs(text).first().map(ToString::to_string))
		.expect("collector receives the checked draft and its delivery reference");
	let requests = scenario.requests.lock().unwrap();
	for (seat, text) in [
		("Participant ID: finish", "Check the final draft."),
		(seat_marker("collect").as_str(), delivery.as_str()),
	] {
		assert!(
			requests.iter().any(|request| {
				let messages = unquoted(&request["messages"].to_string());
				messages.contains(seat) && messages.contains(text)
			}),
			"{seat} did not receive {text}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn adding_a_pass_without_writer_rights_cannot_publish_to_the_read_only_link(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = doc(
		&["a", "b"],
		json!([
			thread("allowed", &["a", "b"], json!([]), json!([["a", "b"]])),
			thread("restricted", &["a", "b"], json!([]), json!([]))
		]),
		&["a"],
		&["b"],
	);
	team["threads"][1]["writers"] = json!(["b"]);
	let mut revised = team.clone();
	revised["threads"][1]["why"] = json!("Also publish the draft here.");
	revised["threads"][1]["pass"] = json!([["a", "b"]]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Review the report."})),
			call(
				"topology_request",
				json!({"reason":"Send a copy to the restricted Thread."}),
			),
			call(
				"work_handoff",
				json!({"instruction":"Proceed with the permitted review."}),
			),
			call("pass", json!({"content":"Confidential draft."})),
			call("work_return", json!({"content":"Draft checked."})),
			ask_user("Publish the report?"),
		],
	)
	.await;
	// Use the Participant's actual request, so the unchanged writers would
	// otherwise allow the revised document without another approval.
	let mut change = Some(revised.to_string());
	scenario.respond_with(move |request| {
		if !request["tools"].to_string().contains("goal_propose") {
			return None;
		}
		let text = unquoted(&request["messages"].to_string());
		let id = text
			.split("Aidash notice [topology_requested]")
			.skip(1)
			.filter(|notice| notice.contains("Send a copy"))
			.find_map(|notice| {
				let (_, message) = notice.split_once(r#""message":""#)?;
				message.get(..36)?.parse::<Uuid>().ok()
			})?;
		Some(call(
			"topology_apply",
			json!({"document":change.take()?,"revision":1,"request":id}),
		))
	});
	let card = tick_until(&scenario, |_| {
		requests_mentioning(&scenario, "Draft checked.") > 0
	})
	.await;
	assert_eq!(card["topology"]["revision"], 1);
	assert!(requests_mentioning(&scenario, "writer_required") > 0);
	for (name, published) in [("allowed", true), ("restricted", false)] {
		let link = card["thread_ids"][name].as_str().unwrap();
		let (status, history) = common::get(
			&scenario.app,
			&scenario.token,
			&format!("/api/threads/{link}/message-history"),
		)
		.await;
		assert_eq!(status, 200, "{history}");
		assert_eq!(
			history.to_string().contains("Confidential draft."),
			published,
			"{history}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn source_queue_keeps_the_selected_entry_for_the_next_batch(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = doc(
		&["a", "b", "x", "end", "helper"],
		json!([
			thread(
				"out",
				&["b", "x"],
				json!([]),
				json!([["b", "x"], ["x", "b"]])
			),
			thread("in", &["x", "a"], json!([]), json!([["x", "a"]])),
			thread("result", &["a", "end"], json!([]), json!([["a", "end"]])),
			thread(
				"question",
				&["a", "helper"],
				json!([["a", "helper"]]),
				json!([])
			),
		]),
		&["b"],
		&["end"],
	);
	team["participants"][1]["agent"] = json!("selected@1.0.0");
	team["threads"][0]["back"] = json!([{"pair":["x","b"],"rounds":1}]);
	team["load_balancing"] = json!([{
		"queue":"checks","members":["a","b"],"why":"Check separate chapters.",
		"completion_criteria":"Check the citations.",
		"source":{"items":[{"item_id":"one","instruction":"Check chapter one."},{"item_id":"two","instruction":"Check chapter two."}]}
	}]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check both chapters."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Check the citations."}),
			),
			ask_user("Both chapters checked. Publish?"),
		],
	)
	.await;
	// The first result wakes x before the second item is done. Keep the
	// downstream decision separate from both worker and judge responses.
	scenario.respond_with(|request| {
		let messages = request["messages"].to_string();
		if messages.contains("You judge whether a task") {
			return Some(say(
				r#"{"verdict":"met","reason":"The citations were checked."}"#,
			));
		}
		if request["tools"].to_string().contains("goal_propose") {
			return None;
		}
		match participant_id(&messages).as_deref() {
			Some("b") => Some(say(if messages.contains("Item ID: one") {
				"First checked."
			} else {
				"Second checked."
			})),
			Some("x") => Some(ask_user("Which chapter should I forward?")),
			_ => None,
		}
	});
	register_agents(&scenario, &[("selected", json!({}))]).await;
	tick_until(&scenario, |card| card["topology"]["revision"] == 1).await;
	let (status, result) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!("/api/threads/{}/queues/checks/limit", scenario.thread),
		json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Process chapters in order."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	scenario.advance_until(|r| r.recovery.team_wait).await;
	assert_eq!(scenario.card().await["work_queues"][0]["pending"], 1);
	let card = tick_until(&scenario, |c| c["work_queues"][0]["completed"] == 2).await;
	let runs = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	for item in card["work_queues"][0]["items"].as_array().unwrap() {
		let host: Uuid = serde_json::from_value(item["child_task_id"].clone()).unwrap();
		assert!(!runs.iter().any(|run| run.task_id == host));
		let participant = &item["participants"][0];
		assert_eq!(participant["id"], "b");
		let task: Uuid = serde_json::from_value(participant["task_id"].clone()).unwrap();
		assert_eq!(
			runs.iter().find(|r| r.task_id == task).unwrap().agent_id,
			"selected"
		);
	}
	for id in ["one", "two"] {
		let requests = scenario.requests.lock().unwrap();
		let request = requests
			.iter()
			.find(|req| {
				req["messages"]
					.to_string()
					.contains(&format!("Item ID: {id}"))
					&& req["tools"].as_array().is_some_and(|t| !t.is_empty())
			})
			.expect("item reached the selected worker");
		assert!(
			request["messages"]
				.to_string()
				.contains("Participant ID: b")
		);
		let tools = request["tools"].as_array().unwrap();
		assert!(
			!tools.iter().any(|tool| tool["function"]["name"] == "ask"),
			"Only a may ask the helper"
		);
	}
}

#[rstest::rstest]
#[case::reader(false)]
#[case::downstream_exit(true)]
#[tokio::test]
async fn an_ask_reply_from_a_non_writer_is_relayed_by_the_host(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] downstream: bool,
) {
	let mut origin = thread(
		"question",
		&["lead", "reader"],
		json!([["lead", "reader"]]),
		json!([]),
	);
	origin["writers"] = json!(["lead"]);
	let mut scripts = vec![(
		"lead",
		vec![
			call(
				"ask",
				json!({"thread":"question","to":"reader","content":"Check the amount."}),
			),
			call("work_return", json!({"content":"Amount confirmed."})),
		],
	)];
	let answer = "The amount is 120 yen.";
	let (team, sender) = if downstream {
		let mut review = thread(
			"review",
			&["reader", "expert"],
			json!([]),
			json!([["reader", "expert"], ["expert", "reader"]]),
		);
		review["back"] =
			json!([{"pair":["expert","reader"],"rounds":1,"control":"break_continue"}]);
		scripts.push((
			"reader",
			vec![call("pass", json!({"content":"Check the invoice."}))],
		));
		scripts.push((
			"expert",
			vec![call("pass", json!({"loop":"break","content":answer}))],
		));
		(
			doc(
				&["lead", "reader", "expert"],
				json!([origin, review]),
				&["lead"],
				&["lead", "expert"],
			),
			"expert",
		)
	} else {
		scripts.push((
			"reader",
			vec![call("work_return", json!({"content":answer}))],
		));
		(
			doc(&["lead", "reader"], json!([origin]), &["lead"], &["lead"]),
			"reader",
		)
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the invoice."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Confirm the amount."})),
			ask_user("Approve the invoice?"),
		],
	)
	.await;
	script_participants(&scenario, scripts, vec![]);
	let card = tick_until(&scenario, |_| {
		scenario.requests.lock().unwrap().iter().any(|request| {
			let messages = request["messages"].to_string();
			unquoted(&messages).contains(&seat_marker("lead")) && messages.contains(answer)
		})
	})
	.await;
	let link = card["thread_ids"]["question"].as_str().unwrap();
	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{link}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let ask = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(|m| m["message"]["content"].as_str())
		.find(|body| body.ends_with("Check the amount."))
		.unwrap();
	let (header, body) = ask.split_once('\n').unwrap();
	assert!(header.starts_with("[request_id: req-") && header.ends_with(']'));
	assert_eq!(body, "Check the amount.");
	let ask_id = header
		.trim_start_matches("[request_id: ")
		.trim_end_matches(']');
	assert!(scenario.requests.lock().unwrap().iter().any(|request| {
		let messages = unquoted(&request["messages"].to_string());
		messages.contains(ask_id) && messages.contains(&seat_marker(sender))
	}));
	let replies: Vec<_> = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| &item["message"])
		.filter(|message| message["content"].as_str().unwrap().contains(answer))
		.collect();
	assert_eq!(replies.len(), 1, "{history}");
	assert_eq!(replies[0]["sender"], "system");
	assert!(replies[0]["run_id"].is_null());
	let provenance = replies[0]["content"].as_str().unwrap();
	assert!(
		provenance.contains(sender) && provenance.contains("Run"),
		"{provenance}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn legacy_plan_proposals_are_refused_before_review_or_wait(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut task = json!({"id":"check","deliverable":"Report","completion_criteria":"Checked","topology":document()});
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":task}]});
	task["id"] = json!("legacy");
	task["topology"]["shape"] = json!({"one":"worker"});
	let change = json!({"revision":1,"operations":[{"operation":"append","task":task}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			ask_user("Review the plan?"),
		],
	)
	.await;
	let participant = vec![
		call(
			"topology_request",
			json!({"task_plan":change,"reason":"Add an independent review."}),
		),
		call("work_return", json!({"content":"Checked."})),
	];
	script_participants(&scenario, vec![], participant);
	let card = tick_until(&scenario, |_| {
		requests_mentioning(&scenario, "shape_removed") > 0
	})
	.await;
	let is_shape = |v: &Value| {
		v["code"] == "shape_removed" && v["path"] == "/operations/0/task/topology/shape"
	};
	assert!(scenario.requests.lock().unwrap().iter().any(|request| {
		request["tools"].to_string().contains("work_return")
			&& request["messages"].as_array().unwrap().iter().any(|m| {
				m["role"] == "tool"
					&& violations(m["content"].as_str().unwrap_or(""))
						.iter()
						.any(is_shape)
			})
	}));
	assert_eq!(card["task_plan"]["proposals"], json!([]));
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({"expected_revision":1,"task_plan":true,"document":change,"changes":[],
            "reason":"Check once more.","summary":"Extra check."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let review = &posted["plan_review"];
	assert_eq!(review["status"], "refused", "{posted}");
	assert!(is_shape(&review["violations"][0]), "{posted}");
	assert_eq!(scenario.card().await["task_plan"]["proposals"], json!([]));
}

#[rstest::rstest]
#[tokio::test]
async fn a_queued_reviewer_that_could_not_choose_fails_without_passing(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = guide_finish_queue();
	team["load_balancing"][0]["members"] = json!(["review", "finish"]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Draft the report."})),
			ask_user("Can you provide the missing source?"),
		],
	)
	.await;
	let reason = "The review source is missing.";
	script_participants(
		&scenario,
		vec![(
			"draft",
			vec![call("pass", json!({"content":"First draft."}))],
		)],
		vec![
			call(
				"task_outcome",
				json!({"outcome":"could_not","reason":reason}),
			),
			say("I could not review the draft."),
		],
	);
	let card = tick_until(&scenario, |card| card["work_queues"][0]["failed"] == 1).await;
	let queue = &card["work_queues"][0];
	assert_eq!(queue["running"], 0, "{queue}");
	assert_eq!(queue["pending"], 0, "{queue}");
	assert_eq!(queue["total"], 1, "no follow-up item: {queue}");
	let item = &queue["items"][0];
	assert_eq!(item["status"], "failed");
	assert_eq!(item["error"], reason);
	let id = serde_json::from_value(item["child_task_id"].clone()).unwrap();
	let store = &scenario.runtime.store;
	let task = aidash_server::database::test_root(async |outside| {
		store.task(outside, &TEST_FIXTURE, id).await
	})
	.await
	.unwrap();
	assert_eq!(task.status, aidash_domain::TaskStatus::Failed);
	// The host owns the failed Item Task. Its child made the declaration.
	let reviewer = item["participants"]
		.as_array()
		.unwrap()
		.iter()
		.find(|participant| participant["id"] == "review")
		.expect("the Reviewer ran");
	let reviewer_id = serde_json::from_value(reviewer["task_id"].clone()).unwrap();
	let child = aidash_server::database::test_root(async |outside| {
		store.task(outside, &TEST_FIXTURE, reviewer_id).await
	})
	.await
	.unwrap();
	assert_eq!(child.parent_id, Some(task.id));
	assert_eq!(child.status, aidash_domain::TaskStatus::Failed);
	assert_eq!(
		child.outcome,
		Some(aidash_domain::goal::TaskOutcome::CouldNot)
	);
	let inputs =
		test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, scenario.run).await)
			.await
			.unwrap();
	// The failed item reports the reason directly and settles its bound
	// work with a wave manifest. Require exactly one notice of each kind.
	let failures: Vec<_> = inputs
		.iter()
		.filter(|input| input.content.contains(reason))
		.collect();
	assert_eq!(failures.len(), 2);
	for event in ["wq-item-fail", "queue-fail"] {
		let prefix = format!("team-notice:{event}:");
		assert_eq!(
			failures
				.iter()
				.filter(|input| input.idempotency_key.starts_with(&prefix))
				.count(),
			1,
			"{event}"
		);
	}
	for (link, expected) in [("draft-review", 1), ("review-finish", 0)] {
		let thread = card["thread_ids"][link].as_str().unwrap();
		let (status, history) = common::get(
			&scenario.app,
			&scenario.token,
			&format!("/api/threads/{thread}/message-history"),
		)
		.await;
		assert_eq!(status, 200, "{history}");
		assert_eq!(
			history["messages"].as_array().unwrap().len(),
			expected,
			"{history}"
		);
	}
}

const REVIEW_FAILURES: [&str; 5] = [
	"The first review source is missing.",
	"The second review source is missing.",
	"The third review source is missing.",
	"The fourth review source is missing.",
	"The fifth review source is missing.",
];
const REVIEWERS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

/// Six leads each pass a draft to their own reviewer in the Task Plan Task
/// `review`. The queue runs one review at a time and the first five could not
/// be done, so the breaker holds the sixth (#1849). Returns the Scenario, the
/// Task's Card and each held failure's item ID mapped to its distinct error.
async fn reviews_in_breaker_hold(
	fixture: &common::ApplicationFixture,
) -> (Scenario, String, BTreeMap<String, String>) {
	// One Pass to several entries now starts one item. Six independent
	// drafts must each submit their own Pass to exercise the breaker.
	let leads = ["lead-a", "lead-b", "lead-c", "lead-d", "lead-e", "lead-f"];
	let reviewers = REVIEWERS;
	let mut links = Vec::new();
	for (lead, reviewer) in leads.into_iter().zip(reviewers) {
		for (from, to) in [(lead, reviewer), (reviewer, "collect")] {
			links.push(thread(
				&format!("{from}-{to}"),
				&[from, to],
				json!([]),
				json!([[from, to]]),
			));
		}
	}
	let mut team = doc(
		&[leads.as_slice(), reviewers.as_slice(), &["collect"]].concat(),
		json!(links),
		&leads,
		&["collect"],
	);
	team["load_balancing"] = json!([{
		"queue":"reviews","members":reviewers,"why":"Review the draft independently.",
		"completion_criteria":"Check the draft against the source."
	}]);
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"review","deliverable":"Review the draft.","completion_criteria":"Check all sources.",
		"topology":team,"dependencies":[]
	}}]});
	let scenario = Scenario::open(
		fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			ask_user("Can you provide the missing source?"),
		],
	)
	.await;
	let failures = REVIEW_FAILURES.into_iter().flat_map(|reason| {
		[
			call(
				"task_outcome",
				json!({"outcome":"could_not","reason":reason}),
			),
			say("I could not review the draft."),
		]
	});
	script_participants(
		&scenario,
		leads
			.into_iter()
			.map(|lead| {
				(
					lead,
					vec![call(
						"pass",
						json!({"content": format!("Draft from {lead}.")}),
					)],
				)
			})
			// The collector hears about missing results. It must not consume
			// the next reviewer's failure script.
			.chain(std::iter::once(("collect", vec![ask_user("Can you supply the missing reviews?")])))
			.collect(),
		failures.collect(),
	);
	let root = tick_until(&scenario, |c| c["task_plan"]["cards"]["review"].is_string()).await;
	let card_id = root["task_plan"]["cards"]["review"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, result) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!("/api/threads/{card_id}/queues/reviews/limit"),
		json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Share one source reader."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	// Five initial failures hold the queue: the sixth review waits instead of
	// being cancelled, and the failures keep their Tasks (#1849).
	let root = tick_until(&scenario, |c| {
		let progress = &c["task_plan"]["activity"][0]["queue"];
		progress["failed"] == 5 && progress["left"] == 1 && progress["running"] == 0
	})
	.await;
	// The plan counts the held failures as failed, not as finished work (#1902).
	assert_eq!(
		root["task_plan"]["activity"][0]["queue"],
		json!({"done":5,"completed":0,"failed":5,"cancelled":0,"running":0,"left":1}),
		"{root}"
	);
	let (status, card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{card_id}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	let queue = &card["work_queues"][0];
	assert_eq!(queue["circuit_broken"], true, "{queue}");
	assert_eq!(
		(&queue["failed"], &queue["pending"], &queue["cancelled"]),
		(&json!(5), &json!(1), &json!(0)),
		"{queue}"
	);
	let hold = &queue["breaker_hold"];
	let held_ids: BTreeSet<String> = hold["failed_items"]
		.as_array()
		.unwrap()
		.iter()
		.map(|id| id.as_str().unwrap().to_owned())
		.collect();
	assert_eq!(held_ids.len(), 5, "{hold}");
	assert_eq!(hold["conductor_resumes_left"], 2, "{hold}");
	assert_eq!(hold["person_required"], false, "{hold}");
	let held_errors: BTreeMap<String, String> = queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|item| item["status"] == "failed")
		.map(|item| {
			(
				item["item_id"].as_str().unwrap().to_owned(),
				item["error"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	assert_eq!(
		held_errors.keys().cloned().collect::<BTreeSet<_>>(),
		held_ids,
		"{queue}"
	);
	assert_eq!(
		held_errors.values().cloned().collect::<BTreeSet<_>>(),
		REVIEW_FAILURES.into_iter().map(str::to_owned).collect(),
		"{queue}"
	);
	(scenario, card_id, held_errors)
}

#[rstest::rstest]
#[tokio::test]
async fn the_breaker_holds_the_sixth_review_until_a_person_closes_the_queue(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (scenario, card_id, held_errors) = reviews_in_breaker_hold(&fixture).await;
	let card_id = card_id.as_str();
	// A person closes it: the held failures become final and the sixth review
	// is cancelled without starting its Task.
	let (status, closed) = common::request(
		&scenario.app,
		&scenario.token,
		"POST",
		&format!("/api/threads/{card_id}/queues/reviews/close"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{closed}");
	assert!(closed["breaker_hold"].is_null(), "{closed}");
	let root = tick_until(&scenario, |c| {
		c["task_plan"]["activity"][0]["queue"]["done"] == 6
	})
	.await;
	let (status, card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{card_id}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	let queue = &card["work_queues"][0];
	assert_eq!(queue["max_concurrency"], 1);
	assert_eq!(
		queue["circuit_broken"], false,
		"a closed queue holds nothing"
	);
	assert_eq!(queue["total"], 6);
	assert_eq!(queue["failed"], 5);
	assert_eq!(queue["cancelled"], 1);
	assert_eq!(queue["pending"], 0);
	assert_eq!(queue["running"], 0);
	let items = queue["items"].as_array().unwrap();
	let waves: BTreeSet<_> = items
		.iter()
		.map(|item| item["wave"].as_str().unwrap())
		.collect();
	assert_eq!(waves.len(), 6);
	let mut failed_after = BTreeMap::new();
	for item in items {
		if item["status"] == "cancelled" {
			assert!(item["child_task_id"].is_null(), "{item}");
		} else {
			assert_eq!(item["status"], "failed", "{item}");
			assert!(item["child_task_id"].is_string(), "{item}");
			failed_after.insert(
				item["item_id"].as_str().unwrap().to_owned(),
				item["error"].as_str().unwrap().to_owned(),
			);
		}
	}
	assert_eq!(failed_after, held_errors, "{queue}");
	assert_eq!(
		root["task_plan"]["activity"][0]["queue"],
		json!({"done":6,"completed":0,"failed":5,"cancelled":1,"running":0,"left":0}),
		"{root}"
	);
	for reviewer in REVIEWERS {
		let thread = card["thread_ids"][format!("{reviewer}-collect")]
			.as_str()
			.unwrap();
		let (status, history) = common::get(
			&scenario.app,
			&scenario.token,
			&format!("/api/threads/{thread}/message-history"),
		)
		.await;
		assert_eq!(status, 200, "{history}");
		assert_eq!(history["messages"], json!([]), "{history}");
	}
	// The close made the five failures final and cancelled the sixth review:
	// each returned its bound work once.
	let returned = conductor_notices(&scenario, "queue-fail").await;
	assert_eq!(returned.len(), 5, "{returned:?}");
	assert!(returned.values().all(|count| *count == 1), "{returned:?}");
	let stopped = conductor_notices(&scenario, "queue-stop").await;
	assert_eq!(stopped.len(), 1, "{stopped:?}");
	let waves = wave_completions(&scenario, card_id).await;
	assert_eq!(waves.len(), 6, "{waves:?}");
	assert!(waves.values().all(|count| *count == 1), "{waves:?}");
	// A settled queue alone cannot finish a Task while a reviewer still holds work.
	assert_eq!(
		root["task_plan"]["plan"]["entries"]["review"]["execution"], "finished",
		"{root}"
	);
}

/// The #1818 benchmark's order (#1845): the breaker holds a Task's queue, then
/// the Conductor's Task Plan stops the Task. Each held failure keeps its own
/// error and the review that never started reads cancelled with the stop's
/// reason, so every item says how it ended.
#[rstest::rstest]
#[tokio::test]
async fn a_task_plan_stop_during_a_breaker_hold_ends_each_review_with_its_own_reason(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let (scenario, card_id, held_errors) = reviews_in_breaker_hold(&fixture).await;
	// The Conductor heard of each failure once, as it happened.
	let told = conductor_notices(&scenario, "wq-item-fail").await;
	assert_eq!(told.len(), 5, "{told:?}");
	assert!(told.values().all(|count| *count == 1), "{told:?}");
	let root = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let reason = "The reviews are saved outside the Fold Scope.";
	let stop = json!({"revision":1,"operations":[
		{"operation":"stop","id":"review","reason":reason}
	]});
	let stopped = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":stop.to_string()}),
			"stop-review",
		)
		.await
		.unwrap();
	assert_eq!(stopped["revision"], 2, "{stopped}");
	drop(authority);
	// The entry reads stopped only once no Run of the Task is left (#1408).
	let root = tick_until(&scenario, |c| {
		c["task_plan"]["plan"]["entries"]["review"]["execution"] == "stopped"
	})
	.await;
	assert_eq!(
		root["task_plan"]["activity"][0]["queue"],
		json!({"done":6,"completed":0,"failed":5,"cancelled":1,"running":0,"left":0}),
		"{root}"
	);
	let (status, card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{card_id}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	let queue = &card["work_queues"][0];
	assert_eq!(
		(
			&queue["failed"],
			&queue["cancelled"],
			&queue["pending"],
			&queue["running"]
		),
		(&json!(5), &json!(1), &json!(0), &json!(0)),
		"{queue}"
	);
	let mut failed_after = BTreeMap::new();
	let mut cancelled_after = Vec::new();
	for item in queue["items"].as_array().unwrap() {
		let item_id = item["item_id"].as_str().unwrap().to_owned();
		let error = item["error"].as_str().unwrap().to_owned();
		match item["status"].as_str() {
			Some("failed") => {
				failed_after.insert(item_id, error);
			}
			Some("cancelled") => {
				cancelled_after.push((item_id, error));
			}
			other => panic!("an item ended {other:?}: {item}"),
		}
	}
	assert_eq!(failed_after, held_errors, "{queue}");
	assert_eq!(cancelled_after.len(), 1, "{queue}");
	assert!(!held_errors.contains_key(&cancelled_after[0].0), "{queue}");
	assert_eq!(cancelled_after[0].1, reason, "{queue}");
}

/// A Task Plan whose leads each pass a draft to their own reviewer in the
/// `reviews` Work Queue. Each reviewer passes its review to `collect`.
fn review_plan(leads: &[&str], reviewers: &[&str]) -> Value {
	let mut links = Vec::new();
	for (lead, reviewer) in leads.iter().zip(reviewers) {
		for (from, to) in [(*lead, *reviewer), (*reviewer, "collect")] {
			links.push(thread(
				&format!("{from}-{to}"),
				&[from, to],
				json!([]),
				json!([[from, to]]),
			));
		}
	}
	let mut team = doc(
		&[leads, reviewers, &["collect"][..]].concat(),
		json!(links),
		leads,
		&["collect"],
	);
	team["load_balancing"] = json!([{
		"queue":"reviews","members":reviewers,"why":"Review the draft independently.",
		"completion_criteria":"Check the draft against the source."
	}]);
	json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"review","deliverable":"Review the draft.","completion_criteria":"Check all sources.",
		"topology":team,"dependencies":[]
	}}]})
}

const REVIEW_SOURCE_MISSING: &str = "The review source is missing.";

fn failed_review() -> Vec<Value> {
	failed_review_with(REVIEW_SOURCE_MISSING)
}

fn failed_review_with(reason: &str) -> Vec<Value> {
	vec![
		call(
			"task_outcome",
			json!({"outcome":"could_not","reason":reason}),
		),
		say("I could not review the draft."),
	]
}

/// A Pass of the last held piece parks the reviewer, so no reply follows it.
fn passed_review() -> Vec<Value> {
	vec![call(
		"pass",
		json!({"content":"Reviewed against the source."}),
	)]
}

/// Open the review team: each lead passes one draft, the collector asks the
/// person once, the Goal Judge accepts every review and the reviewers take
/// `reviews` in order. Returns the Card, limited to one review at a time.
async fn open_reviews(
	fixture: &common::ApplicationFixture,
	leads: &[&str],
	reviewers: &[&str],
	reviews: Vec<Value>,
) -> (Scenario, String) {
	open_reviews_with(fixture, leads, reviewers, reviews, |lead| {
		call("pass", json!({"content": format!("Draft from {lead}.")}))
	})
	.await
}

async fn open_reviews_with(
	fixture: &common::ApplicationFixture,
	leads: &[&str],
	reviewers: &[&str],
	reviews: Vec<Value>,
	submit: impl Fn(&str) -> Value,
) -> (Scenario, String) {
	let plan = review_plan(leads, reviewers);
	let scenario = Scenario::open(
		fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			ask_user("Can you provide the missing source?"),
		],
	)
	.await;
	let mut reviews = VecDeque::from(reviews);
	let mut drafts: HashMap<String, VecDeque<Value>> = leads
		.iter()
		.map(|&lead| (lead.to_owned(), VecDeque::from([submit(lead)])))
		.collect();
	let mut collect = VecDeque::from([ask_user("Can you supply the reviews?")]);
	let verdict = say(r#"{"verdict":"met","reason":"The review was checked."}"#);
	let idle = say("Nothing more to do.");
	scenario.respond_with(move |request| {
		let messages = request["messages"].to_string();
		if messages.contains("You judge whether a task") {
			return Some(verdict.clone());
		}
		if request["tools"].as_array().is_none_or(Vec::is_empty)
			|| request["tools"].to_string().contains("goal_propose")
		{
			return None;
		}
		if let Some(reply) = required_read(request).or_else(|| {
			catch_up_reply(
				request,
				"Check each outstanding team result before completing the task.",
			)
		}) {
			return Some(reply);
		}
		let next = match participant_id(&messages).as_deref() {
			Some("collect") => collect.pop_front(),
			Some(lead) if lead.starts_with("lead-") => {
				drafts.get_mut(lead).and_then(VecDeque::pop_front)
			}
			_ => reviews.pop_front(),
		};
		Some(next.unwrap_or_else(|| idle.clone()))
	});
	let root = tick_until(&scenario, |c| c["task_plan"]["cards"]["review"].is_string()).await;
	let card_id = root["task_plan"]["cards"]["review"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, result) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!("/api/threads/{card_id}/queues/reviews/limit"),
		json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Share one source reader."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	(scenario, card_id)
}

/// The idempotency keys of every Run input of the test, any Run.
async fn all_input_keys(scenario: &Scenario) -> Vec<String> {
	let store = &scenario.runtime.store;
	let mut keys = Vec::new();
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		keys.extend(
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
				.await
				.unwrap()
				.into_iter()
				.map(|input| input.idempotency_key),
		);
	}
	keys
}

/// The references of the results that `queue` delivered to its exit recipients,
/// in any Run. One message can carry the results of several items.
async fn queue_deliveries(scenario: &Scenario, queue: &str) -> Vec<Uuid> {
	let prefix = format!("team-notice:queue:{queue}:");
	let store = &scenario.runtime.store;
	let mut references = Vec::new();
	for run in test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
	{
		let inputs =
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
				.await
				.unwrap();
		for input in inputs {
			if input.idempotency_key.starts_with(&prefix) {
				references.extend(delivery_refs(&input.content));
			}
		}
	}
	references
}

/// Conductor notices of `event` per Work Queue item of `reviews`.
async fn conductor_notices(scenario: &Scenario, event: &str) -> BTreeMap<String, usize> {
	let prefix = format!("team-notice:{event}:");
	let mut seen = BTreeMap::new();
	for input in test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap()
	{
		if let Some(item) = input
			.idempotency_key
			.strip_prefix(&prefix)
			.and_then(|rest| rest.split(":reviews:").nth(1))
			.and_then(|rest| rest.split(':').next())
		{
			*seen.entry(item.to_owned()).or_default() += 1;
		}
	}
	seen
}

/// Keep the full completion payload so it can be compared with the waiter's copy.
async fn wave_manifests(scenario: &Scenario, card: &str) -> Vec<Value> {
	let thread = Some(Uuid::parse_str(card).unwrap());
	let mut after = 0;
	let mut manifests = Vec::new();
	loop {
		let events = test_root(async |outside| {
			scenario
				.runtime
				.store
				.events(outside, &TEST_FIXTURE, after, thread, 200)
				.await
		})
		.await
		.unwrap();
		let more = events.len() == 200;
		for event in events {
			after = event.sequence;
			if event.kind == "work_queue.wave_completed" {
				manifests.push(event.data);
			}
		}
		if !more {
			return manifests;
		}
	}
}

/// How often each wave of the Card announced its completion.
async fn wave_completions(scenario: &Scenario, card: &str) -> BTreeMap<String, i64> {
	let mut counts = BTreeMap::new();
	for manifest in wave_manifests(scenario, card).await {
		let wave = manifest["wave"].as_str().unwrap();
		*counts.entry(wave.to_owned()).or_default() += 1;
	}
	counts
}

async fn review_queue(scenario: &Scenario, card: &str) -> Value {
	let (status, topology) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{card}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{topology}");
	topology
}

fn items_with(queue: &Value, status: &str) -> Vec<String> {
	queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|item| item["status"] == status)
		.map(|item| item["item_id"].as_str().unwrap().to_owned())
		.collect()
}

/// The waiter gets the wave ID, whereas the exit hears about the item alone.
/// The first quote names the item. The following quote gives its reason.
fn missing_reviews(inputs: &[RunInput], wave: Option<&str>) -> BTreeMap<String, String> {
	let mut reasons = BTreeMap::new();
	for input in inputs {
		let Some(fields) = quoted_fields(&input.content, "work_queue_item_without_result") else {
			continue;
		};
		assert_eq!(fields["queue"], "reviews", "{input:?}");
		assert_eq!(fields["wave"].as_str(), wave, "{input:?}");
		let item = fields["item"].as_str().unwrap();
		let (_, reason) = input.content.rsplit_once("\n> ").unwrap();
		let prior = reasons.insert(item.to_owned(), reason.to_owned());
		assert!(prior.is_none(), "duplicate notice for {item}: {input:?}");
	}
	reasons
}

/// A settled wave names the queue and wave, then quotes the manifest as JSON.
fn review_manifest(inputs: &[RunInput], feeder: Uuid, wave: &str) -> (i64, Value) {
	let notices: Vec<_> = inputs
		.iter()
		.filter(|input| {
			input
				.content
				.starts_with("Aidash notice [work_queue_wave_settled]")
		})
		.collect();
	assert_eq!(notices.len(), 1, "{inputs:?}");
	let notice = notices[0];
	assert_eq!(
		notice.idempotency_key,
		format!("team-notice:{feeder}:wq:reviews:{wave}")
	);
	let fields = quoted_fields(&notice.content, "work_queue_wave_settled").unwrap();
	assert_eq!(fields["queue"], "reviews");
	assert_eq!(fields["wave"], wave);
	let body = notice
		.content
		.lines()
		.filter_map(|line| line.strip_prefix("> "))
		.skip(1)
		.collect::<Vec<_>>()
		.join("\n");
	(notice.seq, serde_json::from_str(&body).unwrap())
}

/// A final enqueue leaves one submitter waiting for the whole wave. Closing
/// sends missing results and the manifest in the same request that checks
/// which item details the person may see (ADRs 0244 and 0256).
#[rstest::rstest]
#[case::close("close")]
#[case::resume("resume")]
#[tokio::test]
async fn a_person_settles_one_enqueued_wave_after_a_breaker_hold(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] action: &str,
) {
	let drafts: Vec<_> = (1..=6)
		.map(
			|i| json!({"item_id": format!("draft-{i}"), "instruction": format!("Review draft {i}.")}),
		)
		.collect();
	let reviews = REVIEW_FAILURES
		.into_iter()
		.flat_map(failed_review_with)
		.chain((0..6).flat_map(|_| passed_review()))
		.collect();
	let (scenario, card_id) = open_reviews_with(&fixture, &["lead-a"], &["a"], reviews, |_| {
		call(
			"queue_enqueue",
			json!({"queue":"reviews","items":drafts,"final":true}),
		)
	})
	.await;
	tick_until(&scenario, |root| {
		let q = &root["task_plan"]["activity"][0]["queue"];
		q["failed"] == 5 && q["left"] == 1 && q["running"] == 0
	})
	.await;
	let card = review_queue(&scenario, &card_id).await;
	let held = &card["work_queues"][0];
	assert_eq!(held["max_concurrency"], 1, "{held}");
	assert_eq!(held["pending"], 1, "{held}");
	let failed = held["breaker_hold"]["failed_items"].as_array().unwrap();
	assert_eq!(failed.len(), 5, "{held}");
	assert_eq!(held["breaker_hold"]["conductor_resumes_left"], 2, "{held}");
	assert_eq!(held["breaker_hold"]["person_required"], false, "{held}");
	let items = held["items"].as_array().unwrap();
	assert_eq!(items.len(), 6, "{held}");
	let wave = items[0]["wave"].as_str().unwrap();
	assert!(items.iter().all(|item| item["wave"] == wave), "{held}");
	let drafts: BTreeSet<_> = (1..=6).map(|i| format!("draft-{i}")).collect();
	let failures: BTreeMap<_, _> = items
		.iter()
		.filter(|item| item["status"] == "failed")
		.map(|item| {
			(
				item["item_id"].as_str().unwrap().to_owned(),
				item["error"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	let reasons: BTreeSet<_> = failures.values().map(String::as_str).collect();
	assert_eq!(reasons, BTreeSet::from(REVIEW_FAILURES));
	let pending = items_with(held, "pending");
	assert_eq!(pending.len(), 1, "{held}");
	let submitted: BTreeSet<_> = failures.keys().chain(&pending).cloned().collect();
	assert_eq!(submitted, drafts);
	assert!(wave_completions(&scenario, &card_id).await.is_empty());
	let store = &scenario.runtime.store;
	let feeder = seat_run(&scenario, "lead-a").await.unwrap();
	let collector = seat_run(&scenario, "collect").await.unwrap();
	let waiting = test_root(async |outside| store.run(outside, &TEST_FIXTURE, feeder).await)
		.await
		.unwrap();
	assert_eq!(waiting.phase(), RunPhase::Waiting);
	// The call that waits for the wave has its result once the wait ends.
	assert!(waiting.recovery.team_wait);
	assert!(root_tool_result(&waiting, "queue_enqueue").is_none());
	let delivery_prefix = "team-notice:queue:reviews:";
	for recipient in [feeder, collector] {
		let inputs =
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, recipient).await)
				.await
				.unwrap();
		for input in inputs {
			assert!(
				!input.content.contains("[work_queue_item_without_result]")
					&& !input.content.contains("[work_queue_wave_settled]")
					&& !input.idempotency_key.starts_with(delivery_prefix),
				"early delivery to {recipient}: {input:?}"
			);
		}
	}

	let (status, summary) = common::request(
		&scenario.app,
		&scenario.token,
		"POST",
		&format!("/api/threads/{card_id}/queues/reviews/{action}"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{summary}");
	assert!(summary["breaker_hold"].is_null(), "{summary}");
	assert_eq!(summary["circuit_broken"], false, "{summary}");
	if action == "resume" {
		assert_eq!(summary["pending"], 6, "{summary}");
		aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
			&scenario.runtime,
			Utc::now(),
		)
		.await
		.unwrap();
	} else {
		assert_eq!(summary["failed"], 5, "{summary}");
		assert_eq!(summary["cancelled"], 1, "{summary}");
		assert_eq!(items_with(&summary, "cancelled"), pending);
	}

	let root = tick_until(&scenario, |root| {
		root["task_plan"]["activity"][0]["queue"]["done"] == 6
	})
	.await;
	let progress = &root["task_plan"]["activity"][0]["queue"];
	if action == "resume" {
		assert_eq!(progress["completed"], 6, "{progress}");
	} else {
		assert_eq!(progress["failed"], 5, "{progress}");
		assert_eq!(progress["cancelled"], 1, "{progress}");
	}
	let received =
		test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, feeder).await)
			.await
			.unwrap();
	let (seq, manifest) = review_manifest(&received, feeder, wave);
	assert_eq!(manifest["queue"], "reviews");
	assert_eq!(manifest["wave"], wave);
	assert_eq!(manifest["total"], 6);
	let entries = manifest["items"].as_array().unwrap();
	assert_eq!(entries.len(), 6, "{manifest}");
	let mut remaining = drafts.clone();
	for item in entries {
		assert_eq!(item["wave"], wave, "{item}");
		let id = item["item_id"].as_str().unwrap();
		assert!(remaining.remove(id), "unexpected or duplicate draft {id}");
	}
	assert!(remaining.is_empty(), "omitted drafts: {remaining:?}");
	let events = wave_manifests(&scenario, &card_id).await;
	assert_eq!(events.as_slice(), std::slice::from_ref(&manifest));
	for field in ["completed", "failed", "cancelled"] {
		assert_eq!(manifest[field], progress[field], "{manifest}");
	}
	let exits =
		test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, collector).await)
			.await
			.unwrap();
	let deliveries: Vec<_> = exits
		.iter()
		.filter(|input| input.idempotency_key.starts_with(delivery_prefix))
		.collect();
	if action == "resume" {
		assert!(missing_reviews(&received, Some(wave)).is_empty());
		assert!(missing_reviews(&exits, None).is_empty());
		let completed: BTreeSet<_> = items_with(&manifest, "completed").into_iter().collect();
		assert_eq!(completed, drafts);
		// One input can quote several results. Each draft has one reviewer here,
		// and identical reviews of different drafts still need distinct references.
		let references: Vec<_> = deliveries
			.iter()
			.flat_map(|input| delivery_refs(&input.content))
			.collect();
		assert_eq!(references.len(), drafts.len(), "{deliveries:?}");
		let distinct: BTreeSet<_> = references.iter().collect();
		assert_eq!(
			distinct.len(),
			drafts.len(),
			"a reused delivery: {deliveries:?}"
		);
		let reviews: usize = deliveries
			.iter()
			.map(|input| {
				input
					.content
					.matches("Reviewed against the source.")
					.count()
			})
			.sum();
		assert_eq!(reviews, drafts.len(), "{deliveries:?}");
	} else {
		assert!(deliveries.is_empty(), "{deliveries:?}");
		assert_eq!(missing_reviews(&received, Some(wave)), failures);
		assert_eq!(items_with(&manifest, "cancelled"), pending);
		let mut resultless = failures;
		for item in entries {
			let id = item["item_id"].as_str().unwrap();
			if id == pending[0] {
				let reason = item["error"].as_str().unwrap();
				assert!(!reason.is_empty());
				resultless.insert(id.to_owned(), reason.to_owned());
			} else {
				assert_eq!(item["status"], "failed", "{item}");
				assert_eq!(item["error"], resultless[id], "{item}");
			}
		}
		// The collector also hears that the cancelled draft produced no result.
		assert_eq!(missing_reviews(&exits, None), resultless);
	}

	// Queue settlement precedes the next turn of the waiting submitter.
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..100 {
		let run = test_root(async |outside| store.run(outside, &TEST_FIXTURE, feeder).await)
			.await
			.unwrap();
		if run.observed_input_seq >= seq
			&& scenario.requests.lock().unwrap().iter().any(|request| {
				let text = request["messages"].to_string();
				participant_id(&text).as_deref() == Some("lead-a")
					&& told(&text, "work_queue_wave_settled", wave, "reviews")
			}) {
			let enqueue = root_tool_result(&run, "queue_enqueue").unwrap();
			assert_eq!(enqueue["queue"], "reviews");
			assert_eq!(enqueue["wave"], wave);
			assert_eq!(enqueue["final"], true);
			return;
		}
		tick(&worker).await;
	}
	panic!("the submitter never consumed the manifest for {wave}");
}

/// While nothing has succeeded, a pass-fed item's failure may still join a
/// Breaker Hold and be retried, so neither its asker nor the exit recipients
/// hear of it (#1849). A person resumes the hold, every review succeeds, and
/// each one reaches the collector exactly once.
#[rstest::rstest]
#[tokio::test]
async fn a_resumed_breaker_hold_delivers_each_review_once(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let leads = ["lead-a", "lead-b", "lead-c", "lead-d", "lead-e", "lead-f"];
	let reviewers = ["a", "b", "c", "d", "e", "f"];
	let reviews = (0..5)
		.flat_map(|_| failed_review())
		.chain((0..6).flat_map(|_| passed_review()))
		.collect();
	let (scenario, card_id) = open_reviews(&fixture, &leads, &reviewers, reviews).await;
	tick_until(&scenario, |c| {
		let progress = &c["task_plan"]["activity"][0]["queue"];
		progress["done"] == 5 && progress["left"] == 1 && progress["running"] == 0
	})
	.await;
	let (status, resumed) = common::request(
		&scenario.app,
		&scenario.token,
		"POST",
		&format!("/api/threads/{card_id}/queues/reviews/resume"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");
	assert!(resumed["breaker_hold"].is_null(), "{resumed}");
	assert_eq!(resumed["pending"], 6, "{resumed}");
	// The server's evaluation loop starts the resumed items.
	aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
		&scenario.runtime,
		Utc::now(),
	)
	.await
	.unwrap();
	tick_until(&scenario, |c| {
		c["task_plan"]["activity"][0]["queue"]["done"] == 6
	})
	.await;
	let card = review_queue(&scenario, &card_id).await;
	let queue = &card["work_queues"][0];
	assert_eq!(
		(&queue["completed"], &queue["failed"]),
		(&json!(6), &json!(0)),
		"{queue}"
	);
	// No failure became final, so no asker got a failed manifest and no exit
	// recipient heard of a missing result.
	let keys = all_input_keys(&scenario).await;
	for event in [":queue-fail:", ":missing:", "wq-missing-result:"] {
		assert!(
			!keys.iter().any(|key| key.contains(event)),
			"{event}: {keys:?}"
		);
	}
	// The Conductor heard of each failed attempt as it happened.
	let failures = conductor_notices(&scenario, "wq-item-fail").await;
	assert_eq!(failures.values().sum::<usize>(), 5, "{failures:?}");
	let waves = wave_completions(&scenario, &card_id).await;
	assert_eq!(waves.len(), 6, "{waves:?}");
	assert!(waves.values().all(|count| *count == 1), "{waves:?}");
	// Every review reached the collector once, the retried ones included.
	let delivered = queue_deliveries(&scenario, "reviews").await;
	assert_eq!(delivered.len(), 6, "{delivered:?}");
	let distinct: BTreeSet<_> = delivered.iter().collect();
	assert_eq!(distinct.len(), 6, "{delivered:?}");
}

/// An initial failure that no hold retries still settles, exactly once: when
/// a later review succeeds, or when the queue runs dry (#1849).
#[rstest::rstest]
#[case::a_later_review_succeeds(true)]
#[case::the_queue_runs_dry(false)]
#[tokio::test]
async fn an_initial_review_failure_settles_once_it_is_final(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] later_success: bool,
) {
	let leads = ["lead-a", "lead-b", "lead-c"];
	let reviewers = ["a", "b", "c"];
	let later = if later_success {
		passed_review()
	} else {
		failed_review()
	};
	let reviews = failed_review()
		.into_iter()
		.chain(later.clone())
		.chain(later)
		.collect();
	let (scenario, card_id) = open_reviews(&fixture, &leads, &reviewers, reviews).await;
	tick_until(&scenario, |c| {
		c["task_plan"]["activity"][0]["queue"]["done"] == 3
	})
	.await;
	let card = review_queue(&scenario, &card_id).await;
	let queue = &card["work_queues"][0];
	let failed = items_with(queue, "failed");
	assert_eq!(failed.len(), if later_success { 1 } else { 3 }, "{queue}");
	assert_eq!(queue["circuit_broken"], false, "{queue}");
	// Each final failure returned its bound work once and told the
	// Conductor once. A completed review returned nothing as failed.
	let returned = conductor_notices(&scenario, "queue-fail").await;
	let told = conductor_notices(&scenario, "wq-item-fail").await;
	for item in &failed {
		assert_eq!(returned.get(item), Some(&1), "{item}: {returned:?}");
		assert_eq!(told.get(item), Some(&1), "{item}: {told:?}");
	}
	assert_eq!(returned.len(), failed.len(), "{returned:?}");
	let waves = wave_completions(&scenario, &card_id).await;
	assert_eq!(waves.len(), 3, "{waves:?}");
	assert!(waves.values().all(|count| *count == 1), "{waves:?}");
}

/// The Run of the team seat `id`, once it has one.
async fn seat_run(scenario: &Scenario, id: &str) -> Option<Uuid> {
	let store = &scenario.runtime.store;
	let marker = seat_marker(id);
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		if run.id == scenario.run {
			continue;
		}
		let task = aidash_server::database::test_root(async |outside| {
			store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.title == id || task.description.contains(&marker) {
			return Some(run.id);
		}
	}
	None
}

/// Hold the row of `run_id` in `task_executions`, as a concurrent Writer step would.
async fn hold_run_row(
	scenario: &Scenario,
	run_id: Uuid,
) -> aidash_server::database::native::Transaction {
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	let mut holder = scenario
		.runtime
		.store
		.pool
		.begin_elsewhere(&TEST_FIXTURE)
		.await
		.unwrap();
	let held: Uuid = aidash_server::database::lock_order::scalar_one(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(held, run_id);
	holder
}

/// Queue item IDs delivered to the Conductor Run on `card_id` for `queue`.
async fn conductor_queue_deliveries(
	scenario: &Scenario,
	card_id: &str,
	queue: &str,
) -> BTreeSet<String> {
	let prefix = format!("team-notice:queue:{card_id}:{queue}:");
	test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.filter_map(|input| {
		input
			.idempotency_key
			.strip_prefix(&prefix)
			.and_then(|rest| rest.split(':').next())
			.map(str::to_owned)
	})
	.collect()
}

/// Reviews complete while another transaction holds the collector's Run row,
/// the recipient of their results. A busy recipient refuses at once instead
/// of queueing the statement (ADR 0215, #1914), and nothing is lost or failed
/// meanwhile. Once the row is free, each review reaches the collector once,
/// with its result (#1906).
#[rstest::rstest]
#[tokio::test]
async fn a_review_reaches_its_busy_recipient_once_the_row_is_free(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use std::{
		sync::atomic::{AtomicBool, AtomicU32, Ordering},
		time::Duration,
	};
	let leads = ["lead-a", "lead-b"];
	let reviewers = ["a", "b"];
	let reviews = (0..2).flat_map(|_| passed_review()).collect();
	let (scenario, card_id) = open_reviews(&fixture, &leads, &reviewers, reviews).await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut collector = None;
	for _ in 0..50 {
		collector = seat_run(&scenario, "collect").await;
		if collector.is_some() {
			break;
		}
		tick(&worker).await;
	}
	let collector = collector.expect("the collector has a Run");
	assert!(
		queue_deliveries(&scenario, "reviews").await.is_empty(),
		"a review reached the collector before its Run row was held"
	);

	// A second connection holds the recipient's Run row, as a concurrent
	// Writer step would.
	let holder = hold_run_row(&scenario, collector).await;
	// A step whose end is refused tries its save again in place until the row is
	// free (#1847). So the worker keeps running on a task of its own beside the
	// checks, and the row is freed once a step makes no progress.
	let progress = std::sync::Arc::new((AtomicU32::new(0), AtomicBool::new(false)));
	let (steps, done) = (&progress.0, &progress.1);
	let drive = tokio::spawn({
		let progress = progress.clone();
		async move {
			let mut escaped = Vec::new();
			while !progress.1.load(Ordering::SeqCst) {
				match Box::pin(worker.worker_once()).await {
					Ok(true) => {}
					Ok(false) => tokio::time::sleep(Duration::from_millis(200)).await,
					Err(error) => escaped.push(error.to_string()),
				}
				progress.0.fetch_add(1, Ordering::SeqCst);
			}
			escaped
		}
	});
	let watch = async {
		let mut waiting = 0_i64;
		for _ in 0..80 {
			let before = steps.load(Ordering::SeqCst);
			tokio::time::sleep(Duration::from_secs(5)).await;
			// Every wait on the held row must be a refusal, never a queued lock.
			waiting = super::work_queue_items::waiting_statements(&scenario).await;
			let queue = &review_queue(&scenario, &card_id).await["work_queues"][0];
			if waiting > 0 || steps.load(Ordering::SeqCst) == before || queue["completed"] == 2 {
				break;
			}
		}
		let while_held = review_queue(&scenario, &card_id).await["work_queues"][0].clone();
		let reached = queue_deliveries(&scenario, "reviews").await;
		holder.rollback().await.unwrap();

		// The held notices go out once the row is free.
		let mut delivered = Vec::new();
		for _ in 0..100 {
			delivered = queue_deliveries(&scenario, "reviews").await;
			if delivered.len() == 2 {
				break;
			}
			let pass = aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
				&scenario.runtime,
				Utc::now(),
			)
			.await;
			// The worker runs beside this pass, so either may find a row busy.
			assert!(
				pass.is_ok()
					|| pass
						.as_ref()
						.is_err_and(|error| error.has_database_code("55P03")),
				"{pass:?}"
			);
			tokio::time::sleep(Duration::from_secs(1)).await;
		}
		done.store(true, Ordering::SeqCst);
		(waiting, while_held, reached, delivered)
	};
	let (waiting, while_held, reached, delivered) = Box::pin(watch).await;
	let escaped = drive.await.unwrap();
	assert_eq!(
		waiting, 0,
		"a statement waited on the held row: {while_held}"
	);
	assert!(
		escaped.is_empty(),
		"a refusal escaped a worker step: {escaped:?}"
	);
	assert!(
		reached.is_empty(),
		"delivered through a held row: {reached:?}"
	);
	assert_eq!(
		(&while_held["failed"], &while_held["cancelled"]),
		(&json!(0), &json!(0)),
		"a busy recipient lost a review: {while_held}"
	);
	let card = review_queue(&scenario, &card_id).await;
	let queue = &card["work_queues"][0];
	assert_eq!(
		(&queue["completed"], &queue["failed"], &queue["cancelled"]),
		(&json!(2), &json!(0), &json!(0)),
		"{queue}"
	);
	let distinct: BTreeSet<_> = delivered.iter().collect();
	assert_eq!((delivered.len(), distinct.len()), (2, 2), "{delivered:?}");
	let reviewed: usize = member_inputs(&scenario, "collect")
		.await
		.iter()
		.map(|input| input.matches("Reviewed against the source.").count())
		.sum();
	assert_eq!(reviewed, 2, "each review reaches the collector once");
	let waves = wave_completions(&scenario, &card_id).await;
	assert_eq!(waves.len(), 2, "{waves:?}");
	assert!(waves.values().all(|count| *count == 1), "{waves:?}");
}

/// Queue exit notices targeting the Conductor itself must refuse immediately
/// while the Conductor's Run row is held (ADR 0215, #1914), stay durably
/// pending without marking items failed, and deliver once through the normal
/// evaluation/worker retry path after release.
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_notice_reaches_a_busy_conductor_once_the_row_is_free(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use std::time::Duration;
	let leads = ["lead-a", "lead-b"];
	let reviewers = ["a", "b"];
	let links: Vec<Value> = leads
		.iter()
		.zip(reviewers)
		.map(|(lead, reviewer)| {
			thread(
				&format!("{lead}-{reviewer}"),
				&[lead, reviewer],
				json!([]),
				json!([[lead, reviewer]]),
			)
		})
		.collect();
	let mut team = doc(
		&[leads.as_slice(), reviewers.as_slice()].concat(),
		json!(links),
		&leads,
		&reviewers,
	);
	team["load_balancing"] = json!([{
		"queue":"reviews","members":reviewers,"why":"Review the draft independently.",
		"completion_criteria":"Check the draft against the source."
	}]);
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"review","deliverable":"Review the draft.","completion_criteria":"Check all sources.",
		"topology":team,"dependencies":[]
	}}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the draft."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
			ask_user("Can you provide the missing source?"),
		],
	)
	.await;
	let mut reviews: VecDeque<Value> = (0..2)
		.flat_map(|_| {
			[
				call(
					"work_return",
					json!({"content":"Reviewed against the source."}),
				),
				say("The review is done."),
			]
		})
		.collect();
	let mut drafts: HashMap<String, VecDeque<Value>> = leads
		.iter()
		.map(|lead| {
			(
				(*lead).to_owned(),
				VecDeque::from([call(
					"pass",
					json!({"content": format!("Draft from {lead}.")}),
				)]),
			)
		})
		.collect();
	let verdict = say(r#"{"verdict":"met","reason":"The review was checked."}"#);
	let idle = say("Nothing more to do.");
	scenario.respond_with(move |request| {
		let messages = request["messages"].to_string();
		if messages.contains("You judge whether a task") {
			return Some(verdict.clone());
		}
		if request["tools"].as_array().is_none_or(Vec::is_empty)
			|| request["tools"].to_string().contains("goal_propose")
		{
			return None;
		}
		if let Some(reply) = required_read(request).or_else(|| {
			catch_up_reply(
				request,
				"Check each outstanding team result before completing the task.",
			)
		}) {
			return Some(reply);
		}
		let next = match participant_id(&messages).as_deref() {
			Some(lead) if lead.starts_with("lead-") => {
				drafts.get_mut(lead).and_then(VecDeque::pop_front)
			}
			_ => reviews.pop_front(),
		};
		Some(next.unwrap_or_else(|| idle.clone()))
	});
	let root = tick_until(&scenario, |c| c["task_plan"]["cards"]["review"].is_string()).await;
	let card_id = root["task_plan"]["cards"]["review"]
		.as_str()
		.unwrap()
		.to_owned();
	let (status, result) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!("/api/threads/{card_id}/queues/reviews/limit"),
		json!({"expected_revision":0,"max_concurrency":2,"why_limit":"Run both reviews concurrently."}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	assert!(
		conductor_queue_deliveries(&scenario, &card_id, "reviews")
			.await
			.is_empty(),
		"a review reached the Conductor before its Run row was held"
	);

	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let holder = hold_run_row(&scenario, scenario.run).await;
	let mut escaped = Vec::new();
	let mut blocked = false;
	for _ in 0..80 {
		match tokio::time::timeout(Duration::from_secs(20), worker.worker_once()).await {
			Err(_) => {
				blocked = true;
				break;
			}
			Ok(Ok(true)) => {}
			Ok(Ok(false)) => {
				let reviewed_both = {
					let requests = scenario.requests.lock().unwrap();
					let messages: Vec<String> = requests
						.iter()
						.map(|request| request["messages"].to_string())
						.collect();
					messages.iter().any(|m| m.contains("Draft from lead-a."))
						&& messages.iter().any(|m| m.contains("Draft from lead-b."))
				};
				if reviewed_both {
					break;
				}
				tokio::time::sleep(Duration::from_millis(200)).await;
			}
			Ok(Err(error)) => escaped.push(error.to_string()),
		}
	}
	assert!(!blocked, "a worker step waited on the held Conductor row");
	assert!(
		escaped.is_empty(),
		"a refusal escaped a worker step: {escaped:?}"
	);
	let before_settle = review_queue(&scenario, &card_id).await["work_queues"][0].clone();
	assert_eq!(
		before_settle["total"], 2,
		"both items must be enqueued while Conductor row is held: {before_settle}"
	);
	assert!(
		before_settle["items"]
			.as_array()
			.unwrap()
			.iter()
			.all(|item| item["child_task_id"].is_string()),
		"both distinct items must have started while Conductor row is held: {before_settle}"
	);
	{
		let requests = scenario.requests.lock().unwrap();
		let messages: Vec<String> = requests
			.iter()
			.map(|request| request["messages"].to_string())
			.collect();
		assert!(
			messages.iter().any(|m| m.contains("Draft from lead-a."))
				&& messages.iter().any(|m| m.contains("Draft from lead-b.")),
			"both reviewers must have run before releasing the Conductor lock"
		);
	}

	// Induce and assert the exact busy-Conductor 55P03 refusal while the Run
	// row is still locked, then verify the ordinary evaluation pass swallows
	// that transient refusal without blocking or losing either item (ADR 0215).
	let card_uuid = Uuid::parse_str(&card_id).unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let contention = tokio::time::timeout(
		Duration::from_secs(10),
		Box::pin(
			aidash_server::authorization::services::execution::testing::work_queue_settle_ready_items(
				&scenario.runtime,
				&scope,
				card_uuid,
				true,
			),
		),
	)
	.await
	.expect("settlement waited on the held Conductor row")
	.expect_err("settlement must refuse with 55P03 while Conductor row is held");
	assert!(
		contention.has_database_code("55P03"),
		"expected 55P03 lock_not_available on busy Conductor Run, got: {contention:?}"
	);
	tokio::time::timeout(
		Duration::from_secs(10),
		aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
			&scenario.runtime,
			Utc::now(),
		),
	)
	.await
	.expect("evaluation pass waited on the held Conductor row")
	.unwrap();

	let while_held = review_queue(&scenario, &card_id).await["work_queues"][0].clone();
	let reached = conductor_queue_deliveries(&scenario, &card_id, "reviews").await;
	holder.rollback().await.unwrap();
	assert!(
		reached.is_empty(),
		"delivered to Conductor through a held row: {reached:?}"
	);
	assert_eq!(
		(
			&while_held["completed"],
			&while_held["failed"],
			&while_held["cancelled"],
		),
		(&json!(0), &json!(0), &json!(0)),
		"a busy Conductor lost or prematurely settled a review: {while_held}"
	);

	// The ordinary owner retry delivers each held Conductor notice once.
	let mut delivered = BTreeSet::new();
	for _ in 0..100 {
		delivered = conductor_queue_deliveries(&scenario, &card_id, "reviews").await;
		if delivered.len() == 2 {
			break;
		}
		aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
			&scenario.runtime,
			Utc::now(),
		)
		.await
		.unwrap();
		tick(&worker).await;
	}
	let card = review_queue(&scenario, &card_id).await;
	let queue = &card["work_queues"][0];
	assert_eq!(
		(&queue["completed"], &queue["failed"], &queue["cancelled"]),
		(&json!(2), &json!(0), &json!(0)),
		"{queue}"
	);
	let items: BTreeSet<String> = items_with(queue, "completed").into_iter().collect();
	assert_eq!(delivered, items, "{queue}");
	let conductor_inputs = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	for item in &items {
		let prefix = format!("team-notice:queue:{card_id}:reviews:{item}:");
		assert_eq!(
			conductor_inputs
				.iter()
				.filter(|input| input.idempotency_key.starts_with(&prefix))
				.count(),
			1,
			"{item}: {conductor_inputs:?}"
		);
	}
	let reviewed = conductor_inputs
		.iter()
		.filter(|input| input.content.contains("Reviewed against the source."))
		.count();
	assert_eq!(reviewed, 2, "each review reaches the Conductor once");
	let waves = wave_completions(&scenario, &card_id).await;
	assert_eq!(waves.len(), 2, "{waves:?}");
	assert!(waves.values().all(|count| *count == 1), "{waves:?}");
}

#[rstest::rstest]
#[case::early_break(false)]
#[case::continue_then_exhausted(true)]
#[tokio::test]
async fn a_queued_reviewer_must_choose_before_the_wave_routes(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] again: bool,
) {
	let mut team = guide_finish_queue();
	team["load_balancing"][0]["members"] = json!(["review", "finish"]);
	let verdict = say(r#"{"verdict":"met","reason":"The draft was checked."}"#);
	let script = vec![
		call("goal_propose", json!({"goal":"Review the draft."})),
		call("topology_apply", json!({"document":team.to_string()})),
		call("work_handoff", json!({"instruction":"Draft the report."})),
		ask_user("Publish this report?"),
	];
	let scenario = Scenario::open(&fixture, false, script).await;
	set_round_ceiling(&scenario).await;
	let mut children = vec![
		call("pass", json!({"content":"Missing decision."})),
		say("The draft is ready without a decision."),
	];
	if again {
		children.extend([
			call(
				"pass",
				json!({"loop":"continue","content":"Revise the draft."}),
			),
			call(
				"pass",
				json!({"loop":"continue","content":"Exhausted retry."}),
			),
		]);
	}
	children.extend([
		call(
			"pass",
			json!({"loop":"break","content":"Finish the review."}),
		),
		say("Final checks done."),
	]);
	// The ceiling notification can wake the Conductor before or after the
	// next verdict. Match the judge separately from the Conductor script.
	let mut children = VecDeque::from(children);
	let mut drafts = VecDeque::from([
		call("pass", json!({"content":"First draft."})),
		call("pass", json!({"content":"Final draft."})),
	]);
	scenario.respond_with(move |request| {
		let messages = request["messages"].to_string();
		if messages.contains("You judge whether a task") {
			return Some(verdict.clone());
		}
		if request["tools"].to_string().contains("goal_propose") {
			return None;
		}
		match participant_id(&messages).as_deref() {
			Some("draft") => drafts.pop_front(),
			Some("collect") => Some(call("work_return", json!({"content":"Collected."}))),
			_ => children.pop_front(),
		}
	});
	let card = tick_until(&scenario, |_| {
		scenario.requests.lock().unwrap().iter().any(|request| {
			let messages = request["messages"].to_string();
			participant_id(&messages).as_deref() == Some("collect")
				&& messages.contains("Final checks done.")
		})
	})
	.await;
	assert_eq!(
		card["work_queues"][0]["completed"],
		// Review and finish are two Participants in one item. Continuing
		// to the outside drafter starts a second item on its next Pass.
		if again { 2 } else { 1 },
		"{card}"
	);
	let saw = |seat: &str, body: &str| {
		scenario.requests.lock().unwrap().iter().any(|request| {
			let messages = unquoted(&request["messages"].to_string());
			messages.contains(seat) && messages.contains(body)
		})
	};
	assert!(saw(
		"Participant ID: review",
		"This participant closes a loop."
	));
	assert!(saw("Participant ID: review", "no pass has chosen it"));
	assert!(saw("Participant ID: finish", "Finish the review."));
	assert_eq!(saw(&seat_marker("draft"), "Revise the draft."), again);
	assert_eq!(saw("Participant ID: review", "rounds are used up"), again);
	let link = card["thread_ids"]["draft-review"].as_str().unwrap();
	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{link}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let ceiling = "stopped at the Tenant round limit of 1.";
	assert_eq!(history.to_string().contains(ceiling), again, "{history}");
	let inputs = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		inputs
			.iter()
			.filter(|input| input.content.contains(ceiling))
			.count(),
		usize::from(again)
	);
}

async fn set_round_ceiling(scenario: &Scenario) {
	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let endpoint = "/api/tenants/acme/execution-settings";
	let (status, settings) = admin.send("GET", endpoint, Value::Null).await;
	assert_eq!(status, 200, "{settings}");
	let (status, settings) = admin
		.send(
			"PUT",
			endpoint,
			json!({
				"lease_recovery_limit":settings["lease_recovery_limit"],
				"expected_revision":settings["revision"],
				"topology_max_rounds":1
			}),
		)
		.await;
	assert_eq!(status, 200, "{settings}");
}

/// Five items over the initial window of four, so the last one always starts in
/// a later transaction than the plan that brought it.
const DEFERRED: usize = 5;
/// Only the confirmed result carries this text. The plan names its Message, and
/// every later word about `volume-7` proves that a worker read it.
const MANIFEST: &str = "Manifest ready: volume-7 has pages 12 and 13.";

fn ocr_items(count: usize) -> Value {
	(1..=count)
		.map(
			|n| json!({"item_id": format!("item-{n}"), "instruction": format!("Process item {n}.")}),
		)
		.collect()
}

fn ocrsource_topology(mixed: bool, scribe_agent: &str, items: usize) -> Value {
	let mut document = json!({
		"participants": [
			{"id": "scribe", "agent": scribe_agent, "why": "Queued entry"},
			{"id": "reader", "agent": "research@1.0.0", "why": "Queued worker"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Exit collector"}
		],
		"threads": [
			{"id": "ocr", "participants": ["scribe", "reader"], "writers": ["scribe", "reader"], "ask": [], "pass": [["scribe", "reader"]], "why": "Inside queue"},
			{"id": "out", "participants": ["reader", "collector"], "writers": ["reader", "collector"], "ask": [], "pass": [["reader", "collector"]], "why": "Exit queue"},
			{"id": "in", "participants": ["collector", "scribe"], "writers": ["collector", "scribe"], "ask": [], "pass": [["collector", "scribe"]], "back": [{"pair": ["collector", "scribe"], "rounds": 1}], "why": "Loop back"}
		],
		"load_balancing": [{
			"queue": "fulltext",
			"members": ["scribe", "reader"],
			"source": {"items": ocr_items(items)},
			"completion_criteria": "Transcribe the item.",
			"why": "Bulk OCR"
		}],
		"entry_points": ["scribe"],
		"exit_points": ["collector"],
		"why_entry_exit": "Sole queued entry point"
	});
	if mixed {
		document["participants"].as_array_mut().unwrap().insert(
			0,
			json!({"id": "feeder", "agent": "research@1.0.0", "why": "Persistent entry"}),
		);
		document["threads"][2] = json!({"id": "feed", "participants": ["feeder", "scribe"], "writers": ["feeder", "scribe"], "ask": [], "pass": [["feeder", "scribe"]], "why": "Feed queue"});
		document["entry_points"] = json!(["feeder", "scribe"]);
		document["why_entry_exit"] = json!("Mixed persistent and queued entry points");
	}
	document
}

/// The Task that depends on the confirmed manifest.
fn ocrsource(topology: &Value, manifest: Uuid) -> Value {
	json!({
		"id": "ocrsource",
		"deliverable": "OCR output",
		"completion_criteria": "Process every item.",
		"topology": topology,
		"dependencies": [{
			"producer": "threadlist",
			"result": "manifest",
			"version": manifest,
			"confirmed_by": "conductor"
		}]
	})
}

fn plan_change(revision: &Value, operation: &str, task: Value) -> Value {
	let change =
		json!({"revision": revision, "operations": [{"operation": operation, "task": task}]});
	json!({"document": change.to_string()})
}

/// Script the Conductor to add the dependent Task and then wait for a person.
fn append_ocrsource(scenario: &Scenario, topology: &Value, manifest: Uuid) {
	scenario.responses.lock().unwrap().extend([
		call(
			"task_plan_apply",
			plan_change(&json!(1), "append", ocrsource(topology, manifest)),
		),
		ask_user("Review OCR output?"),
	]);
}

fn called_tool_already(request: &Value) -> bool {
	request["messages"]
		.as_array()
		.is_some_and(|msgs| msgs.iter().any(|m| m["role"] == "tool"))
}

fn judges(request: &Value) -> bool {
	request["messages"]
		.to_string()
		.contains("You judge whether a task")
}

fn offers_goal(request: &Value) -> bool {
	request["tools"].to_string().contains("goal_propose")
}

/// Every Participant finishes on its first turn, without reading anything.
fn script_ocr_team(scenario: &Scenario) {
	scenario.respond_with(|request| {
		if judges(request) {
			return Some(say(r#"{"verdict":"met","reason":"Item done."}"#));
		}
		if offers_goal(request) {
			return None;
		}
		if called_tool_already(request) {
			return Some(say("Done."));
		}
		match participant_id(&request["messages"].to_string()).as_deref() {
			Some("feeder") => Some(call("pass", json!({"content": "Forwarded."}))),
			Some("scribe") => Some(call("pass", json!({"content": "Transcribed."}))),
			Some("reader" | "indexer") => Some(call("pass", json!({"content": "Verified."}))),
			Some("collector") => Some(call("work_return", json!({"content": "Collected."}))),
			_ => None,
		}
	});
}

/// Each worker hands on only what it read: a scribe names the volume of the
/// manifest in its own context, and its readers repeat what they received.
fn script_manifest_readers(scenario: &Scenario) {
	scenario.respond_with(|request| {
		if judges(request) {
			return Some(say(r#"{"verdict":"met","reason":"Item done."}"#));
		}
		if offers_goal(request) {
			return None;
		}
		let messages = request["messages"].to_string();
		let handed_on = |from: &str, to: &str| {
			(1..=DEFERRED)
				.filter(|n| messages.contains(&format!("{from} item-{n} from volume-7.")))
				.map(|n| format!("{to} item-{n} from volume-7."))
				.filter(|line| !messages.contains(line))
				.collect::<Vec<_>>()
				.join(" ")
		};
		match participant_id(&messages).as_deref() {
			Some("scribe" | "reader") if called_tool_already(request) => Some(say("Done.")),
			Some("scribe") => {
				let item = item_of(&messages).expect("a scribe works on an item");
				Some(call(
					"pass",
					json!({"content": if messages.contains(MANIFEST) {
						format!("Transcribed {item} from volume-7.")
					} else {
						format!("Transcribed {item} without a manifest.")
					}}),
				))
			}
			Some("reader") => Some(call(
				"pass",
				json!({"content": format!("Checked. {}", handed_on("Transcribed", "Verified"))}),
			)),
			// More items can follow, so the collector ends only with its team.
			Some("collector") if messages.contains("team_settled") => Some(say("Done.")),
			Some("collector") => Some(call(
				"work_return",
				json!({"content": format!("So far. {}", handed_on("Verified", "Collected"))}),
			)),
			_ => None,
		}
	});
}

/// The Item ID the host names in a queue member's first notice.
fn item_of(messages: &str) -> Option<&str> {
	messages.split_once("Item ID: ").and_then(|(_, tail)| {
		tail.split(|ch: char| ch != '-' && !ch.is_ascii_alphanumeric())
			.next()
	})
}

/// The first request of each Run that worked as `seat` on `item`, in order.
fn first_requests(scenario: &Scenario, seat: &str, item: &str) -> Vec<String> {
	scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.filter(|request| {
			!judges(request) && !offers_goal(request) && !called_tool_already(request)
		})
		.map(|request| request["messages"].to_string())
		.filter(|text| participant_id(text).as_deref() == Some(seat) && item_of(text) == Some(item))
		.collect()
}

/// Drive the worker, and the queue evaluator the server runs beside it, until
/// the condition holds on the Thread's own view.
async fn drive_until(
	scenario: &Scenario,
	thread: Uuid,
	what: &str,
	done: impl Fn(&Value) -> bool,
) -> Value {
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..400 {
		let view = thread_view(scenario, thread).await;
		if done(&view) {
			return view;
		}
		// The evaluator retries a failed Participant and starts items whose
		// turn came while no worker had anything to do.
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(
				aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
					&scenario.runtime,
					Utc::now(),
				),
			)
			.await
			.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
		}
	}
	panic!(
		"{what} never happened: {}",
		thread_view(scenario, thread).await
	);
}

async fn thread_view(scenario: &Scenario, thread: Uuid) -> Value {
	let (status, view) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{thread}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{view}");
	view
}

/// Wait for the dependent Task, then let each of its queues run one more item
/// at a time.
async fn started_ocrsource(scenario: &Scenario, queues: &[&str]) -> Uuid {
	let card = tick_until(scenario, |card| {
		card["task_plan"]["plan"]["entries"]
			.get("ocrsource")
			.is_some()
	})
	.await;
	let subnode: Uuid =
		serde_json::from_value(card["task_plan"]["cards"]["ocrsource"].clone()).unwrap();
	for queue in queues {
		let (status, limit) = common::request(
			&scenario.app,
			&scenario.token,
			"PUT",
			&format!("/api/threads/{subnode}/queues/{queue}/limit"),
			json!({"expected_revision": 0, "max_concurrency": 1, "why_limit": "Force deferred dispatch"}),
		)
		.await;
		assert_eq!(status, 200, "{limit}");
	}
	subnode
}

/// Forbid `agent` to read the confirmed result while the last of the `started`
/// items is judged. Its Runs have ended by then, and a limit of one keeps the
/// next item waiting for this verdict. A Run reads its inputs again at each
/// turn, so an earlier change would also stop the items at work.
fn revoke_at_last_verdict(
	scenario: &Scenario,
	agent: &'static str,
	result_thread: Uuid,
	started: usize,
) {
	let store = scenario.runtime.store.clone();
	let deployment = scenario.runtime.config.deployment.clone();
	let mut judged = 0;
	scenario.before_reply(move |request| {
		if !judges(request)
			|| !request["messages"]
				.to_string()
				.contains("Transcribe the item.")
		{
			return None;
		}
		judged += 1;
		if judged != started {
			return None;
		}
		let (store, deployment) = (store.clone(), deployment.clone());
		Some(Box::pin(async move {
			set_agent_policy(&store, &deployment, agent, Some(result_thread)).await;
		}))
	});
}

/// A new server process on the same database.
async fn restart(scenario: &mut Scenario, fixture: &common::ApplicationFixture) {
	scenario.runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
}

/// The scenario Tenant's policy with `agent` as a subject. `denied` is a Thread
/// that Agent may not read.
async fn set_agent_policy(
	store: &aidash_server::store::Store,
	deployment: &aidash_domain::nodes::DeploymentId,
	agent: &str,
	denied: Option<Uuid>,
) {
	let address = NodeAddress::derived(deployment.as_str(), "acme");
	let subject = aidash_server::domain::qualified_agent(&address, agent, "1.0.0");
	let mut bundle: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(common::policy(deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut bundle, &address);
	let mut policy = json!(bundle);
	policy["subjects"]["bob"] = json!({"kind": "user"});
	policy["subjects"][&subject] = json!({"kind": "agent", "node": address.node});
	if let Some(thread) = denied {
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id": "deny-confirmed-result",
			"effect": "deny",
			"subjects": {"ids": [subject]},
			"actions": ["thread.read"],
			"resources": {"kinds": ["thread"], "ids": [thread.to_string()]}
		}));
	}
	common::replace_policy(store, "acme", policy).await;
}

async fn confirm_threadlist_result(scenario: &Scenario) -> (Uuid, Uuid) {
	confirm_manifest(scenario, None).await
}

async fn confirm_manifest(scenario: &Scenario, file: Option<(Uuid, &[u8])>) -> (Uuid, Uuid) {
	let producer = json!({"revision": 0, "operations": [{"operation": "append", "task": {
		"id": "threadlist",
		"deliverable": "Manifest",
		"completion_criteria": "Produce the manifest.",
		"topology": document(),
		"dependencies": []
	}}]});
	scenario.responses.lock().unwrap().extend([
		call(
			"goal_propose",
			json!({"goal": "Build manifest and run OCR."}),
		),
		call("task_plan_apply", json!({"document": producer.to_string()})),
	]);
	scenario.respond_with(|request| {
		if judges(request) {
			return Some(say(r#"{"verdict":"met","reason":"Done."}"#));
		}
		if offers_goal(request) {
			return None;
		}
		if participant_id(&request["messages"].to_string()).as_deref() == Some("worker") {
			return Some(if called_tool_already(request) {
				// The plan confirms the member's final message, not what it returned.
				say(MANIFEST)
			} else {
				call("work_return", json!({"content": MANIFEST}))
			});
		}
		None
	});
	let card = tick_until(scenario, |card| {
		card["task_plan"]["plan"]["entries"]["threadlist"]["execution"] == "finished"
	})
	.await;
	let _subnode_a: Uuid =
		serde_json::from_value(card["task_plan"]["cards"]["threadlist"].clone()).unwrap();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_front(call("task_plan_read", json!({})));
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_read").is_some())
		.await;
	let read = root_tool_result(&root, "task_plan_read").unwrap();
	let (result_thread, msg_id): (Uuid, Uuid) = read["plan"]["entries"]["threadlist"]["members"]
		.as_array()
		.unwrap_or_else(|| panic!("threadlist members missing: {read}"))
		.iter()
		.find_map(|m| {
			let msg = m["completion_message_id"].as_str()?;
			let thread = m["thread_id"].as_str()?;
			Some((thread.parse().unwrap(), msg.parse().unwrap()))
		})
		.unwrap_or_else(|| panic!("threadlist completion_message_id missing: {read}"));
	if let Some((id, bytes)) = file {
		use aidash_server::collaboration::models::ChannelAttachment;
		use reinhardt::db::{associations::ForeignKeyField, orm::Model};

		// This fixture has no Task Pod. Seed the source file before confirmation,
		// leaving admission, delivery and the recipient's reads to the worker.
		let attachment = ChannelAttachment {
			id,
			tenant: "acme".into(),
			thread: ForeignKeyField::new(),
			thread_id: result_thread,
			uploaded_by: "worker".into(),
			idempotency_key: id,
			filename: "manifest.txt".into(),
			media_type: "text/plain".into(),
			sha256: aidash_server::capabilities::objects::digest(bytes),
			size_bytes: bytes.len() as i64,
			position: 0,
			content: Some(bytes.to_vec()),
			object: ForeignKeyField::new(),
			object_id: None,
			width: None,
			height: None,
			duration_ms: None,
			wav_object: ForeignKeyField::new(),
			wav_object_id: None,
			wav_sha256: None,
			wav_size_bytes: None,
			message_key: Some(msg_id),
			planned_completion: None,
			description: None,
			deliverable_id: None,
		};
		let mut tx = scenario
			.runtime
			.store
			.pool
			.begin(&TEST_FIXTURE)
			.await
			.unwrap();
		ChannelAttachment::objects()
			.insert_with_executor(&mut *tx, &attachment)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	{
		let mut responses = scenario.responses.lock().unwrap();
		responses.push_front(call(
			"task_plan_confirm",
			json!({"task": "threadlist", "result": "manifest", "message": msg_id}),
		));
		responses.push_front(call(
			"capability_load",
			json!({"alias": "task_plan_confirm"}),
		));
	}
	let root = scenario
		.advance_until(|r| root_tool_result(r, "task_plan_confirm").is_some())
		.await;
	assert_eq!(
		root_tool_result(&root, "task_plan_confirm").unwrap()["version"],
		msg_id.to_string()
	);
	(result_thread, msg_id)
}

/// A dependent Entry Point reads the confirmed source, whose text carries
/// no recipient-specific exchange notice. The digest must precede any copy.
#[rstest::rstest]
#[tokio::test]
async fn a_confirmed_result_exposes_the_attachment_digest_to_the_receiving_entry(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let id = Uuid::new_v4();
	let bytes = b"volume-7,chapter-1";
	let (_, message) = confirm_manifest(&scenario, Some((id, bytes))).await;
	let receiver = doc(&["inspector"], json!([]), &["inspector"], &["inspector"]);
	append_ocrsource(&scenario, &receiver, message);
	let reads = vec![
		call("thread_read", json!({"kind":"message","id":message})),
		call(
			"thread_read",
			json!({"kind":"attachment","id":id,"representation":"metadata"}),
		),
	];
	script_participants(&scenario, vec![("inspector", reads)], vec![]);
	let metadata = || async {
		test_root(async |outside| scenario.runtime.store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
			.iter()
			.filter_map(|run| root_tool_result(run, "thread_read"))
			.find(|result| result["metadata"]["id"] == json!(id))
	};
	super::work_queue_items::tick_until_pred(&scenario, "confirmed file read", 80, || async {
		metadata().await.is_some()
	})
	.await;
	let result = metadata().await.unwrap();
	assert_eq!(
		result["metadata"],
		json!({
			"id": id,
			"filename": "manifest.txt",
			"media_type": "text/plain",
			"size_bytes": bytes.len(),
			"sha256": aidash_server::capabilities::objects::digest(bytes)
		}),
		"{result}"
	);
}

fn plan_input_key(message: Uuid) -> String {
	format!(
		"{}{message}",
		aidash_domain::run_input::CONFIRMED_PLAN_INPUT_PREFIX
	)
}

async fn run_ids_with_plan_input(
	scenario: &Scenario,
	subnode: Uuid,
	seat_prefix: &str,
	expected_key: &str,
) -> (usize, usize) {
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let rows: Vec<(String, Option<String>)> = sqlx::query_as(
		"SELECT t.title, ri.idempotency_key
		 FROM task_executions r
		 JOIN tasks t ON t.id = r.task_id
		 JOIN threads th ON th.id = t.thread_id
		 LEFT JOIN run_inputs ri ON ri.run_id = r.id AND ri.idempotency_key = $2
		 WHERE (t.thread_id = $1 OR th.card_thread_id = $1) AND t.title LIKE $3",
	)
	.bind(subnode)
	.bind(expected_key)
	.bind(seat_prefix)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let total = rows.len();
	let admitted = rows.iter().filter(|(_, key)| key.is_some()).count();
	(total, admitted)
}

/// The last result the Conductor read from `task_plan_apply`.
async fn second_apply_result(scenario: &Scenario) -> String {
	let root = scenario
		.advance_until(|r| {
			r.context
				.events()
				.filter(|e| {
					matches!(
						e,
						aidash_domain::context::ContextEvent::Tool { call, .. }
							if call.name == "task_plan_apply"
					)
				})
				.count() >= 2
		})
		.await;
	root_tool_result(&root, "task_plan_apply")
		.unwrap()
		.to_string()
}

/// The refusal names the Entry Point and the input, and nothing of the refused
/// Task stays in the plan.
async fn assert_entry_refused(scenario: &Scenario, applied: &str, message: Uuid) {
	let expected = format!("cannot read the confirmed result {message}.");
	assert!(
		applied.contains("entry_result_unreadable")
			&& applied.contains(&expected)
			&& applied.contains("scribe"),
		"expected explicit refusal {expected:?} naming scribe, got: {applied}"
	);
	assert!(
		!applied.contains(r#""forbidden""#),
		"must not return bare forbidden: {applied}"
	);
	let card = scenario.card().await;
	assert!(
		card["task_plan"]["plan"]["entries"]
			.get("ocrsource")
			.is_none(),
		"refused task must not persist: {card}"
	);
}

#[rstest::rstest]
#[case::sole_queued_entry(false)]
#[case::mixed_persistent_and_queued(true)]
#[tokio::test]
async fn dependent_task_plan_entry_with_queued_entry_point_admits_confirmed_inputs(
	#[case] mixed: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (_, msg_id) = confirm_threadlist_result(&scenario).await;
	let expected_key = plan_input_key(msg_id);
	append_ocrsource(
		&scenario,
		&ocrsource_topology(mixed, "research@1.0.0", 2),
		msg_id,
	);
	script_ocr_team(&scenario);
	let subnode = started_ocrsource(&scenario, &["fulltext"]).await;
	let _ = tick_until(&scenario, |card| {
		card["task_plan"]["plan"]["entries"]["ocrsource"]["execution"] == "finished"
	})
	.await;
	let (scribe_total, scribe_admitted) =
		run_ids_with_plan_input(&scenario, subnode, "fulltext/%/scribe", &expected_key).await;
	assert!(
		scribe_total >= 2,
		"expected both items dispatched, got {scribe_total}"
	);
	assert_eq!(
		scribe_admitted, scribe_total,
		"every queued entry point run must receive confirmed plan input {expected_key}"
	);
	let (reader_total, reader_admitted) =
		run_ids_with_plan_input(&scenario, subnode, "fulltext/%/reader", &expected_key).await;
	assert!(
		reader_total >= 2,
		"expected reader runs for both items, got {reader_total}"
	);
	assert_eq!(
		reader_admitted, 0,
		"non-entry queue member must not receive confirmed plan input directly"
	);
	if mixed {
		let (feeder_total, feeder_admitted) =
			run_ids_with_plan_input(&scenario, subnode, "feeder", &expected_key).await;
		assert_eq!(feeder_total, 1);
		assert_eq!(feeder_admitted, 1);
	}
}

/// A Duty script runs in the one persistent Entry Point, also when a Work Queue
/// member is named before it.
#[rstest::rstest]
#[tokio::test]
async fn a_script_starts_in_the_persistent_entry_point(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (_, msg_id) = confirm_threadlist_result(&scenario).await;
	let mut topology = ocrsource_topology(true, "research@1.0.0", 2);
	topology["entry_points"] = json!(["scribe", "feeder"]);
	append_ocrsource(&scenario, &topology, msg_id);
	script_ocr_team(&scenario);
	let subnode = started_ocrsource(&scenario, &["fulltext"]).await;
	let root = scenario.until(RunPhase::Waiting).await;

	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let started = authority
		.start_subnode_script(&scenario.runtime, &root, subnode, "script")
		.await
		.unwrap();
	drop(authority);

	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let feeder: Uuid = sqlx::query_scalar(
		"SELECT t.id FROM tasks t JOIN threads th ON th.id = t.thread_id
		 WHERE (t.thread_id = $1 OR th.card_thread_id = $1) AND t.title = 'feeder'",
	)
	.bind(subnode)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(started["task_id"], json!(feeder), "{started}");
}

/// The Subnode keeps its confirmed inputs when its Topology is applied again
/// without the plan, so an item that starts after that and after a restart
/// still works from the manifest (ADR 0260).
#[rstest::rstest]
#[tokio::test]
async fn a_deferred_item_reads_the_manifest_after_a_reapply_and_a_restart(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let mut scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (_, msg_id) = confirm_threadlist_result(&scenario).await;
	append_ocrsource(
		&scenario,
		&ocrsource_topology(false, "research@1.0.0", DEFERRED),
		msg_id,
	);
	script_manifest_readers(&scenario);
	let subnode = started_ocrsource(&scenario, &["fulltext"]).await;
	let root = scenario.until(RunPhase::Waiting).await;
	let before = thread_view(&scenario, subnode).await;
	let last = format!("item-{DEFERRED}");
	assert_eq!(
		work_queue_items::item_record(&before, "fulltext", &last)["status"],
		"pending",
		"{before}"
	);

	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let applied = authority
		.reapply_subnode(&scenario.runtime, &root, subnode, "reapply")
		.await
		.unwrap();
	assert_eq!(applied["revision"], 2, "{applied}");
	drop(authority);
	restart(&mut scenario, &fixture).await;

	drive_until(&scenario, scenario.thread, "the Task's end", |card| {
		card["task_plan"]["plan"]["entries"]["ocrsource"]["execution"] == "finished"
	})
	.await;
	let done = thread_view(&scenario, subnode).await;
	let record = work_queue_items::item_record(&done, "fulltext", &last);
	assert_eq!(record["revision"], 2, "{record}");
	for n in 1..=DEFERRED {
		let item = format!("item-{n}");
		let requests = first_requests(&scenario, "scribe", &item);
		let [request] = requests.as_slice() else {
			panic!("expected one scribe Run for {item}, got {}", requests.len());
		};
		assert_eq!(
			request.matches(MANIFEST).count(),
			1,
			"{item} must receive the manifest once: {request}"
		);
	}
	// What the collector was handed names the volume only if the scribes read the
	// manifest. Its own last answer is in no later request.
	let collected: String = scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.map(|request| request["messages"].to_string())
		.filter(|text| participant_id(text).as_deref() == Some("collector"))
		.collect();
	for n in 1..=DEFERRED {
		assert!(
			collected.contains(&format!("Verified item-{n} from volume-7.")),
			"item-{n} never reached the collector: {collected}"
		);
	}
}

/// An item runs with the revision its Item Task pinned: not with the one it was
/// queued under, and not with one applied while it runs, even when a restarted
/// server replaces the Participant that failed.
#[rstest::rstest]
#[tokio::test]
async fn an_item_keeps_the_revision_it_started_under_through_recovery(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (_, msg_id) = confirm_threadlist_result(&scenario).await;
	let mut topology = ocrsource_topology(false, "research@1.0.0", DEFERRED);
	topology["load_balancing"][0]["completion_criteria"] = json!("Follow edition one.");
	append_ocrsource(&scenario, &topology, msg_id);
	script_ocr_team(&scenario);
	let last = format!("item-{DEFERRED}");
	{
		// The deferred item's scribe fails its first Run.
		let mut guard = scenario.responder.lock().unwrap();
		let mut choose = guard.take().unwrap();
		let target = last.clone();
		let mut failed = false;
		*guard = Some(Box::new(move |request| {
			let messages = request["messages"].to_string();
			if !failed
				&& !judges(request)
				&& participant_id(&messages).as_deref() == Some("scribe")
				&& item_of(&messages) == Some(target.as_str())
			{
				failed = true;
				return (Some(http_failure(400, None)), None);
			}
			choose(request)
		}));
	}
	let subnode = started_ocrsource(&scenario, &["fulltext"]).await;
	scenario.until(RunPhase::Waiting).await;
	let queued = thread_view(&scenario, subnode).await;
	let record = work_queue_items::item_record(&queued, "fulltext", &last);
	assert_eq!(record["status"], "pending", "{record}");
	assert!(record["revision"].is_null(), "{record}");

	topology["load_balancing"][0]["completion_criteria"] = json!("Follow edition two.");
	topology["load_balancing"][0]["why"] = json!("Bulk OCR for edition two");
	edit_ocrsource(&scenario, &topology, msg_id, "edition-two").await;
	drive_until(&scenario, subnode, "the deferred item's start", |view| {
		work_queue_items::item_record(view, "fulltext", &last)["status"] == "running"
	})
	.await;
	assert!(
		first_requests(&scenario, "scribe", &last).is_empty(),
		"the third edition must arrive before the item's first turn"
	);
	topology["load_balancing"][0]["completion_criteria"] = json!("Follow edition three.");
	topology["load_balancing"][0]["why"] = json!("Bulk OCR for edition three");
	edit_ocrsource(&scenario, &topology, msg_id, "edition-three").await;
	restart(&mut scenario, &fixture).await;

	let done = drive_until(&scenario, subnode, "the queue's completion", |view| {
		work_queue_items::queue_summary(view, "fulltext")["completed"] == DEFERRED
	})
	.await;
	assert_eq!(done["topology"]["revision"], 3, "{done}");
	let record = work_queue_items::item_record(&done, "fulltext", &last);
	assert_eq!(record["revision"], 2, "{record}");
	let first = work_queue_items::item_record(&done, "fulltext", "item-1");
	assert_eq!(first["revision"], 1, "{first}");

	let runs = first_requests(&scenario, "scribe", &last);
	assert_eq!(runs.len(), 2, "the failed Run and its replacement");
	assert!(runs[1].contains("Replacement Participant:"), "{}", runs[1]);
	let verdicts: Vec<String> = scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.filter(|request| judges(request))
		.map(|request| request["messages"].to_string())
		.filter(|text| text.contains("Follow edition two."))
		.collect();
	assert!(
		!verdicts.is_empty(),
		"the item is judged by its own edition"
	);
	for text in runs.iter().chain(&verdicts) {
		assert!(text.contains("edition two"), "{text}");
		assert!(!text.contains("edition three"), "{text}");
	}
	for run in &runs {
		assert_eq!(run.matches(MANIFEST).count(), 1, "{run}");
	}
	let again = thread_view(&scenario, subnode).await;
	assert_eq!(
		work_queue_items::item_record(&again, "fulltext", &last),
		record,
		"replaying the Journal gives the same item"
	);
}

/// Change the running Task's Topology as the Conductor does, and keep the
/// accepted deliverable and input versions.
async fn edit_ocrsource(scenario: &Scenario, topology: &Value, manifest: Uuid, key: &str) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let root = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	let revision = scenario.card().await["task_plan"]["plan"]["revision"].clone();
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let edited = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			plan_change(&revision, "edit", ocrsource(topology, manifest)),
			key,
		)
		.await
		.unwrap();
	assert!(edited["revision"].is_number(), "{edited}");
}

#[rstest::rstest]
#[tokio::test]
async fn unauthorized_queued_entry_point_refused_without_bare_forbidden(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (result_thread, msg_id) = confirm_threadlist_result(&scenario).await;
	register_agents(&scenario, &[("blocked", json!({}))]).await;
	let f = &scenario.runtime;
	set_agent_policy(
		&f.store,
		&f.config.deployment,
		"blocked",
		Some(result_thread),
	)
	.await;
	append_ocrsource(
		&scenario,
		&ocrsource_topology(false, "blocked@1.0.0", 2),
		msg_id,
	);
	let applied = second_apply_result(&scenario).await;
	assert_entry_refused(&scenario, &applied, msg_id).await;
}

/// An External Agent has no subject of its own and reads as its requester
/// (ADR 0252 §1). So a queued one gets the confirmed result its requester can
/// read, whatever a policy says about a subject with the External Agent's name.
#[rstest::rstest]
#[case::no_policy_names_it(false)]
#[case::a_policy_denies_its_name(true)]
#[tokio::test]
async fn a_queued_external_agent_reads_the_confirmed_result_as_its_requester(
	#[case] denied_by_name: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (result_thread, msg_id) = confirm_threadlist_result(&scenario).await;
	let f = &scenario.runtime;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let (status, registered) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/registry",
		json!({
			"id": "claude-ext", "version": "1.0.0", "kind": "external_agent",
			"name": {"en": "Claude Ext"}, "description": {"en": "ACP external agent"},
			"config": {"harness": "claude_code", "model": "claude-sonnet-4-5", "guidance": "Assist"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node": address.node, "approvals": [{"entry": {"id": "claude-ext", "version": "1.0.0"}, "expected_revision": 0, "enabled": true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	if denied_by_name {
		set_agent_policy(
			&f.store,
			&f.config.deployment,
			"claude-ext",
			Some(result_thread),
		)
		.await;
	}
	let mut doc = ocrsource_topology(false, "claude-ext@1.0.0", 2);
	doc["participants"][0] = json!({
		"id": "scribe",
		"external_agent": "claude-ext@1.0.0",
		"why": "External queued entry"
	});
	append_ocrsource(&scenario, &doc, msg_id);
	let waiting = scenario
		.advance_until(|r| common::awaited_tool_call(r).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "task_plan_apply");
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	let card = tick_until(&scenario, |card| {
		card["task_plan"]["cards"]["ocrsource"].is_string()
	})
	.await;
	let subnode = serde_json::from_value(card["task_plan"]["cards"]["ocrsource"].clone()).unwrap();
	let expected_key = plan_input_key(msg_id);
	let worker = Harness {
		federation: f.clone(),
	};
	let mut started = (0, 0);
	for _ in 0..80 {
		started =
			run_ids_with_plan_input(&scenario, subnode, "fulltext/%/scribe", &expected_key).await;
		if started.0 == 2 {
			break;
		}
		tick(&worker).await;
	}
	assert_eq!(
		started,
		(2, 2),
		"each item starts with the confirmed result"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn revoked_queued_entry_point_blocked_on_deferred_dispatch(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (result_thread, msg_id) = confirm_threadlist_result(&scenario).await;
	register_agents(&scenario, &[("scribe-revoked", json!({}))]).await;
	let expected_key = plan_input_key(msg_id);
	append_ocrsource(
		&scenario,
		&ocrsource_topology(false, "scribe-revoked@1.0.0", DEFERRED),
		msg_id,
	);
	script_ocr_team(&scenario);
	revoke_at_last_verdict(&scenario, "scribe-revoked", result_thread, DEFERRED - 1);
	let subnode = started_ocrsource(&scenario, &["fulltext"]).await;
	let (before, admitted) =
		run_ids_with_plan_input(&scenario, subnode, "fulltext/%/scribe", &expected_key).await;
	assert_eq!((before, admitted), (DEFERRED - 1, DEFERRED - 1));
	drive_until(
		&scenario,
		subnode,
		"the started items' completion",
		|view| {
			let queue = work_queue_items::queue_summary(view, "fulltext");
			queue["running"] == 0 && queue["completed"] == before
		},
	)
	.await;
	aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
		&scenario.runtime,
		Utc::now(),
	)
	.await
	.unwrap();
	let view = thread_view(&scenario, subnode).await;
	let queue = work_queue_items::queue_summary(&view, "fulltext");
	assert_eq!(queue["pending"], 1, "{queue}");
	assert_eq!(queue["failed"], 0, "{queue}");
	let (total, admitted) =
		run_ids_with_plan_input(&scenario, subnode, "fulltext/%/scribe", &expected_key).await;
	assert_eq!(
		(total, admitted),
		(before, before),
		"a revoked queued Entry Point must not start its pending item"
	);
}

/// Two queues of one Card. The first in order loses its Entry Point's authority
/// with an item still pending, and the second keeps working through its items.
#[rstest::rstest]
#[tokio::test]
async fn a_queue_that_cannot_start_does_not_starve_its_sibling(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	const SIBLING: usize = DEFERRED + 1;
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let (result_thread, msg_id) = confirm_threadlist_result(&scenario).await;
	register_agents(&scenario, &[("scribe-revoked", json!({}))]).await;
	let topology = json!({
		"participants": [
			{"id": "scribe", "agent": "scribe-revoked@1.0.0", "why": "Transcribes pages"},
			{"id": "indexer", "agent": "research@1.0.0", "why": "Indexes pages"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Exit collector"}
		],
		"threads": [
			{"id": "text", "participants": ["scribe", "collector"], "writers": ["scribe", "collector"], "ask": [], "pass": [["scribe", "collector"]], "why": "Transcripts"},
			{"id": "index", "participants": ["indexer", "collector"], "writers": ["indexer", "collector"], "ask": [], "pass": [["indexer", "collector"]], "why": "Index entries"},
			{"id": "text-again", "participants": ["collector", "scribe"], "writers": ["collector", "scribe"], "ask": [], "pass": [["collector", "scribe"]], "back": [{"pair": ["collector", "scribe"], "rounds": 1}], "why": "Correct transcripts"},
			{"id": "index-again", "participants": ["collector", "indexer"], "writers": ["collector", "indexer"], "ask": [], "pass": [["collector", "indexer"]], "back": [{"pair": ["collector", "indexer"], "rounds": 1}], "why": "Correct entries"}
		],
		"load_balancing": [
			{"queue": "a-text", "members": ["scribe"], "source": {"items": ocr_items(DEFERRED)}, "completion_criteria": "Transcribe the item.", "why": "Bulk OCR"},
			{"queue": "b-index", "members": ["indexer"], "source": {"items": ocr_items(SIBLING)}, "completion_criteria": "Index the item.", "why": "Bulk index"}
		],
		"entry_points": ["scribe", "indexer"],
		"exit_points": ["collector"],
		"why_entry_exit": "Two queued entry points"
	});
	append_ocrsource(&scenario, &topology, msg_id);
	script_ocr_team(&scenario);
	revoke_at_last_verdict(&scenario, "scribe-revoked", result_thread, DEFERRED - 1);
	let subnode = started_ocrsource(&scenario, &["a-text", "b-index"]).await;

	let blocked = drive_until(&scenario, subnode, "the first queue's block", |view| {
		let queue = work_queue_items::queue_summary(view, "a-text");
		queue["running"] == 0 && queue["completed"] == DEFERRED - 1
	})
	.await;
	let sibling = work_queue_items::queue_summary(&blocked, "b-index");
	assert_ne!(
		sibling["pending"], 0,
		"the sibling must still have work to start: {sibling}"
	);
	let done = drive_until(&scenario, subnode, "the sibling's completion", |view| {
		work_queue_items::queue_summary(view, "b-index")["completed"] == SIBLING
	})
	.await;
	let queue = work_queue_items::queue_summary(&done, "a-text");
	assert_eq!(queue["pending"], 1, "{queue}");
	assert_eq!(queue["failed"], 0, "{queue}");
	let (total, _) = run_ids_with_plan_input(
		&scenario,
		subnode,
		"a-text/%/scribe",
		&plan_input_key(msg_id),
	)
	.await;
	assert_eq!(total, DEFERRED - 1);
}
