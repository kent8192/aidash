//! Application HTTP views.
pub mod policies;

pub mod peer_mappings;

pub mod remote_grants;

pub mod admissions;

pub mod execution;

pub mod reads;

pub mod dependencies;

pub mod sessions;

pub mod approval_preferences;
pub mod plan_connections;
pub mod provider_authorizations;

pub mod management;

pub mod remote_execution;

pub mod peer_execution;

pub mod remote_commands;

pub mod provenance;
pub mod state_management;

pub mod desktop;
pub mod mcp_oauth;

pub mod provider_credentials;
pub mod tenant_secrets;

pub mod tenant_administration;

pub mod node_registrations;
pub mod nodes;
pub mod tenants;
pub mod time_zones;

pub mod invitations;

pub(crate) mod budgets;
pub(crate) mod data_protection;
pub(crate) mod execution_settings;
pub(crate) mod manual_keys;
pub mod oauth_clients;
pub(crate) mod org_chart;
pub(crate) mod standing_instructions;

pub mod oauth_connections;

pub(crate) mod embedding_settings;
pub mod site_signins;

fn no_store_json<T: serde::Serialize>(
	result: crate::Result<T>,
) -> reinhardt::http::ViewResult<reinhardt::Response> {
	crate::http::json(result).map(|response| response.with_header("Cache-Control", "no-store"))
}
