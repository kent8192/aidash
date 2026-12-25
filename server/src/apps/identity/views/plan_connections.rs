//! Plan Connection endpoints: one subject's own Sign in with ChatGPT grant in
//! one Tenant (#159). Every endpoint needs the owner's dashboard or desktop
//! session.
use super::super::{
	serializers::plan_connections::{Complete, Disconnect, Poll, Start},
	services::{oidc::BrowserOrigin, plan_connections::PlanConnections},
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{Depends, Path, Request, Response, delete, get, http::ViewResult, post};

/// A Plan Connection response describes one subject's own grant, so no cache
/// may keep it.
fn json<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}

#[get(
	"/api/tenants/{tenant}/plan-connections/{provider}",
	name = "plan-connection-status",
	auth = "protected"
)]
pub async fn status(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, provider)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.status(outside, actor, origin, tenant, provider)
				.await,
		)
	}))
	.await
}

#[post(
	"/api/tenants/{tenant}/plan-connections/{provider}/authorizations",
	name = "plan-authorization-start",
	auth = "protected"
)]
pub async fn start(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	request: Request,
	Path((tenant, provider)): Path<(String, String)>,
	Json(input): Json<Start>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(
			service
				.start(
					outside,
					actor,
					origin,
					request.headers,
					tenant,
					provider,
					input,
				)
				.await,
		)
	}))
	.await
}

#[post(
	"/api/tenants/{tenant}/plan-connections/{provider}/authorizations/complete",
	name = "plan-authorization-complete",
	auth = "protected"
)]
pub async fn complete(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, provider)): Path<(String, String)>,
	Json(input): Json<Complete>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(
			service
				.complete(outside, actor, origin, tenant, provider, input)
				.await,
		)
	}))
	.await
}

/// Polled by the dashboard while the server's loopback listener waits.
#[post(
	"/api/tenants/{tenant}/plan-connections/{provider}/authorizations/received",
	name = "plan-authorization-received",
	auth = "protected"
)]
pub async fn received(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, provider)): Path<(String, String)>,
	Json(input): Json<Poll>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::response(
			service
				.received(outside, actor, origin, tenant, provider, input)
				.await,
		)
	}))
	.await
}

#[delete(
	"/api/tenants/{tenant}/plan-connections/{provider}",
	name = "plan-connection-disconnect",
	auth = "protected"
)]
pub async fn disconnect(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, provider)): Path<(String, String)>,
	Json(input): Json<Disconnect>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.disconnect(outside, actor, origin, tenant, provider, input)
				.await,
		)
	}))
	.await
}

#[get(
	"/api/tenants/{tenant}/plan-connections/{provider}/models",
	name = "plan-connection-models",
	auth = "protected"
)]
pub async fn models(
	#[inject] service: Depends<PlanConnections>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, provider)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		json(
			service
				.models(outside, actor, origin, tenant, provider)
				.await,
		)
	}))
	.await
}
