//! Management HTTP endpoints.
use crate::http::json::Json;
use crate::http::validated_json;
use crate::{
	apps::workspaces::serializers::tasks::PageQuery, authorization::identity::Actor, domain::*,
};
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Request;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, patch, post};
use uuid::Uuid;

use crate::apps::workspaces::serializers::management::AbandonInput;
use crate::apps::workspaces::serializers::management::ThreadInput;
use crate::apps::workspaces::serializers::management::TitleInput;
use crate::apps::workspaces::services::management::CollaborationManagement;

#[get("/api/tasks", name = "task-list", auth = "protected")]
pub async fn task_list(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Query(page): Query<PageQuery>,
) -> ViewResult<Response> {
	crate::http::json(service.task_list(actor, page).await)
}

#[get("/api/threads", name = "thread-list", auth = "protected")]
pub async fn thread_list(
	#[inject] service: Depends<crate::apps::execution::services::management::HarnessManagement>,
	#[inject] actor: Actor,
	Query(query): Query<crate::apps::execution::serializers::state::ThreadPageQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.thread_page(outside, actor, query).await,
		))
		.await,
	)
}

#[post("/api/threads", name = "thread-create", auth = "protected")]
pub async fn thread_create(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	validated_json::Json(input): validated_json::Json<ThreadInput>,
) -> ViewResult<Response> {
	crate::http::json(service.thread_create(actor, input).await)
}

/// A person corrects a result of a closed Thread. A new Thread does the work and
/// the closed one is not reopened (ADR 0253).
#[post(
	"/api/threads/{id}/corrections",
	name = "thread-correct",
	auth = "protected"
)]
pub async fn thread_correct(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<super::super::serializers::management::CorrectionInput>,
) -> ViewResult<Response> {
	crate::http::json(service.thread_correct(actor, id, input).await)
}

#[get("/api/threads/{id}", name = "thread-get", auth = "protected")]
pub async fn thread_get(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(query): Query<crate::apps::workspaces::serializers::management::ThreadSnapshotQuery>,
) -> ViewResult<Response> {
	crate::http::json(service.thread_get(actor, id, query.events_before).await)
}

#[patch("/api/threads/{id}", name = "thread-update", auth = "protected")]
pub async fn thread_update(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<TitleInput>,
) -> ViewResult<Response> {
	crate::http::json(service.thread_update(actor, id, input).await)
}

#[post("/api/threads/{id}/tasks", name = "task-create", auth = "protected")]
pub async fn task_create(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
	Json(input): Json<NewTask>,
) -> ViewResult<Response> {
	crate::http::json(
		service
			.task_create(actor, id, request.headers.clone(), input)
			.await,
	)
}

#[post("/api/tasks/{id}/abandon", name = "task-abandon", auth = "protected")]
pub async fn task_abandon(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<AbandonInput>,
) -> ViewResult<Response> {
	crate::http::json(service.task_abandon(actor, id, input).await)
}

#[get("/api/tasks/{id}/goal", name = "task-goal", auth = "protected")]
pub async fn task_goal(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(service.task_goal(actor, id, None).await)
}

#[patch("/api/tasks/{id}/goal", name = "task-goal-change", auth = "protected")]
pub async fn task_goal_change(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(change): Json<crate::apps::workspaces::repositories::goals::Change>,
) -> ViewResult<Response> {
	crate::http::json(service.task_goal(actor, id, Some(change)).await)
}

#[post(
	"/api/tasks/{id}/unrecorded-calls/{call}/acknowledge",
	name = "task-call-acknowledge",
	auth = "protected"
)]
pub async fn task_call_acknowledge(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, call)): Path<(Uuid, Uuid)>,
	Json(input): Json<crate::apps::workspaces::repositories::goals::Acknowledge>,
) -> ViewResult<Response> {
	crate::http::json(service.task_call_acknowledge(actor, id, call, input).await)
}

#[get(
	"/api/completion-reviews",
	name = "completion-reviews",
	auth = "protected"
)]
pub async fn completion_reviews(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.completion_reviews(outside, actor).await,
		))
		.await,
	)
}

#[get("/api/nodes/{node}/kanban", name = "node-kanban", auth = "protected")]
pub async fn kanban(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Query(cursors): Query<aidash_domain::threads::kanban::Cursors>,
) -> ViewResult<Response> {
	crate::http::json(service.kanban(actor, node, cursors).await)
}

#[get("/api/nodes/{node}/reports", name = "node-reports", auth = "protected")]
pub async fn reports(
	#[inject] service: Depends<crate::apps::identity::services::reports::ReportsService>,
	#[inject] actor: Actor,
	Path(node): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.node_report(outside, actor, node).await)
	}))
	.await
}

