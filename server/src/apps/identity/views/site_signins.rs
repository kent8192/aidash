//! Saved Site Sign-in endpoints (ADR 0164). Responses forbid caching and none
//! returns a value.
use super::super::{
	serializers::site_signins::AdministerQuery, services::site_signins::SiteSignins,
};
use crate::authorization::identity::Actor;
use reinhardt::{Depends, Path, Query, Response, delete, get, http::ViewResult};

fn response<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}
#[get(
	"/api/tenants/{tenant}/site-signins/mine",
	name = "site-signin-mine",
	auth = "protected"
)]
pub async fn mine(
	#[inject] service: Depends<SiteSignins>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.mine(outside, actor, tenant).await,
		))
		.await,
	)
}
#[delete(
	"/api/tenants/{tenant}/site-signins/mine/{domain}",
	name = "site-signin-delete-mine",
	auth = "protected"
)]
pub async fn delete_mine(
	#[inject] service: Depends<SiteSignins>,
	#[inject] actor: Actor,
	Path((tenant, domain)): Path<(String, String)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.delete_mine(outside, actor, tenant, domain).await,
		))
		.await,
	)
}
#[delete(
	"/api/tenants/{tenant}/site-signins",
	name = "site-signin-administer",
	auth = "protected"
)]
pub async fn administer(
	#[inject] service: Depends<SiteSignins>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Query(query): Query<AdministerQuery>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.administer(outside, actor, tenant, query.subject)
					.await
			},
		))
		.await,
	)
}
