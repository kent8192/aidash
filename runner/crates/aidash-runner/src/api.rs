//! Typed Task Pod, Task Layer, Space Base and capacity routes. Each family has
//! its own trait, so `ControlPlane` keeps only what the remaining routes share.
use crate::{ControlPlane, Plane, Reply, bad, telemetry};
use aidash_runner_protocol::{
	PodReceipt,
	task::{
		AllocationHealth, CapacityMetrics, Deleted, EnsurePod, ExpandRequest, ExpandResponse,
		LayerRelease, ObservationPoll, PodEnded, PodLifecycle, PoolRequest, PoolResponse, Prune,
		PruneChunk, Quiesce, Quiescent, Released, SnapshotRequest, SpaceRequest, StorageCapacity,
		TaskRequest,
	},
};
use axum::{
	Json, Router,
	body::{Body, Bytes},
	extract::{DefaultBodyLimit, Path, Query, State},
	http::{header::CONTENT_TYPE, request::Parts},
	response::{IntoResponse, Response},
	routing::{MethodFilter, get, on, post},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

/// These bodies hold identifiers and Pod settings, never content.
const BODY_LIMIT: usize = 8192;
const PURGE_BODY_LIMIT: usize = 512;
/// One request of a resumable upload.
const BLOB_LIMIT: usize = 16 << 20;

#[async_trait::async_trait]
pub trait TaskPodControl: Send + Sync {
	/// Everything Kubernetes holds now, and the events after `after` when
	/// `boot` still names this Runner start.
	async fn observations(&self, boot: Option<Uuid>, after: u64) -> Reply<ObservationPoll>;
	async fn expand(&self, request: ExpandRequest) -> Reply<ExpandResponse>;
	async fn reconcile_pool(&self, request: PoolRequest) -> Reply<PoolResponse>;
}

/// One Pod incarnation of a Task and the Task Layer volume it mounts. The
/// server owns both life cycles and repeats a call until it is answered.
#[async_trait::async_trait]
pub trait TaskLayerControl: Send + Sync {
	async fn ensure(&self, task: Uuid, request: TaskRequest<EnsurePod>) -> Reply<PodReceipt>;
	async fn stop(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded>;
	async fn delete(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded>;
	async fn quiesce(&self, task: Uuid, request: TaskRequest<Quiesce>) -> Reply<Quiescent>;
	/// The Task Layer as a tar archive, streamed while it is read.
	async fn checkpoint(&self, task: Uuid, request: TaskRequest<SnapshotRequest>) -> Reply<Body>;
	async fn release(&self, task: Uuid, request: TaskRequest<LayerRelease>) -> Reply<Released>;
	async fn prune(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool>;
	async fn prune_chunk(&self, task: Uuid, request: TaskRequest<PruneChunk>) -> Reply<bool>;
	/// Delete the Pod and the volume of a Space from before Task Pods.
	async fn purge_legacy_space(&self, space: Uuid) -> Reply<Deleted>;
}

/// Resumable uploads (tus 1.0) of the immutable blobs of one Space Base.
#[async_trait::async_trait]
pub trait BaseBlobControl: Send + Sync {
	async fn blob(&self, space: Uuid, digest: &str, parts: Parts, body: Bytes) -> Reply<Response>;
}

#[async_trait::async_trait]
pub trait CapacityControl: Send + Sync {
	async fn storage_capacity(&self) -> Reply<StorageCapacity>;
	async fn capacity_metrics(&self) -> Reply<CapacityMetrics>;
	async fn allocations(&self) -> Reply<Vec<AllocationHealth>>;
}

/// Everything the listener serves.
pub trait RunnerApi:
	ControlPlane + TaskPodControl + TaskLayerControl + BaseBlobControl + CapacityControl
{
}
impl<T> RunnerApi for T where
	T: ControlPlane + TaskPodControl + TaskLayerControl + BaseBlobControl + CapacityControl
{
}

type TaskPods = Arc<dyn TaskPodControl>;
type TaskLayers = Arc<dyn TaskLayerControl>;
type BaseBlobs = Arc<dyn BaseBlobControl>;
type Capacity = Arc<dyn CapacityControl>;

fn parse<T: DeserializeOwned>(body: &Bytes) -> Reply<T> {
	serde_json::from_slice(body).map_err(|_| bad())
}

/// Parse a body that has a tighter limit than its router.
fn parse_within<T: DeserializeOwned>(limit: usize, body: &Bytes) -> Reply<T> {
	if body.len() > limit {
		return Err(bad());
	}
	parse(body)
}

fn uuid(value: &str) -> Reply<Uuid> {
	Uuid::parse_str(value).map_err(|_| bad())
}

/// The answer to a call that names a Task Pod, with its ids for the access log.
fn answer<T: Serialize>(body: &Bytes, result: Reply<T>) -> Response {
	logged(body, result.map(Json))
}

fn logged(body: &Bytes, result: impl IntoResponse) -> Response {
	let mut response = result.into_response();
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
	answer(
		&body,
		async { p.expand(parse_within(BODY_LIMIT, &body)?).await }.await,
	)
}

async fn reconcile_pool(State(p): State<TaskPods>, body: Bytes) -> Response {
	answer(
		&body,
		async { p.reconcile_pool(parse_within(BODY_LIMIT, &body)?).await }.await,
	)
}

pub(crate) fn task_pods(plane: TaskPods) -> Router<Plane> {
	Router::new()
		.route("/v3/task-pods/observations", get(observations))
		.route("/v3/task-pods/expand", post(expand))
		.route("/v3/task-pool/reconcile", post(reconcile_pool))
		.with_state(plane)
}

/// A handler for one `TaskRequest` call that answers JSON.
macro_rules! task_call {
	($call:ident) => {
		post(
			|State(p): State<TaskLayers>, Path(task): Path<String>, body: Bytes| async move {
				let result = async { p.$call(uuid(&task)?, parse(&body)?).await };
				answer(&body, result.await)
			},
		)
	};
}

async fn checkpoint(
	State(p): State<TaskLayers>,
	Path(task): Path<String>,
	body: Bytes,
) -> Response {
	let result = async { p.checkpoint(uuid(&task)?, parse(&body)?).await };
	let archive = result.await;
	logged(
		&body,
		archive.map(|archive| ([(CONTENT_TYPE, "application/x-tar")], archive)),
	)
}

async fn purge_legacy_space(State(p): State<TaskLayers>, body: Bytes) -> Response {
	let result = async {
		let request: SpaceRequest = parse_within(PURGE_BODY_LIMIT, &body)?;
		p.purge_legacy_space(uuid(&request.scratch_space_id)?).await
	};
	answer(&body, result.await)
}

pub(crate) fn task_layers(plane: TaskLayers) -> Router<Plane> {
	Router::new()
		.route("/v3/tasks/{task}/pods/ensure", task_call!(ensure))
		.route("/v3/tasks/{task}/pods/stop", task_call!(stop))
		.route("/v3/tasks/{task}/pods/delete", task_call!(delete))
		.route("/v3/tasks/{task}/layer/quiesce", task_call!(quiesce))
		.route("/v3/tasks/{task}/layer/checkpoint", post(checkpoint))
		.route("/v3/tasks/{task}/layer/release", task_call!(release))
		.route("/v3/tasks/{task}/layer/prune", task_call!(prune))
		.route(
			"/v3/tasks/{task}/layer/prune-chunk",
			task_call!(prune_chunk),
		)
		.route("/v3/legacy-spaces/purge", post(purge_legacy_space))
		.with_state(plane)
}

async fn blob(
	State(p): State<BaseBlobs>,
	Path((space, digest)): Path<(String, String)>,
	parts: Parts,
	body: Bytes,
) -> Reply<Response> {
	p.blob(uuid(&space)?, &digest, parts, body).await
}

pub(crate) fn base_blobs(plane: BaseBlobs) -> Router<Plane> {
	let methods = MethodFilter::OPTIONS
		.or(MethodFilter::HEAD)
		.or(MethodFilter::PATCH);
	Router::new()
		.route(
			"/v3/spaces/{space}/base/blobs/{digest}",
			on(methods, blob).layer(DefaultBodyLimit::max(BLOB_LIMIT)),
		)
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
