use super::*;
use serde_json::json;

fn model() -> Entry {
	serde_json::from_value(json!({"id":"example","version":"1.0.0","kind":"model","name":{},"description":{},"config":{"provider":"p","model_id":"m","endpoint":"https://example.com/v1","context_window":100,"provider_max_output_tokens": 1024,"modalities":[],"cost":{}}})).unwrap()
}

fn entry(kind: &str, config: serde_json::Value) -> Entry {
	serde_json::from_value(
		json!({"id":"example","version":"1.0.0","kind":kind,"name":{},"description":{},"config":config}),
	)
	.unwrap()
}

#[test]
fn tool_consent_detects_host_secret_scopes_and_new_read_only() {
	let old = entry(
		"tool",
		json!({"transport":"mcp","endpoint":"https://example.com/a","tool_name":"search","replay":"unsafe","idempotency_argument":null,"secret":"one","scopes":["read"]}),
	);
	for (field, value, expected) in [
		(
			"endpoint",
			json!("https://other.example/a"),
			"endpoint host",
		),
		("secret", json!("two"), "secret"),
		("scopes", json!(["read", "write"]), "scopes"),
		("scopes", json!(null), "scopes"),
		("replay", json!("read_only"), "read-only operation"),
	] {
		let mut new = old.clone();
		new.config[field] = value;
		assert!(
			compare(&old, &new).unwrap().contains(&expected.to_owned()),
			"{field}"
		);
	}
	let mut new = old.clone();
	new.config["endpoint"] = json!("https://example.com/b");
	new.config["scopes"] = json!([]);
	assert!(compare(&old, &new).unwrap().is_empty());
	let mut read_only = old.clone();
	read_only.config["replay"] = json!("read_only");
	assert!(compare(&read_only, &old).unwrap().is_empty());
}

#[test]
fn source_is_the_highest_lower_carrying_enabled_semver() {
	let candidates = [
		CarryCandidate {
			version: "2.1.0",
			enabled: true,
			carry_over: true,
		},
		CarryCandidate {
			version: "2.0.0",
			enabled: true,
			carry_over: true,
		},
		CarryCandidate {
			version: "2.0.1-alpha",
			enabled: true,
			carry_over: false,
		},
		CarryCandidate {
			version: "2.0.1-rc.1",
			enabled: false,
			carry_over: true,
		},
		CarryCandidate {
			version: "1.9.0",
			enabled: true,
			carry_over: true,
		},
	];
	assert_eq!(source_version("2.0.1", &candidates).unwrap(), Some("2.0.0"));
	assert_eq!(source_version("1.0.0", &candidates).unwrap(), None);
	let build = [CarryCandidate {
		version: "2.0.1+first",
		enabled: true,
		carry_over: true,
	}];
	assert_eq!(source_version("2.0.1+second", &build).unwrap(), None);
	assert!(source_version("invalid", &candidates).is_err());
}

fn agent_binding(
	kind: &str,
	id: &str,
	version: &str,
	extra: serde_json::Value,
) -> serde_json::Value {
	let mut binding = json!({"kind":kind,"target":{"registry_deployment":"aidash://local","id":id,"version":version}});
	for (key, value) in extra.as_object().unwrap() {
		binding[key] = value.clone();
	}
	binding
}

fn agent_with(bindings: serde_json::Value) -> Entry {
	entry(
		"agent",
		json!({"model":{"id":"model","version":"1.0.0"},"instructions":"first","exposure":{"version":"deferred@1"},"bindings":bindings}),
	)
}

fn restricted(old: serde_json::Value, new: serde_json::Value) -> Vec<String> {
	compare(&agent_with(json!([old])), &agent_with(json!([new]))).unwrap()
}

#[test]
fn widened_binding_hosts_scope_and_limits_require_approval_and_narrowing_carries() {
	let fetch = |version: &str, narrow: serde_json::Value| {
		agent_binding("tool", "fetch", version, json!({ "narrow": narrow }))
	};
	let base = json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice"]},"limits":{"max_bytes":10}});
	for wider in [
		json!({"scope":{"recipient":["alice"]},"limits":{"max_bytes":10}}),
		json!({"allowed_hosts":["docs.a.com","b.example"],"scope":{"recipient":["alice"]},"limits":{"max_bytes":10}}),
		json!({"allowed_hosts":["docs.a.com"],"limits":{"max_bytes":10}}),
		json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice","bob"]},"limits":{"max_bytes":10}}),
		json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice"]}}),
		json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice"]},"limits":{"max_bytes":20}}),
		json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice"]},"limits":{"max_bytes":10},"provider_tool":{"max_tool_calls":3,"parameters":{}}}),
	] {
		assert!(
			restricted(fetch("1.0.0", base.clone()), fetch("1.1.0", wider.clone()))
				.contains(&"binding restrictions".to_owned()),
			"{wider}"
		);
	}
	for narrower in [
		base.clone(),
		json!({"allowed_hosts":["docs.a.com"],"scope":{"recipient":["alice"],"path":["notes"]},"limits":{"max_bytes":5}}),
	] {
		assert!(
			restricted(
				fetch("1.0.0", base.clone()),
				fetch("2.0.0", narrower.clone())
			)
			.is_empty(),
			"{narrower}"
		);
	}
	assert!(restricted(fetch("1.0.0", json!({})), fetch("1.0.0", base)).is_empty());
}
