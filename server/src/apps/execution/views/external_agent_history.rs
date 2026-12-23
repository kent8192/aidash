//! Reporter and inspection endpoints for External Agent history.

use reinhardt::{Path, Query, Response, get, http::ViewResult, put};
use uuid::Uuid;

use super::super::{
	serializers::external_agent_history::{HistoryQuery, Report},
	services::external_agent_history as history,
};
use crate::{authorization::identity::Actor, federation::Federation, http::json::Json};

#[get(
	"/api/executions/{id}/external-agent-history",
	name = "external-agent-history",
	auth = "protected"
)]
pub async fn list(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path(id): Path<Uuid>,
	Query(query): Query<HistoryQuery>,
) -> ViewResult<Response> {
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| history::page(outside, &runtime, actor, id, query).await,
	))
	.await;
	crate::http::json(result).map(|response| response.with_header("Cache-Control", "no-store"))
}

#[get(
	"/api/executions/{id}/external-agent-history/{exchange}",
	name = "external-agent-history-get",
	auth = "protected"
)]
pub async fn get(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, exchange)): Path<(Uuid, Uuid)>,
) -> ViewResult<Response> {
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| history::get(outside, &runtime, actor, id, exchange).await,
	))
	.await;
	crate::http::json(result).map(|response| response.with_header("Cache-Control", "no-store"))
}

#[put(
	"/api/executions/{id}/external-agent-history/{exchange}",
	name = "external-agent-history-put",
	auth = "protected"
)]
pub async fn put(
	#[inject] runtime: Federation,
	#[inject] actor: Actor,
	Path((id, exchange)): Path<(Uuid, Uuid)>,
	Json(report): Json<Report>,
) -> ViewResult<Response> {
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| history::write(outside, &runtime, actor, id, exchange, report).await,
	))
	.await;
	crate::http::json(result)
}
