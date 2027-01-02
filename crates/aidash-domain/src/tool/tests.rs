use super::script::fixtures::script;
use super::*;
use crate::consent::ConnectionWorkspaceScope;
use crate::tenant::{TenantKind, fixtures};
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

fn mcp(change: Value) -> Result<ToolConfig> {
	let mut config = json!({
		"transport": "mcp",
		"endpoint": "https://example.invalid/mcp",
		"tool_name": "lookup",
		"replay": "read_only",
		"schema_digest": crate::registry::digest(&json!({"type": "object"})),
	});
	for (key, value) in change.as_object().unwrap() {
		config[key] = value.clone();
	}
	let config: ToolConfig = serde_json::from_value(config)?;
	config.validate()?;
	Ok(config)
}

#[rstest]
#[case::read_only(json!({}), true)]
#[case::unsafe_call(json!({"replay": "unsafe"}), true)]
#[case::idempotent(json!({"replay": "idempotent", "idempotency_argument": "key"}), true)]
#[case::no_place_for_the_key(json!({"replay": "idempotent"}), false)]
#[case::unknown_word(json!({"replay": "READ_ONLY"}), false)]
#[case::no_schema(json!({"schema_digest": ""}), false)]
#[case::plain_http(json!({"endpoint": "http://example.invalid"}), false)]
fn an_mcp_definition_says_what_a_repeated_call_does(#[case] change: Value, #[case] valid: bool) {
	assert_eq!(mcp(change).is_ok(), valid);
}

/// The Connection a call goes through holds the secret, so no definition can name one (#296).
#[rstest]
#[case(json!({"transport": "http", "endpoint": "https://example.invalid", "replay": "read_only",
	"credential_env": "AIDASH_SECRET_BRAVE_SEARCH"}))]
#[case(json!({"transport": "http", "endpoint": "https://example.invalid", "replay": "read_only",
	"secret": "brave"}))]
#[case(json!({"transport": "agent", "agent": {"id": "a", "version": "1.0.0"}}))]
#[case(json!({"transport": "native", "operation": "http_get"}))]
fn a_definition_that_names_a_secret_or_another_agent_does_not_decode(#[case] config: Value) {
	assert!(serde_json::from_value::<ToolConfig>(config).is_err());
}

#[rstest]
fn a_script_definition_keeps_its_transport_beside_its_own_fields() {
	let config = ToolConfig::Script(script(Replay::Unsafe, &["records:write"]));

	let stored = serde_json::to_value(&config).unwrap();

	assert_eq!(stored["transport"], "script");
	assert_eq!(
		serde_json::from_value::<ToolConfig>(stored).unwrap(),
		config
	);
}

/// The Workspace that calls: number 1 of Tenant 7.
fn caller() -> Workspace {
	let tenant = fixtures::tenant(7, TenantKind::Shared, fixtures::person(1));
	fixtures::workspace(1, &tenant)
}

fn connection(id: u128, operations: &[&str]) -> ConnectionScope {
	ConnectionScope {
		connection_id: ConnectionId::new(Uuid::from_u128(id)),
		tenant_id: caller().tenant_id,
		workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
		destinations: ["api.example.invalid".to_owned()].into(),
		operations: operations.iter().map(|&name| name.to_owned()).collect(),
		revoked_at: None,
	}
}

fn chosen(
	named: Option<u128>,
	connections: &[ConnectionScope],
) -> std::result::Result<Uuid, OutsideRefusal> {
	let named = named.map(|id| ConnectionId::new(Uuid::from_u128(id)));
	connection_for(
		&caller(),
		named,
		connections,
		"api.example.invalid",
		"invoke",
	)
	.map(|connection| connection.scope().connection_id.get())
}

#[rstest]
fn a_call_that_names_no_connection_uses_the_only_one_that_covers_it() {
	let connections = [connection(2, &["invoke"]), connection(3, &["other"])];

	assert_eq!(chosen(None, &connections), Ok(Uuid::from_u128(2)));
	assert_eq!(chosen(Some(3), &connections), Ok(Uuid::from_u128(3)));
}

#[rstest]
fn aidash_never_picks_one_account_of_several() {
	let connections = [connection(2, &["invoke"]), connection(3, &["invoke"])];

	assert_eq!(
		chosen(None, &connections),
		Err(OutsideRefusal::ConnectionAmbiguous)
	);
	assert_eq!(chosen(Some(3), &connections), Ok(Uuid::from_u128(3)));
}

#[rstest]
fn a_call_without_a_usable_connection_says_that_one_is_needed() {
	let mut revoked = connection(2, &["invoke"]);
	revoked.revoked_at = Some(chrono::DateTime::UNIX_EPOCH);
	let required = Err(OutsideRefusal::ConnectionRequired {
		resource: Some("api.example.invalid".into()),
	});

	let foreign = ConnectionScope {
		tenant_id: Uuid::from_u128(9).into(),
		..connection(2, &["invoke"])
	};
	let of_a_sibling = ConnectionScope {
		workspace_scope: ConnectionWorkspaceScope::SelectedWorkspaces(
			[Uuid::from_u128(2).into()].into(),
		),
		..connection(3, &["invoke"])
	};
	assert_eq!(chosen(Some(2), &[foreign]), required);
	assert_eq!(
		chosen(Some(3), std::slice::from_ref(&of_a_sibling)),
		required
	);
	// One that this Workspace may not use does not make the choice ambiguous either.
	assert_eq!(
		chosen(None, &[of_a_sibling, connection(2, &["invoke"])]),
		Ok(Uuid::from_u128(2))
	);
	assert_eq!(chosen(None, &[]), required);
	assert_eq!(chosen(None, &[revoked]), required);
	assert_eq!(chosen(Some(9), &[connection(2, &["invoke"])]), required);
}

#[test]
fn only_the_requested_scratch_image_reaches_the_model() {
	let read = builtin_contract("file_read").unwrap().behavior;
	let digest = "a".repeat(64);
	let input =
		json!({"path":"plots/one.png","representation":"model_input","expected_digest":digest});
	let mut receipt = json!({"status":"completed",
        "metadata":{"scratch_path":"plots/one.png","digest":digest},
        "selection":{"scratch_path":"plots/one.png","expected_digest":digest}});
	assert!(matches!(
		read.model_media_selection(&input, &receipt).unwrap(),
		Some(crate::media::ModelMedia::ScratchImage(_))
	));
	receipt["selection"]["scratch_path"] = json!("plots/two.png");
	assert!(read.model_media_selection(&input, &receipt).is_err());
}

#[test]
fn page_evidence_binds_the_artifact_version_and_page() {
	let file_id = Uuid::from_u128(20);
	let digest = "a".repeat(64);
	let image = "b".repeat(64);
	let input = json!({"scope":"artifacts","file_id":file_id,"version":2,"representation":"page_image","page":3,"expected_digest":digest});
	let mut receipt = json!({"status":"completed","page":3,"image":{"digest":image},
        "selection":{"source":{"scope":"artifacts","file_id":file_id,"version":2,"path":"book.pdf"},
        "source_digest":digest,"page":3,"page_image":image}});
	assert_eq!(
		ToolBehavior::checked_page_image(&input, &receipt)
			.unwrap()
			.page,
		3
	);
	receipt["selection"]["source"]["version"] = json!(1);
	assert!(ToolBehavior::checked_page_image(&input, &receipt).is_err());
	receipt["selection"]["source"]["version"] = json!(2);
	receipt["selection"]["page"] = json!(4);
	assert!(ToolBehavior::checked_page_image(&input, &receipt).is_err());
}
