use super::*;
use crate::{agent_plugin::fixtures::reference_with_servers, exposure::BindingExposure};
use rstest::rstest;

fn remote(name: &str) -> Value {
	json!({"type": "streamable-http", "url": format!("https://{name}.example.com/mcp")})
}

fn plugin_with(name: &str, servers: &[&str]) -> AgentPluginRef {
	let servers: serde_json::Map<String, Value> = servers
		.iter()
		.map(|server| ((*server).to_owned(), remote(server)))
		.collect();
	reference_with_servers(name, Value::Object(servers))
}

fn acme() -> AgentPluginRef {
	plugin_with("acme-tools", &["docs"])
}

fn schema() -> Value {
	json!({"type": "object", "properties": {"q": {"type": "string"}}})
}

fn tool(name: &str) -> ListedTool {
	ListedTool {
		name: name.to_owned(),
		description: Some(format!("Does {name}.")),
		input_schema: schema(),
	}
}

fn tools(names: &[&str]) -> Listing {
	Listing::Listed(names.iter().map(|name| tool(name)).collect())
}

fn key(plugin: &AgentPluginRef, server: &str) -> (PluginName, ServerName) {
	(plugin.name.clone(), server_name(server))
}

type Listings = BTreeMap<(PluginName, ServerName), Listing>;

fn listings(entries: &[(&AgentPluginRef, &str, Listing)]) -> Listings {
	entries
		.iter()
		.map(|(plugin, server, listing)| (key(plugin, server), listing.clone()))
		.collect()
}

fn choose(plugin: &AgentPluginRef, server: &str, settings: ServerSettings) -> PluginSettings {
	BTreeMap::from([(
		plugin.name.clone(),
		BTreeMap::from([(server_name(server), settings)]),
	)])
}

fn run(plugins: &[AgentPluginRef], settings: &PluginSettings, listed: &Listings) -> PluginTools {
	pin(plugins, settings, listed, &BTreeSet::new())
}

fn pinned_names(pinned: &PluginTools) -> Vec<(String, String, Vec<&str>)> {
	pinned
		.servers
		.iter()
		.map(|server| {
			(
				server.plugin.to_string(),
				server.server.to_string(),
				server.tools.iter().map(|tool| tool.name.as_str()).collect(),
			)
		})
		.collect()
}

fn finding(
	plugin: &AgentPluginRef,
	server: &str,
	outcome: Outcome,
	reason: Reason,
	detail: &str,
) -> PluginFinding {
	PluginFinding {
		connection: None,
		plugin: plugin.name.clone(),
		finding: Finding {
			component: Component::Server(server.to_owned()),
			outcome,
			reason,
			detail: detail.to_owned(),
		},
	}
}

fn reasons(pinned: &PluginTools) -> Vec<Reason> {
	pinned
		.findings
		.iter()
		.map(|finding| finding.finding.reason)
		.collect()
}

#[test]
fn a_listed_server_pins_each_tool_with_its_alias_digest_and_description() {
	let plugin = acme();
	let listed = listings(&[(&plugin, "docs", tools(&["search"]))]);

	let pinned = run(
		std::slice::from_ref(&plugin),
		&PluginSettings::new(),
		&listed,
	);

	assert!(pinned.findings.is_empty());
	assert_eq!(
		pinned.servers,
		[PinnedServer {
			plugin: plugin.name.clone(),
			digest: plugin.digest.clone(),
			server: server_name("docs"),
			tools: vec![PinnedTool {
				name: "search".into(),
				alias: "acme-tools__docs__search".into(),
				description: "Does search.".into(),
				input_schema: schema(),
				schema_digest: schema_digest(&schema()),
				read_only: false,
				eager: false,
			}],
		}]
	);
}

