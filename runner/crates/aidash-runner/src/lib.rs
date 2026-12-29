//! Runner control HTTP boundary. Controllers own admission, journals and operation lifetimes.
pub mod kube_transport;
mod listener;
pub mod telemetry;
pub use api::{
	AppPodControl, BaseBlobControl, CapacityControl, ExecutionPodControl, ExternalAgentControl,
	GuestControl, IsolatedControl, RunnerApi, ScriptControl, TaskLayerControl, TaskPodControl,
};
pub use journal::postgres::{DbAuthMode, PostgresJournal, PostgresJournalConfig};
pub use listener::{Auth, serve};

use aidash_runner_protocol::{control::*, version::*};
use axum::{
	Json, Router,
	body::Bytes,
	extract::{DefaultBodyLimit, Path, Query, Request, State},
	http::StatusCode,
	response::{IntoResponse, Response},
	routing::{get, post},
};
use serde::Serialize;
use std::{
	collections::HashMap,
	sync::Arc,
	time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const SANDBOX_TOOLS: &str = "/opt/aidash/aidash-sandbox-tools";

fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}

#[derive(Serialize)]
pub struct Handshake {
	#[serde(flatten)]
	pub admission: PodHealth,
	pub runner: RunnerManifest,
	pub helper: HelperManifest,
	pub node_guard: NodeGuardManifest,
	pub sandbox: SandboxManifest,
	pub acp: AcpManifest,
}

pub type Reply<T> = Result<T, Failure>;

#[async_trait::async_trait]
pub trait ControlPlane: Send + Sync {
	fn is_leader(&self) -> bool {
		true
	}
	/// Whether this replica may serve non-health requests for the currently
	/// held lease epoch (hydrated, index/recovery reset, and lease valid).
	fn is_serving(&self) -> bool {
		self.is_leader()
	}
	async fn health(&self) -> Reply<RunnerHealth>;
	async fn handshake(&self) -> Reply<Handshake>;
	async fn activity(&self) -> Reply<Activity>;
	async fn receipts(&self, query: ReceiptQuery) -> Reply<ReceiptPage>;
	async fn acknowledge(&self, id: Uuid, ack: AllocationAck) -> Reply<AllocationAcknowledgement>;
}
type Plane = Arc<dyn ControlPlane>;

async fn receipts(State(p): State<Plane>, Query(q): Query<HashMap<String, String>>) -> Response {
	let Ok(limit) = q.get("limit").map_or(Ok(16), |v| v.parse()) else {
		return bad().into_response();
	};
	p.receipts(ReceiptQuery {
		after: q.get("after").cloned().unwrap_or_default(),
		limit,
	})
	.await
	.map(Json)
	.into_response()
}

async fn ack(State(p): State<Plane>, Path(id): Path<Uuid>, body: Bytes) -> Response {
	if body.len() > 256 {
		return too_large("the acknowledgement exceeds 256 bytes").into_response();
	}
	let Ok(payload) = serde_json::from_slice(&body) else {
		return bad().into_response();
	};
	p.acknowledge(id, payload).await.map(Json).into_response()
}

fn routes(p: Arc<dyn RunnerApi>) -> Router {
	let plane: Plane = p.clone();
	Router::new()
		.route(
			"/v1/health",
			get(|State(p): State<Plane>| async move { p.health().await.map(Json) }),
		)
		.route(
			"/v1/activity",
			get(|State(p): State<Plane>| async move { p.activity().await.map(Json) }),
		)
		.route("/v1/allocations/receipts", get(receipts))
		.route("/v1/allocations/{id}/ack", post(ack))
		.route(
			"/v3/health",
			get(|State(p): State<Plane>| async move { p.handshake().await.map(Json) }),
		)
		.merge(api::task_pods(p.clone()))
		.merge(api::task_layers(p.clone()))
		.merge(api::execution_pods(p.clone()))
		.merge(api::guests(p.clone()))
		.merge(api::external_agents(p.clone()))
		.merge(api::base_blobs(p.clone()))
		.merge(api::isolated(p.clone()))
		.merge(api::scripts(p.clone()))
		.merge(api::app_pods(p.clone()))
		.merge(api::capacity(p))
		.layer(DefaultBodyLimit::max(2 << 20))
		.fallback(|| async { missing_route() })
		.layer(axum::middleware::from_fn_with_state(
			plane.clone(),
			boundary,
		))
		.with_state(plane)
}

