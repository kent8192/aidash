//! Search, version choice and stored forms of Registry entries.
use super::*;
use serde_json::json;

fn agent() -> Entry {
	serde_json::from_value(json!({
		"id": "analyst", "version": "1.0.0", "kind": "agent",
		"name": {"en": "Analyst", "ja": "分析担当"}, "description": {"en": "Reads SALES data"},
		"capabilities": ["charts"], "tags": ["finance"], "languages": ["ja-JP"],
		"config": {
			"model": {"id": "fast-model", "version": "1.0.0"},
			"prompt_cache": "explicit",
			"bindings": [
				{"kind": "tool", "target": {"id": "lookup", "version": "1.0.0"}},
				{"kind": "skill", "target": {"id": "forecast", "version": "1.0.0"}}
			]
		}
	}))
	.unwrap()
}

#[test]
fn every_search_field_must_match_the_entry() {
	let entry = agent();
	assert!(Search::default().matches(&entry));
	for (field, hit, miss) in [
		("kind", "agent", "tool"),
		("capability", "charts", "Charts"),
		("language", "JA-jp", "ja"),
		("tag", "finance", "sales"),
		("model", "fast-model", "slow-model"),
		// A Tool Binding with the same id is not a Skill.
		("skill", "forecast", "lookup"),
		("query", "sales", "weather"),
		("query", "分析", "予測"),
		("query", "ANALY", "analyse"),
	] {
		let search = |value: &str| -> Search {
			serde_json::from_value(json!({"kind": "agent", field: value})).unwrap()
		};
		assert!(search(hit).matches(&entry), "{field}={hit}");
		assert!(!search(miss).matches(&entry), "{field}={miss}");
	}
}

#[test]
fn a_copied_agent_drops_only_the_retired_explicit_cache_choice() {
	let mut copied = agent();
	assert!(copied.says_explicit_prompt_cache());
	copied.omit_explicit_prompt_cache();
	assert!(copied.config.get("prompt_cache").is_none());
	assert_eq!(copied.config["model"], agent().config["model"]);

	let mut off = agent();
	off.config["prompt_cache"] = json!("off");
	off.omit_explicit_prompt_cache();
	assert_eq!(off.config["prompt_cache"], "off");
}

#[test]
fn implicit_selection_orders_stable_versions_by_precedence() {
	assert_eq!(
		newest_stable([
			"1.9.0",
			"2.0.0-rc.1",
			"1.10.0",
			"latest",
			"1.10.0+b",
			"1.10.0+a"
		]),
		["1.10.0+b", "1.10.0+a", "1.10.0", "1.9.0"]
	);
}

#[test]
fn a_skill_file_counts_decoded_bytes_within_its_limit() {
	let file = |content: &str, encoding: Option<&str>| SkillFile {
		path: "a.bin".into(),
		content: content.into(),
		encoding: encoding.map(str::to_owned),
	};
	assert_eq!(file("日本", None).byte_len().unwrap(), 6);
	assert_eq!(file("abc", Some("utf8")).byte_len().unwrap(), 3);
	assert_eq!(file("AAEC", Some("base64")).byte_len().unwrap(), 3);
	for (file, message) in [
		(file("*", Some("base64")), "invalid base64"),
		(file("a", Some("gzip")), "unsupported encoding"),
		(file(&"x".repeat(350_001), None), "file size limit"),
	] {
		let refused = file.byte_len().unwrap_err().to_string();
		assert!(refused.contains(message), "{refused}");
		assert!(refused.contains("a.bin"));
	}
}

#[test]
fn a_stored_agent_config_is_checked_and_uses_the_binding_schema() {
	let stored = json!({
		"model": {"id": "model", "version": "1.0.0"},
		"instructions": "Work.", "exposure": {"version": "deferred@1"}
	});
	let config = AgentConfig::from_stored(stored.clone()).unwrap();
	assert_eq!(config.instructions, "Work.");
	let mut silent = stored;
	silent["instructions"] = json!(" ");
	assert!(AgentConfig::from_stored(silent).is_err());
	assert_eq!(AgentConfig::schema_name(), "AgentConfig");
	assert_eq!(
		schemars::schema_for!(AgentConfig).get("properties"),
		schemars::schema_for!(bindings::AgentBindings).get("properties")
	);
}
