//! Runner control HTTP boundary. Controllers own admission, journals and operation lifetimes.
pub mod canonical;
pub mod kube_transport;
mod listener;
pub mod telemetry;
pub use listener::{Auth, serve};

use aidash_runner_protocol::{control::*, version::*};
use axum::{
	Json, Router,
	body::Bytes,
	extract::{DefaultBodyLimit, Path, Query, Request, State},
	http::{StatusCode, request::Parts},
	response::{IntoResponse, Response},
	routing::{any, get, post},
};
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

const SANDBOX_TOOLS: &str = "/opt/aidash/aidash-sandbox-tools";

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

pub struct Failure(pub StatusCode, pub Box<Refusal>);
impl IntoResponse for Failure {
	fn into_response(self) -> Response {
		let code = serde_json::json!(self.1.code);
		let mut r = (self.0, Json(self.1)).into_response();
		r.extensions_mut()
			.insert(Code(code.as_str().unwrap_or("unknown").to_owned()));
		r
	}
}
#[derive(Clone)]
struct Code(String);
pub type Reply<T> = Result<T, Failure>;

#[async_trait::async_trait]
pub trait ControlPlane: Send + Sync {
	async fn health(&self) -> Reply<RunnerHealth>;
	async fn handshake(&self) -> Reply<Handshake>;
	async fn activity(&self) -> Reply<Activity>;
	async fn receipts(&self, query: ReceiptQuery) -> Reply<ReceiptPage>;
	async fn acknowledge(&self, id: Uuid, ack: AllocationAck) -> Reply<AllocationAcknowledgement>;
	async fn dispatch(&self, request: Parts, body: Bytes) -> Reply<Response>;
}
type Plane = Arc<dyn ControlPlane>;

async fn receipts(State(p): State<Plane>, Query(q): Query<HashMap<String, String>>) -> Response {
	let Ok(limit) = q.get("limit").map_or(Ok(16), |v| v.parse()) else {
		return StatusCode::BAD_REQUEST.into_response();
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
		return StatusCode::BAD_REQUEST.into_response();
	}
	let Ok(payload) = serde_json::from_slice(&body) else {
		return StatusCode::BAD_REQUEST.into_response();
	};
	p.acknowledge(id, payload).await.map(Json).into_response()
}

async fn dispatch(State(p): State<Plane>, parts: Parts, body: Bytes) -> Response {
	let mut fields = telemetry::Fields::default();
	if body.len() <= 6 << 20 && body.first() == Some(&b'{') {
		fields = telemetry::Fields::parse(&body);
	}
	let mut response = p.dispatch(parts, body).await.into_response();
	response.extensions_mut().insert(fields);
	response
}

fn routes(p: Plane) -> Router {
	let health = || get(|State(p): State<Plane>| async move { p.handshake().await.map(Json) });
	let mut app = Router::new()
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
		.route("/v2/health", health())
		.route("/v3/health", health())
		.route("/v2/{*path}", any(dispatch))
		.route("/v3/{*path}", any(dispatch))
		.layer(DefaultBodyLimit::max(2 << 20))
		.route(
			"/v3/external-agent-jobs",
			any(dispatch).layer(DefaultBodyLimit::max((2 << 20) + 1024)),
		);
	for path in [
		"/v2/document-jobs",
		"/v2/journal-eval/sessions/{id}/query",
		"/v2/mcp/call",
		"/v2/browser/call",
		"/v3/tasks/{task}/mcp/call",
		"/v3/tasks/{task}/browser/call",
	] {
		app = app.route(path, any(dispatch).layer(DefaultBodyLimit::max(6 << 20)));
	}
	for path in [
		"/v2/base/chunk",
		"/v3/tasks/{task}/base/chunk",
		"/v3/spaces/{space}/base/blobs/{digest}",
		"/v3/external-agent-jobs/{job}/inputs/{file}",
		"/v3/external-agent-jobs/{job}/artifacts/{file}",
	] {
		app = app.route(path, any(dispatch).layer(DefaultBodyLimit::max(16 << 20)));
	}
	for path in [
		"/v2/script-tests",
		"/v2/scripts/run",
		"/v3/tasks/{task}/scripts/run",
	] {
		app = app.route(
			path,
			any(dispatch).layer(DefaultBodyLimit::max(script::BODY_BYTES)),
		);
	}
	app.route(
		"/v2/document-jobs",
		post(dispatch).layer(DefaultBodyLimit::max(23 << 20)),
	)
	.fallback(|| async { StatusCode::NOT_FOUND })
	.layer(axum::middleware::from_fn(boundary))
	.with_state(p)
}

async fn boundary(req: Request, next: axum::middleware::Next) -> Response {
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
			let access = req.extensions().get::<listener::Access>();
			let mut r = match access {
				Some(a) if a.permits(&method, req.uri(), req.headers()) => next.run(req).await,
				Some(listener::Access::Token(_)) => StatusCode::UNAUTHORIZED.into_response(),
				_ => StatusCode::FORBIDDEN.into_response(),
			};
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
	.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

mod admission;
mod allocation;
mod base_transfer;
mod controller;
mod execution_pod;
mod external_agent;
mod guest;
mod isolated;
mod journal;
mod script;
mod task_pods;
use aidash_runner_protocol::ExecutionPodErrorCode;
pub use controller::Controller;

fn refusal(status: StatusCode, code: ExecutionPodErrorCode, message: &str) -> Failure {
	Failure(
		status,
		Box::new(Refusal {
			code,
			message: message.into(),
			detail: None,
		}),
	)
}
fn bad() -> Failure {
	refusal(
		StatusCode::BAD_REQUEST,
		ExecutionPodErrorCode::InvalidRequest,
		"Invalid Runner request",
	)
}
fn unavailable() -> Failure {
	refusal(
		StatusCode::SERVICE_UNAVAILABLE,
		ExecutionPodErrorCode::PodUnavailable,
		"Runner evidence unavailable",
	)
}
pub use controller::runner_manifest;
