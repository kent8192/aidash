//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::federation::remote::serializers::actions::SentResponse;
use crate::apps::workspaces::repositories::topology::{CardTopology, ThreadDetail};
use crate::apps::workspaces::serializers::channels::ChannelAttachment;
use crate::apps::workspaces::serializers::channels::ChannelAttachmentDescription;
use crate::apps::workspaces::serializers::channels::ChannelAttachmentFromUpload;
use crate::apps::workspaces::serializers::channels::ChannelHistoryQuery;
use crate::apps::workspaces::serializers::channels::ChannelMessage;
use crate::apps::workspaces::serializers::channels::ChannelMessageInput;
use crate::apps::workspaces::serializers::channels::ChannelMessagePage;
use crate::apps::workspaces::serializers::entities::NewTask;
use crate::apps::workspaces::serializers::entities::Task;
use crate::apps::workspaces::serializers::entities::Thread;
use crate::apps::workspaces::serializers::management::AbandonInput;
use crate::apps::workspaces::serializers::management::ThreadInput;
use crate::apps::workspaces::serializers::management::TitleInput;
use crate::apps::workspaces::serializers::scratch::{
	ScratchCreate, ScratchLimits, ScratchList, ScratchMember, ScratchSettingsError, ScratchView,
};
use crate::apps::workspaces::serializers::tasks::PageQuery;
use crate::apps::workspaces::serializers::tasks::TaskPage;
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts.json_ok::<_, Vec<aidash_domain::threads::kanban::PendingCompletionReview>>(
		document,
		views::management::completion_reviews,
	)?;
	contracts
		.json_ok::<_, aidash_domain::threads::kanban::Board>(document, views::management::kanban)?;
	contracts
		.query::<_, aidash_domain::threads::kanban::Cursors>(document, views::management::kanban)?;
	contracts.path(document, views::management::kanban, &["String"])?;
	contracts.json_ok::<_, aidash_domain::settlement::ReportSnapshot>(
		document,
		views::management::reports,
	)?;
	contracts.path(document, views::management::reports, &["String"])?;
	contracts.json_ok::<_, super::management::ThreadVisibility>(
		document,
		views::management::set_thread_visibility,
	)?;
	contracts.request::<_, super::management::ThreadVisibility>(
		document,
		views::management::set_thread_visibility,
	)?;
	contracts.path(
		document,
		views::management::set_thread_visibility,
		&["String"],
	)?;
	// Duties (#1011, from the Schedules of #557).
	{
		use super::duties::{
			DeletedView, DetailView, DutyListQuery, DutyView, NoticesView, RunNowView,
			SuccessorInput,
		};
		use aidash_domain::duties::{Definition, Patch};
		let json = "application/json";
		contracts.path(document, views::duties::thread_list, &["Uuid"])?;
		contracts.response::<_, Vec<DutyView>>(document, views::duties::thread_list, 200, json)?;
		contracts.path(document, views::duties::create, &["Uuid"])?;
		contracts.request::<_, Definition>(document, views::duties::create)?;
		contracts.response::<_, DutyView>(document, views::duties::create, 200, json)?;
		contracts.query::<_, DutyListQuery>(document, views::duties::list)?;
		contracts.response::<_, Vec<DutyView>>(document, views::duties::list, 200, json)?;
		contracts.response::<_, NoticesView>(document, views::duties::notices, 200, json)?;
		contracts.path(document, views::duties::read, &["Uuid"])?;
		contracts.response::<_, DetailView>(document, views::duties::read, 200, json)?;
		contracts.path(document, views::duties::update, &["Uuid"])?;
		contracts.request::<_, Patch>(document, views::duties::update)?;
		contracts.response::<_, DutyView>(document, views::duties::update, 200, json)?;
		contracts.path(document, views::duties::pause, &["Uuid"])?;
		contracts.response::<_, DutyView>(document, views::duties::pause, 200, json)?;
		contracts.path(document, views::duties::resume, &["Uuid"])?;
		contracts.response::<_, DutyView>(document, views::duties::resume, 200, json)?;
		contracts.path(document, views::duties::successor, &["Uuid"])?;
		contracts.request::<_, SuccessorInput>(document, views::duties::successor)?;
		contracts.response::<_, DutyView>(document, views::duties::successor, 200, json)?;
		contracts.path(document, views::duties::take_over, &["Uuid"])?;
		contracts.response::<_, DutyView>(document, views::duties::take_over, 200, json)?;
		contracts.path(document, views::duties::run_now, &["Uuid"])?;
		contracts.response::<_, RunNowView>(document, views::duties::run_now, 200, json)?;
		contracts.path(document, views::duties::remove, &["Uuid"])?;
		contracts.response::<_, DeletedView>(document, views::duties::remove, 200, json)?;
	}
	// Duty Triggers and events (#1011).
	{
		use super::duties::{DeletedView, DutyEventReceipt};
		use crate::apps::workspaces::services::duty_events::TriggerView;
		use aidash_domain::duties::events::{CreateTrigger, DutyEvent};
		use views::duty_events as view;
		let json = "application/json";
		contracts.path(document, view::list, &["Uuid"])?;
		contracts.response::<_, Vec<TriggerView>>(document, view::list, 200, json)?;
		contracts.path(document, view::create, &["Uuid"])?;
		contracts.request::<_, CreateTrigger>(document, view::create)?;
		contracts.response::<_, TriggerView>(document, view::create, 200, json)?;
		contracts.path(document, view::replace_secret, &["Uuid", "Uuid"])?;
		contracts.response::<_, TriggerView>(document, view::replace_secret, 200, json)?;
		contracts.path(document, view::remove, &["Uuid", "Uuid"])?;
		contracts.response::<_, DeletedView>(document, view::remove, 200, json)?;
		contracts.path(document, view::events, &["Uuid"])?;
		contracts.query::<_, super::duties::DutyEventsQuery>(document, view::events)?;
		contracts.response::<_, Vec<DutyEvent>>(document, view::events, 200, json)?;
		contracts.path(document, view::redeliver, &["Uuid", "Uuid"])?;
		contracts.response::<_, DutyEvent>(document, view::redeliver, 200, json)?;
		contracts.path(document, view::webhook, &["Uuid"])?;
		contracts.response::<_, DutyEventReceipt>(document, view::webhook, 200, json)?;
		// Another Node's event for a `node_event` trigger (#1013).
		contracts.request::<_, super::duties::NodeEventInput>(document, view::node_event)?;
		contracts.response::<_, DutyEventReceipt>(document, view::node_event, 200, json)?;
	}
	contracts.request::<_, ScratchCreate>(document, views::scratch::create)?;
	contracts.json_ok::<_, ScratchView>(document, views::scratch::create)?;
	contracts.response::<_, ScratchSettingsError<'_>>(
		document,
		views::scratch::create,
		400,
		"application/json",
	)?;
	contracts.query::<_, ScratchList>(document, views::scratch::limits)?;
	contracts.json_ok::<_, ScratchLimits>(document, views::scratch::limits)?;
	contracts.query::<_, ScratchList>(document, views::scratch::list)?;
	contracts.json_ok::<_, Vec<ScratchView>>(document, views::scratch::list)?;
	contracts.json_ok::<_, ScratchView>(document, views::scratch::read)?;
	contracts.path(document, views::scratch::reset_system, &["Uuid"])?;
	contracts.request::<_, super::scratch::SystemReset>(document, views::scratch::reset_system)?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::reset_system)?;
	contracts.path(document, views::scratch::allocation, &["Uuid"])?;
	contracts.query::<_, super::scratch::AllocationQuery>(document, views::scratch::allocation)?;
	contracts
		.json_ok::<_, crate::apps::execution::capabilities::serializers::capacity::AllocationHealth>(
			document,
			views::scratch::allocation,
		)?;
	contracts.path(document, views::scratch::changes, &["Uuid"])?;
	contracts.query::<_, super::scratch::ChangePage>(document, views::scratch::changes)?;
	contracts.json_ok::<_, super::scratch::SystemChangesPage>(document, views::scratch::changes)?;
	contracts.path(document, views::scratch::read, &["Uuid"])?;
	contracts.path(document, views::scratch::threads, &["Uuid"])?;
	contracts.query::<_, super::scratch::ScratchThreadsQuery>(document, views::scratch::threads)?;
	contracts.json_ok::<_, super::scratch::ScratchThreads>(document, views::scratch::threads)?;
	contracts.path(document, views::scratch::duties, &["Uuid"])?;
	contracts.query::<_, super::scratch::ScratchDutiesQuery>(document, views::scratch::duties)?;
	contracts.json_ok::<_, super::scratch::ScratchDuties>(document, views::scratch::duties)?;
	use crate::apps::execution::repositories::task_pods::inspection::{LayerUsage, SystemChange};
	contracts.path(document, views::scratch::layers, &["Uuid"])?;
	contracts.json_ok::<_, Vec<LayerUsage>>(document, views::scratch::layers)?;
	contracts.path(document, views::scratch::system_changes, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, Vec<SystemChange>>(document, views::scratch::system_changes)?;
	contracts.path(document, views::scratch::clear_layer, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::clear_layer)?;
	contracts.path(document, views::scratch::discard_layer, &["Uuid", "Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::discard_layer)?;
	contracts.path(
		document,
		views::scratch::save_layer_again,
		&["Uuid", "Uuid"],
	)?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::save_layer_again)?;
	contracts
		.request::<_, super::scratch::ScratchSettingsUpdate>(document, views::scratch::settings)?;
	contracts.request::<_, ScratchMember>(document, views::scratch::add_member)?;
	contracts.request::<_, ScratchMember>(document, views::scratch::remove_member)?;
	contracts.path(document, views::scratch::settings, &["Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::settings)?;
	contracts.response::<_, ScratchSettingsError<'_>>(
		document,
		views::scratch::settings,
		400,
		"application/json",
	)?;
	contracts.path(document, views::scratch::add_member, &["Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::add_member)?;
	contracts.path(document, views::scratch::clear_thread, &["Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::clear_thread)?;
	contracts.path(document, views::scratch::remove_member, &["Uuid"])?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::remove_member)?;
	contracts.path(document, views::scratch::clear, &["Uuid"])?;
	contracts.request::<_, super::scratch::ScratchClear>(document, views::scratch::clear)?;
	contracts.json_ok::<_, super::scratch::ScratchClearResult>(document, views::scratch::clear)?;
	contracts.path(document, views::scratch::remove, &["Uuid"])?;
	contracts.query::<_, super::scratch::ScratchDeleteQuery>(document, views::scratch::remove)?;
	contracts.json_ok::<_, SentResponse>(document, views::scratch::remove)?;
	contracts.json_ok::<_, TaskPage>(document, views::management::task_list)?;
	contracts.query::<_, PageQuery>(document, views::management::task_list)?;
	contracts.json_ok::<_, aidash_domain::threads::ThreadOpened>(
		document,
		views::management::thread_create,
	)?;
	use crate::apps::workspaces::repositories::goals::{Change, Detail};
	contracts.path(document, views::management::task_goal, &["Uuid"])?;
	contracts.path(document, views::management::task_goal_change, &["Uuid"])?;
	contracts.request::<_, Change>(document, views::management::task_goal_change)?;
	contracts.json_ok::<_, Detail>(document, views::management::task_goal)?;
	contracts.json_ok::<_, Detail>(document, views::management::task_goal_change)?;
	contracts.path(
		document,
		views::management::task_call_acknowledge,
		&["Uuid", "Uuid"],
	)?;
	contracts.request::<_, crate::apps::workspaces::repositories::goals::Acknowledge>(
		document,
		views::management::task_call_acknowledge,
	)?;
	contracts.json_ok::<_, Detail>(document, views::management::task_call_acknowledge)?;
	contracts.request::<_, ThreadInput>(document, views::management::thread_create)?;
	contracts.path(document, views::management::thread_correct, &["Uuid"])?;
	contracts.request::<_, super::management::CorrectionInput>(
		document,
		views::management::thread_correct,
	)?;
	contracts.json_ok::<_, aidash_domain::threads::ThreadOpened>(
		document,
		views::management::thread_correct,
	)?;
	for status in [400, 403, 404, 409] {
		contracts.empty(document, views::management::thread_correct, status)?;
	}
	contracts.path(document, views::management::save_topology, &["Uuid"])?;
	contracts.path(document, views::management::save_playbook_draft, &["Uuid"])?;
	contracts.request::<_, super::management::SaveTopology>(
		document,
		views::management::save_playbook_draft,
	)?;
	contracts.idempotency(document, views::management::save_playbook_draft)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::contracts::RegistryCreateResult>(
		document,
		views::management::save_playbook_draft,
	)?;
	contracts.response::<_, super::management::DraftPending>(
		document,
		views::management::save_playbook_draft,
		202,
		"application/json",
	)?;
	contracts.response::<_, crate::apps::registry::serializers::contracts::PlaybookRefusal>(
		document,
		views::management::save_playbook_draft,
		400,
		"application/json",
	)?;
	contracts.response::<_, super::management::DraftConflict>(
		document,
		views::management::save_playbook_draft,
		409,
		"application/json",
	)?;
	contracts.request::<_, super::management::SaveTopology>(
		document,
		views::management::save_topology,
	)?;
	contracts.json_ok::<_, crate::apps::registry::serializers::contracts::RegistryCreateResult>(
		document,
		views::management::save_topology,
	)?;
	use super::super::repositories::{
		topology_history::{HistoryPage, HistoryQuery},
		topology_requests::{EditRequest, PostedRequest},
	};
	contracts.path(
		document,
		views::management::lift_send_hold,
		&["Uuid", "i64"],
	)?;
	contracts.json_ok::<_, super::management::SendHoldLifted>(
		document,
		views::management::lift_send_hold,
	)?;
	for status in [400, 403, 404, 409] {
		contracts.empty(document, views::management::lift_send_hold, status)?;
	}
	contracts.path(document, views::management::topology_history, &["Uuid"])?;
	contracts.query::<_, HistoryQuery>(document, views::management::topology_history)?;
	contracts.json_ok::<_, HistoryPage>(document, views::management::topology_history)?;
	contracts.path(document, views::management::topology_request, &["Uuid"])?;
	contracts.request::<_, EditRequest>(document, views::management::topology_request)?;
	contracts.json_ok::<_, PostedRequest>(document, views::management::topology_request)?;
	contracts.request_header::<_, uuid::Uuid>(
		document,
		views::management::topology_request,
		"Idempotency-Key",
	)?;
	for status in [400, 403, 404, 409] {
		contracts.empty(document, views::management::topology_request, status)?;
	}
	contracts.path(
		document,
		views::management::queue_limit,
		&["Uuid", "String"],
	)?;
	contracts.request::<_, super::management::QueueLimitInput>(
		document,
		views::management::queue_limit,
	)?;
	contracts.json_ok::<_, super::super::repositories::queue_limits::Applied>(
		document,
		views::management::queue_limit,
	)?;
	for status in [400, 403, 404, 409, 422] {
		contracts.empty(document, views::management::queue_limit, status)?;
	}
	contracts.path(
		document,
		views::management::queue_resume,
		&["Uuid", "String"],
	)?;
	contracts.json_ok::<_, aidash_domain::topology::work_queue::WorkQueueSummary>(
		document,
		views::management::queue_resume,
	)?;
	for status in [403, 404, 409] {
		contracts.empty(document, views::management::queue_resume, status)?;
	}
	contracts.path(
		document,
		views::management::queue_pilot,
		&["Uuid", "String"],
	)?;
	contracts.request::<_, super::management::PilotDecisionInput>(
		document,
		views::management::queue_pilot,
	)?;
	contracts.json_ok::<_, aidash_domain::topology::work_queue::WorkQueueSummary>(
		document,
		views::management::queue_pilot,
	)?;
	for status in [400, 403, 404, 409, 422] {
		contracts.empty(document, views::management::queue_pilot, status)?;
	}
	contracts.path(
		document,
		views::management::queue_close,
		&["Uuid", "String"],
	)?;
	contracts.json_ok::<_, aidash_domain::topology::work_queue::WorkQueueSummary>(
		document,
		views::management::queue_close,
	)?;
	for status in [403, 404, 409] {
		contracts.empty(document, views::management::queue_close, status)?;
	}
	contracts.path(document, views::management::topology, &["Uuid"])?;
	contracts.json_ok::<_, CardTopology>(document, views::management::topology)?;
	contracts.json_ok::<_, ThreadDetail>(document, views::management::thread_get)?;
	contracts.path(document, views::management::thread_get, &["Uuid"])?;
	contracts.query::<_, super::management::ThreadSnapshotQuery>(
		document,
		views::management::thread_get,
	)?;
	contracts.json_ok::<_, Thread>(document, views::management::thread_update)?;
	contracts.request::<_, TitleInput>(document, views::management::thread_update)?;
	contracts.path(document, views::management::thread_update, &["Uuid"])?;
	contracts.json_ok::<_, Task>(document, views::management::task_create)?;
	contracts.response::<_, super::management::TaskCreateError>(
		document,
		views::management::task_create,
		400,
		"application/json",
	)?;
	contracts.request::<_, NewTask>(document, views::management::task_create)?;
	contracts.path(document, views::management::task_create, &["Uuid"])?;
	contracts.json_ok::<_, Task>(document, views::management::task_abandon)?;
	contracts.request::<_, AbandonInput>(document, views::management::task_abandon)?;
	contracts.path(document, views::management::task_abandon, &["Uuid"])?;
	contracts.json_ok::<_, ChannelMessage>(document, views::channels::channel_message_create)?;
	contracts
		.request::<_, ChannelMessageInput>(document, views::channels::channel_message_create)?;
	contracts.path(document, views::channels::channel_message_create, &["Uuid"])?;
	contracts
		.json_ok::<_, ChannelMessagePage>(document, views::channels::channel_message_history)?;
	contracts
		.query::<_, ChannelHistoryQuery>(document, views::channels::channel_message_history)?;
	contracts.path(
		document,
		views::channels::channel_message_history,
		&["Uuid"],
	)?;
	contracts
		.json_ok::<_, ChannelAttachment>(document, views::channels::channel_attachment_upload)?;
	contracts.request::<_, ChannelAttachmentFromUpload>(
		document,
		views::channels::channel_attachment_upload,
	)?;
	contracts.path(
		document,
		views::channels::channel_attachment_upload,
		&["Uuid"],
	)?;
	contracts.json_ok::<_, ChannelAttachment>(
		document,
		views::channels::channel_attachment_description,
	)?;
	contracts.request::<_, ChannelAttachmentDescription>(
		document,
		views::channels::channel_attachment_description,
	)?;
	contracts.path(
		document,
		views::channels::channel_attachment_description,
		&["Uuid", "Uuid"],
	)?;
	contracts.empty(document, views::channels::channel_attachment_download, 200)?;
	contracts.path(
		document,
		views::channels::channel_attachment_download,
		&["Uuid", "Uuid"],
	)?;
	Ok(())
}
