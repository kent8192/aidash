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
	contracts.response::<_, super::tenant_administration::TenantAdministration>(
		document,
		views::tenant_administration::overview,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::tenant_administration::overview,
		&["String"],
	)?;
	contracts.response::<_, Vec<super::tenant_administration::InvitationApprovalNotice>>(
		document,
		views::tenant_administration::invitation_approvals,
		200,
		"application/json",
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
		contracts.response::<_, aidash_domain::provider::cache::report::Report>(
			document,
			v::cache_diagnostics,
			200,
			"application/json",
		)?;
		contracts.path(document, v::registrations, &["String"])?;
		contracts.query::<_, oidc::AdminMappingPage>(document, v::registrations)?;
		contracts.response::<_, Vec<a::TenantRegistration>>(
			document,
			v::registrations,
			200,
			"application/json",
		)?;
		contracts.path(document, v::approve, &["String", "Uuid"])?;
		contracts.request::<_, a::TenantApproval>(document, v::approve)?;
		contracts.response::<_, oidc::ApprovedMapping>(
			document,
			v::approve,
			200,
			"application/json",
		)?;
		contracts.path(document, v::reject, &["String", "Uuid"])?;
		contracts.response::<_, oidc::Registration>(
			document,
			v::reject,
			200,
			"application/json",
		)?;
		contracts.path(document, v::mappings, &["String"])?;
		contracts.query::<_, oidc::AdminMappingPage>(document, v::mappings)?;
		contracts.response::<_, Vec<a::TenantMapping>>(
			document,
			v::mappings,
			200,
			"application/json",
		)?;
		contracts.path(document, v::disable_mapping, &["String", "Uuid"])?;
		contracts.request::<_, oidc::MappingRevision>(document, v::disable_mapping)?;
		contracts.empty(document, v::disable_mapping, 204)?;
		contracts.path(document, v::update_memberships, &["String", "String"])?;
		contracts.request::<_, a::MembershipUpdate>(document, v::update_memberships)?;
		contracts.response::<_, a::Membership>(
			document,
			v::update_memberships,
			200,
			"application/json",
		)?;
	}
	{
		use super::tenant_administration::CredentialMaximum;
		use views::tenant_administration::{credential_maximum, set_credential_maximum};
		contracts.response::<_, CredentialMaximum>(
			document,
			credential_maximum,
			200,
			"application/json",
		)?;
		contracts.path(document, credential_maximum, &["String"])?;
		contracts.request::<_, CredentialMaximum>(document, set_credential_maximum)?;
		contracts.response::<_, CredentialMaximum>(
			document,
			set_credential_maximum,
			200,
			"application/json",
		)?;
		contracts.path(document, set_credential_maximum, &["String"])?;
	}
	{
		use super::manual_keys as k;
		use views::manual_keys as v;
		contracts.query::<_, k::RegistrationKeySelector>(document, v::registration_status)?;
		contracts.request::<_, k::RegistrationKeyChange>(document, v::registration_change)?;
		contracts.response::<_, k::ReceivingKeyStatus>(
			document,
			v::registration_status,
			200,
			"application/json",
		)?;
		contracts.response::<_, k::ReceivingKeyStatus>(
			document,
			v::registration_change,
			200,
			"application/json",
		)?;
		contracts.path(document, v::registration_status, &["String", "String"])?;
		contracts.path(document, v::registration_change, &["String", "String"])?;
	}
	contracts.response::<_, aidash_domain::subnodes::SubnodeLimits>(
		document,
		views::tenant_administration::subnode_limits,
		200,
		"application/json",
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
	contracts.response::<_, aidash_domain::subnodes::SubnodeLimits>(
		document,
		views::tenant_administration::set_subnode_limits,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::tenant_administration::set_subnode_limits,
		&["String"],
	)?;

	use super::desktop;
	{
		use super::memory_scope::{Settings, Update};
		use views::memory_scope as view;
		contracts.response::<_, Settings>(document, view::get, 200, "application/json")?;
		contracts.path(document, view::get, &["String"])?;
		contracts.request::<_, Update>(document, view::update)?;
		contracts.response::<_, Settings>(document, view::update, 200, "application/json")?;
		contracts.path(document, view::update, &["String"])?;
	}
	{
		use crate::apps::identity::repositories::embedding_settings::{Response, Update};
		use views::embedding_settings as view;
		contracts.response::<_, Response>(document, view::get, 200, "application/json")?;
		contracts.path(document, view::get, &["String"])?;
		contracts.request::<_, Update>(document, view::update)?;
		contracts.response::<_, Response>(document, view::update, 200, "application/json")?;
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
		contracts.response::<_, GoalJudgeModel>(
			document,
			view::judge_get,
			200,
			"application/json",
		)?;
		contracts.response::<_, GoalJudgeModel>(
			document,
			view::judge_update,
			200,
			"application/json",
		)?;
		contracts.path(document, view::configurator_thread, &["String"])?;
		contracts.request::<_, super::execution_settings::ConfiguratorThread>(
			document,
			view::configurator_thread,
		)?;
		contracts.response::<_, aidash_domain::threads::ThreadOpened>(
			document,
			view::configurator_thread,
			200,
			"application/json",
		)?;
		contracts.path(document, view::conductor_get, &["String"])?;
		contracts.path(document, view::conductor_update, &["String"])?;
		contracts.request::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_update,
		)?;
		contracts.response::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_get,
			200,
			"application/json",
		)?;
		contracts.response::<_, super::execution_settings::ConductorModel>(
			document,
			view::conductor_update,
			200,
			"application/json",
		)?;
		contracts.response::<_, TenantExecutionSettings>(
			document,
			view::get,
			200,
			"application/json",
		)?;
		contracts.path(document, view::get, &["String"])?;
		contracts.request::<_, TenantExecutionSettingsUpdate>(document, view::update)?;
		contracts.response::<_, TenantExecutionSettings>(
			document,
			view::update,
			200,
			"application/json",
		)?;
		contracts.path(document, view::update, &["String"])?;
	}
	{
		use super::standing_instructions::{Instructions, Update};
		use views::standing_instructions as view;
		contracts.response::<_, Instructions>(document, view::tenant, 200, "application/json")?;
		contracts.path(document, view::tenant, &["String"])?;
		contracts.request::<_, Update>(document, view::tenant_update)?;
		contracts.response::<_, Instructions>(
			document,
			view::tenant_update,
			200,
			"application/json",
		)?;
		contracts.path(document, view::tenant_update, &["String"])?;
		contracts.response::<_, Instructions>(document, view::node, 200, "application/json")?;
		contracts.path(document, view::node, &["String", "String"])?;
		contracts.request::<_, Update>(document, view::node_update)?;
		contracts.response::<_, Instructions>(
			document,
			view::node_update,
			200,
			"application/json",
		)?;
		contracts.path(document, view::node_update, &["String", "String"])?;
	}
	{
		use super::budgets::{BudgetUpdate, BudgetView};
		use aidash_domain::budgets::Definition;
		use views::budgets as view;
		contracts.response::<_, Vec<BudgetView>>(document, view::list, 200, "application/json")?;
		contracts.path(document, view::list, &["String"])?;
		contracts.request::<_, Definition>(document, view::create)?;
		contracts.response::<_, BudgetView>(document, view::create, 200, "application/json")?;
		contracts.path(document, view::create, &["String"])?;
		contracts.request::<_, BudgetUpdate>(document, view::update)?;
		contracts.response::<_, BudgetView>(document, view::update, 200, "application/json")?;
		contracts.path(document, view::update, &["String", "Uuid"])?;
		contracts.empty(document, view::remove, 204)?;
		contracts.path(document, view::remove, &["String", "Uuid"])?;
	}
	{
		use super::flows::FlowStopped;
		use aidash_application::org_chart::OrgChart;
		use views::org_chart as view;
		contracts.response::<_, OrgChart>(document, view::chart, 200, "application/json")?;
		contracts.path(document, view::chart, &["String"])?;
		contracts.response::<_, FlowStopped>(document, view::stop_flow, 200, "application/json")?;
		contracts.path(document, view::stop_flow, &["String", "Uuid"])?;
	}
	{
		use super::data_protection::{Impact, Settings, Update};
		use aidash_domain::data_protection::DataProtection;
		use views::data_protection as view;
		contracts.response::<_, Settings>(document, view::get_policy, 200, "application/json")?;
		contracts.path(document, view::get_policy, &["String"])?;
		contracts.request::<_, Update>(document, view::update_policy)?;
		contracts.response::<_, Settings>(
			document,
			view::update_policy,
			200,
			"application/json",
		)?;
		contracts.path(document, view::update_policy, &["String"])?;
		contracts.query::<_, DataProtection>(document, view::impact_preview)?;
		contracts.response::<_, Impact>(document, view::impact_preview, 200, "application/json")?;
		contracts.path(document, view::impact_preview, &["String"])?;
		contracts.request::<_, DataProtection>(document, view::impact)?;
		contracts.response::<_, Impact>(document, view::impact, 200, "application/json")?;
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
		contracts.response::<_, Vec<t::TenantRecord>>(
			document,
			views::tenants::list,
			200,
			"application/json",
		)?;
		contracts.query::<_, PageQuery>(document, views::tenants::list)?;
		contracts.request::<_, t::LabelUpdate>(document, views::tenants::relabel)?;
		contracts.response::<_, t::TenantLabel>(
			document,
			views::tenants::relabel,
			200,
			"application/json",
		)?;
		contracts.path(document, views::tenants::relabel, &["String"])?;
		{
			use super::time_zones as tz;
			contracts.response::<_, tz::TimeZones>(
				document,
				views::time_zones::mine,
				200,
				"application/json",
			)?;
			contracts.path(document, views::time_zones::mine, &["String"])?;
			contracts.request::<_, tz::TimeZoneChange>(document, views::time_zones::set_mine)?;
			contracts.response::<_, tz::TimeZones>(
				document,
				views::time_zones::set_mine,
				200,
				"application/json",
			)?;
			contracts.path(document, views::time_zones::set_mine, &["String"])?;
			contracts.request::<_, tz::TenantTimeZoneUpdate>(
				document,
				views::time_zones::set_tenant_default,
			)?;
			contracts.response::<_, tz::TenantTimeZone>(
				document,
				views::time_zones::set_tenant_default,
				200,
				"application/json",
			)?;
			contracts.path(document, views::time_zones::set_tenant_default, &["String"])?;
		}
		{
			use super::nodes as n;
			contracts.response::<_, Vec<n::NodeRecord>>(
				document,
				views::nodes::list,
				200,
				"application/json",
			)?;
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
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::relabel,
				200,
				"application/json",
			)?;
			contracts.path(document, views::nodes::relabel, &["String", "String"])?;
			contracts.request::<_, n::NodeDeletionRequest>(document, views::nodes::delete)?;
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::make_default,
				200,
				"application/json",
			)?;
			contracts.path(document, views::nodes::make_default, &["String", "String"])?;
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::delete,
				200,
				"application/json",
			)?;
			contracts.path(document, views::nodes::delete, &["String", "String"])?;
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::restore,
				200,
				"application/json",
			)?;
			contracts.path(document, views::nodes::restore, &["String", "String"])?;
			contracts.response::<_, n::NodeRecord>(
				document,
				views::nodes::purge,
				200,
				"application/json",
			)?;
			contracts.path(document, views::nodes::purge, &["String", "String"])?;
			{
				use super::node_registrations as r;
				use super::tool_asks::{ToolAskPage, ToolAsks};
				contracts.response::<_, Vec<r::RegistrationRecord>>(
					document,
					views::node_registrations::list,
					200,
					"application/json",
				)?;
				contracts.path(
					document,
					views::node_registrations::list,
					&["String", "String"],
				)?;
				contracts.query::<_, MappingPage>(document, views::node_registrations::list)?;
				contracts.response::<_, Vec<r::RegistrationRevision>>(
					document,
					views::node_registrations::history,
					200,
					"application/json",
				)?;
				contracts.path(
					document,
					views::node_registrations::history,
					&["String", "String"],
				)?;
				contracts.query::<_, HistoryPage>(document, views::node_registrations::history)?;
				contracts
					.request::<_, r::RegistrationInput>(document, views::node_registrations::set)?;
				contracts.response::<_, r::RegistrationRecord>(
					document,
					views::node_registrations::set,
					200,
					"application/json",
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
				contracts.response::<_, r::RegistrationRecord>(
					document,
					views::node_registrations::set_tool_lists,
					200,
					"application/json",
				)?;
				contracts.path(
					document,
					views::node_registrations::set_tool_lists,
					&["String", "String", "String"],
				)?;
				contracts.response::<_, ToolAsks>(
					document,
					views::node_registrations::tool_asks,
					200,
					"application/json",
				)?;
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
		contracts.response::<_, t::TenantDeletionView>(
			document,
			views::tenants::delete,
			200,
			"application/json",
		)?;
		contracts.path(document, views::tenants::delete, &["String"])?;
		contracts.response::<_, t::TenantDeletionView>(
			document,
			views::tenants::restore,
			200,
			"application/json",
		)?;
		contracts.path(document, views::tenants::restore, &["String"])?;
		contracts.response::<_, t::TenantDeletionView>(
			document,
			views::tenants::purge,
			200,
			"application/json",
		)?;
		contracts.path(document, views::tenants::purge, &["String"])?;
		contracts.request::<_, inv::InvitationRequest>(document, views::invitations::issue)?;
		contracts.response::<_, inv::IssuedInvitation>(
			document,
			views::invitations::issue,
			201,
			"application/json",
		)?;
		contracts.path(document, views::invitations::issue, &["String"])?;
		contracts.response::<_, Vec<inv::InvitationView>>(
			document,
			views::invitations::list,
			200,
			"application/json",
		)?;
		contracts.path(document, views::invitations::list, &["String"])?;
		contracts.response::<_, inv::InvitationView>(
			document,
			views::invitations::revoke,
			200,
			"application/json",
		)?;
		contracts.path(document, views::invitations::revoke, &["String", "Uuid"])?;
		// The holder's public endpoints, typed like the administrative ones.
		contracts.request::<_, inv::InvitationLink>(document, views::invitations::inspect)?;
		contracts.response::<_, inv::InvitationPreview>(
			document,
			views::invitations::inspect,
			200,
			"application/json",
		)?;
		contracts.request::<_, inv::InvitationLink>(document, views::invitations::redeem)?;
		contracts.response::<_, super::oidc::Registration>(
			document,
			views::invitations::redeem,
			200,
			"application/json",
		)?;
	}
	{
		use super::oauth_clients as oc;
		use aidash_application::oauth_clients::{Metadata as ClientMetadata, ScopeCeiling};
		contracts.response::<_, Vec<ClientMetadata>>(
			document,
			views::oauth_clients::list,
			200,
			"application/json",
		)?;
		contracts.path(document, views::oauth_clients::list, &["String"])?;
		contracts.response::<_, ClientMetadata>(
			document,
			views::oauth_clients::get_record,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::oauth_clients::get_record,
			&["String", "Uuid"],
		)?;
		contracts.request::<_, oc::Write>(document, views::oauth_clients::put_collection)?;
		contracts.response::<_, ClientMetadata>(
			document,
			views::oauth_clients::put_collection,
			200,
			"application/json",
		)?;
		contracts.path(document, views::oauth_clients::put_collection, &["String"])?;
		contracts.request::<_, oc::Write>(document, views::oauth_clients::put_record)?;
		contracts.response::<_, ClientMetadata>(
			document,
			views::oauth_clients::put_record,
			200,
			"application/json",
		)?;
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
		contracts.response::<_, Option<ScopeCeiling>>(
			document,
			views::oauth_clients::ceiling,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::oauth_clients::ceiling,
			&["String", "String"],
		)?;
		contracts.request::<_, oc::CeilingWrite>(document, views::oauth_clients::put_ceiling)?;
		contracts.response::<_, ScopeCeiling>(
			document,
			views::oauth_clients::put_ceiling,
			200,
			"application/json",
		)?;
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
		contracts.response::<_, Vec<SecretMetadata>>(
			document,
			views::tenant_secrets::list,
			200,
			"application/json",
		)?;
		contracts.path(document, views::tenant_secrets::list, &["String"])?;
		contracts.response::<_, SecretMetadata>(
			document,
			views::tenant_secrets::get_record,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::tenant_secrets::get_record,
			&["String", "String"],
		)?;
		contracts.query::<_, ts::OwnerQuery>(document, views::tenant_secrets::get_record)?;
		contracts.request::<_, ts::Write>(document, views::tenant_secrets::put_record)?;
		contracts.response::<_, SecretMetadata>(
			document,
			views::tenant_secrets::put_record,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::tenant_secrets::put_record,
			&["String", "String"],
		)?;
		contracts.request::<_, ts::Revision>(document, views::tenant_secrets::delete_record)?;
		contracts.response::<_, SecretMetadata>(
			document,
			views::tenant_secrets::delete_record,
			200,
			"application/json",
		)?;
		contracts.path(
			document,
			views::tenant_secrets::delete_record,
			&["String", "String"],
		)?;
	}
	contracts.response::<_, Vec<Metadata>>(
		document,
		views::provider_credentials::list,
		200,
		"application/json",
	)?;
	contracts.query::<_, pc::Page>(document, views::provider_credentials::list)?;
	contracts.path(document, views::provider_credentials::list, &["String"])?;
	contracts.request::<_, pc::Supply>(document, views::provider_credentials::supply)?;
	contracts.response::<_, pc::Supplied>(
		document,
		views::provider_credentials::supply,
		200,
		"application/json",
	)?;
	contracts.path(document, views::provider_credentials::supply, &["String"])?;
	contracts.response::<_, Metadata>(
		document,
		views::provider_credentials::get_record,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::get_record,
		&["String", "Uuid"],
	)?;
	contracts.request::<_, pc::Revision>(document, views::provider_credentials::revoke)?;
	contracts.response::<_, Metadata>(
		document,
		views::provider_credentials::revoke,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::revoke,
		&["String", "Uuid"],
	)?;
	contracts.request::<_, pc::Revision>(document, views::provider_credentials::delete_record)?;
	contracts.response::<_, Metadata>(
		document,
		views::provider_credentials::delete_record,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::delete_record,
		&["String", "Uuid"],
	)?;
	contracts.response::<_, Vec<ProviderBinding>>(
		document,
		views::provider_credentials::list_bindings,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::list_bindings,
		&["String"],
	)?;
	contracts.response::<_, ProviderBinding>(
		document,
		views::provider_credentials::get_binding,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::get_binding,
		&["String", "String"],
	)?;
	contracts
		.request::<_, pc::BindingUpdate>(document, views::provider_credentials::update_binding)?;
	contracts.response::<_, ProviderBinding>(
		document,
		views::provider_credentials::update_binding,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::provider_credentials::update_binding,
		&["String", "String"],
	)?;
	{
		use super::oauth_connections as c;
		use aidash_application::oauth_connections::{Disconnection, Metadata};
		use views::oauth_connections as v;
		contracts.response::<_, Vec<Metadata>>(document, v::list, 200, "application/json")?;
		contracts.path(document, v::list, &["String"])?;
		contracts.response::<_, Disconnection>(document, v::disconnect, 200, "application/json")?;
		contracts.path(document, v::disconnect, &["String", "Uuid"])?;
		contracts.response::<_, Vec<Metadata>>(document, v::members, 200, "application/json")?;
		contracts.path(document, v::members, &["String", "String"])?;
		contracts.response::<_, Disconnection>(
			document,
			v::force_disconnect,
			200,
			"application/json",
		)?;
		contracts.path(document, v::force_disconnect, &["String", "String", "Uuid"])?;
		contracts.response::<_, c::Probe>(document, v::probe, 200, "application/json")?;
		contracts.query::<_, c::ProbeQuery>(document, v::probe)?;
		contracts.path(document, v::probe, &["String"])?;
		contracts.request::<_, c::Start>(document, v::start)?;
		contracts.response::<_, c::Started>(document, v::start, 200, "application/json")?;
		contracts.path(document, v::start, &["String"])?;
	}

	{
		use super::site_signins as s;
		use aidash_application::site_signins::{Deletion, Summary};
		use views::site_signins as v;
		contracts.response::<_, Vec<Summary>>(document, v::mine, 200, "application/json")?;
		contracts.path(document, v::mine, &["String"])?;
		contracts.response::<_, Deletion>(document, v::delete_mine, 200, "application/json")?;
		contracts.path(document, v::delete_mine, &["String", "String"])?;
		contracts.response::<_, Deletion>(document, v::administer, 200, "application/json")?;
		contracts.query::<_, s::AdministerQuery>(document, v::administer)?;
		contracts.path(document, v::administer, &["String"])?;
	}
	{
		use super::provider_authorizations as pa;
		contracts.request::<_, pa::Start>(document, views::provider_authorizations::start)?;
		contracts.response::<_, pa::Started>(
			document,
			views::provider_authorizations::start,
			200,
			"application/json",
		)?;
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
		contracts.response::<_, plan::Status>(document, v::status, 200, "application/json")?;
		contracts.path(document, v::status, &["String", "String"])?;
		contracts.request::<_, plan::Start>(document, v::start)?;
		contracts.response::<_, plan::Started>(document, v::start, 200, "application/json")?;
		contracts.path(document, v::start, &["String", "String"])?;
		contracts.request::<_, plan::Complete>(document, v::complete)?;
		contracts.response::<_, plan::Completed>(document, v::complete, 200, "application/json")?;
		contracts.path(document, v::complete, &["String", "String"])?;
		contracts.request::<_, plan::Poll>(document, v::received)?;
		contracts.response::<_, plan::Received>(document, v::received, 200, "application/json")?;
		contracts.path(document, v::received, &["String", "String"])?;
		contracts.request::<_, plan::Disconnect>(document, v::disconnect)?;
		contracts.response::<_, aidash_application::plan_connections::Disconnection>(
			document,
			v::disconnect,
			200,
			"application/json",
		)?;
		contracts.path(document, v::disconnect, &["String", "String"])?;
		contracts.response::<_, plan::Models>(document, v::models, 200, "application/json")?;
		contracts.path(document, v::models, &["String", "String"])?;
	}
	{
		use super::approval_preferences as approval;
		use views::approval_preferences as v;
		contracts.response::<_, approval::Preferences>(
			document,
			v::preferences,
			200,
			"application/json",
		)?;
		contracts.path(document, v::preferences, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::preferences)?;
		contracts.request::<_, approval::PreferencesUpdate>(document, v::update_preferences)?;
		contracts.response::<_, approval::Preferences>(
			document,
			v::update_preferences,
			200,
			"application/json",
		)?;
		contracts.path(document, v::update_preferences, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::update_preferences)?;
		contracts.response::<_, approval::Rules>(document, v::rules, 200, "application/json")?;
		contracts.path(document, v::rules, &["String"])?;
		contracts.request::<_, approval::RuleInput>(document, v::add_rule)?;
		contracts.response::<_, approval::Rule>(document, v::add_rule, 201, "application/json")?;
		contracts.path(document, v::add_rule, &["String"])?;
		contracts.empty(document, v::delete_rule, 204)?;
		contracts.path(document, v::delete_rule, &["String", "Uuid"])?;
		contracts.response::<_, approval::Settings>(
			document,
			v::settings_of,
			200,
			"application/json",
		)?;
		contracts.path(document, v::settings_of, &["String", "String"])?;
		contracts.response::<_, approval::ApprovalDecider>(
			document,
			v::decider,
			200,
			"application/json",
		)?;
		contracts.path(document, v::decider, &["String"])?;
		contracts.query::<_, approval::NodeQuery>(document, v::decider)?;
		contracts.response::<_, approval::ThreadMode>(
			document,
			v::thread_mode,
			200,
			"application/json",
		)?;
		contracts.path(document, v::thread_mode, &["Uuid"])?;
		contracts.request::<_, approval::ThreadModeUpdate>(document, v::set_thread_mode)?;
		contracts.response::<_, approval::ThreadMode>(
			document,
			v::set_thread_mode,
			200,
			"application/json",
		)?;
		contracts.path(document, v::set_thread_mode, &["Uuid"])?;
	}

	contracts.response::<_, desktop::Started>(
		document,
		views::desktop::start,
		200,
		"application/json",
	)?;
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
	contracts.response::<_, desktop::Tokens>(
		document,
		views::desktop::exchange,
		200,
		"application/json",
	)?;
	contracts.request::<_, desktop::Exchange>(document, views::desktop::exchange)?;
	contracts.response::<_, desktop::Tokens>(
		document,
		views::desktop::refresh,
		200,
		"application/json",
	)?;
	contracts.request::<_, desktop::Renewal>(document, views::desktop::refresh)?;
	contracts.empty(document, views::desktop::revoke, 204)?;
	contracts.request::<_, desktop::Revocation>(document, views::desktop::revoke)?;
	contracts.response::<_, SessionResponse>(
		document,
		views::management::session,
		200,
		"application/json",
	)?;
	contracts.response::<_, Vec<Binding>>(
		document,
		views::policies::catalog,
		200,
		"application/json",
	)?;
	contracts.path(document, views::policies::catalog, &["String"])?;
	contracts.query::<_, super::policies::CatalogQuery>(document, views::policies::catalog)?;
	contracts.response::<_, Binding>(
		document,
		views::policies::set_catalog,
		200,
		"application/json",
	)?;
	contracts.request::<_, CatalogInput>(document, views::policies::set_catalog)?;
	contracts.path(document, views::policies::set_catalog, &["String"])?;
	contracts.response::<_, Vec<Binding>>(
		document,
		views::policies::approve_catalog,
		200,
		"application/json",
	)?;
	contracts.request::<_, CatalogApprovals>(document, views::policies::approve_catalog)?;
	contracts.path(document, views::policies::approve_catalog, &["String"])?;
	contracts.response::<_, ApprovalReview>(
		document,
		views::policies::catalog_review,
		200,
		"application/json",
	)?;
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
	contracts.response::<_, CatalogReviewResult>(
		document,
		views::policies::submit_catalog_review,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, ApprovalReviewSubmission>(document, views::policies::submit_catalog_review)?;
	contracts.path(
		document,
		views::policies::submit_catalog_review,
		&["String"],
	)?;
	contracts.response::<_, CatalogApprovalRequestView>(
		document,
		views::policies::create_catalog_request,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, CatalogRequestInput>(document, views::policies::create_catalog_request)?;
	contracts.path(
		document,
		views::policies::create_catalog_request,
		&["String"],
	)?;
	contracts.response::<_, CatalogApprovalRequestView>(
		document,
		views::policies::withdraw_catalog_request,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::withdraw_catalog_request,
		&["String", "Uuid"],
	)?;
	contracts.response::<_, CatalogApprovalRequestView>(
		document,
		views::policies::decline_catalog_request,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, CatalogRequestDecline>(document, views::policies::decline_catalog_request)?;
	contracts.path(
		document,
		views::policies::decline_catalog_request,
		&["String", "Uuid"],
	)?;
	contracts.response::<_, CatalogApprovalRequestPage>(
		document,
		views::policies::catalog_requests_mine,
		200,
		"application/json",
	)?;
	contracts.query::<_, CatalogRequestPage>(document, views::policies::catalog_requests_mine)?;
	contracts.path(
		document,
		views::policies::catalog_requests_mine,
		&["String"],
	)?;
	contracts.response::<_, CatalogApprovalRequestPage>(
		document,
		views::policies::catalog_requests_pending,
		200,
		"application/json",
	)?;
	contracts
		.query::<_, CatalogRequestPage>(document, views::policies::catalog_requests_pending)?;
	contracts.path(
		document,
		views::policies::catalog_requests_pending,
		&["String"],
	)?;

	contracts.response::<_, CatalogMailPreference>(
		document,
		views::policies::catalog_mail_preference,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::catalog_mail_preference,
		&["String"],
	)?;
	contracts.request::<_, CatalogMailPreference>(
		document,
		views::policies::set_catalog_mail_preference,
	)?;
	contracts.response::<_, CatalogMailPreference>(
		document,
		views::policies::set_catalog_mail_preference,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::set_catalog_mail_preference,
		&["String"],
	)?;
	contracts.response::<_, CatalogPendingCount>(
		document,
		views::policies::catalog_requests_pending_count,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::catalog_requests_pending_count,
		&["String"],
	)?;
	contracts.response::<_, IssuedCredential>(
		document,
		views::policies::issue_credential,
		200,
		"application/json",
	)?;
	contracts.request::<_, CredentialInput>(document, views::policies::issue_credential)?;
	contracts.path(document, views::policies::issue_credential, &["String"])?;
	contracts.response::<_, Vec<Credential>>(
		document,
		views::policies::credentials,
		200,
		"application/json",
	)?;
	contracts.path(document, views::policies::credentials, &["String"])?;
	contracts
		.query::<_, super::policies::CredentialPage>(document, views::policies::credentials)?;
	contracts.response::<_, serde_json::Value>(
		document,
		views::remote_commands::delivery_prepare,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryOpen>(
			document,
			views::remote_commands::delivery_prepare,
		)?;
	contracts.response::<_, serde_json::Value>(
		document,
		views::remote_commands::delivery_commit,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryOpen>(
			document,
			views::remote_commands::delivery_commit,
		)?;
	contracts.response::<_, serde_json::Value>(
		document,
		views::remote_commands::delivery_chunk,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::remote_execution_commands::DeliveryChunk>(
			document,
			views::remote_commands::delivery_chunk,
		)?;
	contracts.response::<_, super::policies::CredentialRevocation>(
		document,
		views::policies::revoke_credential,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::revoke_credential,
		&["String", "Uuid"],
	)?;
	contracts.response::<_, Snapshot>(
		document,
		views::policies::snapshot,
		200,
		"application/json",
	)?;
	contracts.path(document, views::policies::snapshot, &["String"])?;
	contracts.response::<_, super::policies::PolicyReplacement>(
		document,
		views::policies::replace,
		200,
		"application/json",
	)?;
	contracts.request::<_, AuthorizationUpdate>(document, views::policies::replace)?;
	contracts.path(document, views::policies::replace, &["String"])?;
	contracts.response::<_, Decision>(
		document,
		views::policies::evaluate,
		200,
		"application/json",
	)?;
	contracts.request::<_, Evaluation>(document, views::policies::evaluate)?;
	contracts.path(document, views::policies::evaluate, &["String"])?;
	contracts.response::<_, Decision>(
		document,
		views::policies::simulate,
		200,
		"application/json",
	)?;
	contracts.request::<_, Evaluation>(document, views::policies::simulate)?;
	contracts.path(document, views::policies::simulate, &["String"])?;
	contracts.response::<_, Vec<Value>>(
		document,
		views::policies::revisions,
		200,
		"application/json",
	)?;
	contracts.query::<_, AuthorizationPage>(document, views::policies::revisions)?;
	contracts.path(document, views::policies::revisions, &["String"])?;
	contracts.response::<_, Vec<Value>>(
		document,
		views::policies::decisions,
		200,
		"application/json",
	)?;
	contracts.query::<_, DecisionPage>(document, views::policies::decisions)?;
	contracts.path(document, views::policies::decisions, &["String"])?;
	contracts.response::<_, Vec<aidash_domain::safety_stop::Record>>(
		document,
		views::policies::safety_stops,
		200,
		"application/json",
	)?;
	contracts.query::<_, crate::apps::execution::serializers::history::HistoryPage>(
		document,
		views::policies::safety_stops,
	)?;
	contracts.path(document, views::policies::safety_stops, &["String"])?;
	contracts.response::<_, Vec<AuthorizationPeerMappingRevision>>(
		document,
		views::peer_mappings::history,
		200,
		"application/json",
	)?;
	contracts.query::<_, HistoryPage>(document, views::peer_mappings::history)?;
	contracts.path(document, views::peer_mappings::history, &["String"])?;
	contracts.response::<_, Vec<PeerMapping>>(
		document,
		views::peer_mappings::list,
		200,
		"application/json",
	)?;
	contracts.query::<_, MappingPage>(document, views::peer_mappings::list)?;
	contracts.path(document, views::peer_mappings::list, &["String"])?;
	contracts.response::<_, PeerMapping>(
		document,
		views::peer_mappings::set,
		200,
		"application/json",
	)?;
	contracts.request::<_, PeerMappingInput>(document, views::peer_mappings::set)?;
	contracts.path(document, views::peer_mappings::set, &["String"])?;
	contracts.response::<_, Vec<aidash_domain::federation::execution::TaskModelOption>>(
		document,
		views::remote_grants::task_models,
		200,
		"application/json",
	)?;
	contracts.request::<_, aidash_domain::federation::execution::TaskModelOptionsInput>(
		document,
		views::remote_grants::task_models,
	)?;
	contracts.path(document, views::remote_grants::task_models, &["Uuid"])?;
	contracts.response::<_, Vec<aidash_domain::federation::execution::TaskModelOption>>(
		document,
		views::peer_mappings::discover_task_models,
		200,
		"application/json",
	)?;
	contracts.request::<_, aidash_domain::registry::EntityRef>(
		document,
		views::peer_mappings::discover_task_models,
	)?;
	contracts.response::<_, aidash_domain::federation::execution::AgentMemoryRequirements>(
		document,
		views::remote_grants::agent_inspection,
		200,
		"application/json",
	)?;
	contracts.request::<_, aidash_domain::federation::execution::AgentInspectionInput>(
		document,
		views::remote_grants::agent_inspection,
	)?;
	contracts.path(document, views::remote_grants::agent_inspection, &["Uuid"])?;
	contracts.response::<_, Prepared>(
		document,
		views::remote_grants::prepare,
		200,
		"application/json",
	)?;
	contracts.request::<_, PrepareInput>(document, views::remote_grants::prepare)?;
	contracts.path(document, views::remote_grants::prepare, &["Uuid"])?;
	contracts.response::<_, Prepared>(
		document,
		views::remote_grants::revoke,
		200,
		"application/json",
	)?;
	contracts.path(document, views::remote_grants::revoke, &["Uuid", "Uuid"])?;
	contracts.response::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionMessageReceipt>(document,views::remote_execution::message,200,"application/json")?;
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
	contracts.response::<_, aidash_domain::HumanRequest>(
		document,
		views::remote_execution::answer_human,
		200,
		"application/json",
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
	contracts.response::<_, aidash_domain::federation::execution::admission::Activation>(
		document,
		views::peer_execution::activate,
		200,
		"application/json",
	)?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::Input>(
		document,
		views::peer_execution::activate,
	)?;
	contracts.path(document, views::peer_execution::activate, &["Uuid"])?;
	contracts.response::<_, aidash_domain::federation::execution::admission::Activation>(
		document,
		views::peer_execution::control,
		200,
		"application/json",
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
	contracts.response::<_, migration::PrepareResponse>(
		document,
		views::execution::topology_migration_prepare,
		200,
		"application/json",
	)?;
	contracts.request::<_, migration::ApplyDecisionRequest>(
		document,
		views::execution::topology_migration_apply,
	)?;
	contracts.response::<_, migration::ParticipantRecord>(
		document,
		views::execution::topology_migration_apply,
		200,
		"application/json",
	)?;
	contracts.request::<_, migration::RereadRequest>(
		document,
		views::execution::topology_migration_outcome,
	)?;
	contracts.response::<_, migration::RereadResponse>(
		document,
		views::execution::topology_migration_outcome,
		200,
		"application/json",
	)?;
	contracts.response::<_, aidash_domain::federation::execution::admission::Declined>(
		document,
		views::peer_execution::decline_call,
		200,
		"application/json",
	)?;
	contracts
		.request::<_, crate::apps::identity::serializers::peer_admission::PeerDeclineCallInput>(
			document,
			views::peer_execution::decline_call,
		)?;
	contracts.path(document, views::peer_execution::decline_call, &["Uuid"])?;
	contracts.response::<_, crate::apps::identity::serializers::remote_execution::RemoteExecutionMessageReceipt>(document,views::peer_execution::message,200,"application/json")?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::MessageInput>(
		document,
		views::peer_execution::message,
	)?;
	contracts.path(document, views::peer_execution::message, &["Uuid"])?;
	contracts.response::<_, Option<aidash_domain::federation::execution::admission::Activation>>(
		document,
		views::peer_execution::status,
		200,
		"application/json",
	)?;
	contracts.request::<_, crate::apps::identity::serializers::peer_admission::Input>(
		document,
		views::peer_execution::status,
	)?;
	contracts.response::<_, serde_json::Value>(
		document,
		views::remote_commands::handle,
		200,
		"application/json",
	)?;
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
	contracts.response::<_, Vec<uuid::Uuid>>(
		document,
		views::policies::transaction_revocations,
		200,
		"application/json",
	)?;
	contracts.path(
		document,
		views::policies::transaction_revocations,
		&["String"],
	)?;
	contracts.response::<_, uuid::Uuid>(
		document,
		views::remote_execution::activation_binding,
		200,
		"application/json",
	)?;
	contracts.request::<_, super::remote::VerifyInput>(
		document,
		views::remote_execution::activation_binding,
	)?;
	contracts.response::<_, crate::authorization::execution::management::ManagementView>(
		document,
		views::state_management::get,
		200,
		"application/json",
	)?;
	contracts.query::<_, crate::authorization::execution::management::ManagementQuery>(
		document,
		views::state_management::get,
	)?;
	contracts.path(document, views::state_management::get, &["Uuid"])?;
	contracts.response::<_, crate::authorization::execution::management::ManagementResult>(
		document,
		views::state_management::control,
		200,
		"application/json",
	)?;
	contracts.request::<_, crate::authorization::execution::management::ManagementRequest>(
		document,
		views::state_management::control,
	)?;
	contracts.idempotency(document, views::state_management::control)?;
	contracts.path(document, views::state_management::control, &["Uuid"])?;
	contracts.response::<_, Option<crate::semantic::remote::status::Provenance>>(
		document,
		views::provenance::provenance,
		200,
		"application/json",
	)?;
	contracts.path(document, views::provenance::provenance, &["Uuid", "Uuid"])?;
	contracts.response::<_, aidash_domain::Task>(
		document,
		views::provenance::follow_up,
		200,
		"application/json",
	)?;
	contracts.request::<_, crate::authorization::remote::execution::FollowUpInput>(
		document,
		views::provenance::follow_up,
	)?;
	contracts.path(document, views::provenance::follow_up, &["Uuid", "Uuid"])?;
	Ok(())
}
