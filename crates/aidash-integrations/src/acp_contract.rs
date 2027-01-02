//! `acp/` is a workspace of its own and shares no type with the domain. These
//! tests compare what both sides say.
use aidash_domain::{
	AgentEngine, Notice, PeerWait, RunKind,
	agent_plugin::{self, Component, Finding, Outcome, PluginFile, Reason},
	external_agent::GATEWAY_HEADER,
	judgment::verdict::Verdict,
	task::{
		AgentRef,
		specialist::{NewSpecialist, WorkingSet},
	},
	tool::builtin::BuiltinTool,
};
use serde::Deserialize;
use serde_json::Value;

const PEER_SKILL: &str =
	include_str!("../acp/assets/aidash-shared-context/skills/shared-task-coordination/SKILL.md");
const JUDGE_SKILL: &str = include_str!("../acp/assets/goal-judge/SKILL.md");

#[test]
fn the_shared_context_package_loads_like_any_agent_plugin() {
	for skill in [PEER_SKILL, JUDGE_SKILL] {
		let files = [
			(
				"plugin.json",
				include_str!("../acp/assets/aidash-shared-context/plugin.json"),
			),
			(
				"mcp.json",
				include_str!("../acp/assets/aidash-shared-context/mcp.json"),
			),
			("skills/shared-task-coordination/SKILL.md", skill),
		]
		.map(|(path, text)| PluginFile {
			path: path.into(),
			bytes: text.into(),
		});
		let plugin = agent_plugin::load(&files).unwrap();
		// Only the Pod of an External Agent has `aidash-acp`.
		let unknown_program = Finding {
			component: Component::Server("aidash_coordination".into()),
			outcome: Outcome::Skipped,
			reason: Reason::UnsupportedCommand,
			detail: "aidash-acp".into(),
		};
		assert_eq!(plugin.findings, [unknown_program]);
		let name = serde_json::to_value(&plugin.manifest.name).unwrap();
		assert_eq!(name, "aidash-shared-context");
		assert_eq!(plugin.manifest.version.as_deref(), Some("1.0.0"));
		assert_eq!(plugin.skills.len(), 1);
	}
}

#[test]
fn the_bridge_offers_aidash_s_own_tools_and_a_judge_the_ones_it_may_use() {
	let tools: Vec<Value> =
		serde_json::from_str(include_str!("../acp/src/coordination/tools.json")).unwrap();
	let (mut judge, mut others) = (Vec::new(), Vec::new());
	for tool in &tools {
		let name = tool["name"].as_str().unwrap();
		match BuiltinTool::parse(name) {
			Some(tool) if tool.available_to(RunKind::GoalJudge) => judge.push(name),
			Some(_) => {}
			None => others.push(name),
		}
	}
	let expected: Vec<&str> =
		serde_json::from_str(include_str!("../acp/tests/fixtures/judge-tools.json")).unwrap();
	assert_eq!(judge, expected);
	// They run what a Workspace Connection or a Workspace Script defines.
	assert_eq!(others, ["connection_call", "script_invoke"]);
	let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
	assert!(names.contains(&"participant_list"));
	assert!(names.contains(&"peer_wait"));
}

#[test]
fn peer_wait_arguments_accepted_by_the_bridge_deserialize_into_domain_peer_wait() {
	let sample = serde_json::json!({
		"any_of": [
			{"kind": "reply", "message_id": "0190a5c0-0000-7000-8000-0000000000b1"},
			{"kind": "artifact", "artifact_id": "0190a5c0-0000-7000-8000-0000000000b2", "minimum_version": 2},
			{"kind": "message_from", "run_id": "0190a5c0-0000-7000-8000-0000000000c1"},
			{"kind": "mention"},
			{"kind": "claim_released", "claim_id": "0190a5c0-0000-7000-8000-0000000000d1", "claim_generation": 1},
			{"kind": "elapsed", "seconds": 30}
		],
		"timeout_seconds": 300
	});
	let parsed: PeerWait = serde_json::from_value(sample).unwrap();
	assert_eq!(parsed.any_of.len(), 6);
	assert_eq!(parsed.timeout_seconds, Some(300));
}

/// The bridge's schema of `specialist_create` is tested with the same arguments.
#[test]
fn the_specialists_the_bridge_is_tested_with_are_ones_aidash_can_create() {
	fn read(arguments: &Value, own: &AgentEngine) -> serde_json::Result<NewSpecialist> {
		let text = |name: &str| arguments[name].as_str().unwrap().to_owned();
		Ok(NewSpecialist {
			agent: AgentRef::deserialize(&arguments["agent"])?,
			name: text("name"),
			instructions: text("instructions"),
			engine: match arguments.get("engine") {
				Some(engine) => AgentEngine::deserialize(engine)?,
				None => own.clone(),
			},
			uses: WorkingSet::deserialize(&arguments["uses"])?,
		})
	}
	let own = AgentEngine::InternalModel {
		model_id: uuid::Uuid::from_u128(1),
	};
	let arguments: Value =
		serde_json::from_str(include_str!("../acp/tests/fixtures/specialists.json")).unwrap();
	let accepted = arguments["accepted"].as_array().unwrap();
	let created: Vec<_> = accepted
		.iter()
		.map(|arguments| read(arguments, &own).unwrap())
		.collect();
	assert_eq!(created[0].engine, own);
	assert_eq!(created[1].uses.connections.len(), 1);
	assert_ne!(created[2].engine, own);
	for refused in arguments["refused"].as_array().unwrap() {
		assert!(read(refused, &own).is_err(), "{refused}");
	}
}

#[test]
fn the_notices_the_bridge_is_tested_with_are_real_ones() {
	let sent: Value =
		serde_json::from_str(include_str!("../acp/tests/fixtures/notices.json")).unwrap();
	let notices: Vec<Notice> = serde_json::from_value(sent.clone()).unwrap();
	assert_eq!(serde_json::to_value(notices).unwrap(), sent);
}

#[test]
fn the_agent_side_knows_the_header_of_the_gateway_s_token() {
	let source = include_str!("../acp/src/gateway.rs");
	assert!(source.contains(&format!("TOKEN_HEADER: &str = \"{GATEWAY_HEADER}\"")));
}

#[test]
fn every_verdict_in_the_judge_s_skill_is_one_aidash_accepts() {
	let examples: Vec<_> = JUDGE_SKILL
		.split("```json\n")
		.skip(1)
		.map(|rest| rest.split_once("```").unwrap().0)
		.collect();
	assert_eq!(examples.len(), 3);
	for example in examples {
		Verdict::parse(example).unwrap();
	}
}
