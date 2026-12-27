//! Management HTTP endpoints.
use crate::http::json::Json;
use crate::{apps::execution::serializers::runs::RunDetailsQuery, authorization::identity::Actor};
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Request;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, post};
use serde_json::Value;
use uuid::Uuid;

use crate::apps::execution::serializers::management::ClaimInput;
use crate::apps::execution::serializers::management::ControlInput;
use crate::apps::execution::serializers::management::DeclineCallInput;
use crate::apps::execution::serializers::management::EventQuery;
use crate::apps::execution::serializers::management::InferenceStreamQuery;
use crate::apps::execution::serializers::management::{HumanListQuery, RunListQuery};
use crate::apps::execution::services::management::HarnessManagement;
use crate::apps::workspaces::serializers::management::MessageInput;

#[get(
	"/api/threads/{id}/executions",
	name = "thread-executions",
	auth = "protected"
)]
pub async fn thread_runs(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(q): Query<crate::apps::execution::serializers::management::ThreadRunListQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.thread_runs(outside, actor, id, q).await,
		))
		.await,
	)
}

/// Reads one page of candidates. Filtered rows can leave a short page with a cursor.
/// The opaque cursor currently contains the last scanned Run ID, restricted to
/// a Task and Thread the subject may read; individual Runs may be hidden.
/// Run visibility retains its dependent checks, including all Human Requests.
#[get(
	"/api/tasks/{id}/executions",
	name = "task-executions",
	auth = "protected"
)]
pub async fn task_runs(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(q): Query<RunListQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.task_runs(outside, actor, id, q).await,
		))
		.await,
	)
}

/// Reads one page of Human Request candidates; filtered rows can leave a cursor on a short page.
/// The opaque cursor currently contains the last scanned request ID, restricted
/// to a Thread the subject may read; individual requests may be hidden.
/// Each Run's visibility is checked once per request; its dependent checks can
/// still read and decide all Human Requests of that Run.
#[get("/api/human-requests", name = "human-requests", auth = "protected")]
pub async fn human_requests(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Query(q): Query<HumanListQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.human_requests(outside, actor, q).await,
		))
		.await,
	)
}

#[get("/api/state", name = "state", auth = "protected")]
pub async fn state(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Query(query): Query<crate::apps::execution::serializers::state::StateQuery>,
) -> ViewResult<Response> {
	crate::http::response(service.state(actor, query).await)
}

#[get(
	"/api/providers/openrouter/models",
	name = "openrouter-models",
	auth = "protected"
)]
pub async fn openrouter_models(
	#[inject] service: Depends<HarnessManagement>,
) -> ViewResult<Response> {
	crate::http::json(service.openrouter_models().await)
}

#[post("/api/tasks/{id}/claim", name = "task-claim", auth = "protected")]
pub async fn task_claim(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ClaimInput>,
) -> ViewResult<Response> {
	crate::http::json(service.task_claim(actor, id, input).await)
}

#[get("/api/executions/{id}", name = "execution-get", auth = "protected")]
pub async fn run_get(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(page): Query<RunDetailsQuery>,
) -> ViewResult<Response> {
	crate::http::json(service.run_get(actor, id, page).await)
}

#[get(
	"/api/executions/{id}/subnodes",
	name = "execution-subnodes",
	auth = "protected"
)]
pub async fn run_subnodes(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.run_subnodes(outside, actor, id).await,
		))
		.await,
	)
}
#[post(
	"/api/subnodes/{id}/dissolve",
	name = "subnode-dissolve",
	auth = "protected"
)]
pub async fn subnode_dissolve(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.dissolve_subnode(outside, actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/control",
	name = "execution-control",
	auth = "protected"
)]
pub async fn run_control(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ControlInput>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.run_control(outside, actor, id, input).await,
		))
		.await,
	)
}

/// The caller's Runs that an Account suspension paused, which
/// `/api/suspended-executions/resume` would resume (#876).
#[get(
	"/api/suspended-executions",
	name = "suspended-executions",
	auth = "protected"
)]
pub async fn suspended_runs(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	crate::http::json(service.suspended_runs(actor).await)
}

