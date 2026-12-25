//! OpenAPI contract registration for Tenant Apps REST endpoints (#1658).
use super::{
	duty_drafts::{CreateAppDutyRequest, CreatedAppDuty, DutyDraftRequest, ShownDutyDraft},
	listings::{PublishAppRequest, PublishedAppDto, TakeInAppRequest},
	service::{
		AppPlacementDto, AppTicketResponseDto, CreatePlacementRequest, IssueTicketRequest,
		PlacementAuditEntryDto, SelectServingVersionRequest, ServingVersionDto, SetAlwaysOnRequest,
		TenantAppSummaryDto, UpdatePlacementRequest, WithdrawVersionRequest,
	},
	trials::OpenTrialRequest,
	views::{self, NodeQuery},
};
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	let json = "application/json";

	contracts.query::<_, NodeQuery>(document, views::list_tenant_apps)?;
	contracts.response::<_, Vec<TenantAppSummaryDto>>(
		document,
		views::list_tenant_apps,
		200,
		json,
	)?;

	contracts.binary_request_as(
		document,
		views::install_marketplace,
		"application/octet-stream",
	)?;
	contracts.response::<_, TenantAppSummaryDto>(
		document,
		views::install_marketplace,
		201,
		json,
	)?;

	contracts.path(document, views::get_tenant_app, &["String"])?;
	contracts.response::<_, TenantAppSummaryDto>(document, views::get_tenant_app, 200, json)?;

	contracts.path(document, views::select_serving_version, &["String"])?;
	contracts.request::<_, SelectServingVersionRequest>(document, views::select_serving_version)?;
	contracts.response::<_, ServingVersionDto>(
		document,
		views::select_serving_version,
		200,
		json,
	)?;

	contracts.path(document, views::open_trial, &["String", "String"])?;
	contracts.request::<_, OpenTrialRequest>(document, views::open_trial)?;
	contracts.response::<_, AppPlacementDto>(document, views::open_trial, 200, json)?;

	contracts.path(document, views::withdraw_version, &["String", "String"])?;
	contracts.request::<_, WithdrawVersionRequest>(document, views::withdraw_version)?;
	contracts.empty(document, views::withdraw_version, 204)?;

	contracts.path(document, views::publish_version, &["String", "String"])?;
	contracts.request::<_, PublishAppRequest>(document, views::publish_version)?;
	contracts.response::<_, PublishedAppDto>(document, views::publish_version, 200, json)?;

	contracts.path(document, views::take_in_listing, &["String"])?;
	contracts.request::<_, TakeInAppRequest>(document, views::take_in_listing)?;
	contracts.response::<_, TenantAppSummaryDto>(document, views::take_in_listing, 201, json)?;

	contracts.path(document, views::set_always_on, &["String"])?;
	contracts.request::<_, SetAlwaysOnRequest>(document, views::set_always_on)?;
	contracts.response::<_, ServingVersionDto>(document, views::set_always_on, 200, json)?;

	contracts.query::<_, NodeQuery>(document, views::list_placements)?;
	contracts.response::<_, Vec<AppPlacementDto>>(document, views::list_placements, 200, json)?;

	contracts.request::<_, CreatePlacementRequest>(document, views::create_placement)?;
	contracts.response::<_, AppPlacementDto>(document, views::create_placement, 201, json)?;

	contracts.query::<_, NodeQuery>(document, views::warm_placements)?;
	contracts.empty(document, views::warm_placements, 204)?;

	contracts.path(document, views::get_placement, &["Uuid"])?;
	contracts.response::<_, AppPlacementDto>(document, views::get_placement, 200, json)?;

	contracts.path(document, views::update_placement, &["Uuid"])?;
	contracts.request::<_, UpdatePlacementRequest>(document, views::update_placement)?;
	contracts.response::<_, AppPlacementDto>(document, views::update_placement, 200, json)?;

	contracts.path(document, views::delete_placement, &["Uuid"])?;
	contracts.empty(document, views::delete_placement, 204)?;

	contracts.path(document, views::list_placement_audit, &["Uuid"])?;
	contracts.response::<_, Vec<PlacementAuditEntryDto>>(
		document,
		views::list_placement_audit,
		200,
		json,
	)?;

	contracts.path(document, views::issue_ticket, &["Uuid"])?;
	contracts.request::<_, IssueTicketRequest>(document, views::issue_ticket)?;
	contracts.response::<_, AppTicketResponseDto>(document, views::issue_ticket, 200, json)?;

	contracts.path(document, views::pin_placement, &["Uuid"])?;
	contracts.response::<_, AppPlacementDto>(document, views::pin_placement, 200, json)?;

	contracts.path(document, views::unpin_placement, &["Uuid"])?;
	contracts.response::<_, AppPlacementDto>(document, views::unpin_placement, 200, json)?;

	contracts.path(document, views::draft_duty, &["Uuid"])?;
	contracts.request::<_, DutyDraftRequest>(document, views::draft_duty)?;
	contracts.response::<_, ShownDutyDraft>(document, views::draft_duty, 200, json)?;

	contracts.path(document, views::create_duty, &["Uuid"])?;
	contracts.request::<_, CreateAppDutyRequest>(document, views::create_duty)?;
	contracts.response::<_, CreatedAppDuty>(document, views::create_duty, 201, json)?;

	Ok(())
}
