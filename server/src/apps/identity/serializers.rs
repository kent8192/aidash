//! Serializers module for authorization app (RESTful)

pub mod policies;

pub mod catalog;

pub mod identity;

pub mod oidc;

pub mod approval_preferences;
pub mod plan_connections;
pub mod provider_authorizations;

pub mod peer_admission;

pub mod peer_execution;

pub mod peer_reads;

pub mod peer;

pub mod remote;

pub mod services_policy;

pub mod contracts;

pub mod session;

pub(crate) mod openapi;

pub mod settings;

pub mod remote_execution;

pub mod remote_execution_commands;

pub(crate) mod desktop;
pub(crate) mod mcp_oauth;

pub mod provider_credentials;
pub mod tenant_secrets;

pub mod keyless_endpoints;

pub mod tenancy_settings;

pub mod demo_data_settings;
pub mod node_registrations;
pub mod nodes;
pub mod tool_asks;

pub mod tenants;
pub mod time_zones;

pub mod invitations;

pub(crate) mod tenant_administration;

pub(crate) mod budgets;
pub(crate) mod data_protection;
pub(crate) mod execution_settings;
pub(crate) mod flows;
pub(crate) mod manual_keys;
pub(crate) mod memory_scope;
pub mod oauth_clients;
pub(crate) mod standing_instructions;

pub mod oauth_connections;
pub mod site_signins;
