//! Model-visible inputs for administration tools. Parameters in braces are
//! consumed by the path; the remaining fields are the route's JSON body.
mod nodes;
pub use nodes::normalize_nodes;

use super::Builtin;
use serde_json::{Value, json};

pub struct Route {
	pub method: &'static str,
	pub path: &'static str,
	pub description: &'static str,
}

/// What a configuration call answers, given whether a change of it is unanswered or applied.
/// An error that would then read as "nothing ran" becomes a receipt, and so does `Internal`,
/// whose lost answer must not lead to the change being sent again.
pub fn settle(
	result: crate::Result<Value>,
	unanswered: bool,
	applied: bool,
) -> crate::Result<Value> {
	match result {
		Err(error)
			if (unanswered || applied)
				&& (error.reads_as_nothing_ran() || matches!(error, crate::Error::Internal(_))) =>
		{
			let words = error.words();
			Ok(if unanswered {
				aidash_domain::coordination::Refusal::ConfigurationOutcomeUnknown { words }
					.receipt("uncertain")
			} else {
				aidash_domain::coordination::Refusal::ConfigurationPartlyApplied { words }
					.after_kept_part()
			})
		}
		result => result,
	}
}

pub fn route(name: &str) -> Option<Route> {
	let (method, path, description) = match name {
		"scratch_space_configure" => (
			"GET",
			"/api/scratch-spaces/{scratch_space_id}",
			r#"Read a Scratch Space and its current limits without settings arguments. Defaults to this Thread's space. To change allowed_hosts, use {"kind":"hosts","hosts":[...]} with hosts permitted by limits.tenant_hosts, or {"kind":"all"} when limits.ceilings.all_hosts_allowed is true and limits.tenant_hosts.kind is all. You can also change External services or the execution image. Omitted settings are preserved. Use the returned id when opening a Thread for an agent or Duty."#,
		),
		"node_update" => (
			"PATCH",
			"/api/tenants/{tenant}/nodes/{node}",
			"Change a Node label, make it the default, or update its instructions.",
		),
		"member_invite" => (
			"POST",
			"/api/tenants/{tenant}/invitations",
			"Invite a member with the proposed groups.",
		),
		"member_set_groups" => (
			"PUT",
			"/api/tenants/{tenant}/subjects/{subject}/groups",
			"Replace a member's Assignable Groups at the given policy revision.",
		),
		"registry_create" | "mcp_server_add" => (
			"POST",
			"/api/registry",
			"Register an immutable definition. For a tool or MCP server supply its tool definition.",
		),
		"tool_add" => (
			"POST",
			"/api/registry",
			"Register an immutable Tool or Script tool version (every Script tool example test must pass). See skill configuring-apps-and-scripts and run `aidash help` in the Pod for SDK usage.",
		),
		"catalog_review_approve" => (
			"POST",
			"/api/authorization/{tenant}/catalog/review",
			"Review and approve an exact Registry version, its dependencies and Marketplace installations. Report remaining blockers.",
		),
		"catalog_approve" => (
			"POST",
			"/api/authorization/{tenant}/catalog",
			"Approve a version on the selected Node or Deployment.",
		),
		"provider_binding_set" => (
			"PUT",
			"/api/tenants/{tenant}/provider-credential-bindings/{provider}",
			"Change the binding to an existing provider credential.",
		),
		"budget_set" => (
			"POST",
			"/api/tenants/{tenant}/budgets",
			"Create a Budget, or update the named Budget at its expected revision.",
		),
		"approval_mode_set" => (
			"PUT",
			"/api/threads/{thread}/approval-mode",
			"Change the person's Approval Mode for a Thread.",
		),
		"approval_rule_set" => (
			"POST",
			"/api/tenants/{tenant}/approval-rules/mine",
			"Create an Approval Rule for the requester.",
		),
		"tenant_instructions_set" => (
			"PUT",
			"/api/tenants/{tenant}/instructions",
			"Replace the Tenant Instructions.",
		),
		"data_protection_set" => (
			"PUT",
			"/api/tenants/{tenant}/data-protection",
			"Preview and set the Tenant data protection level. Omitted switches retain their current values.",
		),
		"tenant_secret_set" => (
			"PUT",
			"/api/tenants/{tenant}/secrets/{name}",
			"Refused for the Configurator: a Tenant Secret's hosts and value change only when the person answers a setting_request secret form.",
		),
		"stint_start" => (
			"POST",
			"/api/threads/{thread}/agents/{agent}/executions",
			"Start an agent in a Thread.",
		),
		"marketplace_install" => (
			"POST",
			"/api/marketplace/packages/{key}/install",
			"Install the selected Marketplace release.",
		),
		"reference_upload" => (
			"POST",
			"/api/references/batch",
			"Upload Reference files with paths and base64 data.",
		),
		"duty_template_install" => (
			"POST",
			"/api/marketplace/packages/{key}/duty",
			"Install a Duty from a Marketplace template.",
		),
		"generation_policy_set" => (
			"POST",
			"/api/generation/{tenant}/policies/{id}",
			"Set a Generation Policy.",
		),
		"node_registration" => (
			"POST",
			"/api/tenants/{tenant}/nodes/{node}/registrations",
			"Register another Node, or update its Peer Mapping.",
		),
		"agent_create" | "agent_plugin_add" | "skill_add" => (
			"POST",
			"/api/workbench/drafts",
			"Create, register and approve the supplied agent version, including its attached plugins and Skills.",
		),
		_ => return None,
	};
	Some(Route {
		method,
		path,
		description,
	})
}

