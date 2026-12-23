//! OAuth Client and connection scope ceiling endpoints.
use super::super::{
	serializers::oauth_clients::{CeilingWrite, Write},
	services::oauth_clients::Management,
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{Depends, Path, Response, delete, get, http::ViewResult, put};
use uuid::Uuid;
fn response<T: serde::Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	crate::http::json(result).map(|response| response.with_header("Cache-Control", "no-store"))
}
#[get(
	"/api/tenants/{tenant}/oauth-clients",
	name = "oauth-clients-list",
	auth = "protected"
)]
pub async fn list(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.list(outside, actor, tenant).await,
		))
		.await,
	)
}
#[get(
	"/api/tenants/{tenant}/oauth-clients/{id}",
	name = "oauth-clients-get-record",
	auth = "protected"
)]
pub async fn get_record(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, Uuid)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.get(outside, actor, tenant, id).await,
		))
		.await,
	)
}
#[put(
	"/api/tenants/{tenant}/oauth-clients",
	name = "oauth-clients-put-collection",
	auth = "protected"
)]
pub async fn put_collection(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path(tenant): Path<String>,
	Json(input): Json<Write>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.put(outside, actor, tenant, None, input).await,
		))
		.await,
	)
}
#[put(
	"/api/tenants/{tenant}/oauth-clients/{id}",
	name = "oauth-clients-put-record",
	auth = "protected"
)]
pub async fn put_record(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, Uuid)>,
	Json(input): Json<Write>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.put(outside, actor, tenant, Some(id), input).await,
		))
		.await,
	)
}
#[delete(
	"/api/tenants/{tenant}/oauth-clients/{id}",
	name = "oauth-clients-delete-record",
	auth = "protected"
)]
pub async fn delete_record(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, id)): Path<(String, Uuid)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.delete(outside, actor, tenant, id).await,
		))
		.await,
	)
}
#[get(
	"/api/tenants/{tenant}/connection-scope-ceilings/{resource}",
	name = "oauth-clients-ceiling",
	auth = "protected"
)]
pub async fn ceiling(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, resource)): Path<(String, String)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.ceiling(outside, actor, tenant, resource).await,
		))
		.await,
	)
}
#[put(
	"/api/tenants/{tenant}/connection-scope-ceilings/{resource}",
	name = "oauth-clients-put-ceiling",
	auth = "protected"
)]
pub async fn put_ceiling(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, resource)): Path<(String, String)>,
	Json(input): Json<CeilingWrite>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.put_ceiling(outside, actor, tenant, resource, input)
					.await
			},
		))
		.await,
	)
}
#[delete(
	"/api/tenants/{tenant}/connection-scope-ceilings/{resource}",
	name = "oauth-clients-delete-ceiling",
	auth = "protected"
)]
pub async fn delete_ceiling(
	#[inject] service: Depends<Management>,
	#[inject] actor: Actor,
	Path((tenant, resource)): Path<(String, String)>,
) -> ViewResult<Response> {
	response(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				service
					.delete_ceiling(outside, actor, tenant, resource)
					.await
			},
		))
		.await,
	)
}