#[test]
fn the_schema_digest_ignores_how_the_server_ordered_the_keys() {
	let one = json!({"type": "object", "properties": {"a": {}, "b": {}}});
	let other: Value =
		serde_json::from_str(r#"{"properties": {"b": {}, "a": {}}, "type": "object"}"#).unwrap();

	assert_eq!(schema_digest(&one), schema_digest(&other));
	assert_ne!(schema_digest(&one), schema_digest(&schema()));
}

#[test]
fn servers_pin_in_plugin_order_then_server_key_order() {
	let first = plugin_with("zeta-tools", &["beta", "alpha"]);
	let second = plugin_with("acme-tools", &["gamma"]);
	let listed = listings(&[
		(&first, "alpha", tools(&["b", "a"])),
		(&first, "beta", tools(&["c"])),
		(&second, "gamma", tools(&["d"])),
	]);

	let pinned = run(&[first, second], &PluginSettings::new(), &listed);

	assert_eq!(
		pinned_names(&pinned),
		[
			("zeta-tools".into(), "alpha".into(), vec!["a", "b"]),
			("zeta-tools".into(), "beta".into(), vec!["c"]),
			("acme-tools".into(), "gamma".into(), vec!["d"]),
		]
	);
}

#[test]
fn an_unavailable_server_is_skipped_with_its_cause_and_the_others_still_pin() {
	let plugin = plugin_with("acme-tools", &["down", "up"]);
	let listed = listings(&[
		(&plugin, "down", Listing::Unavailable("timeout".into())),
		(&plugin, "up", tools(&["search"])),
	]);

	let pinned = run(
		std::slice::from_ref(&plugin),
		&PluginSettings::new(),
		&listed,
	);

	assert_eq!(
		pinned_names(&pinned),
		[("acme-tools".into(), "up".into(), vec!["search"])]
	);
	assert_eq!(
		pinned.findings,
		[finding(
			&plugin,
			"down",
			Outcome::Skipped,
			Reason::ServerUnavailable,
			"timeout"
		)]
	);
}

#[test]
fn an_allowlisted_tool_the_server_did_not_list_is_reported() {
	let plugin = acme();
	let settings = choose(
		&plugin,
		"docs",
		ServerSettings {
			tools: Some(["a".to_owned(), "gone".to_owned()].into()),
			..Default::default()
		},
	);
	let listed = listings(&[(&plugin, "docs", tools(&["a"]))]);

	let pinned = run(std::slice::from_ref(&plugin), &settings, &listed);

	assert_eq!(
		pinned_names(&pinned),
		[("acme-tools".into(), "docs".into(), vec!["a"])]
	);
	assert_eq!(
		pinned.findings,
		[finding(
			&plugin,
			"docs",
			Outcome::Ignored,
			Reason::ToolNotListed,
			"gone"
		)]
	);
}

fn schema_of_size(bytes: usize) -> Value {
	let value = json!({"a": "x".repeat(bytes - 8)});
	assert_eq!(value.to_string().len(), bytes);
	value
}

#[rstest]
#[case::schema_that_is_a_string(json!("object"), "schema_not_object")]
#[case::schema_that_is_an_array(json!([]), "schema_not_object")]
#[case::schema_that_is_null(Value::Null, "schema_not_object")]
#[case::invalid_type(json!({"type": 7}), "schema_invalid")]
#[case::invalid_nested_type(json!({"type": "object", "properties": {"q": {"type": 7}}}), "schema_invalid")]
#[case::invalid_required(json!({"type": "object", "required": "q"}), "schema_invalid")]
#[case::invalid_pattern(json!({"type": "object", "properties": {"q": {"pattern": "["}}}), "schema_invalid")]
#[case::unresolved_reference(json!({"type": "object", "$ref": "#/$defs/missing"}), "schema_invalid")]
#[case::remote_reference(json!({"type": "object", "$ref": "https://schema.example/tool.json"}), "schema_invalid")]
fn a_tool_with_an_unusable_schema_is_skipped(#[case] input_schema: Value, #[case] why: &str) {
	let plugin = acme();
	let mut broken = tool("broken");
	broken.input_schema = input_schema;
	let listed = listings(&[(&plugin, "docs", Listing::Listed(vec![tool("fine"), broken]))]);

	let pinned = run(
		std::slice::from_ref(&plugin),
		&PluginSettings::new(),
		&listed,
	);

	assert_eq!(
		pinned_names(&pinned),
		[("acme-tools".into(), "docs".into(), vec!["fine"])]
	);
	assert_eq!(
		pinned.findings,
		[finding(
			&plugin,
			"docs",
			Outcome::Skipped,
			Reason::ToolInvalid,
			&format!("broken: {why}")
		)]
	);
}

fn numbered(count: usize) -> Vec<String> {
	(0..count).map(|n| format!("t{n:03}")).collect()
}

fn listing_of(names: &[String]) -> Listing {
	Listing::Listed(names.iter().map(|name| tool(name)).collect())
}

#[test]
fn the_earlier_tool_keeps_an_alias_a_later_one_would_share() {
	let plugin = plugin_with("acme-tools", &["a.b", "a_b"]);
	let listed = listings(&[
		(&plugin, "a.b", tools(&["get.file", "get_file", "get_file"])),
		(&plugin, "a_b", tools(&["get_file"])),
	]);

	let pinned = run(
		std::slice::from_ref(&plugin),
		&PluginSettings::new(),
		&listed,
	);

	assert_eq!(
		pinned_names(&pinned),
		[
			("acme-tools".into(), "a.b".into(), vec!["get.file"]),
			("acme-tools".into(), "a_b".into(), vec![]),
		]
	);
	assert_eq!(
		pinned.findings,
		[
			finding(
				&plugin,
				"a.b",
				Outcome::Skipped,
				Reason::AliasCollision,
				"get_file"
			),
			finding(
				&plugin,
				"a.b",
				Outcome::Skipped,
				Reason::AliasCollision,
				"get_file"
			),
			finding(
				&plugin,
				"a_b",
				Outcome::Skipped,
				Reason::AliasCollision,
				"get_file"
			),
		]
	);
}

fn declared(name: &str, schema_digest: &str) -> ReadOnlyTool {
	ReadOnlyTool {
		name: name.to_owned(),
		schema_digest: schema_digest.to_owned(),
	}
}

#[test]
fn a_tool_is_read_only_only_against_the_schema_it_was_declared_for() {
	let plugin = acme();
	let stale = format!("sha256:{}", "0".repeat(64));
	let settings = choose(
		&plugin,
		"docs",
		ServerSettings {
			read_only: vec![
				declared("matching", &schema_digest(&schema())),
				declared("changed", &stale),
				declared("not-listed", &schema_digest(&schema())),
			],
			..Default::default()
		},
	);
	let listed = listings(&[(
		&plugin,
		"docs",
		tools(&["changed", "matching", "undeclared"]),
	)]);

	let pinned = run(std::slice::from_ref(&plugin), &settings, &listed);

	let flags: Vec<_> = pinned.servers[0]
		.tools
		.iter()
		.map(|tool| (tool.name.as_str(), tool.read_only))
		.collect();
	assert_eq!(
		flags,
		[
			("changed", false),
			("matching", true),
			("undeclared", false)
		]
	);
	assert_eq!(
		pinned.findings,
		[finding(
			&plugin,
			"docs",
			Outcome::Ignored,
			Reason::ReadOnlyChanged,
			"changed"
		)]
	);
}
