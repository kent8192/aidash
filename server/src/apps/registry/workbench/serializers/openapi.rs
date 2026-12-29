//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::registry::workbench::serializers::audit::AuditPage;
use crate::apps::registry::workbench::serializers::audit::AuditQuery;
use crate::apps::registry::workbench::serializers::contracts::ArchiveInput;
use crate::apps::registry::workbench::serializers::contracts::CreateDraft;
use crate::apps::registry::workbench::serializers::contracts::Draft;
use crate::apps::registry::workbench::serializers::contracts::DraftShare;
use crate::apps::registry::workbench::serializers::contracts::RegisteredVersion;
use crate::apps::registry::workbench::serializers::contracts::Registration as WorkbenchContractsRegistration;
use crate::apps::registry::workbench::serializers::contracts::RevisionInput;
use crate::apps::registry::workbench::serializers::contracts::SaveDraft;
use crate::apps::registry::workbench::serializers::contracts::ShareInput;
use crate::apps::registry::workbench::serializers::contracts::TransferInput;
use crate::apps::registry::workbench::serializers::contracts::Validation;
use crate::apps::registry::workbench::serializers::incident::CreateIncident;
use crate::apps::registry::workbench::serializers::incident::Incident;
use crate::apps::registry::workbench::serializers::incident::IncidentEvent;
use crate::apps::registry::workbench::serializers::incident::UpdateIncident;
use crate::apps::registry::workbench::serializers::profile::ProfileInput;
use crate::apps::registry::workbench::serializers::profile::ProfileSummary;
use crate::apps::registry::workbench::serializers::profile::TestProfile;
use crate::apps::registry::workbench::serializers::test::TestApprovalAnswer;
use crate::apps::registry::workbench::serializers::test::TestInput;
use crate::apps::registry::workbench::serializers::test::TestLimits;
use crate::apps::registry::workbench::serializers::test::TestSession;
use crate::apps::registry::workbench::serializers::trust::Inspection as WorkbenchTrustInspection;
use crate::apps::registry::workbench::serializers::trust::PermissionContext;
use crate::apps::registry::workbench::serializers::trust::PermissionInput;
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts.json_ok::<_, Draft>(document, views::drafts::create)?;
	contracts.request::<_, CreateDraft>(document, views::drafts::create)?;
	contracts.json_ok::<_, Vec<Draft>>(document, views::drafts::list)?;
	contracts.json_ok::<_, Draft>(document, views::drafts::get)?;
	contracts.path(document, views::drafts::get, &["Uuid"])?;
	contracts.json_ok::<_, Draft>(document, views::drafts::save)?;
	contracts.request::<_, SaveDraft>(document, views::drafts::save)?;
	contracts.path(document, views::drafts::save, &["Uuid"])?;
	contracts.json_ok::<_, Draft>(document, views::drafts::duplicate)?;
	contracts.request::<_, RevisionInput>(document, views::drafts::duplicate)?;
	contracts.path(document, views::drafts::duplicate, &["Uuid"])?;
	contracts.json_ok::<_, Draft>(document, views::drafts::share)?;
	contracts.request::<_, ShareInput>(document, views::drafts::share)?;
	contracts.path(document, views::drafts::share, &["Uuid"])?;
	contracts.json_ok::<_, Vec<DraftShare>>(document, views::drafts::shares)?;
	contracts.path(document, views::drafts::shares, &["Uuid"])?;
	contracts.json_ok::<_, Draft>(document, views::drafts::transfer)?;
	contracts.request::<_, TransferInput>(document, views::drafts::transfer)?;
	contracts.path(document, views::drafts::transfer, &["Uuid"])?;
	contracts.json_ok::<_, Draft>(document, views::drafts::archive)?;
	contracts.request::<_, ArchiveInput>(document, views::drafts::archive)?;
	contracts.path(document, views::drafts::archive, &["Uuid"])?;
	contracts.json_ok::<_, Validation>(document, views::drafts::validate)?;
	contracts.request::<_, RevisionInput>(document, views::drafts::validate)?;
	contracts.path(document, views::drafts::validate, &["Uuid"])?;
	contracts.json_ok::<_, Vec<RegisteredVersion>>(document, views::drafts::versions)?;
	contracts.path(document, views::drafts::versions, &["Uuid"])?;
	contracts.json_ok::<_, WorkbenchContractsRegistration>(document, views::drafts::register)?;
	contracts.request::<_, RevisionInput>(document, views::drafts::register)?;
	contracts.path(document, views::drafts::register, &["Uuid"])?;
	contracts.json_ok::<_, AuditPage>(document, views::audit::audit)?;
	contracts.query::<_, AuditQuery>(document, views::audit::audit)?;
	contracts.path(document, views::audit::audit, &["String", "String"])?;
	contracts.json_ok::<_, Incident>(document, views::incident::create)?;
	contracts.request::<_, CreateIncident>(document, views::incident::create)?;
	contracts.path(document, views::incident::create, &["String", "String"])?;
	contracts.json_ok::<_, Vec<Incident>>(document, views::incident::list)?;
	contracts.path(document, views::incident::list, &["String", "String"])?;
	contracts.json_ok::<_, Incident>(document, views::incident::get)?;
	contracts.path(document, views::incident::get, &["Uuid"])?;
	contracts.json_ok::<_, Incident>(document, views::incident::update)?;
	contracts.request::<_, UpdateIncident>(document, views::incident::update)?;
	contracts.path(document, views::incident::update, &["Uuid"])?;
	contracts.json_ok::<_, Vec<IncidentEvent>>(document, views::incident::events)?;
	contracts.path(document, views::incident::events, &["Uuid"])?;
	contracts.json_ok::<_, Vec<ProfileSummary>>(document, views::profile::list)?;
	contracts.json_ok::<_, Vec<TestProfile>>(document, views::profile::administered)?;
	contracts.path(document, views::profile::administered, &["String"])?;
	contracts
		.query::<_, super::profile::ProfilePageQuery>(document, views::profile::administered)?;
	contracts.json_ok::<_, TestProfile>(document, views::profile::put)?;
	contracts.request::<_, ProfileInput>(document, views::profile::put)?;
	contracts.path(document, views::profile::put, &["String", "String"])?;
	contracts.json_ok::<_, TestLimits>(document, views::test::get_limits)?;
	contracts.path(document, views::test::get_limits, &["Uuid"])?;
	contracts.json_ok::<_, aidash_domain::registry::workbench::sandbox::TenantTestLimits>(
		document,
		views::test::tenant_limits,
	)?;
	contracts.path(document, views::test::tenant_limits, &["String"])?;
	contracts.json_ok::<_, aidash_domain::registry::workbench::sandbox::TenantTestLimits>(
		document,
		views::test::set_limits,
	)?;
	contracts.request::<_, TestLimits>(document, views::test::set_limits)?;
	contracts.path(document, views::test::set_limits, &["String"])?;
	contracts.json_ok::<_, Vec<TestSession>>(document, views::test::sessions)?;
	contracts.path(document, views::test::sessions, &["Uuid"])?;
	contracts.json_ok::<_, TestSession>(document, views::test::stop)?;
	contracts.path(document, views::test::stop, &["Uuid"])?;
	contracts.json_ok::<_, TestSession>(document, views::test::answer_approval)?;
	contracts.request::<_, TestApprovalAnswer>(document, views::test::answer_approval)?;
	contracts.path(document, views::test::answer_approval, &["Uuid"])?;
	contracts.json_ok::<_, TestSession>(document, views::test::start)?;
	contracts.request::<_, TestInput>(document, views::test::start)?;
	contracts.path(document, views::test::start, &["Uuid"])?;
	contracts.json_ok::<_, WorkbenchTrustInspection>(document, views::trust::inspect)?;
	contracts.path(document, views::trust::inspect, &["String", "String"])?;
	contracts.json_ok::<_, PermissionContext>(document, views::trust::permission_context)?;
	contracts.request::<_, PermissionInput>(document, views::trust::permission_context)?;
	contracts.path(
		document,
		views::trust::permission_context,
		&["String", "String"],
	)?;
	contracts.empty(document, views::trust::report, 200)?;
	contracts.path(document, views::trust::report, &["String", "String"])?;
	Ok(())
}
