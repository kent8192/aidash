use super::*;
use serde_json::json;

#[test]
fn an_old_transport_defaults_to_a_shared_secret_without_declared_scopes() {
	for config in [
		json!({
			"transport": "http", "endpoint": "https://api.example.com/run",
			"replay": "safe", "secret": "search"
		}),
		json!({
			"transport": "mcp", "endpoint": "https://mcp.example.com",
			"tool_name": "lookup", "replay": "safe", "idempotency_argument": null,
			"secret": "search"
		}),
	] {
		let parsed: ToolConfig = serde_json::from_value(config.clone()).unwrap();
		let owner = match &parsed {
			ToolConfig::Http { secret_owner, .. } | ToolConfig::Mcp { secret_owner, .. } => {
				*secret_owner
			}
			_ => panic!("not an external transport"),
		};
		assert_eq!(owner, SecretOwner::Any, "{config}");
		if let ToolConfig::Mcp { scopes, .. } = &parsed {
			assert_eq!(*scopes, None, "{config}");
		}
		assert_eq!(serde_json::to_value(&parsed).unwrap(), config);
	}
}
