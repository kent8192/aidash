//! Memory participant, learning, and Episode Promotion routes (legacy Hindsight unit routes retired under ADR 0217/0218).
use crate::{
	apps::knowledge::services::native_memory::{
		CreateParticipant, NativeMemory, UpgradeParticipant,
	},
	authorization::identity::Actor,
	http::json::Json,
};
use reinhardt::{Depends, Path, Response, http::ViewResult, post};
use uuid::Uuid;

#[post(
	"/api/threads/{thread}/memory/participants/{participant}/upgrade",
	name = "memory-participant-upgrade",
	auth = "protected"
)]
pub async fn upgrade(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path((thread, participant)): Path<(Uuid, Uuid)>,
	Json(input): Json<UpgradeParticipant>,
) -> ViewResult<Response> {
	crate::http::json(service.upgrade(actor, thread, participant, input).await)
}

#[post(
	"/api/threads/{thread}/memory/participants",
	name = "memory-participant",
	auth = "protected"
)]
pub async fn participant(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<CreateParticipant>,
) -> ViewResult<Response> {
	crate::http::json(service.participant(actor, thread, input).await)
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct ParticipantCursor {
	pub after: Option<Uuid>,
}
#[reinhardt::get(
	"/api/threads/{thread}/memory/participants",
	name = "memory-participants",
	auth = "protected"
)]
pub async fn participants(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	reinhardt::Query(input): reinhardt::Query<ParticipantCursor>,
) -> ViewResult<Response> {
	crate::http::json(service.participants(actor, thread, input.after).await)
}
#[post(
	"/api/threads/{thread}/tasks/{task}/memory-participant",
	name = "memory-participant-assignment",
	auth = "protected"
)]
pub async fn assign(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path((thread, task)): Path<(Uuid, Uuid)>,
	Json(input): Json<crate::semantic::native_memory::AssignmentChange>,
) -> ViewResult<Response> {
	crate::http::json(service.assign(actor, thread, task, input).await)
}

#[reinhardt::get(
	"/api/threads/{thread}/tasks/{task}/memory-participant",
	name = "memory-participant-current",
	auth = "protected"
)]
pub async fn assignment(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path((thread, task)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	crate::http::json(service.assignment(actor, thread, task).await)
}

#[reinhardt::get(
	"/api/threads/{thread}/memory/learning",
	name = "memory-learning-read",
	auth = "protected"
)]
pub(crate) async fn learning(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_learning::enrollment(
			&runtime, actor, thread, None,
		)
		.await,
	)
}

#[reinhardt::put(
	"/api/threads/{thread}/memory/learning",
	name = "memory-learning-update",
	auth = "protected"
)]
pub(crate) async fn update_learning(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<crate::apps::knowledge::services::memory_learning::EnrollmentUpdate>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_learning::enrollment(
			&runtime,
			actor,
			thread,
			Some(input),
		)
		.await,
	)
}

#[post(
	"/api/threads/{thread}/memory/promotions/preview",
	name = "memory-promotion-preview",
	auth = "protected"
)]
pub(crate) async fn promotion_preview(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<crate::apps::knowledge::services::memory_promotion::PromotionPreviewRequest>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_promotion::preview(
			&runtime.store,
			actor,
			thread,
			input,
		)
		.await,
	)
}

#[post(
	"/api/threads/{thread}/memory/promotions",
	name = "memory-promotion-create",
	auth = "protected"
)]
pub(crate) async fn promotion_create(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<crate::apps::knowledge::services::memory_promotion::PromoteRequest>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_promotion::promote(
			&runtime.store,
			actor,
			thread,
			input,
		)
		.await,
	)
}

#[reinhardt::get("/api/memory/grants", name = "memory-grants-list", auth = "protected")]
pub(crate) async fn grants_list(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	reinhardt::Query(query): reinhardt::Query<
		crate::apps::knowledge::services::memory_promotion::ListGrantsQuery,
	>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_promotion::list_grants(
			&runtime.store,
			actor,
			query,
		)
		.await,
	)
}

#[post(
	"/api/memory/grants/{grant}/unshare",
	name = "memory-grant-unshare",
	auth = "protected"
)]
pub(crate) async fn grant_unshare(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(grant): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_promotion::unshare(&runtime.store, actor, grant)
			.await,
	)
}
