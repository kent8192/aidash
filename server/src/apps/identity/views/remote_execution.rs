//! HTTP endpoints backed by injected application services.
use crate::apps::identity::services::http_auth::InboundCall;
use crate::authorization::remote::execution as api;
use crate::http::json::Json;
use api::*;
use reinhardt::http::ViewResult;
use reinhardt::{Depends, Path, Response, get, post};
use uuid::Uuid;

#[post(
	"/api/tasks/{task}/remote-grants/{id}/messages",
	name = "!remote_execution_message",
	auth = "protected"
)]
pub async fn message(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path((task, id)): Path<(Uuid, Uuid)>,
	Json(input): Json<RemoteExecutionMessageInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(error) = crate::http::validate(&input) {
			return Ok(error.http_response());
		}
		crate::http::json(
			api::message(outside, service.runtime.clone(), actor, (task, id), input).await,
		)
	}))
	.await
}

#[post(
	"/api/tasks/{task}/remote-grants/{id}/control",
	name = "!remote_execution_control",
	auth = "protected"
)]
pub async fn control(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path((task, id)): Path<(Uuid, Uuid)>,
	Json(input): Json<RemoteExecutionControlInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(error) = crate::http::validate(&input) {
			return Ok(error.http_response());
		}
		crate::http::json(
			api::control(outside, service.runtime.clone(), actor, (task, id), input).await,
		)
	}))
	.await
}

/// A person on the Home declines the call a remote Run is paused on.
#[post(
	"/api/tasks/{task}/remote-grants/{id}/declined-calls",
	name = "!remote_execution_decline_call",
	auth = "protected"
)]
pub async fn decline_call(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path((task, id)): Path<(Uuid, Uuid)>,
	Json(input): Json<RemoteExecutionDeclineInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if let Err(error) = crate::http::validate(&input) {
			return Ok(error.http_response());
		}
		crate::http::json(
			api::decline_call(outside, service.runtime.clone(), actor, (task, id), input).await,
		)
	}))
	.await
}

#[get(
	"/api/tasks/{task}/remote-executions",
	name = "!remote_execution_list",
	auth = "protected"
)]
pub async fn list(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path(task): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(api::list(service.runtime.clone(), actor, task).await)
}

#[post(
	"/api/tasks/{task}/remote-grants/{id}/activate",
	name = "!remote_execution_activate",
	auth = "protected"
)]
pub async fn activate(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path((task, id)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(api::activate(outside, service.runtime.clone(), actor, (task, id)).await)
	}))
	.await
}

#[post(
	"/federation/v0.1/scoped/execution/grants/activation",
	name = "remoteexecutionmanagement-activation-binding",
	auth = "protected"
)]
pub async fn activation_binding(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] peer: InboundCall,
	Json(input): Json<VerifyInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			api::activation_binding(outside, service.runtime.clone(), peer.0, input).await,
		)
	}))
	.await
}

use crate::authorization::identity::Actor;

use crate::apps::identity::serializers::remote::VerifyInput;

#[post(
	"/api/tasks/{task}/remote-grants/{grant}/human-requests/answer",
	name = "!remote_human_answer",
	auth = "protected"
)]
pub async fn answer_human(
	#[inject] service: Depends<RemoteExecutionManagement>,
	#[inject] actor: Actor,
	Path((task, grant)): Path<(Uuid, Uuid)>,
	Json(input): Json<crate::apps::identity::serializers::remote_execution::RemoteHumanAnswer>,
) -> ViewResult<Response> {
	crate::http::json(
		aidash_application::authorization::home::answer_human(
			&crate::bootstrap::home_execution_repository(&service.runtime, actor),
			task,
			grant,
			input.id,
			input.response,
		)
		.await
		.map_err(crate::Error::from),
	)
}
