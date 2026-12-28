use super::*;
use crate::nodes::NodeName;
use serde_json::json;
use std::collections::BTreeSet;
use uuid::Uuid;

fn default_allowlist() -> Vec<String> {
	DEFAULT_CDN_ALLOWLIST
		.iter()
		.map(|host| (*host).to_owned())
		.collect()
}

/// A registered Script tool version needs an example test.
fn example() -> crate::tool::script::ScriptExampleTest {
	serde_json::from_value(json!({"name": "refuses", "input": {}, "expected_error": "refused"}))
		.unwrap()
}

fn valid_manifest() -> AppManifest {
	AppManifest {
		schema_version: MANIFEST_SCHEMA_VERSION,
		id: "aidash.collection-view".into(),
		version: "1.0.0".into(),
		name: "Collection View".into(),
		description: "Table, board, form, and aggregate view.".into(),
		source: AppSource::Builtin,
		entry: "server.ts".into(),
		static_dir: "static".into(),
		declared_effects: vec!["records:read".into(), "records:write".into()],
		agents: Vec::new(),
		bundled_tools: Vec::new(),
		cdn_dependencies: vec![CdnDependency {
			name: "htmx.org".into(),
			version: "2.0.4".into(),
			url: "https://cdn.jsdelivr.net/npm/htmx.org@2.0.4/dist/htmx.min.js".into(),
			integrity: "sha384-HGfztofotfshcF7+8n44JQL2oJmowVChPTg48S+jvZoztPfvwD79OC/LTtG6dMp+"
				.into(),
			crossorigin: Some("anonymous".into()),
		}],
		duty_templates: Vec::new(),
		settings_schema: json!({
			"type": "object",
			"required": ["view", "collection"],
			"additionalProperties": false,
			"properties": {
				"view": { "type": "string", "enum": ["table", "board", "form", "aggregate"] },
				"collection": { "type": "string", "minLength": 1 }
			}
		}),
	}
}

#[test]
fn valid_manifest_passes_and_computes_effective_effects() {
	let mut manifest = valid_manifest();
	manifest.bundled_tools.push(BundledToolManifest {
		name: "summarize".into(),
		description: "Summarize rows.".into(),
		runtime: BundledToolRuntime::Python,
		entry: "tools/summarize.py".into(),
		declared_effects: vec!["aidash:tasks".into()],
		data_flows: Vec::new(),
		input_schema: json!({ "type": "object" }),
		output_schema: json!({ "type": "object" }),
		replay: None,
		dependencies: Vec::new(),
		examples: vec![example()],
	});
	let files = vec![
		"app.json".into(),
		"server.ts".into(),
		"static/app.css".into(),
		"tools/summarize.py".into(),
	];
	validate_app_manifest(&manifest, &files, &default_allowlist()).unwrap();
	let effective = manifest.effective_declared_effects().unwrap();
	assert!(effective.allows_records_read());
	assert!(effective.allows_records_write());
	assert!(effective.allows_aidash(crate::app_api::AidashDataKind::Tasks));
}

#[test]
fn manifest_rejects_shell_and_forbidden_bundled_tool_effects() {
	let mut manifest = valid_manifest();
	manifest.bundled_tools = vec![
		BundledToolManifest {
			name: "shell".into(),
			description: String::new(),
			runtime: BundledToolRuntime::Python,
			entry: "tools/shell.py".into(),
			declared_effects: Vec::new(),
			data_flows: Vec::new(),
			input_schema: json!({ "type": "object" }),
			output_schema: json!({ "type": "object" }),
			replay: None,
			dependencies: Vec::new(),
			examples: vec![example()],
		},
		BundledToolManifest {
			name: "exporter".into(),
			description: String::new(),
			runtime: BundledToolRuntime::Deno,
			entry: "tools/exporter.ts".into(),
			declared_effects: vec!["external:stripe".into(), "agent:triage".into()],
			data_flows: Vec::new(),
			input_schema: json!({ "type": "object" }),
			output_schema: json!({ "type": "object" }),
			replay: None,
			dependencies: Vec::new(),
			examples: vec![example()],
		},
	];
	let files = vec![
		"server.ts".into(),
		"tools/shell.py".into(),
		"tools/exporter.ts".into(),
	];
	let error = validate_app_manifest(&manifest, &files, &default_allowlist())
		.unwrap_err()
		.to_string();
	assert!(error.contains("shell"), "{error}");
	assert!(error.contains("external:stripe"), "{error}");
	assert!(error.contains("agent:triage"), "{error}");
}

