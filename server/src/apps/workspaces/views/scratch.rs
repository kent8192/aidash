//! Scratch Space HTTP endpoints.
use super::super::{
	serializers::scratch::{
		ScratchClear, ScratchCreate, ScratchDeleteQuery, ScratchDutiesQuery, ScratchList,
		ScratchMember, ScratchSettingsUpdate, ScratchThreadsQuery,
	},
	services::scratch::{Operation, execute},
};
use crate::{authorization::identity::Actor, federation::Federation, http::json::Json};
use reinhardt::http::ViewResult;
use reinhardt::{Path, Query, Response, delete, get, post, put};
use uuid::Uuid;

#[post("/api/scratch-spaces", name = "scratch-create", auth = "protected")]
pub async fn create(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Json(input): Json<ScratchCreate>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Create(input)).await)
	}))
	.await
}
#[get("/api/scratch-spaces", name = "scratch-list", auth = "protected")]
pub async fn list(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Query(input): Query<ScratchList>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::List(input.node)).await)
	}))
	.await
}
#[get(
	"/api/scratch-spaces/limits",
	name = "scratch-limits",
	auth = "protected"
)]
pub async fn limits(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Query(input): Query<ScratchList>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Limits(input.node)).await)
	}))
	.await
}
#[get("/api/scratch-spaces/{id}", name = "scratch-read", auth = "protected")]
pub async fn read(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Read(id)).await)
	}))
	.await
}
/// The Cards that work in a named Scratch Space and that the caller may read (#724).
#[get(
	"/api/scratch-spaces/{id}/threads",
	name = "scratch-threads",
	auth = "protected"
)]
pub async fn threads(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(input): Query<ScratchThreadsQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Threads(id, input)).await)
	}))
	.await
}
/// The Duties that work in a named Scratch Space and that the caller may see;
/// deleting the space stops them (#1377).
#[get(
	"/api/scratch-spaces/{id}/duties",
	name = "scratch-duties",
	auth = "protected"
)]
pub async fn duties(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(input): Query<ScratchDutiesQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Duties(id, input)).await)
	}))
	.await
}
#[get(
	"/api/scratch-spaces/{id}/system-changes",
	name = "scratch-system-changes",
	auth = "protected"
)]
pub async fn changes(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(page): Query<super::super::serializers::scratch::ChangePage>,
) -> ViewResult<Response> {
	crate::http::json(super::super::services::scratch::changes(&runtime, actor, id, page).await)
}
#[get(
	"/api/scratch-spaces/{id}/allocation",
	name = "scratch-allocation",
	auth = "protected"
)]
pub async fn allocation(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(query): Query<super::super::serializers::scratch::AllocationQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		super::super::services::scratch::allocation(&runtime, actor, id, query.generation).await,
	)
}
#[post(
	"/api/scratch-spaces/{id}/system-reset",
	name = "scratch-system-reset",
	auth = "protected"
)]
pub async fn reset_system(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<super::super::serializers::scratch::SystemReset>,
) -> ViewResult<Response> {
	crate::http::json(
		super::super::services::scratch::reset_system(&runtime, actor, id, input).await,
	)
}
#[put(
	"/api/scratch-spaces/{id}/settings",
	name = "scratch-settings",
	auth = "protected"
)]
pub async fn settings(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ScratchSettingsUpdate>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Settings(id, input)).await)
	}))
	.await
}
#[post(
	"/api/scratch-spaces/{id}/members",
	name = "scratch-member-add",
	auth = "protected"
)]
pub async fn add_member(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ScratchMember>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::AddMember(id, input.subject)).await)
	}))
	.await
}
#[post(
	"/api/scratch-spaces/{id}/members/remove",
	name = "scratch-member-remove",
	auth = "protected"
)]
pub async fn remove_member(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ScratchMember>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(
			execute(&runtime, actor, Operation::RemoveMember(id, input.subject)).await,
		)
	}))
	.await
}
#[post(
	"/api/scratch-spaces/{id}/clear",
	name = "scratch-clear",
	auth = "protected"
)]
pub async fn clear(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Json(input): Json<ScratchClear>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Clear(id, input)).await)
	}))
	.await
}
#[post(
	"/api/threads/{id}/scratch/clear",
	name = "thread-scratch-clear",
	auth = "protected"
)]
pub async fn clear_thread(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::ClearThread(id)).await)
	}))
	.await
}

#[delete(
	"/api/scratch-spaces/{id}",
	name = "scratch-delete",
	auth = "protected"
)]
pub async fn remove(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(input): Query<ScratchDeleteQuery>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Delete(id, input)).await)
	}))
	.await
}

#[get(
	"/api/scratch-spaces/{id}/layers",
	name = "scratch-layers",
	auth = "protected"
)]
pub async fn layers(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::Layers(id)).await)
	}))
	.await
}
#[get(
	"/api/scratch-spaces/{id}/layers/{task}/system-changes",
	name = "scratch-layer-system-changes",
	auth = "protected"
)]
pub async fn system_changes(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, task)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::SystemChanges(id, task)).await)
	}))
	.await
}
#[delete(
	"/api/scratch-spaces/{id}/layers/{task}",
	name = "scratch-layer-clear",
	auth = "protected"
)]
pub async fn clear_layer(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, task)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::ClearLayer(id, task)).await)
	}))
	.await
}
#[delete(
	"/api/scratch-spaces/{id}/task-layers/{layer}",
	name = "scratch-task-layer-discard",
	auth = "protected"
)]
pub async fn discard_layer(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, layer)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::DiscardLayer(id, layer)).await)
	}))
	.await
}
#[post(
	"/api/scratch-spaces/{id}/task-layers/{layer}/save-again",
	name = "scratch-task-layer-save-again",
	auth = "protected"
)]
pub async fn save_layer_again(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, layer)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::http::json(execute(&runtime, actor, Operation::SaveLayerAgain(id, layer)).await)
	}))
	.await
}
