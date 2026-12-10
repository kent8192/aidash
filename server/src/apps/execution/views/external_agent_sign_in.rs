//! Requester-only endpoints for External Agent OAuth loopback sign-in (ADR 0187).

use reinhardt::{Path, Response, get, http::ViewResult, post};
use uuid::Uuid;

use super::super::{
	serializers::external_agent_sign_in::CallbackInput, services::external_agent_sign_in as sign_in,
};
use crate::{authorization::identity::Actor, federation::Federation, http::json::Json};

#[get(
	"/api/human-requests/{id}/external-agent-sign-in",
	name = "external-agent-sign-in-challenge",
	auth = "protected"
)]
pub async fn challenge(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(sign_in::challenge(&runtime, actor, id).await)
		.map(|response| response.with_header("Cache-Control", "no-store"))
}

#[post(
	"/api/human-requests/{id}/external-agent-sign-in/callback",
	name = "external-agent-sign-in-callback",
	auth = "protected"
)]
pub async fn callback(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<CallbackInput>,
) -> ViewResult<Response> {
	crate::http::json(sign_in::deliver_callback(&runtime, actor, id, input).await)
		.map(|response| response.with_header("Cache-Control", "no-store"))
}
