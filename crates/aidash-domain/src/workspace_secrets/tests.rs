use super::*;

#[test]
fn names_are_lowercase_identifiers() {
	for good in ["search", "brave-key", "a_1", "0abc"] {
		assert!(validate_name(good).is_ok(), "{good}");
	}
	for bad in [
		"",
		"Search",
		"-lead",
		"_lead",
		"has space",
		"a.b",
		&"x".repeat(65),
	] {
		assert!(validate_name(bad).is_err(), "{bad}");
	}
}

#[test]
fn hosts_are_bare_normalized_and_deduplicated() {
	assert_eq!(
		normalize_hosts(&[
			"API.Example.com".into(),
			"api.example.com".into(),
			"b.example".into()
		])
		.unwrap(),
		["api.example.com", "b.example"]
	);
	for bad in [
		"https://a.example",
		"a.example/path",
		"a.example:8443",
		"*.example",
		"user@a.example",
		"",
	] {
		assert!(normalize_host(bad).is_err(), "{bad}");
	}
	assert!(normalize_hosts(&[]).is_err());
	let many: Vec<String> = (0..=MAX_HOSTS).map(|i| format!("h{i}.example")).collect();
	assert!(normalize_hosts(&many).is_err());
}

#[test]
fn a_secret_goes_only_to_a_recorded_https_host() {
	let hosts = vec!["api.example.com".to_owned()];
	assert!(permits(&hosts, "https://API.example.com/v1/tool").unwrap());
	assert!(permits(&hosts, "https://api.example.com:8443/v1").unwrap());
	assert!(!permits(&hosts, "https://evil.example/v1").unwrap());
	assert!(!permits(&hosts, "https://sub.api.example.com/").unwrap());
	// Never in plaintext, except to a literal loopback address.
	assert!(permits(&hosts, "http://api.example.com/").is_err());
	assert!(permits(&["127.0.0.1".to_owned()], "http://127.0.0.1:9/").unwrap());
}

fn agent_with_server_secrets(settings: serde_json::Value) -> crate::registry::Entry {
	let plugin = crate::agent_plugin::fixtures::reference_with_servers(
		"acme-tools",
		serde_json::json!({
			"docs": {"type": "streamable-http", "url": "https://docs.example.com/mcp"},
			"wiki": {"type": "streamable-http", "url": "https://wiki.example.com/mcp"},
		}),
	);
	serde_json::from_value(serde_json::json!({
		"id":"agent","version":"1.0.0","kind":"agent",
		"name":{"en":"agent"},"description":{"en":"agent"},
		"config":{
			"model":{"id":"model","version":"1.0.0"},"instructions":"Work",
			"agent_plugins":[plugin],"agent_plugin_settings":{"acme-tools":settings}
		}
	}))
	.unwrap()
}

#[test]
fn an_agent_names_the_secret_of_each_plugin_server_and_where_it_goes() {
	let agent = agent_with_server_secrets(serde_json::json!({
		"docs": {"secret": {"name": "docs-token"}},
	}));

	assert_eq!(definition_secret_names(&agent), ["docs-token"]);
	assert_eq!(
		plugin_targets(&agent),
		[(
			"docs-token".to_owned(),
			"https://docs.example.com/mcp".to_owned()
		)]
	);
}

#[test]
fn the_same_secret_on_two_servers_is_named_once() {
	let agent = agent_with_server_secrets(serde_json::json!({
		"docs": {"secret": {"name": "shared-token"}},
		"wiki": {"secret": {"name": "shared-token"}},
	}));

	assert_eq!(definition_secret_names(&agent), ["shared-token"]);
}