fn inputs(name: &str) -> Value {
	let string = json!({"type":"string"});
	let integer = json!({"type":"integer"});
	let strings = json!({"type":"array","items":string});
	let object = json!({"type":"object"});
	let mut schemas = schemars::SchemaGenerator::default();
	let approval = || {
		json!({
			"type":"object",
			"properties":{"node":string,"scope":{"enum":["node","deployment"]},
				"expected_revision":integer,"expected_node_revisions":{"type":"object","additionalProperties":integer},
				"carry_over":{"type":"boolean"},"provider_warning_acknowledged":{"type":"boolean"},
				"groups":strings,"restriction":{"type":"object","properties":{"groups":strings,"subjects":strings}}},
			"required":["node","scope","expected_revision"],
			"additionalProperties":false
		})
	};
	let (fields, required) = match name {
		"aidash_api" => (
			json!({"method":{"enum":["GET","POST","PUT","PATCH","DELETE"]},"path":string,"body":{}}),
			vec!["method", "path"],
		),
		"aidash_api_catalog" => (json!({"query":string}), vec!["query"]),
		"tenant_overview" => (json!({}), vec![]),
		"scratch_space_configure" => (
			json!({"scratch_space_id":{"type":"string","format":"uuid"},
				"allowed_hosts":schemas.subschema_for::<aidash_domain::scratch::HostAllowlist>(),
				"external_services":strings,"execution_image":{"type":["string","null"],"description":"A digest-pinned image, or null to use the default."},
				"expected_revision":integer}),
			vec![],
		),
		"node_update" => (
			json!({"node":string,"action":{"enum":["label","default","instructions"]},"label":string,"text":string,"expected_revision":integer}),
			vec!["node", "action"],
		),
		"member_invite" => (
			json!({"groups":strings,"expires_in_seconds":integer,"join_directly":{"type":"boolean"}}),
			vec![],
		),
		"member_set_groups" => (
			json!({"subject":string,"groups":strings,"expected_policy_revision":integer}),
			vec!["subject", "groups", "expected_policy_revision"],
		),
		"data_protection_set" => {
			let boolean = json!({"type":"boolean"});
			let level = schemas.subschema_for::<aidash_domain::data_protection::Level>();
			let policy = schemas.subschema_for::<aidash_domain::data_protection::DataProtection>();
			(
				json!({"level": level,"allow_keyless_endpoints":boolean,"allow_plan_connections":boolean,
				"forbid_keyless_endpoints":boolean,"forbid_plan_connections":boolean,"policy":policy}),
				vec![],
			)
		}
		"stint_start" => (
			json!({"agent":string,"thread":string,"idempotency_key":string,"agent_version":string,"title":string,"description":string,"task_model":object,"read_pages":strings}),
			vec![
				"agent",
				"thread",
				"idempotency_key",
				"agent_version",
				"title",
				"description",
			],
		),
		"marketplace_install" => (
			json!({"key":string,"digest":string,"config":object,"bindings":{"type":"array","items":object},"secrets":object,"idempotency_key":string}),
			vec!["key", "digest", "idempotency_key"],
		),
		"duty_template_install" => (
			json!({"key":string,"digest":string,"thread_id":string,"agent":object,"task_model":object,"idempotency_key":string}),
			vec!["key", "digest", "thread_id", "idempotency_key"],
		),
		"registry_create" | "tool_add" | "mcp_server_add" => {
			return json!(schemars::schema_for!(aidash_domain::registry::Entry));
		}
		"catalog_review_approve" => (
			json!({"node":string,"entry":schemas.subschema_for::<aidash_domain::registry::EntityRef>(),"scope":{"enum":["node","deployment"]},"root_groups":strings}),
			vec!["node", "entry"],
		),
		"catalog_approve" => (
			json!({"node":string,"entry":{"type":"object","properties":{"id":string,"version":string},"required":["id","version"]},"expected_revision":integer,"scope":{"enum":["node","deployment"]},"enabled":{"type":"boolean"},"groups":strings,"restriction":object,"expected_node_revisions":object,"carry_over":{"type":"boolean"},"provider_warning_acknowledged":{"type":"boolean"}}),
			vec!["node", "entry", "expected_revision", "scope"],
		),
		"provider_binding_set" => (
			json!({"provider":string,"provider_credential_id":{"type":["null","string"]},"expected_revision":integer}),
			vec!["provider", "provider_credential_id", "expected_revision"],
		),
		"budget_set" => (
			json!({"budget":string,"definition":schemas.subschema_for::<aidash_domain::budgets::Definition>(),"expected_revision":integer}),
			vec!["definition"],
		),
		"approval_mode_set" => (
			json!({"thread":string,"mode":{"type":["null","string"]}}),
			vec!["thread", "mode"],
		),
		"approval_rule_set" => (
			json!({"kind":string,"effect":string,"target":{}}),
			vec!["kind", "effect", "target"],
		),
		"tenant_instructions_set" => (
			json!({"expected_revision":integer,"text":string}),
			vec!["expected_revision", "text"],
		),
		"tenant_secret_set" => (
			json!({"name":string,"expected_revision":integer,"hosts":strings}),
			vec!["name", "expected_revision", "hosts"],
		),
		"reference_upload" => (
			json!({"thread":string,"filename":string,"media_type":string,"idempotency_key":string,"data":string,"files":{"type":"array","items":{"type":"object","properties":{"data":string,"path":string},"required":["data","path"],"additionalProperties":false}}}),
			vec![],
		),
		"agent_create" => (
			json!({"draft":schemas.subschema_for::<aidash_domain::registry::workbench::CreateDraft>(),"approval":approval()}),
			vec!["draft", "approval"],
		),
		"skill_add" => (
			json!({"draft":schemas.subschema_for::<aidash_domain::registry::workbench::CreateDraft>(),"approval":approval(),"skill":schemas.subschema_for::<aidash_domain::registry::Entry>(),"skill_approval":approval(),"source":{"type":"object","properties":{"url":string,"skill_path":string},"required":["url"]}}),
			vec!["draft", "approval", "skill", "skill_approval"],
		),
		"agent_plugin_add" => (
			json!({"draft":schemas.subschema_for::<aidash_domain::registry::workbench::CreateDraft>(),"approval":approval(),"plugin":schemas.subschema_for::<aidash_domain::agent_plugin::AgentPluginRef>(),"source":{"type":"object","properties":{"url":string,"plugin_path":string},"required":["url"]}}),
			vec!["draft", "approval"],
		),
		"node_registration" => (
			json!({"node":string,"registration":schemas.subschema_for::<aidash_domain::nodes::registration::RegistrationInput>(),"peer_mapping":schemas.subschema_for::<aidash_domain::identity::peer_mapping::PeerMappingInput>()}),
			vec!["node"],
		),
		"generation_policy_set" => (
			json!({"id":string,"expected_revision":integer,"spec":schemas.subschema_for::<aidash_domain::generation::policy::Spec>()}),
			vec!["id", "expected_revision", "spec"],
		),
		_ => unreachable!("undeclared Configurator operation"),
	};
	let mut input = json!({"type":"object","properties":fields,"required":required,"additionalProperties":false});
	let definitions = schemas.take_definitions(true);
	if !definitions.is_empty() {
		input["$defs"] = Value::Object(definitions);
	}
	input
}