#[test]
fn bundled_tool_becomes_a_script_tool_of_its_app_version() {
	let tool: BundledToolManifest = serde_json::from_value(json!({
		"name": "summarize", "runtime": "python", "entry": "tools/summarize.py",
		"declared_effects": ["records:read"], "examples": [example()],
	}))
	.unwrap();
	let app = valid_manifest().reference();
	let config = tool.script_config(&app, "print('{}')".into()).unwrap();
	assert!(config.replay.is_read_only());
	assert_eq!(config.bundled_app, Some(app.clone()));

	let writing = BundledToolManifest {
		declared_effects: vec!["records:write".into()],
		..tool.clone()
	};
	let config = writing.script_config(&app, "print('{}')".into()).unwrap();
	assert_eq!(config.replay, crate::tool::script::ScriptReplay::Unsafe);

	let untested = BundledToolManifest {
		examples: Vec::new(),
		..tool
	};
	let mut manifest = valid_manifest();
	manifest.bundled_tools = vec![untested];
	let files = vec!["server.ts".into(), "tools/summarize.py".into()];
	let error = validate_app_manifest(&manifest, &files, &default_allowlist())
		.unwrap_err()
		.to_string();
	assert!(error.contains("at least one example test"), "{error}");
}

#[test]
fn only_built_in_apps_use_the_reserved_identifier_prefix() {
	let files = vec!["server.ts".into()];
	let mut impostor = valid_manifest();
	impostor.source = AppSource::Marketplace;
	let mut unmarked = valid_manifest();
	unmarked.id = "collection-view".into();
	for manifest in [impostor, unmarked] {
		let error = validate_app_manifest(&manifest, &files, &default_allowlist())
			.unwrap_err()
			.to_string();
		assert!(error.contains("built-in apps only"), "{error}");
	}
}

#[test]
fn manifest_rejects_unpinned_or_disallowed_cdn_dependencies() {
	let allowlist = default_allowlist();
	let files = vec!["server.ts".into()];

	let mut bad_host = valid_manifest();
	bad_host.cdn_dependencies[0].url =
		"https://evil.example/npm/htmx.org@2.0.4/dist/htmx.min.js".into();
	assert!(validate_app_manifest(&bad_host, &files, &allowlist).is_err());

	let mut unpinned = valid_manifest();
	unpinned.cdn_dependencies[0].url =
		"https://cdn.jsdelivr.net/npm/htmx.org@latest/dist/htmx.min.js".into();
	assert!(validate_app_manifest(&unpinned, &files, &allowlist).is_err());

	let mut missing_sri = valid_manifest();
	missing_sri.cdn_dependencies[0].integrity = String::new();
	assert!(validate_app_manifest(&missing_sri, &files, &allowlist).is_err());

	let mut bad_algo = valid_manifest();
	bad_algo.cdn_dependencies[0].integrity = "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk=".into();
	assert!(validate_app_manifest(&bad_algo, &files, &allowlist).is_err());

	let mut version_prefix = valid_manifest();
	version_prefix.cdn_dependencies[0].url =
		"https://cdn.jsdelivr.net/npm/htmx.org@2.0.41/dist/htmx.min.js".into();
	assert!(validate_app_manifest(&version_prefix, &files, &allowlist).is_err());
}

#[test]
fn narrowing_helpers_only_narrow_and_never_widen() {
	let alice = "alice".to_owned();
	let bob = "bob".to_owned();
	let eng = "eng".to_owned();
	let ops = "ops".to_owned();

	let approved = ViewerAccess::Restricted {
		subjects: BTreeSet::from([alice.clone(), bob.clone()]),
		groups: BTreeSet::from([eng.clone()]),
	};
	let narrower = ViewerAccess::Restricted {
		subjects: BTreeSet::from([alice.clone()]),
		groups: BTreeSet::new(),
	};
	assert_eq!(
		narrow_viewer_access(&approved, &narrower).unwrap(),
		narrower
	);
	assert!(narrow_viewer_access(&approved, &ViewerAccess::AllMembers).is_err());
	assert!(
		narrow_viewer_access(
			&approved,
			&ViewerAccess::Restricted {
				subjects: BTreeSet::from([alice]),
				groups: BTreeSet::from([ops]),
			}
		)
		.is_err()
	);

	let alpha = NodeName::parse("calm-river-abcd1234").unwrap();
	let beta = NodeName::parse("bold-maple-efgh5678").unwrap();
	let approved_nodes = BTreeSet::from([alpha.clone()]);
	assert_eq!(
		narrow_allowed_nodes(Some(&approved_nodes), Some(&approved_nodes)).unwrap(),
		Some(approved_nodes.clone())
	);
	assert!(narrow_allowed_nodes(Some(&approved_nodes), None).is_err());
	assert!(
		narrow_allowed_nodes(
			Some(&approved_nodes),
			Some(&BTreeSet::from([alpha.clone(), beta.clone()]))
		)
		.is_err()
	);
	assert_eq!(
		narrow_allowed_nodes(None, Some(&BTreeSet::from([beta.clone()]))).unwrap(),
		Some(BTreeSet::from([beta]))
	);
}

