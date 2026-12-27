//! Native typed contracts for core capabilities.
use super::super::views;
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;
pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::ConfiguredAgent>(
			document,
			views::management::configure_agent,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::configuration::Configure>(
			document,
			views::management::configure_agent,
		)?;
	contracts.path(document, views::management::configure_agent, &["String"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::AreaPage>(
			document,
			views::management::areas,
		)?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::AreaQuery>(
		document,
		views::management::areas,
	)?;
	contracts.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Area>(
		document,
		views::management::area_for_run,
	)?;
	contracts.path(document, views::management::area_for_run, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::file_read,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::ToolFileRead>(
			document,
			views::management::file_read,
		)?;
	contracts.path(document, views::management::file_read, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::file_search,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::ToolFileSearch>(
			document,
			views::management::file_search,
		)?;
	contracts.path(document, views::management::file_search, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::OperationResult>(
			document,
			views::management::shell,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::contracts::Shell>(
		document,
		views::management::shell,
	)?;
	contracts.path(document, views::management::shell, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::apply_patch,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::contracts::Patch>(
		document,
		views::management::apply_patch,
	)?;
	contracts.path(document, views::management::apply_patch, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::OperationResult>(
			document,
			views::management::shell_poll,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::OperationInput>(
			document,
			views::management::shell_poll,
		)?;
	contracts.path(document, views::management::shell_poll, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::OperationResult>(
			document,
			views::management::shell_cancel,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::OperationInput>(
			document,
			views::management::shell_cancel,
		)?;
	contracts.path(document, views::management::shell_cancel, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::SessionStatus>(
			document,
			views::management::session,
		)?;
	contracts.path(document, views::management::session, &["Uuid"])?;
	contracts.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Steered>(
		document,
		views::management::steer,
	)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::contracts::Steer>(
		document,
		views::management::steer,
	)?;
	contracts.path(document, views::management::steer, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::skills::SkillAttachment>(
			document,
			views::management::skill_import,
		)?;
	contracts.request::<_, crate::skill_import::ImportRequest>(
		document,
		views::management::skill_import,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::skill_list,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::skills::SkillList>(
		document,
		views::management::skill_list,
	)?;
	contracts.path(document, views::management::skill_list, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::skill_load,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::skills::SkillLoad>(
		document,
		views::management::skill_load,
	)?;
	contracts.path(document, views::management::skill_load, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::skill_read,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::skills::SkillRead>(
		document,
		views::management::skill_read,
	)?;
	contracts.path(document, views::management::skill_read, &["Uuid"])?;
	contracts.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Area>(
		document,
		views::management::thread_run,
	)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::contracts::Enqueue>(
		document,
		views::management::thread_run,
	)?;
	contracts.path(document, views::management::thread_run, &["Uuid", "String"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::outbound_get,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::approvals::Outbound>(
			document,
			views::management::outbound_get,
		)?;
	contracts.path(document, views::management::outbound_get, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::endpoints::OutboundPage>(
			document,
			views::management::outbound_history,
		)?;
	contracts.path(document, views::management::outbound_history, &["Uuid"])?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::Page>(
		document,
		views::management::outbound_history,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::ApprovalPage>(
			document,
			views::management::approval_list,
		)?;
	contracts
		.query::<_, crate::apps::execution::capabilities::serializers::endpoints::ApprovalQuery>(
			document,
			views::management::approval_list,
		)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::ApprovalDecided>(
			document,
			views::management::approval_decide,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::approvals::ApprovalDecision>(
			document,
			views::management::approval_decide,
		)?;
	contracts.path(document, views::management::approval_decide, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::Revoked>(
			document,
			views::management::approval_revoke,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::approvals::Revoke>(
		document,
		views::management::approval_revoke,
	)?;
	contracts.path(document, views::management::approval_revoke, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::Revoked>(
			document,
			views::management::grant_revoke,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::approvals::Revoke>(
		document,
		views::management::grant_revoke,
	)?;
	contracts.path(document, views::management::grant_revoke, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::python,
		)?;
	contracts.request::<_, crate::apps::execution::capabilities::serializers::python::Python>(
		document,
		views::management::python,
	)?;
	contracts.path(document, views::management::python, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::python_poll,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::OperationInput>(
			document,
			views::management::python_poll,
		)?;
	contracts.path(document, views::management::python_poll, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::contracts::Envelope>(
			document,
			views::management::python_cancel,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::contracts::OperationInput>(
			document,
			views::management::python_cancel,
		)?;
	contracts.path(document, views::management::python_cancel, &["Uuid"])?;
	contracts.json_ok::<_, crate::apps::execution::capabilities::serializers::references::Added>(
		document,
		views::management::reference_create,
	)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::references::FromUpload>(
			document,
			views::management::reference_create,
		)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::references::Reference>(
			document,
			views::management::reference_inspect,
		)?;
	contracts.path(document, views::management::reference_inspect, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::ReferenceRevocation>(
			document,
			views::management::reference_revocation,
		)?;
	contracts.path(document, views::management::reference_revocation, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::ReferenceRevoked>(
			document,
			views::management::reference_revoke,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::endpoints::ExpectedRevision>(
			document,
			views::management::reference_revoke,
		)?;
	contracts.path(document, views::management::reference_revoke, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::endpoints::DownloadChunk>(
			document,
			views::management::reference_download,
		)?;
	contracts.path(document, views::management::reference_download, &["Uuid"])?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::Offset>(
		document,
		views::management::reference_download,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::endpoints::DownloadChunk>(
			document,
			views::management::command_output_download,
		)?;
	contracts.path(
		document,
		views::management::command_output_download,
		&["Uuid", "Uuid", "Uuid"],
	)?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::Offset>(
		document,
		views::management::command_output_download,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::PreviewAvailability>(
			document,
			views::previews::availability,
		)?;
	contracts.path(document, views::previews::remote_ticket, &["Uuid"])?;
	contracts.request::<_, aidash_domain::federation::preview::Target>(
		document,
		views::previews::remote_ticket,
	)?;
	contracts.json_ok::<_, aidash_domain::federation::preview::Ticket>(
		document,
		views::previews::remote_ticket,
	)?;
	contracts.path(document, views::previews::remote_inspect, &["Uuid"])?;
	contracts.json_ok::<_, aidash_domain::federation::preview::Inspection>(
		document,
		views::previews::remote_inspect,
	)?;
	contracts.path(document, views::live_previews::live_preview, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus>(
			document,
			views::live_previews::live_preview,
		)?;
	contracts.path(document, views::live_previews::live_preview_stop, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::LivePreviewStatus>(
			document,
			views::live_previews::live_preview_stop,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::previews::LivePreviewTicketInput>(
			document,
			views::live_previews::live_ticket,
		)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::PreviewTicket>(
			document,
			views::live_previews::live_ticket,
		)?;
	{
		use crate::apps::execution::capabilities::serializers::capacity::{
			CapacityLimitsInput, CapacityLimitsList, CapacityLimitsRemoved, CapacityLimitsRow,
		};
		contracts.json_ok::<_, Vec<super::capacity::AllocationHealth>>(
			document,
			views::capacity::allocations,
		)?;
		contracts
			.json_ok::<_, Vec<super::capacity::OutageRow>>(document, views::capacity::outages)?;
		contracts.json_ok::<_, CapacityLimitsList>(document, views::capacity::list)?;
		contracts.request::<_, CapacityLimitsInput>(document, views::capacity::set_deployment)?;
		contracts.json_ok::<_, CapacityLimitsRow>(document, views::capacity::set_deployment)?;
		contracts.request::<_, CapacityLimitsInput>(document, views::capacity::set_tenant)?;
		contracts.path(document, views::capacity::set_tenant, &["String"])?;
		contracts.json_ok::<_, CapacityLimitsRow>(document, views::capacity::set_tenant)?;
		contracts.path(document, views::capacity::remove_tenant, &["String"])?;
		contracts.json_ok::<_, CapacityLimitsRemoved>(document, views::capacity::remove_tenant)?;
	}
	contracts.path(document, views::live_previews::handover_ticket, &["Uuid"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::PreviewTicket>(
			document,
			views::live_previews::handover_ticket,
		)?;
	contracts.path(document, views::live_previews::preview_limits, &["String"])?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::TenantPreviewLimits>(
			document,
			views::live_previews::preview_limits,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::previews::PreviewLimitInput>(
			document,
			views::live_previews::set_preview_limits,
		)?;
	contracts.path(
		document,
		views::live_previews::set_preview_limits,
		&["String"],
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::previews::TenantPreviewLimits>(
			document,
			views::live_previews::set_preview_limits,
		)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::OperationPage>(
			document,
			views::management::operation_history,
		)?;
	contracts.path(document, views::management::operation_history, &["Uuid"])?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::Page>(
		document,
		views::management::operation_history,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::endpoints::ReferencePage>(
			document,
			views::management::reference_list,
		)?;
	contracts.query::<_, crate::apps::execution::capabilities::serializers::endpoints::Page>(
		document,
		views::management::reference_list,
	)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::management::DeletedThread>(
			document,
			views::management::thread_delete,
		)?;
	contracts
		.request::<_, crate::apps::execution::capabilities::serializers::thread_lifecycle::DeleteThread>(
			document,
			views::management::thread_delete,
		)?;
	contracts.path(document, views::management::thread_delete, &["Uuid"])?;
	Ok(())
}
