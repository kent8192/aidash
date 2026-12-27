//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::identity::serializers::catalog::Binding;
use crate::apps::identity::serializers::contracts::Snapshot;
use crate::apps::identity::serializers::identity::Credential;
use crate::apps::identity::serializers::identity::IssuedCredential;
use crate::apps::identity::serializers::peer::HistoryPage;
use crate::apps::identity::serializers::peer::MappingPage;
use crate::apps::identity::serializers::peer::MappingRevision as AuthorizationPeerMappingRevision;
use crate::apps::identity::serializers::peer::PeerMapping;
use crate::apps::identity::serializers::peer::PeerMappingInput;
use crate::apps::identity::serializers::policies::AuthorizationUpdate;
use crate::apps::identity::serializers::policies::CredentialInput;
use crate::apps::identity::serializers::policies::{AuthorizationPage, DecisionPage};
use crate::apps::identity::serializers::policies::{
	CatalogApprovalRequestPage, CatalogApprovalRequestView, CatalogApprovals, CatalogImpactQuery,
	CatalogInput, CatalogMailPreference, CatalogPendingCount, CatalogRequestDecline,
	CatalogRequestInput, CatalogRequestPage, CatalogReviewQuery, CatalogReviewResult,
};
use crate::apps::identity::serializers::remote::PrepareInput;
use crate::apps::identity::serializers::remote::Prepared;
use crate::apps::identity::serializers::services_policy::Decision;
use crate::apps::identity::serializers::services_policy::Evaluation;
use crate::apps::identity::serializers::session::SessionResponse;
use crate::apps::workspaces::serializers::tasks::PageQuery;
use crate::{Result, config::openapi::Contracts};
use aidash_application::authorization::catalog::review::{
	ApprovalReview, ApprovalReviewSubmission,
};
use reinhardt::rest::openapi::OpenApiSchema;
use serde_json::Value;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts.json_ok::<_, super::tenant_administration::TenantAdministration>(
		document,
		views::tenant_administration::overview,
	)?;
	contracts.path(
		document,
		views::tenant_administration::overview,
		&["String"],
	)?;
	contracts.json_ok::<_, Vec<super::tenant_administration::InvitationApprovalNotice>>(
		document,
		views::tenant_administration::invitation_approvals,
	)?;
	contracts.path(
		document,
		views::tenant_administration::invitation_approvals,
		&["String"],
	)?;
	{
		use super::{oidc, tenant_administration as a};
		use views::tenant_administration as v;
		contracts.path(document, v::cache_diagnostics, &["String"])?;
		contracts.query::<_, crate::apps::execution::repositories::cache_report::Filters>(
			document,
			v::cache_diagnostics,
		)?;
		contracts.json_ok::<_, aidash_domain::provider::cache::report::Report>(
			document,
			v::cache_diagnostics,
		)?;
		contracts.path(document, v::registrations, &["String"])?;
		contracts.query::<_, oidc::AdminMappingPage>(document, v::registrations)?;
		contracts.json_ok::<_, Vec<a::TenantRegistration>>(document, v::registrations)?;
		contracts.path(document, v::approve, &["String", "Uuid"])?;
		contracts.request::<_, a::TenantApproval>(document, v::approve)?;
		contracts.json_ok::<_, oidc::ApprovedMapping>(document, v::approve)?;
		contracts.path(document, v::reject, &["String", "Uuid"])?;
		contracts.json_ok::<_, oidc::Registration>(document, v::reject)?;
		contracts.path(document, v::mappings, &["String"])?;
		contracts.query::<_, oidc::AdminMappingPage>(document, v::mappings)?;
		contracts.json_ok::<_, Vec<a::TenantMapping>>(document, v::mappings)?;
		contracts.path(document, v::disable_mapping, &["String", "Uuid"])?;
		contracts.request::<_, oidc::MappingRevision>(document, v::disable_mapping)?;
		contracts.empty(document, v::disable_mapping, 204)?;
		contracts.path(document, v::update_memberships, &["String", "String"])?;
		contracts.request::<_, a::MembershipUpdate>(document, v::update_memberships)?;
		contracts.json_ok::<_, a::Membership>(document, v::update_memberships)?;
	}
	{
		use super::tenant_administration::CredentialMaximum;
		use views::tenant_administration::{credential_maximum, set_credential_maximum};
		contracts.json_ok::<_, CredentialMaximum>(document, credential_maximum)?;
		contracts.path(document, credential_maximum, &["String"])?;
		contracts.request::<_, CredentialMaximum>(document, set_credential_maximum)?;
		contracts.json_ok::<_, CredentialMaximum>(document, set_credential_maximum)?;
		contracts.path(document, set_credential_maximum, &["String"])?;
	}
	{
		use super::manual_keys as k;
		use views::manual_keys as v;
		contracts.query::<_, k::RegistrationKeySelector>(document, v::registration_status)?;
		contracts.request::<_, k::RegistrationKeyChange>(document, v::registration_change)?;
		contracts.json_ok::<_, k::ReceivingKeyStatus>(document, v::registration_status)?;
		contracts.json_ok::<_, k::ReceivingKeyStatus>(document, v::registration_change)?;
		contracts.path(document, v::registration_status, &["String", "String"])?;
		contracts.path(document, v::registration_change, &["String", "String"])?;
	}
	contracts.json_ok::<_, aidash_domain::subnodes::SubnodeLimits>(
		document,
		views::tenant_administration::subnode_limits,
	)?;
	contracts.path(
		document,
		views::tenant_administration::subnode_limits,
		&["String"],
	)?;
	contracts.request::<_, aidash_domain::subnodes::SubnodeLimits>(
		document,
		views::tenant_administration::set_subnode_limits,
	)?;
	contracts.json_ok::<_, aidash_domain::subnodes::SubnodeLimits>(
		document,
		views::tenant_administration::set_subnode_limits,
	)?;
	contracts.path(
		document,
		views::tenant_administration::set_subnode_limits,
		&["String"],
	)?;

	use super::desktop;
	{
		use crate::apps::identity::repositories::embedding_settings::{Response, Update};
		use views::embedding_settings as view;
		contracts.json_ok::<_, Response>(document, view::get)?;
		contracts.path(document, view::get, &["String"])?;
		contracts.request::<_, Update>(document, view::update)?;
		contracts.json_ok::<_, Response>(document, view::update)?;
		contracts.path(document, view::update, &["String"])?;
	}

	{
		use super::execution_settings::{
			GoalJudgeModel, TenantExecutionSettings, TenantExecutionSettingsUpdate,
		};
		use views::execution_settings as view;
		contracts.path(document, view::judge_get, &["String"])?;
		contracts.path(document, view::judge_update, &["String"])?;
		contracts.request::<_, GoalJudgeModel>(document, view::judge_update)?;
		contracts.json_ok::<_, GoalJudgeModel>(document, view::judge_get)?;
		contracts.json_ok::<_, GoalJudgeModel>(document, view::judge_update)?;
		contracts.path(document, view::configurator_thread, &["String"])?;
		contracts.request::<_, super::execution_settings::ConfiguratorThread>(
			document,
			view::configurator_thread,
		)?;
		contracts.json_ok::<_, aidash_domain::threads::ThreadOpened>(
			document,
			view::configurator_thread,
		)?;
		contracts.path(document, view::conductor_get, &["String"])?;
		contracts.path(document, view::conductor_update, &["String"])?;
		contracts.request::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_update,
		)?;
		contracts.json_ok::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_get,
		)?;
		contracts.json_ok::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_update,
		)?;
		contracts.json_ok::<_, TenantExecutionSettings>(document, view::get)?;
		contracts.path(document, view::get, &["String"])?;
		contracts.request::<_, TenantExecutionSettingsUpdate>(document, view::update)?;
		contracts.json_ok::<_, TenantExecutionSettings>(document, view::update)?;
		contracts.path(document, view::update, &["String"])?;
	}
	{
		use super::standing_instructions::{Instructions, Update};
		use views::standing_instructions as view;
		contracts.json_ok::<_, Instructions>(document, view::tenant)?;
		contracts.path(document, view::tenant, &["String"])?;
		contracts.request::<_, Update>(document, view::tenant_update)?;
		contracts.json_ok::<_, Instructions>(document, view::tenant_update)?;
		contracts.path(document, view::tenant_update, &["String"])?;
		contracts.json_ok::<_, Instructions>(document, view::node)?;
		contracts.path(document, view::node, &["String", "String"])?;
		contracts.request::<_, Update>(document, view::node_update)?;
		contracts.json_ok::<_, Instructions>(document, view::node_update)?;
		contracts.path(document, view::node_update, &["String", "String"])?;
	}
	{
		use super::budgets::{BudgetUpdate, BudgetView};
		use aidash_domain::budgets::Definition;
		use views::budgets as view;
		contracts.json_ok::<_, Vec<BudgetView>>(document, view::list)?;
		contracts.path(document, view::list, &["String"])?;
		contracts.request::<_, Definition>(document, view::create)?;
		contracts.json_ok::<_, BudgetView>(document, view::create)?;
		contracts.path(document, view::create, &["String"])?;
		contracts.request::<_, BudgetUpdate>(document, view::update)?;
		contracts.json_ok::<_, BudgetView>(document, view::update)?;
		contracts.path(document, view::update, &["String", "Uuid"])?;
		contracts.empty(document, view::remove, 204)?;
		contracts.path(document, view::remove, &["String", "Uuid"])?;
	}
	{
		use super::flows::FlowStopped;
		use aidash_application::org_chart::OrgChart;
		use views::org_chart as view;
		contracts.json_ok::<_, OrgChart>(document, view::chart)?;
		contracts.path(document, view::chart, &["String"])?;
		contracts.json_ok::<_, FlowStopped>(document, view::stop_flow)?;
		contracts.path(document, view::stop_flow, &["String", "Uuid"])?;
	}
	{
		use super::data_protection::{Impact, Settings, Update};
		use aidash_domain::data_protection::DataProtection;
		use views::data_protection as view;
		contracts.json_ok::<_, Settings>(document, view::get_policy)?;
		contracts.path(document, view::get_policy, &["String"])?;
		contracts.request::<_, Update>(document, view::update_policy)?;
		contracts.json_ok::<_, Settings>(document, view::update_policy)?;
		contracts.path(document, view::update_policy, &["String"])?;
		contracts.query::<_, DataProtection>(document, view::impact_preview)?;
		contracts.json_ok::<_, Impact>(document, view::impact_preview)?;
		contracts.path(document, view::impact_preview, &["String"])?;
		contracts.request::<_, DataProtection>(document, view::impact)?;
		contracts.json_ok::<_, Impact>(document, view::impact)?;
		contracts.path(document, view::impact, &["String"])?;
	}
	use super::provider_credentials as pc;
	use aidash_application::provider_credentials::Metadata;
	use aidash_domain::provider_credentials::Binding as ProviderBinding;
	{
		use super::invitations as inv;
		use super::tenants as t;
		contracts.request::<_, t::TenantCreation>(document, views::tenants::create)?;
		contracts.response::<_, t::CreatedTenant>(
			document,
			views::tenants::create,
			201,
			"application/json",
		)?;
		contracts.json_ok::<_, Vec<t::TenantRecord>>(document, views::tenants::list)?;
		contracts.query::<_, PageQuery>(document, views::tenants::list)?;
		contracts.request::<_, t::LabelUpdate>(document, views::tenants::relabel)?;
		contracts.json_ok::<_, t::TenantLabel>(document, views::tenants::relabel)?;
		contracts.path(document, views::tenants::relabel, &["String"])?;
		{
			use super::time_zones as tz;
			contracts.json_ok::<_, tz::TimeZones>(document, views::time_zones::mine)?;
			contracts.path(document, views::time_zones::mine, &["String"])?;
			contracts.request::<_, tz::TimeZoneChange>(document, views::time_zones::set_mine)?;
			contracts.json_ok::<_, tz::TimeZones>(document, views::time_zones::set_mine)?;
			contracts.path(document, views::time_zones::set_mine, &["String"])?;
			contracts.request::<_, tz::TenantTimeZoneUpdate>(
				document,
				views::time_zones::set_tenant_default,
			)?;
			contracts.json_ok::<_, tz::TenantTimeZone>(
				document,
				views::time_zones::set_tenant_default,
			)?;
			contracts.path(document, views::time_zones::set_tenant_default, &["String"])?;
		}
		{
			use super::nodes as n;
			contracts.json_ok::<_, Vec<n::NodeRecord>>(document, views::nodes::list)?;
			contracts.path(document, views::nodes::list, &["String"])?;
			contracts.query::<_, n::NodeList>(document, views::nodes::list)?;
			contracts.request::<_, n::NodeCreation>(document, views::nodes::create)?;
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::create,
				201,
				"application/json",
			)?;
			contracts.path(document, views::nodes::create, &["String"])?;
			contracts.request::<_, n::NodeLabelUpdate>(document, views::nodes::relabel)?;
			contracts.json_ok::<_, n::NodeRecord>(document, views::nodes::relabel)?;
			contracts.path(document, views::nodes::relabel, &["String", "String"])?;
			contracts.request::<_, n::NodeDeletionRequest>(document, views::nodes::delete)?;
			contracts.json_ok::<_, n::NodeRecord>(document, views::nodes::make_default)?;
			contracts.path(document, views::nodes::make_default, &["String", "String"])?;
			contracts.json_ok::<_, n::NodeRecord>(document, views::nodes::delete)?;
			contracts.path(document, views::nodes::delete, &["String", "String"])?;
			contracts.json_ok::<_, n::NodeRecord>(document, views::nodes::restore)?;
			contracts.path(document, views::nodes::restore, &["String", "String"])?;
			contracts.json_ok::<_, n::NodeRecord>(document, views::nodes::purge)?;
			contracts.path(document, views::nodes::purge, &["String", "String"])?;
			{
				use super::node_registrations as r;
				use super::tool_asks::{ToolAskPage, ToolAsks};
				contracts.json_ok::<_, Vec<r::RegistrationRecord>>(
					document,
					views::node_registrations::list,
				)?;
				contracts.path(
					document,
					views::node_registrations::list,
					&["String", "String"],
				)?;
				contracts.query::<_, MappingPage>(document, views::node_registrations::list)?;
				contracts.json_ok::<_, Vec<r::RegistrationRevision>>(
					document,
					views::node_registrations::history,
				)?;
				contracts.path(
					document,
					views::node_registrations::history,
					&["String", "String"],
				)?;
				contracts.query::<_, HistoryPage>(document, views::node_registrations::history)?;
				contracts
					.request::<_, r::RegistrationInput>(document, views::node_registrations::set)?;
				contracts.json_ok::<_, r::RegistrationRecord>(
					document,
					views::node_registrations::set,
				)?;
				contracts.path(
					document,
					views::node_registrations::set,
					&["String", "String"],
				)?;
				contracts.request::<_, r::ToolListsInput>(
					document,
					views::node_registrations::set_tool_lists,
				)?;
				contracts.json_ok::<_, r::RegistrationRecord>(
					document,
					views::node_registrations::set_tool_lists,
				)?;
				contracts.path(
					document,
					views::node_registrations::set_tool_lists,
					&["String", "String", "String"],
				)?;
				contracts.json_ok::<_, ToolAsks>(document, views::node_registrations::tool_asks)?;
				contracts.path(
					document,
					views::node_registrations::tool_asks,
					&["String", "String", "String"],
				)?;
				contracts
					.query::<_, ToolAskPage>(document, views::node_registrations::tool_asks)?;
			}
		}
		contracts.response::<_, t::CreatedTenant>(
			document,
			views::tenants::recreate_personal,
			201,
			"application/json",
		)?;
		contracts.request::<_, t::TenantDeletionRequest>(document, views::tenants::delete)?;
		contracts.json_ok::<_, t::TenantDeletionView>(document, views::tenants::delete)?;
		contracts.path(document, views::tenants::delete, &["String"])?;
		contracts.json_ok::<_, t::TenantDeletionView>(document, views::tenants::restore)?;
		contracts.path(document, views::tenants::restore, &["String"])?;
		contracts.json_ok::<_, t::TenantDeletionView>(document, views::tenants::purge)?;
		contracts.path(document, views::tenants::purge, &["String"])?;
		contracts.request::<_, inv::InvitationRequest>(document, views::invitations::issue)?;
		contracts.response::<_, inv::IssuedInvitation>(
			document,
			views::invitations::issue,
			201,
			"application/json",
		)?;
		contracts.path(document, views::invitations::issue, &["String"])?;
		contracts.json_ok::<_, Vec<inv::InvitationView>>(document, views::invitations::list)?;
		contracts.path(document, views::invitations::list, &["String"])?;
		contracts.json_ok::<_, inv::InvitationView>(document, views::invitations::revoke)?;
		contracts.path(document, views::invitations::revoke, &["String", "Uuid"])?;
		// The holder's public endpoints, typed like the administrative ones.
		contracts.request::<_, inv::InvitationLink>(document, views::invitations::inspect)?;
		contracts.json_ok::<_, inv::InvitationPreview>(document, views::invitations::inspect)?;
		contracts.request::<_, inv::InvitationLink>(document, views::invitations::redeem)?;
		contracts.json_ok::<_, super::oidc::Registration>(document, views::invitations::redeem)?;
	}
	{
		use super::oauth_clients as oc;
		use aidash_application::oauth_clients::{Metadata as ClientMetadata, ScopeCeiling};
		contracts.json_ok::<_, Vec<ClientMetadata>>(document, views::oauth_clients::list)?;
		contracts.path(document, views::oauth_clients::list, &["String"])?;
		contracts.json_ok::<_, ClientMetadata>(document, views::oauth_clients::get_record)?;
		contracts.path(
			document,
			views::oauth_clients::get_record,
			&["String", "Uuid"],
		)?;
		contracts.request::<_, oc::Write>(document, views::oauth_clients::put_collection)?;
		contracts.json_ok::<_, ClientMetadata>(document, views::oauth_clients::put_collection)?;
		contracts.path(document, views::oauth_clients::put_collection, &["String"])?;
		contracts.request::<_, oc::Write>(document, views::oauth_clients::put_record)?;
		contracts.json_ok::<_, ClientMetadata>(document, views::oauth_clients::put_record)?;
		contracts.path(
			document,
			views::oauth_clients::put_record,
			&["String", "Uuid"],
		)?;
		contracts.response::<_, ()>(
			document,
			views::oauth_clients::delete_record,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::oauth_clients::delete_record,
			&["String", "Uuid"],
		)?;
		contracts.json_ok::<_, Option<ScopeCeiling>>(document, views::oauth_clients::ceiling)?;
		contracts.path(
			document,
			views::oauth_clients::ceiling,
			&["String", "String"],
		)?;
		contracts.request::<_, oc::CeilingWrite>(document, views::oauth_clients::put_ceiling)?;
		contracts.json_ok::<_, ScopeCeiling>(document, views::oauth_clients::put_ceiling)?;
		contracts.path(
			document,
			views::oauth_clients::put_ceiling,
			&["String", "String"],
		)?;
		contracts.response::<_, ()>(
			document,
			views::oauth_clients::delete_ceiling,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::oauth_clients::delete_ceiling,
			&["String", "String"],
		)?;
	}

	{
		use super::tenant_secrets as ts;
		use aidash_application::tenant_secrets::Metadata as SecretMetadata;
		contracts.json_ok::<_, Vec<SecretMetadata>>(document, views::tenant_secrets::list)?;
		contracts.path(document, views::tenant_secrets::list, &["String"])?;
		contracts.json_ok::<_, SecretMetadata>(document, views::tenant_secrets::get_record)?;
		contracts.path(
			document,
			views::tenant_secrets::get_record,
			&["String", "String"],
		)?;
		contracts.query::<_, ts::OwnerQuery>(document, views::tenant_secrets::get_record)?;
		contracts.request::<_, ts::Write>(document, views::tenant_secrets::put_record)?;
		contracts.json_ok::<_, SecretMetadata>(document, views::tenant_secrets::put_record)?;
		contracts.path(
			document,
			views::tenant_secrets::put_record,
			&["String", "String"],
		)?;
		contracts.request::<_, ts::Revision>(document, views::tenant_secrets::delete_record)?;
		contracts.json_ok::<_, SecretMetadata>(document, views::tenant_secrets::delete_record)?;
		contracts.path(
			document,
			views::tenant_secrets::delete_record,
			&["String", "String"],
		)?;
	}
	contracts.json_ok::<_, Vec<Metadata>>(document, views::provider_credentials::list)?;
	contracts.query::<_, pc::Page>(document, views::provider_credentials::list)?;
	contracts.path(document, views::provider_credentials::list, &["String"])?;
	contracts.request::<_, pc::Supply>(document, views::provider_credentials::supply)?;
	contracts.json_ok::<_, pc::Supplied>(document, views::provider_credentials::supply)?;
	contracts.path(document, views::provider_credentials::supply, &["String"])?;
	contracts.json_ok::<_, Metadata>(document, views::provider_credentials::get_record)?;
	contracts.path(
		document,
		views::provider_credentials::get_record,
		&["String", "Uuid"],
	)?;
	contracts.request::<_, pc::Revision>(document, views::provider_credentials::revoke)?;
	contracts.json_ok::<_, Metadata>(document, views::provider_credentials::revoke)?;
	contracts.path(
		document,
		views::provider_credentials::revoke,
		&["String", "Uuid"],
	)?;
	contracts.request::<_, pc::Revision>(document, views::provider_credentials::delete_record)?;
	contracts.json_ok::<_, Metadata>(document, views::provider_credentials::delete_record)?;
	contracts.path(
		document,
		views::provider_credentials::delete_record,
		&["String", "Uuid"],
	)?;
	contracts
		.json_ok::<_, Vec<ProviderBinding>>(document, views::provider_credentials::list_bindings)?;
	contracts.path(
		document,
		views::provider_credentials::list_bindings,
		&["String"],
	)?;
	contracts.json_ok::<_, ProviderBinding>(document, views::provider_credentials::get_binding)?;
	contracts.path(
		document,
		views::provider_credentials::get_binding,
		&["String", "String"],
	)?;
	contracts
		.request::<_, pc::BindingUpdate>(document, views::provider_credentials::update_binding)?;
	contracts
		.json_ok::<_, ProviderBinding>(document, views::provider_credentials::update_binding)?;
	contracts.path(
		document,
		views::provider_credentials::update_binding,
		&["String", "String"],
	)?;
	{
		use super::oauth_connections as c;
		use aidash_application::oauth_connections::{Disconnection, Metadata};
		use views::oauth_connections as v;
		contracts.json_ok::<_, Vec<Metadata>>(document, v::list)?;
		contracts.path(document, v::list, &["String"])?;
		contracts.json_ok::<_, Disconnection>(document, v::disconnect)?;
		contracts.path(document, v::disconnect, &["String", "Uuid"])?;
		contracts.json_ok::<_, Vec<Metadata>>(document, v::members)?;
		contracts.path(document, v::members, &["String", "String"])?;
		contracts.json_ok::<_, Disconnection>(document, v::force_disconnect)?;
		contracts.path(document, v::force_disconnect, &["String", "String", "Uuid"])?;
		contracts.json_ok::<_, c::Probe>(document, v::probe)?;
		contracts.query::<_, c::ProbeQuery>(document, v::probe)?;
		contracts.path(document, v::probe, &["String"])?;
		contracts.request::<_, c::Start>(document, v::start)?;
		contracts.json_ok::<_, c::Started>(document, v::start)?;
		contracts.path(document, v::start, &["String"])?;
	}

	{
		use super::site_signins as s;
		use aidash_application::site_signins::{Deletion, Summary};
		use views::site_signins as v;
		contracts.json_ok::<_, Vec<Summary>>(document, v::mine)?;
		contracts.path(document, v::mine, &["String"])?;
		contracts.json_ok::<_, Deletion>(document, v::delete_mine)?;
		contracts.path(document, v::delete_mine, &["String", "String"])?;
		contracts.json_ok::<_, Deletion>(document, v::administer)?;
		contracts.query::<_, s::AdministerQuery>(document, v::administer)?;
		contracts.path(document, v::administer, &["String"])?;
	}
	{
		use super::provider_authorizations as pa;
		contracts.request::<_, pa::Start>(document, views::provider_authorizations::start)?;
		contracts.json_ok::<_, pa::Started>(document, views::provider_authorizations::start)?;
		contracts.path(
			document,
			views::provider_authorizations::start,
			&["String", "String"],
		)?;
		// The callback is a browser redirect target, like `/auth/callback`, and
		// stays out of the API document.
	}
	{
		use super::plan_connections as plan;
		use views::plan_connections as v;
		contracts.json_ok::<_, plan::Status>(document, v::status)?;
		contracts.path(document, v::status, &["String", "String"])?;
		contracts.request::<_, plan::Start>(document, v::start)?;
		contracts.json_ok::<_, plan::Started>(document, v::start)?;
		contracts.path(document, v::start, &["String", "String"])?;
		contracts.request::<_, plan::Complete>(document, v::complete)?;
		contracts.json_ok::<_, plan::Completed>(document, v::complete)?;
		contracts.path(document, v::complete, &["String", "String"])?;
		contracts.request::<_, plan::Poll>(document, v::received)?;
		contracts.json_ok::<_, plan::Received>(document, v::received)?;
		contracts.path(document, v::received, &["String", "String"])?;
		contracts.request::<_, plan::Disconnect>(document, v::disconnect)?;
		contracts.json_ok::<_, aidash_application::plan_connections::Disconnection>(
			document,
			v::disconnect,
		)?;
		contracts.path(document, v::disconnect, &["String", "String"])?;
		contracts.json_ok::<_, plan::Models>(document, v::models)?;
		contracts.path(document, v::models, &["String", "String"])?;
	}
	{
		use super::approval_preferences as approval;
		use views::approval_preferences as v;
		contracts.json_ok::<_, approval::Preferences>(document, v::preferences)?;
		contracts.path(document, v::preferences, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::preferences)?;
		contracts.request::<_, approval::PreferencesUpdate>(document, v::update_preferences)?;
		contracts.json_ok::<_, approval::Preferences>(document, v::update_preferences)?;
		contracts.path(document, v::update_preferences, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::update_preferences)?;
		contracts.json_ok::<_, approval::Rules>(document, v::rules)?;
		contracts.path(document, v::rules, &["String"])?;
		contracts.request::<_, approval::RuleInput>(document, v::add_rule)?;
		contracts.response::<_, approval::Rule>(document, v::add_rule, 201, "application/json")?;
		contracts.path(document, v::add_rule, &["String"])?;
		contracts.empty(document, v::delete_rule, 204)?;
		contracts.path(document, v::delete_rule, &["String", "Uuid"])?;
		contracts.json_ok::<_, approval::Settings>(document, v::settings_of)?;
		contracts.path(document, v::settings_of, &["String", "String"])?;
		contracts.json_ok::<_, approval::ApprovalDecider>(document, v::decider)?;
		contracts.path(document, v::decider, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::decider)?;
		contracts.json_ok::<_, approval::ThreadMode>(document, v::thread_mode)?;
		contracts.path(document, v::thread_mode, &["Uuid"])?;
		contracts.request::<_, approval::ThreadModeUpdate>(document, v::set_thread_mode)?;
		contracts.json_ok::<_, approval::ThreadMode>(document, v::set_thread_mode)?;
		contracts.path(document, v::set_thread_mode, &["Uuid"])?;
	}

	contracts.json_ok::<_, desktop::Started>(document, views::desktop::start)?;
	contracts.request::<_, desktop::Start>(document, views::desktop::start)?;
	contracts.response::<_, String>(document, views::desktop::authorize, 200, "text/html")?;
	contracts.query::<_, desktop::AuthorizationRequest>(document, views::desktop::authorize)?;
	contracts.empty(document, views::desktop::consent, 307)?;
	contracts.response_header::<_, String>(
		document,
		views::desktop::consent,
		307,
		"Location",
		"Bound loopback callback",
	)?;
	contracts.form::<_, desktop::Consent>(document, views::desktop::consent)?;
	contracts.json_ok::<_, desktop::Tokens>(document, views::desktop::exchange)?;
	contracts.request::<_, desktop::Exchange>(document, views::desktop::exchange)?;
	contracts.json_ok::<_, desktop::Tokens>(document, views::desktop::refresh)?;
	contracts.request::<_, desktop::Renewal>(document, views::desktop::refresh)?;
	contracts.empty(document, views::desktop::revoke, 204)?;
	contracts.request::<_, desktop::Revocation>(document, views::desktop::revoke)?;
	contracts.json_ok::<_, SessionResponse>(document, views::management::session)?;
	contracts.json_ok::<_, Vec<Binding>>(document, views::policies::catalog)?;
	contracts.path(document, views::policies::catalog, &["String"])?;
	contracts.query::<_, super::policies::CatalogQuery>(document, views::policies::catalog)?;
	contracts.json_ok::<_, Binding>(document, views::policies::set_catalog)?;
	contracts.request::<_, CatalogInput>(document, views::policies::set_catalog)?;
	contracts.path(document, views::policies::set_catalog, &["String"])?;
	contracts.json_ok::<_, Vec<Binding>>(document, views::policies::approve_catalog)?;
	contracts.request::<_, CatalogApprovals>(document, views::policies::approve_catalog)?;
	contracts.path(document, views::policies::approve_catalog, &["String"])?;
	contracts.json_ok::<_, ApprovalReview>(document, views::policies::catalog_review)?;
	contracts.query::<_, CatalogReviewQuery>(document, views::policies::catalog_review)?;
	contracts.path(document, views::policies::catalog_review, &["String"])?;
	contracts
		.response::<_, aidash_application::authorization::catalog::withdrawal::WithdrawalImpact>(
			document,
			views::policies::catalog_impact,
			200,
			"application/json",
		)?;
	contracts.query::<_, CatalogImpactQuery>(document, views::policies::catalog_impact)?;
	contracts.path(document, views::policies::catalog_impact, &["String"])?;
	contracts
		.json_ok::<_, CatalogReviewResult>(document, views::policies::submit_catalog_review)?;
	contracts
		.request::<_, ApprovalReviewSubmission>(document, views::policies::submit_catalog_review)?;
	contracts.path(
		document,
		views::policies::submit_catalog_review,
		&["String"],
	)?;
	contracts.json_ok::<_, CatalogApprovalRequestView>(
		document,
		views::policies::create_catalog_request,
	)?;
	contracts
		.request::<_, CatalogRequestInput>(document, views::policies::create_catalog_request)?;
	contracts.path(
		document,
		views::policies::create_catalog_request,
		&["String"],
	)?;
	contracts.json_ok::<_, CatalogApprovalRequestView>(
		document,
		views::policies::withdraw_catalog_request,
	)?;
	contracts.path(
		document,
		views::policies::withdraw_catalog_request,
		&["String", "Uuid"],
	)?;
	contracts.json_ok::<_, CatalogApprovalRequestView>(
		document,
		views::policies::decline_catalog_request,
	)?;
	contracts
		.request::<_, CatalogRequestDecline>(document, views::policies::decline_catalog_request)?;
	contracts.path(
		document,
		views::policies::decline_catalog_request,
		&["String", "Uuid"],
	)?;
	contracts.json_ok::<_, CatalogApprovalRequestPage>(
		document,
		views::policies::catalog_requests_mine,
	)?;
	contracts.query::<_, CatalogRequestPage>(document, views::policies::catalog_requests_mine)?;
	contracts.path(
		document,
		views::policies::catalog_requests_mine,
		&["String"],
	)?;
	contracts.json_ok::<_, CatalogApprovalRequestPage>(
		document,
		views::policies::catalog_requests_pending,
	)?;
	contracts
		.query::<_, CatalogRequestPage>(document, views::policies::catalog_requests_pending)?;
	contracts.path(
		document,
		views::policies::catalog_requests_pending,
		&["String"],
	)?;

	contracts
		.json_ok::<_, CatalogMailPreference>(document, views::policies::catalog_mail_preference)?;
	contracts.path(
		document,
		views::policies::catalog_mail_preference,
		&["String"],
	)?;
	contracts.request::<_, CatalogMailPreference>(
		document,
		views::policies::set_catalog_mail_preference,
	)?;
	contracts.json_ok::<_, CatalogMailPreference>(
		document,
		views::policies::set_catalog_mail_preference,
	)?;
	contracts.path(
		document,
		views::policies::set_catalog_mail_preference,
		&["String"],
	)?;
	contracts.json_ok::<_, CatalogPendingCount>(
		document,
		views::policies::catalog_requests_pending_count,
	)?;
	contracts.path(
		document,
		views::policies::catalog_requests_pending_count,
		&["String"],
	)?;
	contracts.json_ok::<_, IssuedCredential>(document, views::policies::issue_credential)?;
	contracts.request::<_, CredentialInput>(document, views::policies::issue_credential)?;
	contracts.path(document, views::policies::issue_credential, &["String"])?;
	contracts.json_ok::<_, Vec<Credential>>(document, views::policies::credentials)?;
	contracts.path(document, views::policies::credentials, &["String"])?;
	contracts
		.query::<_, super::policies::CredentialPage>(document, views::policies::credentials)?;
	contracts
		.json_ok::<_, serde_json::Value>(document, views::remote_commands::delivery_prepare)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryOpen>(
			document,
			views::remote_commands::delivery_prepare,
		)?;
	contracts.json_ok::<_, serde_json::Value>(document, views::remote_commands::delivery_commit)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryOpen>(
			document,
			views::remote_commands::delivery_commit,
		)?;
	contracts.json_ok::<_, serde_json::Value>(document, views::remote_commands::delivery_chunk)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryChunk>(
			document,
			views::remote_commands::delivery_chunk,
		)?;
	contracts.json_ok::<_, super::policies::CredentialRevocation>(
		document,
		views::policies::revoke_credential,
	)?;
	contracts.path(
		document,
		views::policies::revoke_credential,
		&["String", "Uuid"],
	)?;
	contracts.json_ok::<_, Snapshot>(document, views::policies::snapshot)?;
	contracts.path(document, views::policies::snapshot, &["String"])?;
	contracts
		.json_ok::<_, super::policies::PolicyReplacement>(document, views::policies::replace)?;
	contracts.request::<_, AuthorizationUpdate>(document, views::policies::replace)?;
	contracts.path(document, views::policies::replace, &["String"])?;
	contracts.json_ok::<_, Decision>(document, views::policies::evaluate)?;
	contracts.request::<_, Evaluation>(document, views::policies::evaluate)?;
	contracts.path(document, views::policies::evaluate, &["String"])?;
	contracts.json_ok::<_, Decision>(document, views::policies::simulate)?;
	contracts.request::<_, Evaluation>(document, views::policies::simulate)?;
	contracts.path(document, views::policies::simulate, &["String"])?;
	contracts.json_ok::<_, Vec<Value>>(document, views::policies::revisions)?;
	contracts.query::<_, AuthorizationPage>(document, views::policies::revisions)?;
	contracts.path(document, views::policies::revisions, &["String"])?;
	contracts.json_ok::<_, Vec<Value>>(document, views::policies::decisions)?;
	contracts.query::<_, DecisionPage>(document, views::policies::decisions)?;
	contracts.path(document, views::policies::decisions, &["String"])?;
	contracts.json_ok::<_, Vec<aidash_domain::safety_stop::Record>>(
		document,
		views::policies::safety_stops,
	)?;
	contracts.query::<_, crate::apps::execution::serializers::history::HistoryPage>(
		document,
		views::policies::safety_stops,
	)?;
	contracts.path(document, views::policies::safety_stops, &["String"])?;
	contracts.json_ok::<_, Vec<AuthorizationPeerMappingRevision>>(
		document,
		views::peer_mappings::history,
	)?;
	contracts.query::<_, HistoryPage>(document, views::peer_mappings::history)?;
	contracts.path(document, views::peer_mappings::history, &["String"])?;
	contracts.json_ok::<_, Vec<PeerMapping>>(document, views::peer_mappings::list)?;
	contracts.query::<_, MappingPage>(document, views::peer_mappings::list)?;
	contracts.path(document, views::peer_mappings::list, &["String"])?;
	contracts.json_ok::<_, PeerMapping>(document, views::peer_mappings::set)?;
	contracts.request::<_, PeerMappingInput>(document, views::peer_mappings::set)?;
	contracts.path(document, views::peer_mappings::set, &["String"])?;
	contracts.json_ok::<_, Vec<aidash_domain::federation::execution::TaskModelOption>>(
		document,
		views::remote_grants::task_models,
	)?;
	contracts.request::<_, aidash_domain::federation::execution::TaskModelOptionsInput>(
		document,
		views::remote_grants::task_models,
	)?;
	contracts.path(document, views::remote_grants::task_models, &["Uuid"])?;
	contracts.json_ok::<_, Vec<aidash_domain::federation::execution::TaskModelOption>>(
		document,
		views::peer_mappings::discover_task_models,
	)?;
	contracts.request::<_, aidash_domain::registry::EntityRef>(
		document,
		views::peer_mappings::discover_task_models,
	)?;
	contracts.json_ok::<_, aidash_domain::federation::execution::AgentMemoryRequirements>(
		document,
		views::remote_grants::agent_inspection,
	)?;
	contracts.request::<_, aidash_domain::federation::execution::AgentInspectionInput>(
		document,
		views::remote_grants::agent_inspection,
	)?;
	contracts.path(document, views::remote_grants::agent_inspection, &["Uuid"])?;
	contracts.json_ok::<_, Prepared>(document, views::remote_grants::prepare)?;
	contracts.request::<_, PrepareInput>(document, views::remote_grants::prepare)?;
	contracts.path(document, views::remote_grants::prepare, &["Uuid"])?;
	contracts.json_ok::<_, Prepared>(document, views::remote_grants::revoke)?;
	contracts.path(document, views::remote_grants::revoke, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionMessageReceipt>(document, views::remote_execution::message)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionMessageInput>(
			document,
			views::remote_execution::message,
		)?;
	contracts.path(
		document,
		views::remote_execution::message,
		&["Uuid", "Uuid"],
	)?;
	contracts
		.response::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionActivation>(
			document,
			views::remote_execution::control,
			200,
			"application/json",
		)?;
	contracts
		.request::<_, crate::apps::identity::serializers::peer_admission::RemoteExecutionControlInput>(
			document,
			views::remote_execution::control,
		)?;
	contracts.path(
		document,
		views::remote_execution::control,
		&["Uuid", "Uuid"],
	)?;
	contracts
		.response::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionActivation>(
			document,
			views::remote_execution::decline_call,
			200,
			"application/json",
		)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionDeclineInput>(
			document,
			views::remote_execution::decline_call,
		)?;
	contracts.path(
		document,
		views::remote_execution::decline_call,
		&["Uuid", "Uuid"],
	)?;
	contracts
		.response::<_, Vec<crate::apps::identity::serializers::remote_execution::RemoteExecutionStatus>>(
			document,
			views::remote_execution::list,
			200,
			"application/json",
		)?;
	contracts.path(document, views::remote_execution::list, &["Uuid"])?;
	contracts.json_ok::<_, aidash_domain::HumanRequest>(
		document,
		views::remote_execution::answer_human,
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution::RemoteHumanAnswer>(
			document,
			views::remote_execution::answer_human,
		)?;
	contracts.path(
		document,
		views::remote_execution::answer_human,
		&["Uuid", "Uuid"],
	)?;
	contracts
		.response::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionActivation>(
			document,
			views::remote_execution::activate,
			200,
			"application/json",
		)?;
	contracts.path(
		document,
		views::remote_execution::activate,
		&["Uuid", "Uuid"],
	)?;
	contracts.json_ok::<_, aidash_domain::federation::execution::admission::Activation>(
		document,
		views::peer_execution::activate,
	)?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::Input>(
		document,
		views::peer_execution::activate,
	)?;
	contracts.path(document, views::peer_execution::activate, &["Uuid"])?;
	contracts.json_ok::<_, aidash_domain::federation::execution::admission::Activation>(
		document,
		views::peer_execution::control,
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::peer_admission::RemoteExecutionControlInput>(
			document,
			views::peer_execution::control,
		)?;
	contracts.path(document, views::peer_execution::control, &["Uuid"])?;
	use aidash_domain::topology::migration::nodes as migration;
	contracts.request::<_, migration::PrepareRequest>(
		document,
		views::execution::topology_migration_prepare,
	)?;
	contracts.json_ok::<_, migration::PrepareResponse>(
		document,
		views::execution::topology_migration_prepare,
	)?;
	contracts.request::<_, migration::ApplyDecisionRequest>(
		document,
		views::execution::topology_migration_apply,
	)?;
	contracts.json_ok::<_, migration::ParticipantRecord>(
		document,
		views::execution::topology_migration_apply,
	)?;
	contracts.request::<_, migration::RereadRequest>(
		document,
		views::execution::topology_migration_outcome,
	)?;
	contracts.json_ok::<_, migration::RereadResponse>(
		document,
		views::execution::topology_migration_outcome,
	)?;
	contracts.json_ok::<_, aidash_domain::federation::execution::admission::Declined>(
		document,
		views::peer_execution::decline_call,
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::peer_admission::PeerDeclineCallInput>(
			document,
			views::peer_execution::decline_call,
		)?;
	contracts.path(document, views::peer_execution::decline_call, &["Uuid"])?;
	contracts.json_ok::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionMessageReceipt>(document, views::peer_execution::message)?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::MessageInput>(
		document,
		views::peer_execution::message,
	)?;
	contracts.path(document, views::peer_execution::message, &["Uuid"])?;
	contracts.json_ok::<_, Option<aidash_domain::federation::execution::admission::Activation>>(
		document,
		views::peer_execution::status,
	)?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::Input>(
		document,
		views::peer_execution::status,
	)?;
	contracts.json_ok::<_, serde_json::Value>(document, views::remote_commands::handle)?;
	contracts.request::<_, crate::apps::identity::serializers::remote_execution_commands::Input>(
		document,
		views::remote_commands::handle,
	)?;
	contracts
		.response::<_, crate::apps::identity::serializers::remote_execution_commands::AttachmentResponse>(
			document,
			views::remote_commands::thread_attachment,
			200,
			"application/json",
		)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::AttachmentInput>(
			document,
			views::remote_commands::thread_attachment,
		)?;
	contracts.response::<_, super::policies::CredentialRevocation>(
		document,
		views::policies::revoke_credential,
		202,
		"application/json",
	)?;
	contracts.response::<_, super::policies::PolicyReplacement>(
		document,
		views::policies::replace,
		202,
		"application/json",
	)?;
	contracts.json_ok::<_, Vec<uuid::Uuid>>(document, views::policies::transaction_revocations)?;
	contracts.path(
		document,
		views::policies::transaction_revocations,
		&["String"],
	)?;
	contracts.json_ok::<_, uuid::Uuid>(document, views::remote_execution::activation_binding)?;
	contracts.request::<_, super::remote::VerifyInput>(
		document,
		views::remote_execution::activation_binding,
	)?;
	contracts.json_ok::<_, crate::authorization::execution::management::ManagementView>(
		document,
		views::state_management::get,
	)?;
	contracts.query::<_, crate::authorization::execution::management::ManagementQuery>(
		document,
		views::state_management::get,
	)?;
	contracts.path(document, views::state_management::get, &["Uuid"])?;
	contracts.json_ok::<_, crate::authorization::execution::management::ManagementResult>(
		document,
		views::state_management::control,
	)?;
	contracts.request::<_, crate::authorization::execution::management::ManagementRequest>(
		document,
		views::state_management::control,
	)?;
	contracts.idempotency(document, views::state_management::control)?;
	contracts.path(document, views::state_management::control, &["Uuid"])?;
	contracts.json_ok::<_, Option<crate::semantic::remote::status::Provenance>>(
		document,
		views::provenance::provenance,
	)?;
	contracts.path(document, views::provenance::provenance, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, aidash_domain::Task>(document, views::provenance::follow_up)?;
	contracts.request::<_, crate::authorization::remote::execution::FollowUpInput>(
		document,
		views::provenance::follow_up,
	)?;
	contracts.path(document, views::provenance::follow_up, &["Uuid", "Uuid"])?;
	Ok(())
}