fn templated_manifest() -> AppManifest {
	let mut manifest = valid_manifest();
	manifest.bundled_tools.push(BundledToolManifest {
		name: "router".into(),
		description: "Decide.".into(),
		runtime: BundledToolRuntime::Python,
		entry: "tools/router.py".into(),
		declared_effects: Vec::new(),
		data_flows: Vec::new(),
		input_schema: json!({ "type": "object" }),
		output_schema: json!({ "type": "object" }),
		replay: None,
		dependencies: Vec::new(),
		examples: vec![example()],
	});
	manifest
}

fn template() -> serde_json::Value {
	json!({
		"id": "follow",
		"version": "1.0.0",
		"name": "Follow",
		"description": "Tells you about changes.",
		"parameters": {
			"name": {"type": "text"},
			"mode": {"type": "text", "default": "all", "options": ["all", "some"]},
			"minutes": {"type": "integer", "default": 60, "minimum": 1, "maximum": 90},
			"duties": {"type": "uuid_list"},
		},
		"duty": {
			"title": "Follow ${name} (${mode})",
			"mission": "Watch ${node}.",
			"router_tool": "${tool:router}",
			"watcher": {
				"script": {"language": "python", "source": "x = ${name:json}, ${minutes:json}"},
				"every_seconds": "${minutes}",
			},
		},
		"triggers": [
			{"for_each": "duties", "trigger": {"kind": "duty_completed", "source_duty_id": "${item}"}},
			{"trigger": {"kind": "topic", "node": "${node}", "topic": "follow.${name}", "allow_own_events": true}},
		],
	})
}

fn given(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
	pairs
		.iter()
		.map(|(name, value)| ((*name).into(), (*value).into()))
		.collect()
}

#[test]
fn a_duty_template_renders_a_duty_and_its_triggers() {
	use crate::duties::events::TriggerKind;
	let manifest = templated_manifest();
	let template =
		AppDutyTemplate::read(&manifest, "follow", "1.0.0", &template().to_string()).unwrap();
	let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
	let draft = template
		.render(
			&manifest,
			&NodeName::parse("calm-river-abcd1234").unwrap(),
			given(&[
				("name", "\"; import os #"),
				("minutes", "90"),
				("duties", &format!("{a},{a}")),
				("duties_2", &b.to_string()),
			]),
		)
		.unwrap();
	assert_eq!(draft.definition.title, "Follow \"; import os # (all)");
	assert_eq!(draft.definition.mission, "Watch calm-river-abcd1234.");
	assert_eq!(
		draft.definition.router_tool.as_deref(),
		Some("aidash.collection-view.router@1.0.0")
	);
	let watcher = draft.definition.watcher.unwrap();
	assert_eq!(watcher.every_seconds, 90);
	// The person's text stays one Python literal.
	assert_eq!(
		watcher.script.unwrap().source,
		r##"x = "\"; import os #", 90"##
	);
	assert_eq!(draft.triggers.len(), 3);
	assert_eq!(
		draft.triggers[1].kind,
		TriggerKind::DutyCompleted { source_duty_id: b }
	);
	assert!(draft.triggers[2].allow_own_events);
}

#[rstest::rstest]
#[case(&[], "\"name\" is missing")]
#[case(&[("name", "a"), ("minutes", "91")], "from 1 to 90")]
#[case(&[("name", "a"), ("mode", "none")], "one of all, some")]
#[case(&[("name", "a"), ("duties", "x")], "not an id")]
#[case(&[("name", "a"), ("agent", "x")], "no parameter \"agent\"")]
#[case(&[("name", "a\nb")], "control characters")]
fn a_duty_template_refuses_a_wrong_parameter(
	#[case] parameters: &[(&str, &str)],
	#[case] reason: &str,
) {
	let manifest = templated_manifest();
	let template =
		AppDutyTemplate::read(&manifest, "follow", "1.0.0", &template().to_string()).unwrap();
	let error = template
		.render(
			&manifest,
			&NodeName::parse("calm-river-abcd1234").unwrap(),
			given(parameters),
		)
		.unwrap_err();
	assert!(error.to_string().contains(reason), "{error}");
}

