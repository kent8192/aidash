//! Live preview status, its stop, tickets and the Tenant's lowered limits
//! (ADR 0068, ADR 0070).
use crate::{
	apps::execution::capabilities::serializers::previews::{
		LivePreviewTicketInput, PreviewLimitInput, PreviewTicket, TenantPreviewLimits,
	},
	authorization::identity::Actor,
	capabilities::endpoints::{self as api, CapabilitiesManagement},
	http::json::Json,
};
use reinhardt::{Depends, Path, Request, Response, get, http::ViewResult, post, put};
use uuid::Uuid;

#[get(
	"/api/executions/{id}/live-preview",
	name = "!core_live_preview",
	auth = "protected"
)]
pub async fn live_preview(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| api::live_preview(outside, service.runtime.clone(), actor, id).await,
		))
		.await,
	)
}

#[post(
	"/api/executions/{id}/live-preview/stop",
	name = "!core_live_preview_stop",
	auth = "protected"
)]
pub async fn live_preview_stop(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::live_preview_stop(outside, service.runtime.clone(), actor, id).await
			},
		))
		.await,
	)
}

#[post(
	"/api/previews/live-tickets",
	name = "!core_preview_live_ticket",
	auth = "protected"
)]
pub async fn live_ticket(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	request: Request,
	Json(input): Json<LivePreviewTicketInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	let origin = request
		.headers
		.get("origin")
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned)
		.unwrap_or_else(|| service.runtime.config.dashboard_origin.clone());
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::preview_live_ticket(outside, service.runtime.clone(), actor, input, origin)
					.await
					.map(PreviewTicket::from)
			},
		))
		.await,
	)
}

/// `POST /api/human-requests/{id}/handover`: the one-time ticket URL of the
/// Agent Browser's screen for a Browser Handover.
#[post(
	"/api/human-requests/{id}/handover",
	name = "!core_human_request_handover",
	auth = "protected"
)]
pub async fn handover_ticket(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	request: Request,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	let origin = request
		.headers
		.get("origin")
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned)
		.unwrap_or_else(|| service.runtime.config.dashboard_origin.clone());
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::handover_ticket(outside, service.runtime.clone(), actor, id, origin)
					.await
					.map(PreviewTicket::from)
			},
		))
		.await,
	)
}

#[get(
	"/api/preview-limits/{tenant}",
	name = "!core_preview_limits",
	auth = "protected"
)]
pub async fn preview_limits(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::preview_limits(outside, service.runtime.clone(), actor, tenant).await
			},
		))
		.await,
	)
}

#[put(
	"/api/preview-limits/{tenant}",
	name = "!core_preview_limits_update",
	auth = "protected"
)]
pub async fn set_preview_limits(
	#[inject] service: Depends<CapabilitiesManagement>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<PreviewLimitInput>,
) -> ViewResult<Response> {
	if let Err(error) = crate::http::validate(&input) {
		return Ok(error.http_response());
	}
	if input.tenant != tenant {
		return crate::http::json(Err::<TenantPreviewLimits, _>(crate::Error::Invalid(
			"tenant mismatch".into(),
		)));
	}
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				api::set_preview_limits(outside, service.runtime.clone(), actor, input).await
			},
		))
		.await,
	)
}
