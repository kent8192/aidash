//! HTTP endpoints backed by injected application services.
use crate::capabilities::endpoints as api;
use crate::http::json::Json;
use api::*;
use reinhardt::di::params::PathStruct;
use reinhardt::http::ViewResult;
use reinhardt::{Depends, Path, Query, Request, Response, get, post};
use uuid::Uuid;

#[post(
	"/api/agents/{id}/capabilities",
	name = "!core_agent_configure",
	auth = "protected"
)]
pub async fn configure_agent(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<String>,
	Json(input): Json<crate::capabilities::configuration::Configure>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::configure_agent(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[get(
	"/api/execution-scopes",
	name = "!execution_scope_list",
	auth = "protected"
)]
pub async fn areas(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Query(page): Query<AreaQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::areas(outside, service.runtime.clone(), actor, Query(page)).await,
		))
		.await,
	)
}

#[get(
	"/api/executions/{id}/execution-scope",
	name = "!execution_scope",
	auth = "protected"
)]
pub async fn area_for_run(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::area_for_run(outside, service.runtime.clone(), actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/files/read",
	name = "!core_file_read",
	auth = "protected"
)]
pub async fn file_read(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ToolFileRead>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::file_read(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/files/search",
	name = "!core_file_search",
	auth = "protected"
)]
pub async fn file_search(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ToolFileSearch>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::file_search(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post("/api/executions/{id}/shell", name = "!core_shell", auth = "protected")]
pub async fn shell(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<Shell>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::shell(outside, service.runtime.clone(), actor, id, input).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/patch",
	name = "!core_apply_patch",
	auth = "protected"
)]
pub async fn apply_patch(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<Patch>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::apply_patch(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/shell/poll",
	name = "!core_shell_poll",
	auth = "protected"
)]
pub async fn shell_poll(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<OperationInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::shell_poll(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/shell/cancel",
	name = "!core_shell_cancel",
	auth = "protected"
)]
pub async fn shell_cancel(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<OperationInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::shell_cancel(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[get(
	"/api/execution-scopes/{id}/session",
	name = "!core_session_status",
	auth = "protected"
)]
pub async fn session(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::session(outside, service.runtime.clone(), actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/execution-scopes/{id}/steer",
	name = "!core_session_steer",
	auth = "protected"
)]
pub async fn steer(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<Steer>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::steer(outside, service.runtime.clone(), actor, id, input).await,
		))
		.await,
	)
}

#[post(
	"/api/capabilities/skills/import",
	name = "!core_skill_import",
	auth = "protected"
)]
pub async fn skill_import(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Json(input): Json<crate::skill_import::ImportRequest>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::skill_import(outside, service.runtime.clone(), actor, input).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/skills/list",
	name = "!core_skill_list",
	auth = "protected"
)]
pub async fn skill_list(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::skills::SkillList>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::skill_list(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/skills/load",
	name = "!core_skill_load",
	auth = "protected"
)]
pub async fn skill_load(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::skills::SkillLoad>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::skill_load(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/skills/read",
	name = "!core_skill_read",
	auth = "protected"
)]
pub async fn skill_read(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::skills::SkillRead>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::skill_read(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/threads/{thread}/agents/{agent}/executions",
	name = "!core_thread_execution",
	auth = "protected"
)]
pub async fn thread_run(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	request: Request,
	Json(input): Json<Enqueue>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	let thread = request
		.path_params
		.get("thread")
		.and_then(|value| value.parse::<Uuid>().ok())
		.ok_or_else(|| FrameworkError::Validation("invalid thread path".into()))?;
	let agent = request
		.path_params
		.get("agent")
		.map(str::to_owned)
		.ok_or_else(|| FrameworkError::Validation("missing agent path".into()))?;

	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::thread_run(
					outside,
					service.runtime.clone(),
					actor,
					(thread, agent),
					input,
				)
				.await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/outbound",
	name = "!core_outbound_get",
	auth = "protected"
)]
pub async fn outbound_get(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::approvals::Outbound>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::outbound_get(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[get(
	"/api/executions/{id}/outbound",
	name = "!core_outbound_history",
	auth = "protected"
)]
pub async fn outbound_history(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(page): Query<Page>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::outbound_history(outside, service.runtime.clone(), actor, id, Query(page))
					.await
			},
		))
		.await,
	)
}

