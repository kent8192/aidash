//! Unit-level memory routes. There is no whole-bank replacement endpoint.
use crate::{
	apps::knowledge::services::native_memory::{
		CreateParticipant, NativeMemory, Operation, ReadBank, UpgradeParticipant,
	},
	authorization::identity::Actor,
	http::json::Json,
};
use aidash_domain::memory::Mutation;
use reinhardt::{Depends, Path, Response, http::ViewResult, post};
use uuid::Uuid;

#[post(
	"/api/threads/{thread}/memory/operate",
	name = "memory-operate",
	auth = "protected"
)]
pub async fn operate(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<Operation>,
) -> ViewResult<Response> {
	crate::http::json(service.operate(actor, thread, input).await)
}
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
	"/api/threads/{thread}/memory/units/query",
	name = "memory-units",
	auth = "protected"
)]
pub async fn units(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<ReadBank>,
) -> ViewResult<Response> {
	crate::http::json(service.list(actor, thread, input).await)
}
#[post(
	"/api/threads/{thread}/memory/units/mutate",
	name = "memory-mutate",
	auth = "protected"
)]
pub async fn mutate(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<Mutation>,
) -> ViewResult<Response> {
	crate::http::json(service.mutate(actor, thread, input).await)
}
/// Content-free preview and post-change view of the visible Runs and derived
/// Units that depend on the given Units.
#[post(
	"/api/threads/{thread}/memory/units/impact",
	name = "memory-impact",
	auth = "protected"
)]
pub async fn impact(
	#[inject] service: Depends<NativeMemory>,
	#[inject] actor: Actor,
	Path(thread): Path<Uuid>,
	Json(input): Json<aidash_domain::memory::impact::ImpactQuery>,
) -> ViewResult<Response> {
	crate::http::json(service.impact(actor, thread, input).await)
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

#[reinhardt::get(
	"/api/memory/reconciliation/supersessions",
	name = "memory-reconciliation-supersessions-list",
	auth = "protected"
)]
pub(crate) async fn reconciliation_supersessions_list(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	reinhardt::Query(query): reinhardt::Query<
		crate::apps::knowledge::services::memory_reconciliation::ListSupersessionsQuery,
	>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_reconciliation::list_supersessions(
			&runtime.store,
			actor,
			query,
		)
		.await,
	)
}

#[post(
	"/api/memory/reconciliation/supersessions/{supersession}/undo",
	name = "memory-reconciliation-supersession-undo",
	auth = "protected"
)]
pub(crate) async fn reconciliation_supersession_undo(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(supersession): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_reconciliation::undo_supersession(
			&runtime.store,
			actor,
			supersession,
		)
		.await,
	)
}

#[post(
	"/api/memory/reconciliation/pins/{pin}/clear",
	name = "memory-reconciliation-pin-clear",
	auth = "protected"
)]
pub(crate) async fn reconciliation_pin_clear(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(pin): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_reconciliation::clear_undo_pin(
			&runtime.store,
			actor,
			pin,
		)
		.await,
	)
}

#[reinhardt::get(
	"/api/memory/reconciliation/counter-evidence",
	name = "memory-reconciliation-counter-evidence-list",
	auth = "protected"
)]
pub(crate) async fn reconciliation_counter_evidence_list(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	reinhardt::Query(query): reinhardt::Query<
		crate::apps::knowledge::services::memory_reconciliation::ListCounterEvidenceQuery,
	>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_reconciliation::list_counter_evidence(
			&runtime.store,
			actor,
			query,
		)
		.await,
	)
}

#[post(
	"/api/memory/reconciliation/counter-evidence/{counter_evidence}/acknowledge",
	name = "memory-reconciliation-counter-evidence-acknowledge",
	auth = "protected"
)]
pub(crate) async fn reconciliation_counter_evidence_acknowledge(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: Actor,
	Path(counter_evidence): Path<Uuid>,
) -> ViewResult<Response> {
	crate::http::json(
		crate::apps::knowledge::services::memory_reconciliation::acknowledge_counter_evidence(
			&runtime.store,
			actor,
			counter_evidence,
		)
		.await,
	)
}
