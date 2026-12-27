//! Public process probes bypass authentication and Visibility Epoch checks.
use super::super::services::lifecycle::ProcessHealth;
use reinhardt::http::ViewResult;
use reinhardt::{Depends, Response, StatusCode, get};

#[get("/live", name = "process-live")]
pub async fn live() -> ViewResult<Response> {
	Ok(Response::new(StatusCode::OK))
}

#[get("/ready", name = "process-ready")]
pub async fn ready(#[inject] health: Depends<ProcessHealth>) -> ViewResult<Response> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		let status = if health.ready(outside).await {
			StatusCode::OK
		} else {
			StatusCode::SERVICE_UNAVAILABLE
		};
		Ok(Response::new(status))
	}))
	.await
}