pub(super) fn builtins() -> impl Iterator<Item = Builtin> {
	aidash_domain::tool::configurator::TOOLS.iter().map(|&name|Builtin{name,
		contract:aidash_domain::tool::builtin_contract(name).expect("declared configurator tool"),
		description:match name {
			"aidash_api"=>"Call an Aidash JSON API in this Tenant as the requester. Pass a relative API path.",
			"aidash_api_catalog"=>"Find permitted API operations by path or operation name, with their parameter and body schemas.",
			"tenant_overview"=>"Read Nodes, memberships, approved definitions, provider connections, Budgets and approval preferences.",
			_=>route(name).expect("configurator route").description,
		},schema:inputs(name)})
}

#[cfg(test)]
mod settle_tests {
	use super::settle;
	use crate::Error;
	use aidash_domain::agent_result::Explain;
	use aidash_domain::tool::ReceiptRefusal;
	use rstest::rstest;

	#[rstest]
	#[case::unanswered(true, false, "uncertain", "configuration_outcome_unknown")]
	#[case::partly_applied(false, true, "refused", "configuration_partly_applied")]
	fn a_failure_after_a_change_is_a_receipt(
		#[case] unanswered: bool,
		#[case] applied: bool,
		#[case] status: &str,
		#[case] code: &str,
		#[values(
			Error::Invalid("409 /api/x: {}".into()),
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
			Error::Internal("lost".into())
		)]
		error: Error,
	) {
		let receipt = settle(Err(error), unanswered, applied).unwrap();

		assert_eq!(receipt["status"], status, "{receipt}");
		let refusal: ReceiptRefusal = serde_json::from_value(receipt["refusal"].clone()).unwrap();
		assert_eq!(refusal.explain().code().as_str(), code);
	}

	#[rstest]
	fn a_failure_before_any_change_stays_the_calls_error() {
		assert!(matches!(
			settle(Err(Error::Invalid("409".into())), false, false),
			Err(Error::Invalid(_))
		));
	}

	#[rstest]
	fn a_failure_the_call_is_not_recorded_with_stays_its_error() {
		assert!(matches!(
			settle(Err(Error::Unavailable("down".into())), false, true),
			Err(Error::Unavailable(_))
		));
	}
}