#[get(
	"/api/capabilities/approvals",
	name = "!core_approval_list",
	auth = "protected"
)]
pub async fn approval_list(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Query(query): Query<ApprovalQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::approval_list(outside, service.runtime.clone(), actor, Query(query)).await
			},
		))
		.await,
	)
}

#[post(
	"/api/capabilities/approvals/{id}/decide",
	name = "!core_approval_decide",
	auth = "protected"
)]
pub async fn approval_decide(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::approvals::ApprovalDecision>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::approval_decide(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/capabilities/approvals/{id}/revoke",
	name = "!core_approval_revoke",
	auth = "protected"
)]
pub async fn approval_revoke(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::approvals::Revoke>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::approval_revoke(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/capabilities/grants/{id}/revoke",
	name = "!core_grant_revoke",
	auth = "protected"
)]
pub async fn grant_revoke(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::approvals::Revoke>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::grant_revoke(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/python",
	name = "!core_python",
	auth = "protected"
)]
pub async fn python(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<crate::capabilities::python::Python>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::python(outside, service.runtime.clone(), actor, id, input).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/python/poll",
	name = "!core_python_poll",
	auth = "protected"
)]
pub async fn python_poll(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<OperationInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::python_poll(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/python/cancel",
	name = "!core_python_cancel",
	auth = "protected"
)]
pub async fn python_cancel(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<OperationInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::python_cancel(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

/// Make a finished upload (`POST /api/uploads`, tus 1.0) a Reference file.
#[post("/api/references", name = "!reference_create", auth = "protected")]
pub async fn reference_create(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Json(input): Json<crate::capabilities::references::FromUpload>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_create(outside, service.runtime.clone(), actor, input).await
			},
		))
		.await,
	)
}

#[get(
	"/api/references/{id}",
	name = "!reference_inspect",
	auth = "protected"
)]
pub async fn reference_inspect(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_inspect(outside, service.runtime.clone(), actor, id).await
			},
		))
		.await,
	)
}

#[get(
	"/api/references/{id}/revocation",
	name = "!reference_revocation",
	auth = "protected"
)]
pub async fn reference_revocation(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_revocation(outside, service.runtime.clone(), actor, id).await
			},
		))
		.await,
	)
}

#[post(
	"/api/references/{id}/revoke",
	name = "!reference_revoke",
	auth = "protected"
)]
pub async fn reference_revoke(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ExpectedRevision>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_revoke(outside, service.runtime.clone(), actor, id, input).await
			},
		))
		.await,
	)
}

#[get(
	"/api/references/{id}/download",
	name = "!reference_download",
	auth = "protected"
)]
pub async fn reference_download(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(input): Query<Offset>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_download(outside, service.runtime.clone(), actor, id, Query(input))
					.await
			},
		))
		.await,
	)
}

/// The Run, command, and output identifier in the download path.
#[derive(serde::Deserialize)]
pub struct CommandOutputPath {
	pub id: Uuid,
	pub operation: Uuid,
	pub file: Uuid,
}

#[get(
	"/api/executions/{id}/core-operations/{operation}/files/{file}/download",
	name = "!command_output_download",
	auth = "protected"
)]
pub async fn command_output_download(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	PathStruct(CommandOutputPath {
		id,
		operation,
		file,
	}): PathStruct<CommandOutputPath>,
	Query(input): Query<Offset>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::command_output_download(
					outside,
					service.runtime.clone(),
					actor,
					(id, operation, file),
					Query(input),
				)
				.await
			},
		))
		.await,
	)
}

#[get(
	"/api/executions/{id}/core-operations",
	name = "!core_operation_history",
	auth = "protected"
)]
pub async fn operation_history(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(page): Query<Page>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::operation_history(outside, service.runtime.clone(), actor, id, Query(page))
					.await
			},
		))
		.await,
	)
}

#[get("/api/references", name = "!reference_list", auth = "protected")]
pub async fn reference_list(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Query(page): Query<Page>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::reference_list(outside, service.runtime.clone(), actor, Query(page)).await
			},
		))
		.await,
	)
}

#[post(
	"/api/threads/{thread}/delete",
	name = "!core_thread_delete",
	auth = "protected"
)]
pub async fn thread_delete(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<crate::capabilities::thread_lifecycle::DeleteThread>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::thread_delete(outside, service.runtime.clone(), actor, thread, input).await
			},
		))
		.await,
	)
}

use crate::authorization::identity::Actor;
use crate::capabilities::contracts::*;

use reinhardt::core::exception::Error as FrameworkError;