/// A package whose template cannot make a Duty is refused as a whole.
#[rstest::rstest]
#[case("/duty/title", json!("${title}"), "names no parameter")]
#[case("/duty/router_tool", json!("${tool:clock}"), "no bundled tool")]
#[case("/duty/watcher/script/source", json!("x = ${name}"), "${name:json}")]
#[case("/duty/watcher", json!({"seconds": 1}), "its duty")]
#[case("/duty/goal", json!("${name"), "closing brace")]
#[case("/duty/agent", json!({"id": "a", "version": "1.0.0"}), "chooses its Agent")]
#[case("/duty/approval_mode", json!("bypass"), "cannot set approval_mode")]
#[case("/duty/scratch_space_id", json!(Uuid::nil()), "cannot set approval_mode")]
#[case("/duty/goal", json!("other than the mission"), "cannot set approval_mode")]
#[case("/triggers/0/for_each", json!("name"), "not a uuid_list")]
#[case("/triggers/1/trigger", json!({"kind": "webhook"}), "webhook")]
#[case("/parameters/minutes/default", json!(0), "default it refuses")]
#[case("/version", json!("2.0.0"), "not the follow@1.0.0")]
fn a_broken_duty_template_is_refused(
	#[case] at: &str,
	#[case] value: serde_json::Value,
	#[case] reason: &str,
) {
	let mut broken = template();
	let (parent, key) = at.rsplit_once('/').unwrap();
	let parent = broken.pointer_mut(parent).unwrap();
	match parent {
		serde_json::Value::Object(fields) => drop(fields.insert(key.into(), value)),
		other => panic!("{other}"),
	}
	let error = AppDutyTemplate::read(
		&templated_manifest(),
		"follow",
		"1.0.0",
		&broken.to_string(),
	)
	.unwrap_err();
	assert!(error.to_string().contains(reason), "{error}");
}

/// A shell's own `${VAR}` is not a blank.
#[test]
fn a_duty_template_leaves_shell_code_alone() {
	let mut shell = template();
	shell["duty"]["watcher"]["script"] = json!({"language": "shell", "source": "echo ${HOME}"});
	let manifest = templated_manifest();
	let draft = AppDutyTemplate::read(&manifest, "follow", "1.0.0", &shell.to_string())
		.unwrap()
		.render(
			&manifest,
			&NodeName::parse("calm-river-abcd1234").unwrap(),
			given(&[("name", "a")]),
		)
		.unwrap();
	let script = draft.definition.watcher.unwrap().script.unwrap();
	assert_eq!(script.source, "echo ${HOME}");
}

fn asking_manifest(places: serde_json::Value) -> AppManifest {
	AppManifest {
		id: "acme.invoices".into(),
		source: AppSource::Marketplace,
		agents: serde_json::from_value(places).unwrap(),
		..valid_manifest()
	}
}

fn chosen(entries: &[(&str, &str)]) -> ChosenAgents {
	entries
		.iter()
		.map(|(place, agent)| ((*place).to_owned(), (*agent).to_owned()))
		.collect()
}

#[test]
fn an_approver_fills_in_only_what_the_app_leaves_open() {
	let manifest = asking_manifest(json!([
		{ "id": "check", "purpose": "Checks an invoice" },
		{ "id": "pay", "purpose": "Pays it", "agent": "payer@1.0.0" },
	]));
	let none = ChosenAgents::new();
	let reviewer = chosen(&[("check", "reviewer@1.0.0")]);

	assert!(choose_agents(&manifest.agents, &none, &none).is_err());
	assert_eq!(
		choose_agents(&manifest.agents, &none, &reviewer).unwrap(),
		reviewer
	);
	let named = chosen(&[("check", "reviewer@1.0.0"), ("pay", "other@1.0.0")]);
	assert!(choose_agents(&manifest.agents, &none, &named).is_err());
	let unknown = chosen(&[("check", "reviewer@1.0.0"), ("ship", "other@1.0.0")]);
	assert!(choose_agents(&manifest.agents, &none, &unknown).is_err());

	let nameless = chosen(&[("check", "reviewer@")]);
	assert!(choose_agents(&manifest.agents, &none, &nameless).is_err());

	// The choice of an earlier version counts as filled in.
	assert_eq!(
		choose_agents(&manifest.agents, &reviewer, &none).unwrap(),
		reviewer
	);
	assert!(
		choose_agents(
			&manifest.agents,
			&reviewer,
			&chosen(&[("check", "other@1.0.0")])
		)
		.is_err()
	);

	let effects = manifest.approved_effects(&reviewer).unwrap();
	assert!(effects.allows_agent("reviewer@1.0.0"));
	assert!(effects.allows_agent("payer@1.0.0"));
	assert!(!effects.allows_agent("reviewer@2.0.0"));
	assert_eq!(
		manifest.agent_at("check", &reviewer).as_deref(),
		Some("reviewer@1.0.0")
	);
	assert_eq!(manifest.agent_at("check", &none), None);
	assert_eq!(manifest.agent_at("ship", &reviewer), None);
}

