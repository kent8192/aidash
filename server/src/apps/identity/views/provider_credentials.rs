//! Tenant-scoped Provider Credential endpoints; all responses forbid caching.
use super::super::{
	serializers::provider_credentials::*, services::provider_credentials::Management,
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{Depends, Path, Query, Response, delete, get, http::ViewResult, post, put};
fn response<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|r| r.with_header("Cache-Control", "no-store"))
}
#[get(
	"/api/tenants/{tenant}/provider-credentials",
	name = "provider-credential-list",
	auth = "protected"
)]
pub async fn list(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Query(page): Query<Page>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.list(outside, actor, tenant, page).await,
		))
		.await,
	)
}
/// Pasted Key Material, accepted only on a Self-hosted Deployment (#892).
#[post(
	"/api/tenants/{tenant}/provider-credentials",
	name = "provider-credential-supply",
	auth = "protected"
)]
pub async fn supply(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<Supply>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.supply(outside, actor, tenant, input).await,
		))
		.await,
	)
}
#[get(
	"/api/tenants/{tenant}/provider-credentials/{id}",
	name = "provider-credential-get",
	auth = "protected"
)]
pub async fn get_record(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, uuid::Uuid)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.get(outside, actor, tenant, id).await,
		))
		.await,
	)
}
#[post(
	"/api/tenants/{tenant}/provider-credentials/{id}/revoke",
	name = "provider-credential-revoke",
	auth = "protected"
)]
pub async fn revoke(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, uuid::Uuid)>,
	Json(input): Json<Revision>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.control(outside, actor, tenant, id, input, false)
					.await
			},
		))
		.await,
	)
}
#[delete(
	"/api/tenants/{tenant}/provider-credentials/{id}",
	name = "provider-credential-delete",
	auth = "protected"
)]
pub async fn delete_record(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, uuid::Uuid)>,
	Json(input): Json<Revision>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.control(outside, actor, tenant, id, input, true)
					.await
			},
		))
		.await,
	)
}
#[get(
	"/api/tenants/{tenant}/provider-credential-bindings",
	name = "provider-credential-binding-list",
	auth = "protected"
)]
pub async fn list_bindings(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.bindings(outside, actor, tenant, None).await,
		))
		.await,
	)
}
#[get(
	"/api/tenants/{tenant}/provider-credential-bindings/{provider}",
	name = "provider-credential-binding-get",
	auth = "protected"
)]
pub async fn get_binding(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, provider)): Path<(String, String)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.get_binding(outside, actor, tenant, provider).await,
		))
		.await,
	)
}
#[put(
	"/api/tenants/{tenant}/provider-credential-bindings/{provider}",
	name = "provider-credential-binding-update",
	auth = "protected"
)]
pub async fn update_binding(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, provider)): Path<(String, String)>,
	Json(input): Json<BindingUpdate>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.bind(outside, actor, tenant, provider, input).await,
		))
		.await,
	)
}
