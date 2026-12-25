//! Native HTTP endpoints.
use crate::apps::identity::oidc::BrowserOrigin;
use crate::apps::identity::peer::PeerMappings;
use crate::apps::identity::serializers::peer::PeerMappingInput;
use crate::apps::identity::serializers::peer::{DiscoveryInput, HistoryPage, MappingPage};
use crate::apps::identity::services::http_auth::InboundCall;
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, post};

#[get(
	"/api/authorization/{tenant}/peer-mapping-history",
	name = "authorization-peer-mapping-history",
	auth = "protected"
)]
pub async fn history(
	#[inject] service: Depends<PeerMappings>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<HistoryPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.history(outside, actor, origin, tenant, page).await)
	}))
	.await
}

#[get(
	"/api/authorization/{tenant}/peer-mappings",
	name = "authorization-peer-mappings",
	auth = "protected"
)]
pub async fn list(
	#[inject] service: Depends<PeerMappings>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Query(page): Query<MappingPage>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.list(outside, actor, origin, tenant, page).await)
	}))
	.await
}

#[post(
	"/api/authorization/{tenant}/peer-mappings",
	name = "authorization-set-peer-mapping",
	auth = "protected"
)]
pub async fn set(
	#[inject] service: Depends<PeerMappings>,
	#[inject] actor: Actor,
	#[inject] origin: Option<BrowserOrigin>,
	Path(tenant): Path<String>,
	Json(input): Json<PeerMappingInput>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(service.set(outside, actor, origin, tenant, input).await)
	}))
	.await
}

#[post(
	"/federation/v0.1/scoped/discover",
	name = "peer-mappings-discover",
	auth = "protected"
)]
pub async fn discover(
	#[inject] service: Depends<PeerMappings>,
	#[inject] peer: InboundCall,
	Json(input): Json<DiscoveryInput>,
) -> ViewResult<Response> {
	crate::http::json(service.discover(peer.0, input).await)
}

#[post(
	"/federation/v0.1/scoped/task-models",
	name = "peer-task-models",
	auth = "protected"
)]
pub async fn discover_task_models(
	#[inject] service: Depends<PeerMappings>,
	#[inject] peer: InboundCall,
	Json(agent): Json<aidash_domain::registry::EntityRef>,
) -> ViewResult<Response> {
	crate::http::json(service.discover_task_models(peer.0, agent).await)
}

/// The tools this Node offers the calling Node to request (ADR 0139).
#[post(
	"/federation/v0.1/scoped/tools/discover",
	name = "peer-mappings-discover-tools",
	auth = "protected"
)]
pub async fn discover_tools(
	#[inject] service: Depends<PeerMappings>,
	#[inject] peer: InboundCall,
) -> ViewResult<Response> {
	crate::http::json(service.discover_tools(peer.0).await)
}
