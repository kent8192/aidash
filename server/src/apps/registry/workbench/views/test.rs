//! Native HTTP endpoints.
use crate::apps::registry::workbench::serializers::test::{TestInput, TestLimits};
use crate::apps::registry::workbench::test::BehavioralTests;
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, post, put};
use uuid::Uuid;

#[post(
	"/api/workbench/tests/{id}/approval",
	name = "workbench-answer-approval",
	auth = "protected"
)]
pub async fn answer_approval(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::apps::registry::workbench::serializers::test::TestApprovalAnswer>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.answer_approval(outside, actor, id, input).await,
		))
		.await,
	)
}

#[get(
	"/api/workbench/drafts/{id}/test-limits",
	name = "workbench-get-test-limits",
	auth = "protected"
)]
pub async fn get_limits(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.get_limits(outside, actor, id).await,
		))
		.await,
	)
}

#[get(
	"/api/workbench/test-limits/{tenant}",
	name = "workbench-tenant-test-limits",
	auth = "protected"
)]
pub async fn tenant_limits(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.tenant_limits(outside, actor, tenant).await,
		))
		.await,
	)
}

#[put(
	"/api/workbench/test-limits/{tenant}",
	name = "workbench-set-test-limits",
	auth = "protected"
)]
pub async fn set_limits(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<TestLimits>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.set_limits(outside, actor, tenant, input).await,
		))
		.await,
	)
}

#[get(
	"/api/workbench/drafts/{id}/tests",
	name = "workbench-test-sessions",
	auth = "protected"
)]
pub async fn sessions(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.sessions(outside, actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/workbench/tests/{id}/stop",
	name = "workbench-stop-test",
	auth = "protected"
)]
pub async fn stop(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.stop(outside, actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/workbench/drafts/{id}/tests",
	name = "workbench-start-test",
	auth = "protected"
)]
pub async fn start(
	#[inject] service: Depends<BehavioralTests>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<TestInput>,
) -> ViewResult<Response> {
	crate::http::json(service.start(actor, id, input).await)
}
