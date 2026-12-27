//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::registry::serializers::agent_plugin_import::{
	AgentPluginImportResult, AttachListing, PluginImportRequest, PluginToolsRequest,
};
use crate::apps::registry::serializers::contracts::Entry as RegistryContractsEntry;
use crate::apps::registry::serializers::contracts::Search;
use crate::apps::registry::serializers::contracts::{
	McpToolHint, McpToolHintRequest, ReferenceRevocationHint, ReferenceRevocationsQuery,
	RegistryCreateResult,
};
use crate::apps::registry::serializers::knowledge::PersonalAgent;
use crate::apps::registry::serializers::skill_import::ImportRequest;
use crate::apps::registry::serializers::skill_import::ImportResult;
use crate::apps::registry::services::script_data_flows;
use crate::{Result, config::openapi::Contracts};
use aidash_application::tenant_secrets::readiness::Fact;
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts.named::<aidash_domain::registry::Localized>(document, "BTreeMap")?;
	// Entry.config is extensible JSON; expose its model definition contract.
	contracts.named::<aidash_domain::model::ModelConfig>(document, "ModelConfig")?;
	contracts
		.json_ok::<_, Vec<RegistryContractsEntry>>(document, views::management::registry_list)?;
	contracts.query::<_, Search>(document, views::management::registry_list)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::contracts::RegistryVersions>(
		document,
		views::management::registry_versions,
	)?;
	contracts.query::<_, crate::apps::registry::serializers::contracts::VersionPage>(
		document,
		views::management::registry_versions,
	)?;
	contracts.json_ok::<_, RegistryContractsEntry>(document, views::management::registry_get)?;
	contracts.path(
		document,
		views::management::registry_get,
		&["String", "String"],
	)?;
	contracts.json_ok::<_, Vec<ReferenceRevocationHint>>(
		document,
		views::management::source_revocations,
	)?;
	contracts.path(
		document,
		views::management::source_revocations,
		&["String", "String"],
	)?;
	contracts
		.query::<_, ReferenceRevocationsQuery>(document, views::management::source_revocations)?;
	contracts.json_ok::<_, Vec<Fact>>(document, views::management::secret_readiness)?;
	contracts.path(
		document,
		views::management::secret_readiness,
		&["String", "String"],
	)?;
	contracts.json_ok::<_, RegistryCreateResult>(document, views::management::registry_create)?;
	contracts.request::<_, RegistryContractsEntry>(document, views::management::registry_create)?;
	contracts.idempotency(document, views::management::registry_create)?;
	contracts.request::<_, super::contracts::PlaybookFile>(
		document,
		views::management::import_playbook,
	)?;
	contracts.json_ok::<_, RegistryCreateResult>(document, views::management::import_playbook)?;
	contracts.response::<_, super::contracts::PlaybookRefusal>(
		document,
		views::management::import_playbook,
		400,
		"application/json",
	)?;
	contracts.json_ok::<_, McpToolHint>(document, views::management::mcp_tool_hint)?;
	contracts.request::<_, McpToolHintRequest>(document, views::management::mcp_tool_hint)?;
	contracts.json_ok::<_, ImportResult>(document, views::management::skill_import)?;
	contracts.request::<_, ImportRequest>(document, views::management::skill_import)?;
	contracts
		.json_ok::<_, AgentPluginImportResult>(document, views::management::agent_plugin_import)?;
	contracts
		.request::<_, PluginImportRequest>(document, views::management::agent_plugin_import)?;
	contracts.json_ok::<_, AttachListing>(document, views::management::agent_plugin_tools)?;
	contracts.request::<_, PluginToolsRequest>(document, views::management::agent_plugin_tools)?;
	contracts.json_ok::<_, RegistryCreateResult>(document, views::personal_agents::create)?;
	contracts.request::<_, PersonalAgent>(document, views::personal_agents::create)?;
	contracts.path(
		document,
		views::personal_agents::documents,
		&["String", "String"],
	)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::knowledge::PersonalDocuments>(
		document,
		views::personal_agents::documents,
	)?;
	contracts.path(
		document,
		views::personal_agents::cancel_document,
		&["String", "String", "usize"],
	)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::knowledge::PersonalDocuments>(
		document,
		views::personal_agents::cancel_document,
	)?;
	contracts.path(
		document,
		views::personal_agents::retry_document,
		&["String", "String", "usize"],
	)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::knowledge::PersonalDocuments>(
		document,
		views::personal_agents::retry_document,
	)?;
	contracts.path(
		document,
		views::script_tools::effects,
		&["String", "String"],
	)?;
	contracts.json_ok::<_, views::script_tools::ScriptEffectsResponse>(
		document,
		views::script_tools::effects,
	)?;
	contracts.path(document, views::script_tools::tests, &["String", "String"])?;
	contracts.json_ok::<_, views::script_tools::ScriptTestsResponse>(
		document,
		views::script_tools::tests,
	)?;
	contracts.path(
		document,
		views::script_tools::invocations,
		&["String", "String"],
	)?;
	contracts.query::<_, views::script_tools::InvocationsQuery>(
		document,
		views::script_tools::invocations,
	)?;
	contracts.json_ok::<_, views::script_tools::ScriptInvocationsResponse>(
		document,
		views::script_tools::invocations,
	)?;
	contracts.path(
		document,
		views::script_tools::data_flows,
		&["String", "String"],
	)?;
	contracts.query::<_, views::script_tools::DataFlowsQuery>(
		document,
		views::script_tools::data_flows,
	)?;
	contracts.json_ok::<_, script_data_flows::ScriptDataFlowsResponse>(
		document,
		views::script_tools::data_flows,
	)?;
	contracts.path(
		document,
		views::script_tools::decide_data_flow,
		&["String", "String"],
	)?;
	contracts.request::<_, script_data_flows::DecideDataFlowRequest>(
		document,
		views::script_tools::decide_data_flow,
	)?;
	contracts.empty(document, views::script_tools::decide_data_flow, 204)?;
	contracts.path(
		document,
		views::script_tools::try_script,
		&["String", "String"],
	)?;
	contracts.request::<_, views::script_tools::TryScriptToolRequest>(
		document,
		views::script_tools::try_script,
	)?;
	contracts.json_ok::<_, views::script_tools::TryScriptToolResponse>(
		document,
		views::script_tools::try_script,
	)?;
	contracts.response::<_, views::script_tools::TryScriptToolResponse>(
		document,
		views::script_tools::try_script,
		202,
		"application/json",
	)?;
	Ok(())
}