/// The caller resumes every Run of theirs that an Account suspension paused.
/// Each Run gets the checks of a resume through `/control`; the answer lists
/// each Run's outcome (#876).
#[post(
	"/api/suspended-executions/resume",
	name = "suspended-executions-resume",
	auth = "protected"
)]
pub async fn suspended_runs_resume(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
) -> ViewResult<Response> {
	crate::http::json(service.resume_suspended(actor).await)
}

/// A person answers the tool call a paused Run stopped on, so the Run goes on without it.
#[post(
	"/api/executions/{id}/declined-calls",
	name = "execution-decline-call",
	auth = "protected"
)]
pub async fn run_decline_call(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<DeclineCallInput>,
) -> ViewResult<Response> {
	crate::http::json(service.run_decline_call(actor, id, input).await)
}

#[post(
	"/api/executions/{id}/message",
	name = "execution-message",
	auth = "protected"
)]
pub async fn run_message(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<MessageInput>,
) -> ViewResult<Response> {
	crate::http::json(service.run_message(actor, id, input).await)
}

#[post(
	"/api/completion-reviews/{id}/decide",
	name = "!decide_completion_review",
	auth = "protected"
)]
pub async fn decide_completion_review(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<aidash_domain::threads::kanban::CompletionReviewDecisionRequest>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.decide_completion_review(outside, actor, id, input)
					.await
			},
		))
		.await,
	)
}

#[post(
	"/api/human-requests/{id}/answer",
	name = "human-answer",
	auth = "protected"
)]
pub async fn human_answer(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(response): Json<Value>,
) -> ViewResult<Response> {
	crate::http::json(service.human_answer(actor, id, response).await)
}

#[post(
	"/api/setting-requests/{id}/answer",
	name = "setting-request-answer",
	auth = "protected"
)]
pub async fn setting_answer(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<aidash_domain::setting_requests::Answer>,
) -> ViewResult<Response> {
	crate::http::json(service.setting_answer(actor, id, input).await)
}

#[get("/api/events", name = "events", auth = "protected")]
pub async fn events(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	Query(q): Query<EventQuery>,
) -> ViewResult<Response> {
	crate::http::response(service.events(actor, q).await)
}

#[get("/api/events/stream", name = "stream", auth = "protected")]
pub async fn stream(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	#[inject] browser: Option<crate::dashboard_auth::BrowserOrigin>,
	request: Request,
	Query(q): Query<EventQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		match service
			.stream(
				outside,
				actor,
				browser,
				request.headers.clone(),
				q,
				request.extensions.get::<crate::http::SseLeaseHandle>(),
			)
			.await
		{
			Ok(stream) => Ok(Response::ok()
				.with_stream(stream)
				.with_header("Content-Type", "text/event-stream")
				.with_header("Cache-Control", "no-cache")),
			Err(error) => Ok(error.http_response()),
		}
	}))
	.await
}

#[get(
	"/api/executions/{id}/inference/stream",
	name = "execution-inference-stream",
	auth = "protected"
)]
pub async fn run_inference_stream(
	#[inject] service: Depends<HarnessManagement>,
	#[inject] actor: Actor,
	#[inject] browser: Option<crate::dashboard_auth::BrowserOrigin>,
	request: Request,
	Path(id): Path<Uuid>,
	Query(q): Query<InferenceStreamQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		match service
			.run_inference_stream(
				outside,
				actor,
				browser,
				request.headers.clone(),
				id,
				q,
				request.extensions.get::<crate::http::SseLeaseHandle>(),
			)
			.await
		{
			Ok(stream) => Ok(Response::ok()
				.with_stream(stream)
				.with_header("Content-Type", "text/event-stream")
				.with_header("Cache-Control", "no-cache")),
			Err(error) => Ok(error.http_response()),
		}
	}))
	.await
}

#[get("/health", name = "health", auth = "public")]
pub async fn health(#[inject] service: Depends<HarnessManagement>) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.health(outside).await)
	}))
	.await
}