#[reinhardt::put(
	"/api/nodes/{node}/thread-visibility",
	name = "node-thread-visibility-update",
	auth = "protected"
)]
pub async fn set_thread_visibility(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(node): Path<String>,
	Json(input): Json<super::super::serializers::management::ThreadVisibility>,
) -> ViewResult<Response> {
	crate::http::json(service.set_thread_visibility(actor, node, input).await)
}

#[reinhardt::get(
	"/api/threads/{id}/topology",
	name = "thread-topology",
	auth = "protected"
)]
pub async fn topology(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(service.topology(actor, id).await)
}

#[post(
	"/api/threads/{id}/topology/drafts",
	name = "thread-topology-save",
	auth = "protected"
)]
pub async fn save_topology(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
	Json(input): Json<super::super::serializers::management::SaveTopology>,
) -> ViewResult<Response> {
	crate::http::json(
		service
			.save_topology(actor, id, request.headers.clone(), input)
			.await,
	)
}

#[post(
	"/api/threads/{id}/drafts",
	name = "thread-playbook-draft",
	auth = "protected"
)]
pub async fn save_playbook_draft(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
	Json(input): Json<super::super::serializers::management::SaveTopology>,
) -> ViewResult<Response> {
	crate::http::response(
		service
			.save_playbook_draft(actor, id, request.headers.clone(), input)
			.await,
	)
}

#[post(
	"/api/threads/{id}/topology/requests",
	name = "thread-topology-request",
	auth = "protected"
)]
pub async fn topology_request(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	request: Request,
	Json(input): Json<super::super::repositories::topology_requests::EditRequest>,
) -> ViewResult<Response> {
	crate::http::json(
		service
			.topology_request(actor, id, request.headers.clone(), input)
			.await,
	)
}

/// A person sets, replaces or clears a Work Queue's protective concurrency
/// ceiling (ADR 0193). The Conductor never chooses it; a clear returns the
/// queue to unbounded-but-scaled slow-start/AIMD.
#[reinhardt::put(
	"/api/threads/{id}/queues/{queue}/limit",
	name = "thread-queue-limit",
	auth = "protected"
)]
pub async fn queue_limit(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, queue)): Path<(Uuid, String)>,
	Json(input): Json<super::super::serializers::management::QueueLimitInput>,
) -> ViewResult<Response> {
	crate::http::json(service.queue_limit(actor, id, queue, input).await)
}

/// A person resumes a Work Queue's Breaker Hold (#1849). The failed items are
/// retried first, from their saved work.
#[reinhardt::post(
	"/api/threads/{id}/queues/{queue}/resume",
	name = "thread-queue-resume",
	auth = "protected"
)]
pub async fn queue_resume(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, queue)): Path<(Uuid, String)>,
) -> ViewResult<Response> {
	crate::http::json(service.queue_resume(actor, id, queue).await)
}

/// A person takes an exit of a Work Queue's Pilot Gate (ADR 0253): a new round
/// with a fresh sample, or a waiver for the present configuration. `epoch` is
/// the state the person decided about. Closing the queue is its own operation.
#[reinhardt::post(
	"/api/threads/{id}/queues/{queue}/pilot",
	name = "thread-queue-pilot",
	auth = "protected"
)]
pub async fn queue_pilot(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, queue)): Path<(Uuid, String)>,
	Json(input): Json<super::super::serializers::management::PilotDecisionInput>,
) -> ViewResult<Response> {
	crate::http::json(service.queue_pilot(actor, id, queue, input).await)
}

/// A person closes a Work Queue (#1849): pending items are cancelled and a
/// Breaker Hold's failures become final.
#[reinhardt::post(
	"/api/threads/{id}/queues/{queue}/close",
	name = "thread-queue-close",
	auth = "protected"
)]
pub async fn queue_close(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, queue)): Path<(Uuid, String)>,
) -> ViewResult<Response> {
	crate::http::json(service.queue_close(actor, id, queue).await)
}

#[get(
	"/api/threads/{id}/topology/history",
	name = "thread-topology-history",
	auth = "protected"
)]
pub async fn topology_history(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(query): Query<super::super::repositories::topology_history::HistoryQuery>,
) -> ViewResult<Response> {
	crate::http::json(service.topology_history(actor, id, query).await)
}

#[post(
	"/api/threads/{id}/topology/send-holds/{hold}/lift",
	name = "thread-send-hold-lift",
	auth = "protected"
)]
pub async fn lift_send_hold(
	#[inject] service: Depends<CollaborationManagement>,
	#[inject] actor: Actor,
	Path((id, hold)): Path<(Uuid, i64)>,
) -> ViewResult<Response> {
	// A negative id names no hold: 0 is never assigned, so it is refused as unknown.
	let hold = u64::try_from(hold).unwrap_or(0);
	crate::http::json(service.lift_send_hold(actor, id, hold).await)
}
