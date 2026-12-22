//! Typed Task Pod and capacity routes. Each family has its own trait, so
//! `ControlPlane` keeps only what the remaining routes share.
use crate::{ControlPlane, Plane, Reply, bad, telemetry};
use aidash_runner_protocol::task::{
	AllocationHealth, CapacityMetrics, ExpandRequest, ExpandResponse, ObservationPoll, PoolRequest,
	PoolResponse, StorageCapacity,
};
use axum::{
	Json, Router,
	body::Bytes,
	extract::{Query, State},
	response::{IntoResponse, Response},
	routing::{get, post},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

/// These bodies hold identifiers and Pod settings, never content.
const BODY_LIMIT: usize = 8192;

#[async_trait::async_trait]
pub trait TaskPodControl: Send + Sync {
	/// Everything Kubernetes holds now, and the events after `after` when
	/// `boot` still names this Runner start.
	async fn observations(&self, boot: Option<Uuid>, after: u64) -> Reply<ObservationPoll>;
	async fn expand(&self, request: ExpandRequest) -> Reply<ExpandResponse>;
	async fn reconcile_pool(&self, request: PoolRequest) -> Reply<PoolResponse>;
}

#[async_trait::async_trait]
pub trait CapacityControl: Send + Sync {
	async fn storage_capacity(&self) -> Reply<StorageCapacity>;
	async fn capacity_metrics(&self) -> Reply<CapacityMetrics>;
	async fn allocations(&self) -> Reply<Vec<AllocationHealth>>;
}

/// Everything the listener serves.
pub trait RunnerApi: ControlPlane + TaskPodControl + CapacityControl {}
impl<T: ControlPlane + TaskPodControl + CapacityControl> RunnerApi for T {}

type TaskPods = Arc<dyn TaskPodControl>;
type Capacity = Arc<dyn CapacityControl>;

fn parse<T: DeserializeOwned>(body: &Bytes) -> Reply<T> {
	if body.len() > BODY_LIMIT {
		return Err(bad());
	}
	serde_json::from_slice(body).map_err(|_| bad())
}

/// The answer to a call that names a Task Pod, with its ids for the access log.
fn answer<T: Serialize>(body: &Bytes, result: Reply<T>) -> Response {
	let mut response = result.map(Json).into_response();
	response
		.extensions_mut()
		.insert(telemetry::Fields::parse(body));
	response
}

/// An unreadable cursor asks for everything, as a new `boot` does.
async fn observations(
	State(p): State<TaskPods>,
	Query(q): Query<HashMap<String, String>>,
) -> Response {
	let boot = q.get("boot").and_then(|v| Uuid::parse_str(v).ok());
	let after = q.get("after").and_then(|v| v.parse().ok()).unwrap_or(0);
	p.observations(boot, after).await.map(Json).into_response()
}

async fn expand(State(p): State<TaskPods>, body: Bytes) -> Response {
	answer(&body, async { p.expand(parse(&body)?).await }.await)
}

async fn reconcile_pool(State(p): State<TaskPods>, body: Bytes) -> Response {
	answer(&body, async { p.reconcile_pool(parse(&body)?).await }.await)
}

pub(crate) fn task_pods(plane: TaskPods) -> Router<Plane> {
	Router::new()
		.route("/v3/task-pods/observations", get(observations))
		.route("/v3/task-pods/expand", post(expand))
		.route("/v3/task-pool/reconcile", post(reconcile_pool))
		.with_state(plane)
}

pub(crate) fn capacity(plane: Capacity) -> Router<Plane> {
	Router::new()
		.route(
			"/v2/storage-capacity",
			get(|State(p): State<Capacity>| async move { p.storage_capacity().await.map(Json) }),
		)
		.route(
			"/v2/capacity-metrics",
			get(|State(p): State<Capacity>| async move { p.capacity_metrics().await.map(Json) }),
		)
		.route(
			"/v2/allocations",
			get(|State(p): State<Capacity>| async move { p.allocations().await.map(Json) }),
		)
		.with_state(plane)
}