async fn boundary(
	State(plane): State<Plane>,
	req: Request,
	next: axum::middleware::Next,
) -> Response {
	use tracing::Instrument;
	let span = telemetry::request_span(req.headers());
	// Drop of the Hyper service future only drops a JoinHandle. A partial body
	// still fails extraction, while a complete mutation runs through journaling.
	tokio::spawn(
		async move {
			let start = std::time::Instant::now();
			let method = req.method().clone();
			let path = req.uri().path().to_owned();
			let id = req.headers().get("x-request-id").cloned();
			use hyper::body::Body as _;
			let has_body = !req.body().is_end_stream();
			let access = req.extensions().get::<listener::Access>();
			let health_probe = matches!(path.as_str(), "/v1/health" | "/v3/health");
			let mut r = match access {
				Some(a) if a.permits(&method, req.uri(), req.headers()) => {
					if !health_probe && !plane.is_serving() {
						refusal(
							StatusCode::SERVICE_UNAVAILABLE,
							ExecutionPodErrorCode::RunnerUnavailable,
							"Runner replica is standby; leader lease not held or not ready to serve",
						)
						.into_response()
					} else {
						next.run(req).await
					}
				}
				Some(listener::Access::Token(_)) => {
					access_refused(StatusCode::UNAUTHORIZED).into_response()
				}
				_ => access_refused(StatusCode::FORBIDDEN).into_response(),
			};
			r = refusal::code_framework_errors(&method, r);
			// Authentication and body extractors can reject a request before
			// consuming it. Never offer that HTTP/1 connection for reuse.
			if has_body && r.status().is_client_error() {
				r.headers_mut().insert(
					axum::http::header::CONNECTION,
					axum::http::HeaderValue::from_static("close"),
				);
			}
			if let Some(id) = id {
				r.headers_mut().insert("x-request-id", id);
			}
			r.headers_mut()
				.insert("cache-control", "no-store".parse().unwrap());
			telemetry::record(&method, &path, start.elapsed(), &r);
			r
		}
		.instrument(span),
	)
	.await
	.unwrap_or_else(|_| {
		refusal(
			StatusCode::INTERNAL_SERVER_ERROR,
			ExecutionPodErrorCode::RunnerInternalError,
			"The Runner failed to answer",
		)
		.into_response()
	})
}

mod admission;
mod allocation;
mod api;
mod app_pod;
mod base_transfer;
mod controller;
mod execution_pod;
mod external_agent;
mod guest;
mod isolated;
mod journal;
mod refusal;
mod script;
mod task_pods;
use aidash_runner_protocol::ExecutionPodErrorCode;
pub use controller::Controller;
pub use refusal::Failure;
use refusal::{absent, bad, changed, conflict, refusal, too_large, unavailable};

/// The caller's identity does not permit the route. That is a fault of the
/// Deployment, never of the work the request names.
fn access_refused(status: StatusCode) -> Failure {
	refusal(
		status,
		ExecutionPodErrorCode::RunnerUnavailable,
		"The Runner does not accept this caller",
	)
}
/// Never `operation_not_found`: a route of another version says nothing about work.
fn missing_route() -> Failure {
	refusal(
		StatusCode::NOT_FOUND,
		ExecutionPodErrorCode::RouteNotFound,
		"The Runner does not serve this route",
	)
}

pub use controller::runner_manifest;
