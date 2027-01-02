//! The typed routes of the Runner. Each family has its own trait, so
//! `ControlPlane` keeps only health, activity and receipts.
use crate::{ControlPlane, Plane, Reply, bad, refusal, script, telemetry, unavailable};
use aidash_runner_protocol::{
	BackgroundProcesses, BrowserCallRequest, BrowserCallResult, BrowserStartRequest,
	BrowserStarted, BrowserState, BrowserStopped, CommandRefusal, CommandRequest, CommandResult,
	ExecutionPodErrorCode, FileChunk, FileManifestRequest, FileManifestResult, FilePatchRequest,
	FilePatchResult, FileReadRequest, FileSearchRequest, FileSearchResult, FileWriteRequest,
	FileWriteResult, LogChunk, LogRequest, McpCallRequest, McpSession, McpStartRequest, PodReceipt,
	PreviewStartRequest, PreviewTarget, PythonSession, PythonStartRequest,
	isolated::{
		CancelDocumentJob, CreateJournalSession, DocumentAck, DocumentChunk, DocumentJob,
		DocumentLimits, IsolatedAcknowledged, IsolatedReceipt, JournalAck, JournalQuery,
		JournalSession, JournalSessionState, JournalStopped, OutputName, StopJournalSession,
	},
	job::{
		Acknowledged, AcpControl, AuthCallback, AuthChallenge, Chunk, Delivered, InputData,
		JobHealth, JobRequest, JobResponse, PermissionAnswer, Received,
	},
	script::{ScriptReceipt, ScriptRun, ScriptStop, ScriptTest},
	task::{
		AcpStart, Active, Address, AllocationHealth, BackgroundEnded, BackgroundEndedRequest,
		BrowserRequest, Cancelled, CapacityMetrics, ChangeLog, ChangeRequest, ClearStatus,
		ClearThread, Cleared, Deleted, EnsurePod, ExpandRequest, ExpandResponse, LayerRelease,
		MAX_ARCHIVE_FACTS_HEADER_BYTES, McpReply, ObservationPoll, OperationRequest,
		PackageInventoryResponse, PackagesRequest, PodEnded, PodLifecycle, PodRenewed,
		PodSuspended, PodsRetired, PoolRequest, PoolResponse, Prune, PruneChunk, Quiesce,
		Quiescent, RefuseCommand, Released, RenewPod, RetirePods, RunRequest, ScratchArchiveFacts,
		ScratchArchiveReadRequest, ScratchArchiveWriteRequest, ScratchArchiveWritten,
		ScratchFingerprint, ScratchFingerprintRequest, SnapshotRequest, SpaceRequest, StopRun,
		Stopped, StorageCapacity, SuspendPod, SystemReset, TaskRequest, ThreadWipeProbe, Usage,
		ViewerHeartbeat,
	},
};
use axum::{
	Json, Router,
	body::{Body, Bytes},
	extract::{DefaultBodyLimit, Path, Query, Request, State},
	http::{StatusCode, header::CONTENT_TYPE, request::Parts},
	response::{IntoResponse, Response},
	routing::{MethodFilter, get, on, post, put},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

/// These bodies hold identifiers and Pod settings, never content.
const BODY_LIMIT: usize = 8192;
const PURGE_BODY_LIMIT: usize = 512;
/// One request of a resumable upload.
const BLOB_LIMIT: usize = 16 << 20;
/// One 4 MiB input chunk in Base64 (5.34 MiB) and its manifest, or the message
/// of one MCP or browser call.
const CHUNK_BODY_LIMIT: usize = 6 << 20;
/// A job of at most 1 MiB, and the manifest of its files.
const JOB_BODY_LIMIT: usize = (2 << 20) + 1024;
const CALLBACK_BODY_LIMIT: usize = 16384;
const ANSWER_BODY_LIMIT: usize = 4096;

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
	async fn suspend(&self, task: Uuid, request: TaskRequest<SuspendPod>) -> Reply<PodSuspended>;
	async fn renew(&self, task: Uuid, request: TaskRequest<RenewPod>) -> Reply<PodRenewed>;
	async fn stop(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded>;
	async fn delete(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded>;
	/// End the Pods of all generations up to one, however many there were.
	async fn retire(&self, task: Uuid, request: TaskRequest<RetirePods>) -> Reply<PodsRetired>;
	async fn quiesce(&self, task: Uuid, request: TaskRequest<Quiesce>) -> Reply<Quiescent>;
	/// The Task Layer as a tar archive, streamed while it is read.
	async fn checkpoint(&self, task: Uuid, request: TaskRequest<SnapshotRequest>) -> Reply<Body>;
	async fn scratch_fingerprint(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchFingerprintRequest>,
	) -> Reply<ScratchFingerprint>;
	async fn scratch_archive(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveReadRequest>,
	) -> Reply<(ScratchArchiveFacts, Body)>;
	async fn scratch_restore(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveWriteRequest>,
		body: Body,
	) -> Reply<ScratchArchiveWritten>;
	async fn packages(
		&self,
		task: Uuid,
		call: TaskRequest<PackagesRequest>,
	) -> Reply<PackageInventoryResponse>;
	async fn release(&self, task: Uuid, request: TaskRequest<LayerRelease>) -> Reply<Released>;
	async fn prune(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool>;
	async fn prune_chunk(&self, task: Uuid, request: TaskRequest<PruneChunk>) -> Reply<bool>;
	/// Delete the Pod and the volume of a Space from before Task Pods.
	async fn purge_legacy_space(&self, space: Uuid) -> Reply<Deleted>;
}

/// The commands of a Task Pod. A repeated call answers what the first one
/// recorded.
#[async_trait::async_trait]
pub trait ExecutionPodControl: Send + Sync {
	async fn acp_start(&self, task: Uuid, call: TaskRequest<AcpStart>) -> Reply<JobResponse>;
	async fn acp_status(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<JobResponse>;
	async fn acp_cancel(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<JobResponse>;
	async fn submit(&self, task: Uuid, call: TaskRequest<CommandRequest>) -> Reply<CommandResult>;
	async fn result(&self, task: Uuid, call: TaskRequest<OperationRequest>)
	-> Reply<CommandResult>;
	/// Stop a foreground command. Answers only once its end is proven.
	async fn stop_command(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult>;
	/// Refuse a command that may still be on its way.
	async fn refuse_command(
		&self,
		task: Uuid,
		call: TaskRequest<RefuseCommand>,
	) -> Reply<CommandRefusal>;
	/// Stop the foreground commands of a Run.
	async fn cancel_run(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Cancelled>;
	/// Stop all commands of a Run and refuse later ones.
	async fn stop_run(&self, task: Uuid, call: TaskRequest<StopRun>) -> Reply<Stopped>;
	/// Stop the Python and MCP sessions of a Run and refuse later ones.
	async fn stop_run_sessions(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped>;
	async fn background(
		&self,
		task: Uuid,
		call: TaskRequest<SpaceRequest>,
	) -> Reply<BackgroundProcesses>;
	async fn background_log(&self, task: Uuid, call: TaskRequest<LogRequest>) -> Reply<LogChunk>;
	async fn stop_background(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult>;
	/// Whether a Background process is known to have ended.
	async fn background_ended(
		&self,
		task: Uuid,
		call: TaskRequest<BackgroundEndedRequest>,
	) -> Reply<BackgroundEnded>;
	/// The files a Task changed, from the log its Pod keeps.
	async fn changes(&self, task: Uuid, call: TaskRequest<ChangeRequest>) -> Reply<ChangeLog>;
	async fn viewer_heartbeat(
		&self,
		task: Uuid,
		call: TaskRequest<ViewerHeartbeat>,
	) -> Reply<Active>;
	/// The state of the only Task Pod of a Space, or a row without one.
	async fn pod_health(&self, space: Uuid) -> Reply<AllocationHealth>;
}

/// Files, sessions, browsers and previews inside a Task Pod.
#[async_trait::async_trait]
pub trait GuestControl: Send + Sync {
	async fn write_file(
		&self,
		task: Uuid,
		call: TaskRequest<FileWriteRequest>,
	) -> Reply<FileWriteResult>;
	async fn read_file(&self, task: Uuid, call: TaskRequest<FileReadRequest>) -> Reply<FileChunk>;
	async fn patch_files(
		&self,
		task: Uuid,
		call: TaskRequest<FilePatchRequest>,
	) -> Reply<FilePatchResult>;
	async fn search_files(
		&self,
		task: Uuid,
		call: TaskRequest<FileSearchRequest>,
	) -> Reply<FileSearchResult>;
	async fn list_files(
		&self,
		task: Uuid,
		call: TaskRequest<FileManifestRequest>,
	) -> Reply<FileManifestResult>;
	/// The bytes the Task Layer holds, also while no Pod runs.
	async fn layer_usage(&self, task: Uuid, call: TaskRequest<SpaceRequest>) -> Reply<Usage>;
	/// Whether a ticket already cleared a Thread from the volume.
	async fn thread_status(
		&self,
		task: Uuid,
		call: TaskRequest<ClearStatus>,
	) -> Reply<ThreadWipeProbe>;
	async fn clear_thread(&self, task: Uuid, call: TaskRequest<ClearThread>) -> Reply<Cleared>;
	async fn start_python(
		&self,
		task: Uuid,
		call: TaskRequest<PythonStartRequest>,
	) -> Reply<PythonSession>;
	/// Run code in the Python session of a Run, started when it has none.
	async fn run_cell(&self, task: Uuid, call: TaskRequest<CommandRequest>)
	-> Reply<CommandResult>;
	async fn stop_python(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped>;
	async fn start_mcp(&self, task: Uuid, call: TaskRequest<McpStartRequest>) -> Reply<McpSession>;
	async fn call_mcp(&self, task: Uuid, call: TaskRequest<McpCallRequest>) -> Reply<McpReply>;
	async fn stop_mcp(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult>;
	async fn stop_run_mcp(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped>;
	async fn start_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserStartRequest>,
	) -> Reply<BrowserStarted>;
	async fn call_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserCallRequest>,
	) -> Reply<BrowserCallResult>;
	async fn browser_state(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserRequest>,
	) -> Reply<BrowserState>;
	async fn browser_address(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Address>;
	async fn stop_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserRequest>,
	) -> Reply<BrowserStopped>;
	async fn start_preview(
		&self,
		task: Uuid,
		call: TaskRequest<PreviewStartRequest>,
	) -> Reply<PreviewTarget>;
	/// Stop a preview, or refuse one that may still be on its way.
	async fn stop_preview(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult>;
}

/// ACP jobs in sandboxes of their own. The Runner starts a job at most once.
#[async_trait::async_trait]
pub trait ExternalAgentControl: Send + Sync {
	async fn job_health(&self) -> Reply<JobHealth>;
	async fn submit_job(&self, request: JobRequest) -> Reply<JobResponse>;
	async fn job(&self, job: Uuid) -> Reply<JobResponse>;
	/// Cancel a job, also one that may still be on its way.
	async fn cancel_job(&self, job: Uuid) -> Reply<JobResponse>;
	/// Forget the reply and the files of a settled job.
	async fn acknowledge_job(&self, job: Uuid) -> Reply<Acknowledged>;
	/// Run a job whose input files are all staged.
	async fn start_job(&self, job: Uuid) -> Reply<JobResponse>;
	/// Reattach fresh direct-control credentials to an `accepted` job whose
	/// previous Runner leader exited before dispatch.
	async fn attach_control(&self, _job: Uuid, _control: AcpControl) -> Reply<JobResponse> {
		Err(unavailable())
	}
	async fn auth_challenge(&self, job: Uuid) -> Reply<AuthChallenge>;
	async fn deliver_callback(&self, job: Uuid, callback: AuthCallback) -> Reply<Delivered>;
	async fn answer_permission(
		&self,
		job: Uuid,
		permission: &str,
		answer: PermissionAnswer,
	) -> Reply<JobResponse>;
	async fn stage_input(
		&self,
		job: Uuid,
		file: Uuid,
		offset: u64,
		input: InputData,
	) -> Reply<Received>;
	async fn artifact(&self, job: Uuid, file: Uuid, offset: u64) -> Reply<Chunk>;
}

/// Resumable uploads (tus 1.0) of the immutable blobs of one Space Base.
#[async_trait::async_trait]
pub trait BaseBlobControl: Send + Sync {
	async fn blob(&self, space: Uuid, digest: &str, parts: Parts, body: Bytes) -> Reply<Response>;
}

/// Journal evaluation and Document processing in sandboxes that hold no Task
/// authority (ADR 0237). The caller repeats a request until it is answered.
#[async_trait::async_trait]
pub trait IsolatedControl: Send + Sync {
	async fn create_session(&self, request: CreateJournalSession) -> Reply<JournalSession>;
	async fn session(&self, session: Uuid) -> Reply<JournalSessionState>;
	/// Stage one input chunk, or read the receipt when the request has none.
	async fn query(&self, session: Uuid, request: JournalQuery) -> Reply<IsolatedReceipt>;
	async fn acknowledge_query(
		&self,
		session: Uuid,
		ack: JournalAck,
	) -> Reply<IsolatedAcknowledged>;
	async fn stop_session(
		&self,
		session: Uuid,
		request: StopJournalSession,
	) -> Reply<JournalStopped>;
	async fn document_limits(&self) -> Reply<DocumentLimits>;
	async fn submit_document(&self, job: DocumentJob) -> Reply<IsolatedReceipt>;
	async fn document(&self, operation: Uuid) -> Reply<IsolatedReceipt>;
	/// Cancel a job. The committed intent also settles a job that never
	/// arrived; without it, only a job the Runner holds can be cancelled.
	async fn cancel_document(
		&self,
		operation: Uuid,
		intent: Option<CancelDocumentJob>,
	) -> Reply<IsolatedReceipt>;
	async fn acknowledge_document(
		&self,
		operation: Uuid,
		ack: DocumentAck,
	) -> Reply<IsolatedAcknowledged>;
	async fn document_output(
		&self,
		operation: Uuid,
		file: OutputName,
		offset: u64,
	) -> Reply<DocumentChunk>;
}

/// Script tools (#1657). Each call answers within a time of its own, whether or
/// not the script has ended, and a repeated call answers for the same script.
#[async_trait::async_trait]
pub trait ScriptControl: Send + Sync {
	/// Start a script in the Run's Task Pod, or say how it is doing.
	async fn run_script(&self, task: Uuid, call: TaskRequest<ScriptRun>) -> Reply<ScriptReceipt>;
	/// Stop a script, or refuse one that may still be on its way.
	async fn stop_script(&self, task: Uuid, call: TaskRequest<ScriptStop>) -> Reply<ScriptReceipt>;
	/// Run an example test in a sandbox that holds no Task authority.
	async fn test_script(&self, test: ScriptTest) -> Reply<ScriptReceipt>;
}

#[async_trait::async_trait]
pub trait CapacityControl: Send + Sync {
	async fn storage_capacity(&self) -> Reply<StorageCapacity>;
	async fn capacity_metrics(&self) -> Reply<CapacityMetrics>;
	async fn allocations(&self) -> Reply<Vec<AllocationHealth>>;
}

/// Everything the listener serves.
pub trait RunnerApi:
	ControlPlane
	+ TaskPodControl
	+ TaskLayerControl
	+ ExecutionPodControl
	+ GuestControl
	+ ExternalAgentControl
	+ BaseBlobControl
	+ IsolatedControl
	+ ScriptControl
	+ CapacityControl
{
}
impl<T> RunnerApi for T where
	T: ControlPlane
		+ TaskPodControl
		+ TaskLayerControl
		+ ExecutionPodControl
		+ GuestControl
		+ ExternalAgentControl
		+ BaseBlobControl
		+ IsolatedControl
		+ ScriptControl
		+ CapacityControl
{
}

type TaskPods = Arc<dyn TaskPodControl>;
type TaskLayers = Arc<dyn TaskLayerControl>;
type ExecutionPods = Arc<dyn ExecutionPodControl>;
type Guests = Arc<dyn GuestControl>;
type ExternalAgents = Arc<dyn ExternalAgentControl>;
type BaseBlobs = Arc<dyn BaseBlobControl>;
type Isolated = Arc<dyn IsolatedControl>;
type Scripts = Arc<dyn ScriptControl>;
type Capacity = Arc<dyn CapacityControl>;

fn parse<T: DeserializeOwned>(body: &Bytes) -> Reply<T> {
	serde_json::from_slice(body).map_err(|_| bad())
}

/// Parse a body that has a tighter limit than its router.
fn parse_within<T: DeserializeOwned>(limit: usize, body: &Bytes) -> Reply<T> {
	if body.len() > limit {
		return Err(crate::too_large(&format!(
			"the request exceeds {limit} bytes"
		)));
	}
	parse(body)
}

fn uuid(value: &str) -> Reply<Uuid> {
	Uuid::parse_str(value).map_err(|_| bad())
}

/// Where a transfer goes on. One without an `offset` starts at the beginning.
fn offset(query: &HashMap<String, String>) -> Reply<u64> {
	query
		.get("offset")
		.map_or(Ok(0), |offset| offset.parse().map_err(|_| bad()))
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
	($plane:ty, $call:ident) => {
		post(
			|State(p): State<$plane>, Path(task): Path<String>, body: Bytes| async move {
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

async fn scratch_archive(
	State(p): State<TaskLayers>,
	Path(task): Path<String>,
	body: Bytes,
) -> Response {
	let result = async {
		let (facts, gzip) = p
			.scratch_archive(uuid(&task)?, parse_within(BODY_LIMIT, &body)?)
			.await?;
		let raw = serde_json::to_vec(&facts).map_err(|_| unavailable())?;
		if raw.len() > MAX_ARCHIVE_FACTS_HEADER_BYTES {
			return Err(unavailable());
		}
		let encoded = STANDARD.encode(&raw);
		if encoded.len() > MAX_ARCHIVE_FACTS_HEADER_BYTES * 2 {
			return Err(unavailable());
		}
		Ok::<_, crate::Failure>((
			[
				("content-type", "application/gzip".to_owned()),
				("x-aidash-archive-facts", encoded),
			],
			gzip,
		))
	};
	logged(&body, result.await)
}

async fn scratch_restore(
	State(p): State<TaskLayers>,
	Path(task): Path<String>,
	request: Request,
) -> Reply<Response> {
	let headers = request.headers();
	if !headers
		.get(CONTENT_TYPE)
		.is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"application/gzip"))
	{
		return Err(bad());
	}
	let mut values = headers.get_all("x-aidash-task-request").iter();
	let encoded = values.next().ok_or_else(bad)?;
	if values.next().is_some() || encoded.len() > BODY_LIMIT * 2 {
		return Err(bad());
	}
	let envelope = Bytes::from(STANDARD.decode(encoded.as_bytes()).map_err(|_| bad())?);
	let call = parse_within(BODY_LIMIT, &envelope)?;
	let result = p
		.scratch_restore(uuid(&task)?, call, request.into_body())
		.await;
	Ok(answer(&envelope, result))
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
		.route(
			"/v3/tasks/{task}/pods/ensure",
			task_call!(TaskLayers, ensure),
		)
		.route(
			"/v3/tasks/{task}/pods/suspend",
			task_call!(TaskLayers, suspend),
		)
		.route("/v3/tasks/{task}/pods/renew", task_call!(TaskLayers, renew))
		.route("/v3/tasks/{task}/pods/stop", task_call!(TaskLayers, stop))
		.route(
			"/v3/tasks/{task}/pods/delete",
			task_call!(TaskLayers, delete),
		)
		.route(
			"/v3/tasks/{task}/pods/retire",
			task_call!(TaskLayers, retire),
		)
		.route(
			"/v3/tasks/{task}/layer/quiesce",
			task_call!(TaskLayers, quiesce),
		)
		.route("/v3/tasks/{task}/layer/checkpoint", post(checkpoint))
		.route(
			"/v3/tasks/{task}/scratch/fingerprint",
			task_call!(TaskLayers, scratch_fingerprint),
		)
		.route("/v3/tasks/{task}/scratch/archive", post(scratch_archive))
		.route(
			"/v3/tasks/{task}/scratch/archive",
			// Streaming byte limit is enforced dynamically against Pod storage capacity
			// and request quota_bytes inside `Bound::scratch_restore` (ADR 0295 R2-M4).
			put(scratch_restore).layer(DefaultBodyLimit::disable()),
		)
		.route(
			"/v3/tasks/{task}/packages",
			task_call!(TaskLayers, packages),
		)
		.route(
			"/v3/tasks/{task}/layer/release",
			task_call!(TaskLayers, release),
		)
		.route(
			"/v3/tasks/{task}/layer/prune",
			task_call!(TaskLayers, prune),
		)
		.route(
			"/v3/tasks/{task}/layer/prune-chunk",
			task_call!(TaskLayers, prune_chunk),
		)
		.route("/v3/legacy-spaces/purge", post(purge_legacy_space))
		.with_state(plane)
}

async fn pod_health(State(p): State<ExecutionPods>, body: Bytes) -> Response {
	let result = async {
		let request: SpaceRequest = parse_within(PURGE_BODY_LIMIT, &body)?;
		p.pod_health(uuid(&request.scratch_space_id)?).await
	};
	answer(&body, result.await)
}

/// The server owns the Task Layer and resets it by ensuring a new generation.
async fn refuse_system_reset(body: Bytes) -> Response {
	let result = parse_within::<SystemReset>(PURGE_BODY_LIMIT, &body).and_then(|_| {
		Err::<(), _>(refusal(
			StatusCode::CONFLICT,
			ExecutionPodErrorCode::SettingsMismatch,
			"Reset the affected Task Layer from the Scratch Space",
		))
	});
	answer(&body, result)
}

pub(crate) fn execution_pods(plane: ExecutionPods) -> Router<Plane> {
	Router::new()
		.route(
			"/v3/tasks/{task}/acp/start",
			task_call!(ExecutionPods, acp_start),
		)
		.route(
			"/v3/tasks/{task}/acp/status",
			task_call!(ExecutionPods, acp_status),
		)
		.route(
			"/v3/tasks/{task}/acp/cancel",
			task_call!(ExecutionPods, acp_cancel),
		)
		.route(
			"/v3/tasks/{task}/commands/submit",
			task_call!(ExecutionPods, submit),
		)
		.route(
			"/v3/tasks/{task}/commands/result",
			task_call!(ExecutionPods, result),
		)
		.route(
			"/v3/tasks/{task}/commands/stop",
			task_call!(ExecutionPods, stop_command),
		)
		.route(
			"/v3/tasks/{task}/commands/refuse",
			task_call!(ExecutionPods, refuse_command),
		)
		.route(
			"/v3/tasks/{task}/runs/cancel",
			task_call!(ExecutionPods, cancel_run),
		)
		.route(
			"/v3/tasks/{task}/runs/stop",
			task_call!(ExecutionPods, stop_run),
		)
		.route(
			"/v3/tasks/{task}/runs/stop_sessions",
			task_call!(ExecutionPods, stop_run_sessions),
		)
		.route(
			"/v3/tasks/{task}/background/list",
			task_call!(ExecutionPods, background),
		)
		.route(
			"/v3/tasks/{task}/background/log",
			task_call!(ExecutionPods, background_log),
		)
		.route(
			"/v3/tasks/{task}/background/stop",
			task_call!(ExecutionPods, stop_background),
		)
		.route(
			"/v3/tasks/{task}/background/ended",
			task_call!(ExecutionPods, background_ended),
		)
		.route(
			"/v3/tasks/{task}/changes",
			task_call!(ExecutionPods, changes),
		)
		.route(
			"/v3/tasks/{task}/viewers/heartbeat",
			task_call!(ExecutionPods, viewer_heartbeat),
		)
		.route("/v2/pods/health", post(pod_health))
		.route("/v2/pods/request-system-reset", post(refuse_system_reset))
		.with_state(plane)
}

pub(crate) fn guests(plane: Guests) -> Router<Plane> {
	let message = || DefaultBodyLimit::max(CHUNK_BODY_LIMIT);
	Router::new()
		.route(
			"/v3/tasks/{task}/files/write",
			task_call!(Guests, write_file),
		)
		.route("/v3/tasks/{task}/files/read", task_call!(Guests, read_file))
		.route(
			"/v3/tasks/{task}/files/patch",
			task_call!(Guests, patch_files),
		)
		.route(
			"/v3/tasks/{task}/files/search",
			task_call!(Guests, search_files),
		)
		.route(
			"/v3/tasks/{task}/files/manifest",
			task_call!(Guests, list_files),
		)
		.route(
			"/v3/tasks/{task}/files/usage",
			task_call!(Guests, layer_usage),
		)
		.route(
			"/v3/tasks/{task}/files/clear-status",
			task_call!(Guests, thread_status),
		)
		.route(
			"/v3/tasks/{task}/files/clear-thread",
			task_call!(Guests, clear_thread),
		)
		.route(
			"/v3/tasks/{task}/python/start",
			task_call!(Guests, start_python),
		)
		.route("/v3/tasks/{task}/python/cell", task_call!(Guests, run_cell))
		.route(
			"/v3/tasks/{task}/python/stop",
			task_call!(Guests, stop_python),
		)
		.route("/v3/tasks/{task}/mcp/start", task_call!(Guests, start_mcp))
		.route(
			"/v3/tasks/{task}/mcp/call",
			task_call!(Guests, call_mcp).layer(message()),
		)
		.route("/v3/tasks/{task}/mcp/stop", task_call!(Guests, stop_mcp))
		.route(
			"/v3/tasks/{task}/mcp/stop_run",
			task_call!(Guests, stop_run_mcp),
		)
		.route(
			"/v3/tasks/{task}/browser/start",
			task_call!(Guests, start_browser),
		)
		.route(
			"/v3/tasks/{task}/browser/call",
			task_call!(Guests, call_browser).layer(message()),
		)
		.route(
			"/v3/tasks/{task}/browser/state",
			task_call!(Guests, browser_state),
		)
		.route(
			"/v3/tasks/{task}/browser/address",
			task_call!(Guests, browser_address),
		)
		.route(
			"/v3/tasks/{task}/browser/stop",
			task_call!(Guests, stop_browser),
		)
		.route(
			"/v3/tasks/{task}/previews/start",
			task_call!(Guests, start_preview),
		)
		.route(
			"/v3/tasks/{task}/previews/stop",
			task_call!(Guests, stop_preview),
		)
		.with_state(plane)
}

/// A handler for one call on a job that carries no body.
macro_rules! job_call {
	($call:ident) => {
		|State(p): State<ExternalAgents>, Path(job): Path<String>| async move {
			p.$call(uuid(&job)?).await.map(Json)
		}
	};
}

async fn deliver_callback(
	State(p): State<ExternalAgents>,
	Path(job): Path<String>,
	body: Bytes,
) -> Reply<Json<Delivered>> {
	let callback = parse_within(CALLBACK_BODY_LIMIT, &body)?;
	p.deliver_callback(uuid(&job)?, callback).await.map(Json)
}

async fn attach_control(
	State(p): State<ExternalAgents>,
	Path(job): Path<String>,
	body: Bytes,
) -> Reply<Json<JobResponse>> {
	let control = parse_within(CALLBACK_BODY_LIMIT, &body)?;
	p.attach_control(uuid(&job)?, control).await.map(Json)
}

async fn answer_permission(
	State(p): State<ExternalAgents>,
	Path((job, permission)): Path<(String, String)>,
	body: Bytes,
) -> Reply<Json<JobResponse>> {
	let answer = parse_within(ANSWER_BODY_LIMIT, &body)?;
	p.answer_permission(uuid(&job)?, &permission, answer)
		.await
		.map(Json)
}

async fn stage_input(
	State(p): State<ExternalAgents>,
	Path((job, file)): Path<(String, String)>,
	Query(q): Query<HashMap<String, String>>,
	body: Bytes,
) -> Reply<Json<Received>> {
	let input = parse(&body)?;
	p.stage_input(uuid(&job)?, uuid(&file)?, offset(&q)?, input)
		.await
		.map(Json)
}

async fn artifact(
	State(p): State<ExternalAgents>,
	Path((job, file)): Path<(String, String)>,
	Query(q): Query<HashMap<String, String>>,
) -> Reply<Json<Chunk>> {
	p.artifact(uuid(&job)?, uuid(&file)?, offset(&q)?)
		.await
		.map(Json)
}

pub(crate) fn external_agents(plane: ExternalAgents) -> Router<Plane> {
	Router::new()
		.route(
			"/v3/external-agent-jobs",
			get(|State(p): State<ExternalAgents>| async move { p.job_health().await.map(Json) })
				.post(|State(p): State<ExternalAgents>, body: Bytes| async move {
					p.submit_job(parse(&body)?).await.map(Json)
				})
				.layer(DefaultBodyLimit::max(JOB_BODY_LIMIT)),
		)
		.route("/v3/external-agent-jobs/{job}", get(job_call!(job)))
		.route(
			"/v3/external-agent-jobs/{job}/cancel",
			post(job_call!(cancel_job)),
		)
		.route(
			"/v3/external-agent-jobs/{job}/ack",
			post(job_call!(acknowledge_job)),
		)
		.route(
			"/v3/external-agent-jobs/{job}/start",
			post(job_call!(start_job)),
		)
		.route(
			"/v3/external-agent-jobs/{job}/control",
			post(attach_control),
		)
		.route(
			"/v3/external-agent-jobs/{job}/auth",
			get(job_call!(auth_challenge)),
		)
		.route(
			"/v3/external-agent-jobs/{job}/auth/callback",
			post(deliver_callback),
		)
		.route(
			"/v3/external-agent-jobs/{job}/permissions/{permission}",
			post(answer_permission),
		)
		.route(
			"/v3/external-agent-jobs/{job}/inputs/{file}",
			post(stage_input).layer(DefaultBodyLimit::max(CHUNK_BODY_LIMIT)),
		)
		.route(
			"/v3/external-agent-jobs/{job}/artifacts/{file}",
			get(artifact),
		)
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

/// A handler for one isolated profile call with a JSON body.
macro_rules! isolated_call {
	($call:ident) => {
		post(
			|State(p): State<Isolated>, Path(id): Path<String>, body: Bytes| async move {
				let result = async { p.$call(uuid(&id)?, parse(&body)?).await };
				result.await.map(Json)
			},
		)
	};
}

async fn cancel_document(
	State(p): State<Isolated>,
	Path(operation): Path<String>,
	body: Bytes,
) -> Reply<Json<IsolatedReceipt>> {
	// An empty object names no intent, however it is written.
	let intent = if body.trim_ascii().is_empty()
		|| parse::<serde_json::Value>(&body)?
			.as_object()
			.is_some_and(serde_json::Map::is_empty)
	{
		None
	} else {
		Some(parse(&body)?)
	};
	p.cancel_document(uuid(&operation)?, intent).await.map(Json)
}

async fn document_output(
	State(p): State<Isolated>,
	Path((operation, file)): Path<(String, String)>,
	Query(q): Query<HashMap<String, String>>,
) -> Reply<Json<DocumentChunk>> {
	let file = OutputName::try_from(file).map_err(|_| bad())?;
	let operation = uuid(&operation)?;
	p.document_output(operation, file, offset(&q)?)
		.await
		.map(Json)
}

pub(crate) fn isolated(plane: Isolated) -> Router<Plane> {
	let chunk = || DefaultBodyLimit::max(CHUNK_BODY_LIMIT);
	Router::new()
		.route(
			"/v2/journal-eval/sessions",
			post(|State(p): State<Isolated>, body: Bytes| async move {
				p.create_session(parse(&body)?).await.map(Json)
			}),
		)
		.route(
			"/v2/journal-eval/sessions/{session}",
			get(
				|State(p): State<Isolated>, Path(session): Path<String>| async move {
					p.session(uuid(&session)?).await.map(Json)
				},
			),
		)
		.route(
			"/v2/journal-eval/sessions/{session}/query",
			isolated_call!(query).layer(chunk()),
		)
		.route(
			"/v2/journal-eval/sessions/{session}/ack",
			isolated_call!(acknowledge_query),
		)
		.route(
			"/v2/journal-eval/sessions/{session}/stop",
			isolated_call!(stop_session),
		)
		.route(
			"/v2/document-jobs/limits",
			get(|State(p): State<Isolated>| async move { p.document_limits().await.map(Json) }),
		)
		.route(
			"/v2/document-jobs",
			post(|State(p): State<Isolated>, body: Bytes| async move {
				p.submit_document(parse(&body)?).await.map(Json)
			})
			.layer(chunk()),
		)
		.route(
			"/v2/document-jobs/{operation}",
			get(
				|State(p): State<Isolated>, Path(operation): Path<String>| async move {
					p.document(uuid(&operation)?).await.map(Json)
				},
			),
		)
		.route(
			"/v2/document-jobs/{operation}/cancel",
			post(cancel_document),
		)
		.route(
			"/v2/document-jobs/{operation}/ack",
			isolated_call!(acknowledge_document),
		)
		.route(
			"/v2/document-jobs/{operation}/files/{file}",
			get(document_output),
		)
		.with_state(plane)
}

/// A script's dependency files make its body too large to read between requests.
async fn run_script(State(p): State<Scripts>, Path(task): Path<String>, body: Bytes) -> Response {
	let read = script::blocking(move || Ok((telemetry::Fields::parse(&body), parse(&body))));
	let (fields, call) = match read.await {
		Ok(read) => read,
		Err(failure) => return failure.into_response(),
	};
	let result = async { p.run_script(uuid(&task)?, call?).await };
	let mut response = result.await.map(Json).into_response();
	response.extensions_mut().insert(fields);
	response
}

async fn test_script(State(p): State<Scripts>, body: Bytes) -> Reply<Json<ScriptReceipt>> {
	let test = script::blocking(move || parse(&body)).await?;
	p.test_script(test).await.map(Json)
}

pub(crate) fn scripts(plane: Scripts) -> Router<Plane> {
	let program = || DefaultBodyLimit::max(script::BODY_BYTES);
	Router::new()
		.route(
			"/v3/tasks/{task}/scripts/run",
			post(run_script).layer(program()),
		)
		.route(
			"/v3/tasks/{task}/scripts/stop",
			task_call!(Scripts, stop_script),
		)
		.route("/v2/script-tests", post(test_script).layer(program()))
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
