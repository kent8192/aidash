use super::super::{
	oidc::BrowserOrigin, serializers::standing_instructions::Update,
	services::tenant_administration::TenantAdministrations,
};
use crate::{authorization::identity::Actor, http::json::Json};
use reinhardt::{Depends, Path, Response, get, http::ViewResult, put};

#[get(
	"/api/tenants/{tenant}/instructions",
	name = "tenant-instructions",
	auth = "protected"
)]
pub async fn tenant(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.tenant_instructions(outside, actor, origin, tenant, None)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/instructions",
	name = "tenant-instructions-update",
	auth = "protected"
)]
pub async fn tenant_update(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(update): Json<Update>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.tenant_instructions(outside, actor, origin, tenant, Some(update))
				.await,
		)
	}))
	.await
}

#[get(
	"/api/tenants/{tenant}/nodes/{node}/instructions",
	name = "node-instructions",
	auth = "protected"
)]
pub async fn node(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, node)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.node_instructions(outside, actor, origin, tenant, node, None)
				.await,
		)
	}))
	.await
}

#[put(
	"/api/tenants/{tenant}/nodes/{node}/instructions",
	name = "node-instructions-update",
	auth = "protected"
)]
pub async fn node_update(
	#[inject] service: Depends<TenantAdministrations>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path((tenant, node)): Path<(String, String)>,
	Json(update): Json<Update>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			service
				.node_instructions(outside, actor, origin, tenant, node, Some(update))
				.await,
		)
	}))
	.await
}