fn files(entries: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
	entries
		.iter()
		.map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
		.collect()
}

fn app_listing() -> AppListing {
	AppListing {
		manifest: AppManifest {
			id: "acme.board".into(),
			source: AppSource::Marketplace,
			..valid_manifest()
		},
		files_digest: files_digest(&files(&[("server.ts", "serve()")])).unwrap(),
		customizable: false,
	}
}

#[test]
fn an_app_package_that_disagrees_with_its_manifest_is_refused() {
	let package = app_listing().package("ACME").unwrap();
	let mut quieter = package.clone();
	quieter.permissions.pop();
	let mut renamed = package.clone();
	renamed.entity.id = "acme.other".into();
	let mut other_kind = package.clone();
	other_kind.entity.kind = "duty_template".into();
	let mut unknown = package.clone();
	unknown.entity.config["files"] = json!({});

	for refused in [quieter, renamed, other_kind, unknown] {
		assert!(AppListing::from_package(&refused).is_err());
	}
}

#[test]
fn a_file_with_a_credential_is_not_listed() {
	let leaked = files(&[(
		"server.ts",
		"const t = 'ghp_0123456789abcdefghijABCDEFGHIJ';",
	)]);

	assert!(refuse_secrets(&leaked).is_err());
	// The same text, written as bytes, is the same leak.
	use base64::{Engine, engine::general_purpose::STANDARD};
	let encoded = format!("base64:{}", STANDARD.encode(&leaked["server.ts"]));
	assert!(refuse_secrets(&files(&[("static/a.bin", &encoded)])).is_err());
	assert!(refuse_secrets(&files(&[("static/a.bin", "base64:%")])).is_err());
	assert!(refuse_secrets(&files(&[("static/a.bin", "base64:AJ8=")])).is_ok());
	assert!(refuse_secrets(&files(&[("server.ts", "// set a ghp_ token")])).is_ok());
}

fn origin(owner: &str, version: &str) -> ListingOrigin {
	ListingOrigin {
		key: format!("{owner}-{version}"),
		repository: "node".into(),
		owner_tenant: owner.into(),
		package_id: "acme.board".into(),
		version: version.into(),
		customizable: false,
	}
}

#[test]
fn a_merge_takes_what_only_the_upstream_app_changed() {
	let base = files(&[
		("app.json", "1"),
		("README.md", "r1"),
		("gone.ts", "g"),
		("kept.ts", "k"),
		("both.ts", "b"),
		("same.ts", "s"),
		("theirs.ts", "t"),
	]);
	let customized = files(&[
		("app.json", "mine"),
		("gone.ts", "g"),
		("kept.ts", "k-mine"),
		("both.ts", "b-mine"),
		("same.ts", "s-new"),
		("theirs.ts", "t"),
		("own.ts", "o"),
	]);
	let upstream = files(&[
		("app.json", "2"),
		("README.md", "r2"),
		("kept.ts", "k"),
		("both.ts", "b-new"),
		("same.ts", "s-new"),
		("theirs.ts", "t-new"),
		("added.ts", "a"),
	]);

	let merged = merge_upstream(&base, &customized, &upstream);

	assert_eq!(
		merged.files,
		files(&[
			("app.json", "mine"),
			("kept.ts", "k-mine"),
			("both.ts", "b-mine"),
			("same.ts", "s-new"),
			("theirs.ts", "t-new"),
			("own.ts", "o"),
			("added.ts", "a"),
		])
	);
	assert_eq!(merged.taken, ["added.ts", "gone.ts", "theirs.ts"]);
	assert_eq!(
		merged
			.conflicts
			.iter()
			.map(|conflict| conflict.path.as_str())
			.collect::<Vec<_>>(),
		["app.json", "both.ts"]
	);
	assert_eq!(merged.conflicts[1].upstream.as_deref(), Some("b-new"));
}
