//! Routes for the signed-in person's time zone and the Tenant's default (#1867).
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::serializers::time_zones::{TenantTimeZoneUpdate, TimeZoneChange};
use crate::apps::identity::services::time_zones::TimeZoneSettings;
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::{Depends, Path, Response, get, http::ViewResult, post, put};

#[get(
	"/api/tenants/{tenant}/time-zone/mine",
	name = "time-zone-mine",
	auth = "protected"
)]
pub async fn mine(
	#[inject] service: Depends<TimeZoneSettings>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.mine(outside, actor, tenant, None).await,
		))
		.await,
	)
}

#[post(
	"/api/tenants/{tenant}/time-zone/mine",
	name = "time-zone-set-mine",
	auth = "protected"
)]
pub async fn set_mine(
	#[inject] service: Depends<TimeZoneSettings>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<TimeZoneChange>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.mine(outside, actor, tenant, Some(input)).await,
		))
		.await,
	)
}

#[put(
	"/api/tenants/{tenant}/time-zone",
	name = "tenants-time-zone",
	auth = "protected"
)]
pub async fn set_tenant_default(
	#[inject] service: Depends<TimeZoneSettings>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<TenantTimeZoneUpdate>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.set_tenant_default(outside, actor, origin, tenant, input)
					.await
			},
		))
		.await,
	)
}
