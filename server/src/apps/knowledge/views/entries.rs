//! HTTP endpoints backed by native dependency injection.
use crate::apps::knowledge::serializers::contracts::ConfigureThreadIndex;
use crate::apps::knowledge::services::entries::SemanticEntries;
use crate::apps::knowledge::*;
use crate::authorization::identity::Actor;
use crate::http::json::Json;
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{delete, get, post};
use uuid::Uuid;

#[post(
	"/api/threads/{thread}/semantic/index",
	name = "semantic-configure",
	auth = "protected"
)]
pub async fn configure(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<ConfigureThreadIndex>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.configure(outside, actor, thread, input).await,
		))
		.await,
	)
}

#[get(
	"/api/threads/{thread}/semantic/index",
	name = "semantic-index",
	auth = "protected"
)]
pub async fn index(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.index(outside, actor, thread).await,
		))
		.await,
	)
}

#[post(
	"/api/threads/{thread}/semantic/entries",
	name = "semantic-put",
	auth = "protected"
)]
pub async fn put(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<PutEntry>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.put(outside, actor, thread, input).await,
		))
		.await,
	)
}

#[get(
	"/api/threads/{thread}/semantic/entries",
	name = "semantic-entries",
	auth = "protected"
)]
pub async fn entries(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.entries(outside, actor, thread).await,
		))
		.await,
	)
}

#[delete(
	"/api/threads/{thread}/semantic/entries/{id}",
	name = "semantic-delete",
	auth = "protected"
)]
pub async fn delete(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path((thread, id)): Path<(Uuid, Uuid)>,
	Json(input): Json<Revision>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.delete(outside, actor, (thread, id), input).await,
		))
		.await,
	)
}

#[post(
	"/api/threads/{thread}/semantic/entries/{id}/reindex",
	name = "semantic-reindex",
	auth = "protected"
)]
pub async fn reindex(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path((thread, id)): Path<(Uuid, Uuid)>,
	Json(input): Json<Revision>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.reindex(outside, actor, (thread, id), input).await,
		))
		.await,
	)
}

#[post(
	"/api/threads/{thread}/semantic/search",
	name = "semantic-search",
	auth = "protected"
)]
pub async fn search(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<Search>,
) -> ViewResult<Response> {
	crate::http::json(service.search(actor, thread, input).await)
}

#[get(
	"/api/threads/{thread}/semantic/history",
	name = "semantic-history",
	auth = "protected"
)]
pub async fn history(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.history(outside, actor, thread).await,
		))
		.await,
	)
}

#[get(
	"/api/threads/{thread}/semantic/cleanup",
	name = "semantic-cleanup",
	auth = "protected"
)]
pub async fn cleanup(
	#[inject] service: Depends<SemanticEntries>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| service.cleanup(outside, actor, thread).await,
		))
		.await,
	)
}
