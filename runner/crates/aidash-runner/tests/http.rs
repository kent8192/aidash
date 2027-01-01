use aidash_runner::*;
use aidash_runner_protocol::{control::*, isolated::*, job::*, script::*, task::*, version::*, *};
use axum::{
	body::{Body, Bytes},
	http::request::Parts,
	response::{IntoResponse, Response},
};
use opentelemetry::trace::TraceContextExt;
use rcgen::{
	BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
};
use serde_json::json;
use std::{fs, net::SocketAddr, sync::Arc};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	sync::Notify,
	time::{Duration, timeout},
};
use tokio_rustls::{
	TlsConnector,
	rustls::{ClientConfig, RootCertStore, pki_types::PrivatePkcs8KeyDer},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

#[derive(Default)]
struct Controller {
	accepted: Notify,
	release: Notify,
	done: Notify,
	chunks: std::sync::Mutex<std::collections::HashMap<Uuid, Vec<u8>>>,
	polls: std::sync::Mutex<Vec<(Option<Uuid>, u64)>>,
	standby: std::sync::atomic::AtomicBool,
}
fn stale() -> Failure {
	Failure::new(
		axum::http::StatusCode::CONFLICT,
		aidash_runner_protocol::ExecutionPodErrorCode::StaleGeneration,
		"placement retired",
	)
}
fn trace() -> opentelemetry::TraceId {
	tracing::Span::current()
		.context()
		.span()
		.span_context()
		.trace_id()
}
#[async_trait::async_trait]
impl TaskPodControl for Controller {
	/// Answers the trace of the request as its boot.
	async fn observations(&self, boot: Option<Uuid>, after: u64) -> Reply<ObservationPoll> {
		self.polls.lock().unwrap().push((boot, after));
		Ok(ObservationPoll {
			boot: Uuid::from_bytes(trace().to_bytes()),
			next: after,
			observed_at: 0,
			settled_at: 0,
			complete: true,
			snapshot: Snapshot {
				pods: vec![],
				volumes: vec![],
				nodes: vec![],
			},
			observations: vec![],
			warm_pool_size: 2,
		})
	}
	async fn expand(&self, request: ExpandRequest) -> Reply<ExpandResponse> {
		if request.target_bytes == 1 {
			return Err(stale());
		}
		Ok(ExpandResponse {
			requested_bytes: request.target_bytes,
			provisioned_bytes: request.target_bytes,
			request,
			rejected: false,
		})
	}
	async fn reconcile_pool(&self, request: PoolRequest) -> Reply<PoolResponse> {
		let retired = matches!(request, PoolRequest::Retire { .. });
		Ok(PoolResponse {
			accepted: !retired,
			retired,
		})
	}
}
/// The path and the placement name one Task; a stale one is refused.
fn placed<T>(task: Uuid, request: &TaskRequest<T>) -> Reply<()> {
	if task == request.placement.fence.task_id {
		Ok(())
	} else {
		Err(stale())
	}
}
#[async_trait::async_trait]
impl TaskLayerControl for Controller {
	async fn ensure(&self, task: Uuid, request: TaskRequest<EnsurePod>) -> Reply<PodReceipt> {
		placed(task, &request)?;
		Ok(PodReceipt {
			protocol: "aidash-runner/3".into(),
			pod: trace().to_string(),
			claim: request.request.scratch_space_id,
			pod_uid: "00000000-0000-0000-0000-000000000012".into(),
			node: "test".into(),
			reused: false,
			reset: false,
			image_changed: false,
			claim_uid: None,
			clears: 0,
		})
	}
	async fn suspend(&self, task: Uuid, request: TaskRequest<SuspendPod>) -> Reply<PodSuspended> {
		placed(task, &request)?;
		Ok(PodSuspended {
			outcome: SuspendOutcome::Suspended,
			terminated: 0,
			reason: None,
		})
	}
	async fn renew(&self, task: Uuid, request: TaskRequest<RenewPod>) -> Reply<PodRenewed> {
		placed(task, &request)?;
		Ok(PodRenewed {
			lease_expires_at: request.lease_expires_at,
		})
	}
	async fn stop(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		placed(task, &request)?;
		Ok(PodEnded {
			gone: false,
			stopped: true,
			deleted: false,
		})
	}
	async fn delete(&self, task: Uuid, request: TaskRequest<PodLifecycle>) -> Reply<PodEnded> {
		placed(task, &request)?;
		Ok(PodEnded {
			gone: false,
			stopped: false,
			deleted: true,
		})
	}
	async fn retire(&self, task: Uuid, request: TaskRequest<RetirePods>) -> Reply<PodsRetired> {
		placed(task, &request)?;
		Ok(PodsRetired { stopped: vec![1] })
	}
	async fn quiesce(&self, task: Uuid, request: TaskRequest<Quiesce>) -> Reply<Quiescent> {
		placed(task, &request)?;
		Ok(Quiescent { quiescent: true })
	}
	/// Sends its trace as the archive.
	async fn checkpoint(&self, task: Uuid, request: TaskRequest<SnapshotRequest>) -> Reply<Body> {
		placed(task, &request)?;
		Ok(Body::from(trace().to_string()))
	}
	async fn scratch_fingerprint(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchFingerprintRequest>,
	) -> Reply<ScratchFingerprint> {
		placed(task, &call)?;
		Err(stale())
	}
	async fn scratch_archive(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveReadRequest>,
	) -> Reply<(ScratchArchiveFacts, Body)> {
		placed(task, &call)?;
		Err(stale())
	}
	async fn scratch_restore(
		&self,
		task: Uuid,
		call: TaskRequest<ScratchArchiveWriteRequest>,
		_: Body,
	) -> Reply<ScratchArchiveWritten> {
		placed(task, &call)?;
		Err(stale())
	}
	async fn packages(
		&self,
		task: Uuid,
		call: TaskRequest<PackagesRequest>,
	) -> Reply<PackageInventoryResponse> {
		placed(task, &call)?;
		Ok(PackageInventoryResponse {
			packages: vec![],
			complete: true,
			present_managers: vec![],
		})
	}
	async fn release(&self, task: Uuid, request: TaskRequest<LayerRelease>) -> Reply<Released> {
		placed(task, &request)?;
		Ok(Released {
			released: true,
			gone: false,
		})
	}
	async fn prune(&self, task: Uuid, request: TaskRequest<Prune>) -> Reply<bool> {
		placed(task, &request).map(|()| true)
	}
	async fn prune_chunk(&self, task: Uuid, request: TaskRequest<PruneChunk>) -> Reply<bool> {
		placed(task, &request).map(|()| true)
	}
	async fn purge_legacy_space(&self, _: Uuid) -> Reply<Deleted> {
		Ok(Deleted { deleted: true })
	}
}
/// Calls on one Task Pod that each answer JSON of their own.
macro_rules! task_calls {
	($family:ident { $($call:ident($request:ty) -> $reply:ty = $answer:tt;)+ } $($rest:tt)*) => {
		#[async_trait::async_trait]
		impl $family for Controller {
			$(async fn $call(&self, task: Uuid, call: TaskRequest<$request>) -> Reply<$reply> {
				placed(task, &call)?;
				Ok(serde_json::from_value(json!($answer)).unwrap())
			})+
			$($rest)*
		}
	};
}
task_calls!(ExecutionPodControl {
	acp_start(AcpStart) -> JobResponse = {"operation_id":Uuid::nil(),"status":"running"};
	acp_status(OperationRequest) -> JobResponse = {"operation_id":Uuid::nil(),"status":"running"};
	acp_cancel(OperationRequest) -> JobResponse = {"operation_id":Uuid::nil(),"status":"cancelled"};
	submit(CommandRequest) -> CommandResult = {"operation_id":"submit","status":"running"};
	result(OperationRequest) -> CommandResult = {"operation_id":"result","status":"running"};
	stop_command(OperationRequest) -> CommandResult = {"operation_id":"stop","status":"cancelled"};
	refuse_command(RefuseCommand) -> CommandRefusal = {"refused":true};
	cancel_run(RunRequest) -> Cancelled = {"cancelled_waiting":true};
	stop_run(StopRun) -> Stopped = {"stopped":["run"]};
	stop_run_sessions(RunRequest) -> Stopped = {"stopped":["sessions"]};
	background(SpaceRequest) -> BackgroundProcesses = {"processes":[]};
	background_log(LogRequest) -> LogChunk = {"data":"log","next_offset":0,"eof":true,"size":0};
	stop_background(OperationRequest) -> CommandResult = {"operation_id":"background","status":"cancelled"};
	background_ended(BackgroundEndedRequest) -> BackgroundEnded = {"ended":true};
	changes(ChangeRequest) -> ChangeLog = {"data":"changes","next_offset":0,"eof":true};
	viewer_heartbeat(ViewerHeartbeat) -> Active = {"active":true};
}
	async fn pod_health(&self, space: Uuid) -> Reply<AllocationHealth> {
		Ok(serde_json::from_value(json!({"scratch_space_id":space})).unwrap())
	}
);
task_calls!(GuestControl {
	write_file(FileWriteRequest) -> FileWriteResult = {"size":11};
	read_file(FileReadRequest) -> FileChunk = {"data":"file","size":0,"next_offset":0,"eof":true};
	patch_files(FilePatchRequest) -> FilePatchResult = {"changed":["patched"]};
	search_files(FileSearchRequest) -> FileSearchResult = {"matches":[],"truncated":true};
	list_files(FileManifestRequest) -> FileManifestResult = {"files":[],"skipped_symlinks":["listed"],"truncated":false};
	layer_usage(SpaceRequest) -> Usage = {"bytes":12};
	thread_status(ClearStatus) -> ThreadWipeProbe = {"wiped":false,"volume":"absent"};
	clear_thread(ClearThread) -> Cleared = {"cleared":true};
	start_python(PythonStartRequest) -> PythonSession = {"operation_id":"python","scratch_space_id":"","run_id":"","socket_path":""};
	run_cell(CommandRequest) -> CommandResult = {"operation_id":"cell","status":"running"};
	stop_python(RunRequest) -> Stopped = {"stopped":["python"]};
	start_mcp(McpStartRequest) -> McpSession = {"operation_id":"mcp"};
	call_mcp(McpCallRequest) -> McpReply = {"ready":true,"message":{"id":1}};
	stop_mcp(OperationRequest) -> CommandResult = {"operation_id":"mcp-stop","status":"cancelled"};
	stop_run_mcp(RunRequest) -> Stopped = {"stopped":["mcp"]};
	start_browser(BrowserStartRequest) -> BrowserStarted = {"handover_port":1,"handover_token":"","display":""};
	call_browser(BrowserCallRequest) -> BrowserCallResult = {"content":["called"],"is_error":false};
	browser_state(BrowserRequest) -> BrowserState = {"storage_state":"state"};
	browser_address(RunRequest) -> Address = {"address":"10.0.0.1"};
	stop_browser(BrowserRequest) -> BrowserStopped = {"storage_state":"stopped"};
	start_preview(PreviewStartRequest) -> PreviewTarget = {"operation_id":"","address":"10.0.0.2:1"};
	stop_preview(OperationRequest) -> CommandResult = {"operation_id":"preview-stop","status":"cancelled"};
});
task_calls!(ScriptControl {
	run_script(ScriptRun) -> ScriptReceipt = {"operation_id":Uuid::nil(),"status":"running","ok":false,"termination_confirmed":false};
	stop_script(ScriptStop) -> ScriptReceipt = {"operation_id":Uuid::max(),"status":"running","ok":false,"termination_confirmed":false};
}
	async fn test_script(&self, test: ScriptTest) -> Reply<ScriptReceipt> {
		Ok(serde_json::from_value(json!({"operation_id":test.operation_id,"status":"running","ok":false,"termination_confirmed":false})).unwrap())
	}
);
/// How a route answers a body it does not accept: a size over its own limit
/// names itself, so that nobody looks for a fault in the content (#2197).
fn refused_body(size: usize, limit: usize) -> (u16, &'static str) {
	if size > limit {
		(413, "request_too_large")
	} else {
		(400, "invalid_request")
	}
}
/// Answers what was asked of it as the status.
fn job(job: Uuid, asked: &str) -> Reply<JobResponse> {
	Ok(serde_json::from_value(json!({"operation_id":job,"status":asked})).unwrap())
}
#[async_trait::async_trait]
impl ExternalAgentControl for Controller {
	async fn job_health(&self) -> Reply<JobHealth> {
		Ok(JobHealth {
			protocol: "jobs".into(),
			verified: true,
			sign_in: true,
			capabilities: None,
		})
	}
	async fn submit_job(&self, request: JobRequest) -> Reply<JobResponse> {
		job(request.operation_id, "submitted")
	}
	async fn job(&self, id: Uuid) -> Reply<JobResponse> {
		job(id, "read")
	}
	async fn cancel_job(&self, id: Uuid) -> Reply<JobResponse> {
		job(id, "cancelled")
	}
	async fn acknowledge_job(&self, _: Uuid) -> Reply<Acknowledged> {
		Ok(Acknowledged { acknowledged: true })
	}
	async fn start_job(&self, id: Uuid) -> Reply<JobResponse> {
		job(id, "started")
	}
	async fn auth_challenge(&self, _: Uuid) -> Reply<AuthChallenge> {
		Err(stale())
	}
	async fn deliver_callback(&self, _: Uuid, _: AuthCallback) -> Reply<Delivered> {
		Ok(Delivered { delivered: true })
	}
	async fn answer_permission(
		&self,
		id: Uuid,
		permission: &str,
		answer: PermissionAnswer,
	) -> Reply<JobResponse> {
		job(id, &format!("{permission} {}", answer.answer))
	}
	async fn stage_input(
		&self,
		_: Uuid,
		_: Uuid,
		offset: u64,
		input: InputData,
	) -> Reply<Received> {
		Ok(Received {
			received: offset + input.data.len() as u64,
		})
	}
	/// Sends 8 MiB, more than a socket buffers.
	async fn artifact(&self, _: Uuid, _: Uuid, offset: u64) -> Reply<Chunk> {
		Ok(Chunk {
			data: "0".repeat(8 << 20),
			offset,
			size: 0,
			digest: String::new(),
		})
	}
}
#[async_trait::async_trait]
impl BaseBlobControl for Controller {
	async fn blob(&self, _: Uuid, digest: &str, _: Parts, body: Bytes) -> Reply<Response> {
		assert_eq!(digest, "d");
		Ok(format!("{} {}", body.len(), trace()).into_response())
	}
}
impl Controller {
	fn stage(&self, operation: Uuid, chunk: Option<InputChunk>) -> Reply<()> {
		let data = decode_b64(&chunk.ok_or_else(stale)?.data);
		let mut chunks = self.chunks.lock().unwrap();
		chunks.entry(operation).or_default().extend(data);
		Ok(())
	}
}
/// Answers the trace of the request as its status.
fn receipt(profile: IsolatedProfile, operation: Uuid) -> IsolatedReceipt {
	IsolatedReceipt {
		profile,
		operation_id: operation,
		status: trace().to_string(),
		termination_confirmed: false,
		writer_frozen: false,
		acknowledged: false,
		result_digest: None,
		stdout: None,
		truncated: None,
		files: None,
		disk_wait_reason: None,
		error: None,
	}
}
#[async_trait::async_trait]
impl IsolatedControl for Controller {
	async fn create_session(&self, request: CreateJournalSession) -> Reply<JournalSession> {
		Ok(JournalSession {
			session_id: Uuid::nil(),
			run_id: request.run_id,
			instance: Uuid::nil(),
		})
	}
	async fn session(&self, session: Uuid) -> Reply<JournalSessionState> {
		Ok(JournalSessionState {
			session_id: session,
			live: true,
		})
	}
	async fn query(&self, _: Uuid, request: JournalQuery) -> Reply<IsolatedReceipt> {
		self.stage(request.operation_id, request.chunk)?;
		Ok(receipt(IsolatedProfile::JournalEval, request.operation_id))
	}
	async fn acknowledge_query(&self, _: Uuid, _: JournalAck) -> Reply<IsolatedAcknowledged> {
		Ok(IsolatedAcknowledged { acknowledged: true })
	}
	async fn stop_session(&self, _: Uuid, _: StopJournalSession) -> Reply<JournalStopped> {
		Ok(JournalStopped {
			termination_confirmed: true,
		})
	}
	async fn document_limits(&self) -> Reply<DocumentLimits> {
		Ok(DocumentLimits {
			output_bytes: 1,
			disk_bytes: 2,
		})
	}
	async fn submit_document(&self, job: DocumentJob) -> Reply<IsolatedReceipt> {
		self.stage(job.operation_id, job.chunk)?;
		Ok(receipt(IsolatedProfile::Document, job.operation_id))
	}
	async fn document(&self, operation: Uuid) -> Reply<IsolatedReceipt> {
		Ok(receipt(IsolatedProfile::Document, operation))
	}
	/// Answers `cancelled` only to a cancellation that carries the intent.
	async fn cancel_document(
		&self,
		operation: Uuid,
		intent: Option<CancelDocumentJob>,
	) -> Reply<IsolatedReceipt> {
		Ok(IsolatedReceipt {
			status: intent.map_or("cancelling", |_| "cancelled").into(),
			..receipt(IsolatedProfile::Document, operation)
		})
	}
	async fn acknowledge_document(&self, _: Uuid, _: DocumentAck) -> Reply<IsolatedAcknowledged> {
		Err(stale())
	}
	async fn document_output(
		&self,
		_: Uuid,
		file: OutputName,
		offset: u64,
	) -> Reply<DocumentChunk> {
		Ok(DocumentChunk {
			data: file.as_ref().into(),
			offset,
			size: 9,
			digest: String::new(),
		})
	}
}
#[async_trait::async_trait]
impl CapacityControl for Controller {
	async fn storage_capacity(&self) -> Reply<StorageCapacity> {
		Ok(StorageCapacity {
			adaptive: true,
			minimum_bytes: 1,
			unit_bytes: 1,
			largest_free_bytes: None,
			layers: vec![],
		})
	}
	async fn capacity_metrics(&self) -> Reply<CapacityMetrics> {
		Ok(CapacityMetrics {
			unavailable: Default::default(),
			oldest_seconds: Default::default(),
			crashes_last_hour: Default::default(),
			max_crashes_last_hour: 0,
			sampled: 3,
			over_memory: 0,
			orphans_deleted: 0,
		})
	}
	async fn allocations(&self) -> Reply<Vec<AllocationHealth>> {
		Ok(vec![])
	}
}
#[async_trait::async_trait]
impl ControlPlane for Controller {
	fn is_leader(&self) -> bool {
		!self.standby.load(std::sync::atomic::Ordering::Acquire)
	}
	async fn health(&self) -> Reply<RunnerHealth> {
		Ok(RunnerHealth {
			protocol: "aidash-runner/1".into(),
			runtime_class: "runsc".into(),
			image: "test".into(),
			maximum_seconds: 10,
			instance: Uuid::nil(),
			verified: false,
			probe: None,
			python_verified: false,
		})
	}
	async fn handshake(&self) -> Reply<Handshake> {
		let v = SemVer {
			major: 1,
			minor: 0,
			patch: 0,
		};
		Ok(Handshake {
			admission: PodHealth {
				protocol: "aidash-runner/3".into(),
				verified: false,
				error: Some("probe pending".into()),
			},
			runner: RunnerManifest {
				protocol_version: WireProtocolVersion(v),
				capabilities: Default::default(),
			},
			helper: HelperManifest {
				protocol_version: HelperProtocolVersion(v),
				capabilities: Default::default(),
			},
			node_guard: NodeGuardManifest {
				protocol_version: NodeGuardProtocolVersion(v),
				capabilities: Default::default(),
			},
			sandbox: SandboxManifest {
				protocol_version: SandboxProtocolVersion(v),
				capabilities: Default::default(),
			},
			acp: AcpManifest {
				protocol_version: AcpProtocolVersion(v),
				capabilities: Default::default(),
			},
		})
	}
	async fn activity(&self) -> Reply<Activity> {
		Ok(Activity {
			protocol: "aidash-runner-activity/1".into(),
			counts: Default::default(),
			busy: true,
			last_work_completed: 0.into(),
		})
	}
	async fn receipts(&self, q: ReceiptQuery) -> Reply<ReceiptPage> {
		Ok(ReceiptPage {
			instance: Uuid::nil(),
			receipts: vec![],
			next_after: q.after,
			pending_evidence: 0,
		})
	}
	async fn acknowledge(&self, id: Uuid, ack: AllocationAck) -> Reply<AllocationAcknowledgement> {
		self.accepted.notify_one();
		self.release.notified().await;
		self.done.notify_one();
		Ok(AllocationAcknowledgement {
			allocation_id: id,
			instance: ack.instance,
			digest: ack.digest,
			acknowledged: true,
		})
	}
}

async fn start(auth: Auth) -> (SocketAddr, Arc<Controller>) {
	static INIT: std::sync::Once = std::sync::Once::new();
	INIT.call_once(|| telemetry::initialize().unwrap());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let plane = Arc::new(Controller::default());
	tokio::spawn(serve(listener, auth, plane.clone()));
	(addr, plane)
}
async fn send(mut stream: impl AsyncRead + AsyncWrite + Unpin, route: &str, body: &[u8]) -> String {
	let request = format!(
		"{route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nx-request-id: abc\r\ntraceparent: 00-0123456789abcdef0123456789abcdef-0123456789abcdef-01\r\nContent-Length: {}\r\n\r\n",
		body.len()
	);
	// In one write: a route that answers without reading the body closes the
	// connection, and a body still on its way would then reset it.
	let _ = stream.write_all(&[request.as_bytes(), body].concat()).await;
	let mut response = String::new();
	let _ = timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
		.await
		.unwrap();
	response
}

const TASK: &str = "POST /v3/tasks/00000000-0000-0000-0000-000000000004";
const JOB: &str = "/v3/external-agent-jobs/00000000-0000-0000-0000-00000000000e";
const FILE: &str = "00000000-0000-0000-0000-0000000000f1";
const BLOB: &str = "PATCH /v3/spaces/00000000-0000-0000-0000-000000000001/base/blobs/d";

#[tokio::test]
async fn limits_and_trace() {
	let (addr, _) = start(Auth::Loopback).await;
	let session = "/v2/journal-eval/sessions/00000000-0000-0000-0000-000000000000";
	for (route, limit) in [
		(format!("{TASK}/commands/submit"), 2 << 20),
		(format!("{TASK}/files/write"), 2 << 20),
		(format!("{TASK}/mcp/call"), 6 << 20),
		(format!("{TASK}/browser/call"), 6 << 20),
		("POST /v3/external-agent-jobs".into(), (2 << 20) + 1024),
		(format!("POST {JOB}/inputs/{FILE}"), 6 << 20),
		("POST /v2/document-jobs".into(), 6 << 20),
		(format!("POST {session}/query"), 6 << 20),
		(BLOB.into(), 16 << 20),
	] {
		// The largest body reaches the handler, which cannot read zeros.
		let status = if route == BLOB { 200 } else { 400 };
		for (size, status) in [(limit, status), (limit + 1, 413)] {
			let stream = TcpStream::connect(addr).await.unwrap();
			let r = send(stream, &route, &vec![0; size]).await;
			assert!(
				r.starts_with(&format!("HTTP/1.1 {status}")) && r.contains("x-request-id: abc"),
				"{route} {size}: {r}"
			);
			// The framework refuses these before any handler runs.
			assert_eq!(status == 413, r.contains("request_too_large"), "{r}");
			if status == 200 {
				let trace = "0123456789abcdef0123456789abcdef";
				assert!(r.ends_with(&format!("{size} {trace}")), "{r}");
			}
		}
	}
}

const EXPAND: &str = r#"{"pod_id":"00000000-0000-0000-0000-000000000005","generation":7,"layer_id":"00000000-0000-0000-0000-000000000006","claim_uid":"c","pool_id":"p","target_bytes":2}"#;

#[tokio::test]
async fn typed_routes_keep_the_boundary_of_the_others() {
	let (addr, plane) = start(Auth::Loopback).await;
	let call = async |route: &str, body: &[u8]| {
		let r = send(TcpStream::connect(addr).await.unwrap(), route, body).await;
		assert!(r.contains("x-request-id: abc"), "{route}: {r}");
		assert!(r.contains("cache-control: no-store"), "{route}: {r}");
		let (head, body) = r.split_once("\r\n\r\n").unwrap();
		let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
		let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
		(status, body)
	};
	let retire = br#"{"action":"retire","pod_id":"00000000-0000-0000-0000-000000000005","generation":1,"scratch_space_id":"00000000-0000-0000-0000-000000000001"}"#;
	for (route, body, key, want) in [
		(
			"GET /v3/task-pods/observations",
			"".as_bytes(),
			"/boot",
			serde_json::json!("01234567-89ab-cdef-0123-456789abcdef"),
		),
		(
			"POST /v3/task-pods/expand",
			EXPAND.as_bytes(),
			"/requested_bytes",
			2.into(),
		),
		(
			"POST /v3/task-pool/reconcile",
			retire,
			"/retired",
			true.into(),
		),
		("GET /v2/storage-capacity", b"", "/adaptive", true.into()),
		("GET /v2/capacity-metrics", b"", "/sampled", 3.into()),
		("GET /v2/allocations", b"", "", serde_json::json!([])),
	] {
		let (status, answer) = call(route, body).await;
		assert_eq!(status, 200, "{route}: {answer}");
		assert_eq!(answer.pointer(key), Some(&want), "{route}");
		// The path is known, so another method is not a missing route.
		let (method, path) = route.split_once(' ').unwrap();
		let other = if method == "GET" { "POST" } else { "GET" };
		let (status, refusal) = call(&format!("{other} {path}"), b"").await;
		assert_eq!((status, &refusal["code"]), (405, &"route_not_found".into()));
	}
	for route in ["POST /v3/task-pods/expand", "POST /v3/task-pool/reconcile"] {
		let mut padded = EXPAND.as_bytes().to_vec();
		padded.resize(8193, b' ');
		for body in [&b"{}"[..], b"not json", &padded] {
			let (status, refusal) = call(route, body).await;
			let want = refused_body(body.len(), 8192);
			assert_eq!(
				(status, refusal["code"].as_str()),
				(want.0, Some(want.1)),
				"{route}"
			);
		}
		assert_eq!(call(route, &vec![b' '; (2 << 20) + 1]).await.0, 413);
	}
	let mut largest = EXPAND.as_bytes().to_vec();
	largest.resize(8192, b' ');
	assert_eq!(call("POST /v3/task-pods/expand", &largest).await.0, 200);

	// A cursor the Runner cannot read starts over instead of failing the poll.
	plane.polls.lock().unwrap().clear();
	let boot = Uuid::from_u128(9);
	for query in [
		format!("?boot={boot}&after=4"),
		format!("?after=x&boot={boot}"),
		"?boot=old&after=-1".into(),
	] {
		let route = format!("GET /v3/task-pods/observations{query}");
		assert_eq!(call(&route, b"").await.0, 200, "{query}");
	}
	assert_eq!(
		*plane.polls.lock().unwrap(),
		[(Some(boot), 4), (Some(boot), 0), (None, 0)]
	);
}

#[tokio::test]
async fn task_layer_routes_take_their_own_requests_only() {
	let (addr, _) = start(Auth::Loopback).await;
	let call = async |route: &str, body: &str| {
		let stream = TcpStream::connect(addr).await.unwrap();
		let r = send(stream, route, body.as_bytes()).await;
		assert!(r.contains("x-request-id: abc"), "{route}: {r}");
		assert!(r.contains("cache-control: no-store"), "{route}: {r}");
		let (head, body) = r.split_once("\r\n\r\n").unwrap();
		let status: u16 = head.split(' ').nth(1).unwrap().parse().unwrap();
		(status, head.to_owned(), body.to_owned())
	};
	let requests: Vec<serde_json::Value> =
		serde_json::from_str(include_str!("../../../fixtures/server-requests.json")).unwrap();
	let trace = "0123456789abcdef0123456789abcdef";
	for (scenario, want) in [
		("pod_ensure", trace),
		("pod_renew", r#"{"lease_expires_at":"#),
		("pod_suspend", r#"{"outcome":"suspended""#),
		("pod_stop", r#"{"stopped":true}"#),
		("pod_delete", r#"{"deleted":true}"#),
		("pod_retire", r#"{"stopped":[1]}"#),
		("layer_quiesce", r#"{"quiescent":true}"#),
		("layer_checkpoint_final", trace),
		("layer_checkpoint_stint", trace),
		("layer_release", r#"{"released":true}"#),
		("layer_prune_chunk", "true"),
		("layer_prune", "true"),
		("legacy_space_purge", r#"{"deleted":true}"#),
	] {
		let case = requests.iter().find(|c| c["scenario"] == scenario).unwrap();
		let (path, body) = (case["path"].as_str().unwrap(), case["body"].to_string());
		let (status, head, answer) = call(&format!("POST {path}"), &body).await;
		assert_eq!(status, 200, "{scenario}: {answer}");
		assert!(answer.contains(want), "{scenario}: {answer}");
		let archive = scenario.starts_with("layer_checkpoint");
		assert_eq!(head.contains("content-type: application/x-tar"), archive);
		assert_eq!(call(&format!("GET {path}"), "").await.0, 405, "{scenario}");

		let named = path.contains("/tasks/");
		let mut wrong = vec![(format!("POST {path}"), "{}".to_owned())];
		if named {
			let (head, route) = path.split_at("/v3/tasks/".len());
			let route = route.split_once('/').unwrap().1;
			wrong.push((format!("POST {head}not-a-task/{route}"), body.clone()));
			let other = format!("POST {head}00000000-0000-0000-0000-0000000000ff/{route}");
			let (status, _, refusal) = call(&other, &body).await;
			assert_eq!(status, 409, "{scenario}: {refusal}");
			assert!(refusal.contains("stale_generation"), "{scenario}");
		} else {
			wrong.push((format!("POST {path}"), format!("{body:513}")));
		}
		for (route, body) in wrong {
			let (status, _, refusal) = call(&route, &body).await;
			// Only the reset has a limit of its own.
			let limit = if named { usize::MAX } else { 512 };
			let (want, code) = refused_body(body.len(), limit);
			assert_eq!(status, want, "{route}: {refusal}");
			assert!(refusal.contains(code), "{route}: {refusal}");
		}
	}
	for method in ["OPTIONS", "HEAD", "PATCH"] {
		let route = BLOB.replace("PATCH", method);
		assert_eq!(call(&route, "").await.0, 200, "{route}");
	}
	assert_eq!(call(&BLOB.replace("PATCH", "POST"), "").await.0, 405);
	let over = |limit: usize| "0".repeat(limit + 1);
	assert_eq!(call(BLOB, &over(16 << 20)).await.0, 413);
	let ensure = "POST /v3/tasks/00000000-0000-0000-0000-000000000004/pods/ensure";
	assert_eq!(call(ensure, &over(2 << 20)).await.0, 413);
	let route = "PATCH /v3/spaces/not-a-space/base/blobs/d";
	let (status, _, refusal) = call(route, "").await;
	assert_eq!(status, 400);
	assert!(refusal.contains("invalid_request"), "{refusal}");
}

/// Active-Standby Runner gating (ADR 0278): standby replicas continue answering
/// liveness probes (`/v1/health`, `/v3/health`) while rejecting mutating and
/// control traffic with 503 `runner_unavailable`.
#[tokio::test]
async fn standby_runner_allows_health_and_refuses_control_routes_with_503() {
	let (addr, plane) = start(Auth::Loopback).await;
	plane
		.standby
		.store(true, std::sync::atomic::Ordering::Release);
	for health in ["GET /v1/health", "GET /v3/health"] {
		let (status, _) = exchange(addr, health, "").await;
		assert_eq!(status, 200, "{health}");
	}
	let ensure = sent("pod_ensure").to_string();
	for (route, body) in [
		("GET /v3/task-pods/observations", ""),
		("GET /v1/allocations/receipts", ""),
		(
			"POST /v3/tasks/00000000-0000-0000-0000-000000000004/pods/ensure",
			ensure.as_str(),
		),
	] {
		let (status, refusal) = exchange(addr, route, body).await;
		assert_eq!(status, 503, "{route}: {refusal}");
		assert!(refusal.contains("runner_unavailable"), "{route}: {refusal}");
	}
}

/// One request, and its status and body.
async fn exchange(addr: SocketAddr, route: &str, body: &str) -> (u16, String) {
	let stream = TcpStream::connect(addr).await.unwrap();
	let r = send(stream, route, body.as_bytes()).await;
	assert!(r.contains("x-request-id: abc"), "{route}: {r}");
	assert!(r.contains("cache-control: no-store"), "{route}: {r}");
	let (head, body) = r.split_once("\r\n\r\n").unwrap();
	let status = head.split(' ').nth(1).unwrap().parse().unwrap();
	(status, body.to_owned())
}
fn sent(scenario: &str) -> serde_json::Value {
	let requests: Vec<serde_json::Value> =
		serde_json::from_str(include_str!("../../../fixtures/server-requests.json")).unwrap();
	let case = requests.iter().find(|c| c["scenario"] == scenario).unwrap();
	case["body"].clone()
}

#[tokio::test]
async fn task_pod_routes_take_their_own_requests_only() {
	let (addr, _) = start(Auth::Loopback).await;
	let envelope = sent("command_result");
	let settings = sent("pod_ensure");
	let (id, space, run) = (Uuid::from_u128(3), Uuid::from_u128(1), Uuid::from_u128(2));
	let of_run = json!({"scratch_space_id":space,"run_id":run});
	let of_browser = json!({"run_id":run});
	let of_operation = json!({"operation_id":id});
	for (route, body, want) in [
		("commands/submit", sent("command_submit"), r#""submit""#),
		("commands/result", of_operation.clone(), r#""result""#),
		("commands/stop", of_operation.clone(), r#""stop""#),
		(
			"commands/refuse",
			json!({"operation_id":id,"scratch_space_id":space,"run_id":run}),
			r#""refused":true"#,
		),
		("runs/cancel", of_run.clone(), r#""cancelled_waiting":true"#),
		(
			"runs/stop",
			json!({"scratch_space_id":space,"run_id":run,"reason":"run_cancelled"}),
			r#"["run"]"#,
		),
		("runs/stop_sessions", of_run.clone(), r#"["sessions"]"#),
		(
			"background/list",
			json!({"scratch_space_id":space}),
			r#""processes":[]"#,
		),
		(
			"background/log",
			json!({"operation_id":id,"stream":"stdout","offset":null,"limit":1}),
			r#""log""#,
		),
		("background/stop", of_operation.clone(), r#""background""#),
		(
			"background/ended",
			json!({"operation_id":id,"scratch_space_id":space,"run_id":run,"pod_uid":null}),
			r#"{"ended":true}"#,
		),
		(
			"changes",
			json!({"scratch_space_id":space,"offset":0,"limit":1}),
			r#""changes""#,
		),
		(
			"viewers/heartbeat",
			json!({"scratch_space_id":space,"viewer_id":"v"}),
			r#"{"active":true}"#,
		),
		("files/write", sent("file_write"), r#"{"size":11}"#),
		("files/read", sent("file_read"), r#""file""#),
		("files/patch", sent("file_patch"), r#"["patched"]"#),
		("files/search", sent("file_search"), r#""truncated":true"#),
		("files/manifest", sent("file_manifest"), r#"["listed"]"#),
		(
			"files/usage",
			json!({"scratch_space_id":space}),
			r#"{"bytes":12,"root_bytes":0}"#,
		),
		(
			"files/clear-status",
			json!({"thread_id":id,"wipe_ticket":"1","include_precondition":true}),
			r#"{"wiped":false,"volume":"absent"}"#,
		),
		(
			"files/clear-thread",
			json!({"settings":settings,"thread_id":id}),
			r#"{"cleared":true}"#,
		),
		("python/start", sent("python_start"), r#""python""#),
		("python/cell", sent("python_cell"), r#""cell""#),
		("python/stop", of_run.clone(), r#"["python"]"#),
		("mcp/start", sent("mcp_start"), r#""mcp""#),
		("mcp/call", sent("mcp_call"), r#""ready":true"#),
		("mcp/stop", of_operation.clone(), r#""mcp-stop""#),
		("mcp/stop_run", of_run.clone(), r#"["mcp"]"#),
		(
			"browser/start",
			sent("browser_start"),
			r#""handover_port":1"#,
		),
		("browser/call", sent("browser_call"), r#"["called"]"#),
		("browser/state", of_browser.clone(), r#""state""#),
		("browser/address", of_run, r#""10.0.0.1""#),
		("browser/stop", of_browser, r#""stopped""#),
		("previews/start", sent("preview_start"), r#""10.0.0.2:1""#),
		("previews/stop", of_operation, r#""preview-stop""#),
	] {
		let mut named = body.clone();
		for part in ["placement", "lease_expires_at"] {
			named[part] = envelope[part].clone();
		}
		let named = named.to_string();
		let path = format!("{TASK}/{route}");
		let (status, answer) = exchange(addr, &path, &named).await;
		assert_eq!(status, 200, "{route}: {answer}");
		assert!(answer.contains(want), "{route}: {answer}");
		let get = path.replace("POST", "GET");
		assert_eq!(exchange(addr, &get, "").await.0, 405, "{route}");

		// Another Task cannot use this placement, and no call goes without one.
		let task = "00000000-0000-0000-0000-000000000004";
		let other = path.replace(task, "00000000-0000-0000-0000-0000000000ff");
		let (status, refusal) = exchange(addr, &other, &named).await;
		assert_eq!(status, 409, "{route}: {refusal}");
		assert!(refusal.contains("stale_generation"), "{route}: {refusal}");
		let mut unplaced = body;
		unplaced.as_object_mut().unwrap().remove("placement");
		for (path, body) in [
			(&path, unplaced.to_string()),
			(&path, "[]".into()),
			(&path.replace(task, "not-a-task"), named),
		] {
			let (status, refusal) = exchange(addr, path, &body).await;
			assert_eq!(status, 400, "{path}: {refusal}");
			assert!(refusal.contains("invalid_request"), "{path}: {refusal}");
		}
		// The routes without a Task are gone.
		let alias = format!("POST /v2/{route}");
		assert_eq!(exchange(addr, &alias, "{}").await.0, 404, "{route}");
	}
	for route in ["commands/list", "files/clear", "mcp", "pods/health", "x"] {
		let path = format!("{TASK}/{route}");
		assert_eq!(exchange(addr, &path, "{}").await.0, 404, "{route}");
	}
	assert_eq!(exchange(addr, "GET /v2/health", "").await.0, 404);
}

/// No catch-all answers for a path the router does not name (#2119).
#[tokio::test]
async fn an_unknown_path_is_missing_and_a_known_one_refuses_other_methods() {
	let (addr, _) = start(Auth::Loopback).await;
	for path in [
		"/",
		"/v1",
		"/v1/operations",
		"/v2",
		"/v2/x",
		"/v3",
		"/v3/x/y",
		"/v4/health",
	] {
		for method in ["GET", "POST", "PATCH", "DELETE", "OPTIONS"] {
			let route = format!("{method} {path}");
			assert_eq!(exchange(addr, &route, "").await.0, 404, "{route}");
		}
	}
	let ack = "/v1/allocations/00000000-0000-0000-0000-000000000001/ack";
	for (method, path) in [
		("POST", "/v1/health"),
		("POST", "/v1/activity"),
		("POST", "/v1/allocations/receipts"),
		("GET", ack),
		("POST", "/v3/health"),
	] {
		let route = format!("{method} {path}");
		assert_eq!(exchange(addr, &route, "").await.0, 405, "{route}");
	}
}

#[tokio::test]
async fn the_routes_of_a_space_answer_its_state_and_refuse_its_reset() {
	let (addr, _) = start(Auth::Loopback).await;
	let (space, pod) = (Uuid::from_u128(1), Uuid::from_u128(2));
	let of_space = json!({"scratch_space_id":space}).to_string();
	let reset = json!({"scratch_space_id":space,"pod_uid":pod}).to_string();
	let health = "POST /v2/pods/health";
	let (status, row) = exchange(addr, health, &of_space).await;
	assert_eq!(status, 200, "{row}");
	assert_eq!(
		serde_json::from_str::<serde_json::Value>(&row).unwrap(),
		json!({"scratch_space_id":space,"pod_uid":null,"cause":null,"asked":null,"detail":null})
	);
	let refuse = "POST /v2/pods/request-system-reset";
	let (status, refusal) = exchange(addr, refuse, &reset).await;
	assert_eq!(status, 409, "{refusal}");
	let refusal: serde_json::Value = serde_json::from_str(&refusal).unwrap();
	assert_eq!(refusal["code"], "settings_mismatch");
	assert_eq!(
		refusal["message"],
		"Reset the affected Task Layer from the Scratch Space"
	);
	for (route, body) in [
		(health, "{}".into()),
		(health, r#"{"scratch_space_id":"x"}"#.into()),
		(health, format!("{of_space:513}")),
		(refuse, of_space),
		(refuse, format!("{reset:513}")),
	] {
		let (status, refusal) = exchange(addr, route, &body).await;
		let (want, code) = refused_body(body.len(), 512);
		assert_eq!(status, want, "{route}: {refusal}");
		assert!(refusal.contains(code), "{route}: {refusal}");
	}
	for path in [health, refuse] {
		let get = path.replace("POST", "GET");
		assert_eq!(exchange(addr, &get, "").await.0, 405, "{path}");
	}
}

#[tokio::test]
async fn external_agent_routes_take_their_own_requests_only() {
	let (addr, _) = start(Auth::Loopback).await;
	let mut submission = sent("external_agent_job");
	submission["job"]["request"] = serde_json::json!({"operation":"inspect_authentication"});
	let submit = submission.to_string();
	let answer = r#"{"answer":"allow_once"}"#;
	let callback = r#"{"callback_url":"http://localhost/"}"#;
	let jobs = "/v3/external-agent-jobs";
	for (route, body, status, want) in [
		(format!("GET {jobs}"), "", 200, r#""sign_in":true"#),
		(format!("POST {jobs}"), &submit, 200, "submitted"),
		(format!("GET {JOB}"), "", 200, "read"),
		(format!("POST {JOB}/cancel"), "", 200, "cancelled"),
		(
			format!("POST {JOB}/ack"),
			"",
			200,
			r#"{"acknowledged":true}"#,
		),
		(format!("POST {JOB}/start"), "", 200, "started"),
		(format!("GET {JOB}/auth"), "", 409, "stale_generation"),
		(
			format!("POST {JOB}/auth/callback"),
			callback,
			200,
			r#"{"delivered":true}"#,
		),
		(
			format!("POST {JOB}/permissions/p1"),
			answer,
			200,
			"p1 allow_once",
		),
		(
			format!("POST {JOB}/inputs/{FILE}?offset=5"),
			r#"{"data":"YQ=="}"#,
			200,
			r#"{"received":9}"#,
		),
		(
			format!("GET {JOB}/artifacts/{FILE}?offset=5"),
			"",
			200,
			r#""offset":5"#,
		),
	] {
		let reply = exchange(addr, &route, body).await;
		assert_eq!(reply.0, status, "{route}");
		assert!(reply.1.contains(want), "{route}");
		let (_, path) = route.split_once(' ').unwrap();
		let put = format!("PUT {path}");
		assert_eq!(exchange(addr, &put, "").await.0, 405, "{path}");
	}
	let long = |body: &str, limit: usize| format!("{body:0$}", limit + 1);
	for (route, body) in [
		(format!("POST {jobs}"), "{}".into()),
		(format!("POST {jobs}"), String::new()),
		(format!("GET {jobs}/not-a-job"), String::new()),
		(format!("POST {JOB}/auth/callback"), long(callback, 16384)),
		(format!("POST {JOB}/permissions/p1"), long(answer, 4096)),
		(format!("POST {JOB}/permissions/p1"), "{}".into()),
		(format!("POST {JOB}/inputs/{FILE}"), "{}".into()),
		(
			format!("POST {JOB}/inputs/{FILE}?offset=-1"),
			r#"{"data":""}"#.into(),
		),
		(format!("POST {JOB}/inputs/x"), r#"{"data":""}"#.into()),
		(
			format!("GET {JOB}/artifacts/{FILE}?offset=x"),
			String::new(),
		),
	] {
		let (status, refusal) = exchange(addr, &route, &body).await;
		let limit = if route.contains("callback") {
			16384
		} else {
			4096
		};
		let (want, code) = refused_body(body.len(), limit);
		assert_eq!(status, want, "{route}: {refusal}");
		assert!(refusal.contains(code), "{route}: {refusal}");
	}
	for path in ["/log", "/auth/other", "/inputs"] {
		let route = format!("POST {JOB}{path}");
		assert_eq!(exchange(addr, &route, "{}").await.0, 404, "{route}");
	}
}

#[tokio::test]
async fn isolated_routes_take_their_own_requests_only() {
	let (addr, _) = start(Auth::Loopback).await;
	let call = async |route: &str, body: &str| exchange(addr, route, body).await;
	let trace = "0123456789abcdef0123456789abcdef";
	let id = "00000000-0000-0000-0000-00000000001f";
	let (session, job) = (
		format!("/v2/journal-eval/sessions/{id}"),
		format!("/v2/document-jobs/{id}"),
	);
	let digest = "a".repeat(64);
	let mut intent = serde_json::json!({"instance": id, "job": sent("document_job")});
	intent["job"].as_object_mut().unwrap().remove("chunk");
	for (path, body, status, want) in [
		(
			"/v2/journal-eval/sessions".to_owned(),
			sent("journal_session"),
			200,
			"run_id",
		),
		(
			format!("{session}/query"),
			sent("journal_query"),
			200,
			trace,
		),
		(
			format!("{session}/ack"),
			serde_json::json!({"operation_id": id, "result_digest": digest}),
			200,
			r#"{"acknowledged":true}"#,
		),
		(
			format!("{session}/stop"),
			serde_json::json!({"run_id": id, "instance": id}),
			200,
			r#"{"termination_confirmed":true}"#,
		),
		("/v2/document-jobs".into(), sent("document_job"), 200, trace),
		(format!("{job}/cancel"), intent, 200, r#""cancelled""#),
		(
			format!("{job}/ack"),
			serde_json::json!({"result_digest": digest}),
			409,
			"stale_generation",
		),
	] {
		let post = format!("POST {path}");
		let answer = call(&post, &body.to_string()).await;
		assert_eq!(answer.0, status, "{path}: {}", answer.1);
		assert!(answer.1.contains(want), "{path}: {}", answer.1);
		let mut unknown = body.clone();
		unknown["command"] = "sh".into();
		let mut wrong = vec![(post.clone(), unknown.to_string()), (post, "[]".into())];
		if path.contains(id) {
			let other = format!("POST {}", path.replace(id, "not-an-id"));
			wrong.push((other, body.to_string()));
		}
		for (route, body) in wrong {
			let (status, refusal) = call(&route, &body).await;
			assert_eq!(status, 400, "{route}: {refusal}");
			assert!(refusal.contains("invalid_request"), "{route}: {refusal}");
		}
		assert_eq!(call(&format!("DELETE {path}"), "").await.0, 405, "{path}");
	}
	for body in ["", "{}"] {
		let (status, answer) = call(&format!("POST {job}/cancel"), body).await;
		assert_eq!(status, 200, "{answer}");
		assert!(answer.contains(r#""cancelling""#), "{answer}");
	}
	for (path, status, want) in [
		(session.clone(), 200, r#""live":true"#),
		(job.clone(), 200, trace),
		(
			"/v2/document-jobs/limits".into(),
			200,
			r#"{"output_bytes":1,"disk_bytes":2}"#,
		),
		(format!("{job}/files/a.txt"), 200, r#""offset":0"#),
		(format!("{job}/files/a.txt?offset=7"), 200, r#""offset":7"#),
		(
			format!("{job}/files/a.txt?offset=-1"),
			400,
			"invalid_request",
		),
		(format!("{job}/files/..%2Fa"), 400, "invalid_request"),
		("/v2/document-jobs/not-an-id".into(), 400, "invalid_request"),
	] {
		let answer = call(&format!("GET {path}"), "").await;
		assert_eq!(answer.0, status, "{path}: {}", answer.1);
		assert!(answer.1.contains(want), "{path}: {}", answer.1);
		assert_eq!(call(&format!("PUT {path}"), "").await.0, 405, "{path}");
	}
	// Only the two routes that carry input chunks take more than 2 MiB.
	let over = "0".repeat((2 << 20) + 1);
	for path in [format!("{session}/ack"), format!("{job}/cancel")] {
		assert_eq!(call(&format!("POST {path}"), &over).await.0, 413, "{path}");
	}
}

fn encode_b64(bytes: &[u8]) -> String {
	const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
	for chunk in bytes.chunks(3) {
		let b0 = chunk[0] as u32;
		let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
		let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
		let n = (b0 << 16) | (b1 << 8) | b2;
		out.push(T[((n >> 18) & 63) as usize] as char);
		out.push(T[((n >> 12) & 63) as usize] as char);
		out.push(if chunk.len() > 1 {
			T[((n >> 6) & 63) as usize] as char
		} else {
			'='
		});
		out.push(if chunk.len() > 2 {
			T[(n & 63) as usize] as char
		} else {
			'='
		});
	}
	out
}

fn decode_b64(s: &str) -> Vec<u8> {
	let val = |b: u8| match b {
		b'A'..=b'Z' => b - b'A',
		b'a'..=b'z' => b - b'a' + 26,
		b'0'..=b'9' => b - b'0' + 52,
		b'+' => 62,
		b'/' => 63,
		_ => 0,
	};
	let mut out = Vec::with_capacity(s.len() * 3 / 4);
	for q in s.as_bytes().chunks(4) {
		let n = ((val(q[0]) as u32) << 18)
			| ((val(q[1]) as u32) << 12)
			| ((val(q[2]) as u32) << 6)
			| (val(q[3]) as u32);
		out.push(((n >> 16) & 0xff) as u8);
		if q[2] != b'=' {
			out.push(((n >> 8) & 0xff) as u8);
		}
		if q[3] != b'=' {
			out.push((n & 0xff) as u8);
		}
	}
	out
}

#[tokio::test]
async fn isolated_profile_6mib_chunk_contract() {
	let (addr, plane) = start(Auth::Loopback).await;
	let first_chunk: Vec<u8> = (0..(4 << 20)).map(|i| (i % 251) as u8).collect();
	let second_chunk: Vec<u8> = (0..65536).map(|i| ((i * 7) % 251) as u8).collect();
	let expected = [first_chunk.as_slice(), second_chunk.as_slice()].concat();

	for (label, route, input, manifest) in [
		(
			"document",
			"POST /v2/document-jobs",
			"original",
			serde_json::json!({
				"profile": "document",
				"operation": {"kind": "extract", "mode": "all"},
				"output_bytes": 1,
				"disk_bytes": 1,
			}),
		),
		(
			"journal",
			"POST /v2/journal-eval/sessions/11111111-1111-1111-1111-111111111111/query",
			"journal.jsonl",
			serde_json::json!({
				"profile": "journal_eval",
				"run_id": Uuid::nil(),
				"instance": Uuid::nil(),
				"epoch": 1,
				"code": "journal()",
			}),
		),
	] {
		let op = Uuid::new_v4();
		for (offset, chunk) in [(0usize, &first_chunk), (first_chunk.len(), &second_chunk)] {
			let mut payload = serde_json::json!({
				"operation_id": op,
				"usage_tenant": "tenant",
				"seconds": 1,
				"input": {"path": input, "size": expected.len(), "digest": "a".repeat(64)},
				"chunk": {"offset": offset, "data": encode_b64(chunk)},
			});
			let rest = manifest.as_object().unwrap().clone();
			payload.as_object_mut().unwrap().extend(rest);
			let payload = payload.to_string();
			assert!(payload.len() > (2 << 20) || offset > 0);
			assert!(payload.len() <= (6 << 20));
			let r = send(
				TcpStream::connect(addr).await.unwrap(),
				route,
				payload.as_bytes(),
			)
			.await;
			assert!(
				r.starts_with("HTTP/1.1 200"),
				"{label} offset={offset}: {r}"
			);
		}
		assert_eq!(
			plane.chunks.lock().unwrap()[&op],
			expected,
			"{label} bytes mismatch"
		);
	}
}

#[tokio::test]
async fn default_stderr_logs_successful_get_and_refusal() {
	if std::env::var_os("AIDASH_TEST_STDERR_CHILD").is_some() {
		let (addr, _) = start(Auth::Loopback).await;
		let get_resp = send(
			TcpStream::connect(addr).await.unwrap(),
			"GET /v1/health",
			b"",
		)
		.await;
		assert!(get_resp.starts_with("HTTP/1.1 200"), "{get_resp}");
		let ref_resp = send(
			TcpStream::connect(addr).await.unwrap(),
			&format!("GET {JOB}/auth"),
			b"",
		)
		.await;
		assert!(ref_resp.starts_with("HTTP/1.1 409"), "{ref_resp}");
		let expand = EXPAND.replace("\"target_bytes\":2", "\"target_bytes\":1");
		let typed = send(
			TcpStream::connect(addr).await.unwrap(),
			"POST /v3/task-pods/expand",
			expand.as_bytes(),
		)
		.await;
		assert!(typed.starts_with("HTTP/1.1 409"), "{typed}");
		return;
	}
	let exe = std::env::current_exe().unwrap();
	let output = std::process::Command::new(exe)
		.args([
			"--exact",
			"default_stderr_logs_successful_get_and_refusal",
			"--nocapture",
		])
		.env("AIDASH_TEST_STDERR_CHILD", "1")
		.env_remove("RUST_LOG")
		.output()
		.unwrap();
	assert!(output.status.success(), "{output:?}");
	let stderr = String::from_utf8_lossy(&output.stderr);
	let events: Vec<serde_json::Value> = stderr
		.lines()
		.filter_map(|line| serde_json::from_str(line).ok())
		.filter(|v: &serde_json::Value| v["fields"]["message"] == "runner_request")
		.collect();
	let get_event = events
		.iter()
		.find(|v| v["fields"]["method"] == "GET" && v["fields"]["path"] == "/v1/health")
		.unwrap_or_else(|| panic!("missing GET /v1/health stderr record in:\n{stderr}"));
	assert_eq!(get_event["fields"]["status"], 200);
	assert_eq!(get_event["fields"]["code"], "");
	assert_eq!(
		get_event["fields"]["trace_id"],
		"0123456789abcdef0123456789abcdef"
	);

	let ref_event = events
		.iter()
		.find(|v| v["fields"]["path"] == format!("{JOB}/auth"))
		.unwrap_or_else(|| panic!("missing GET {JOB}/auth stderr record in:\n{stderr}"));
	assert_eq!(ref_event["fields"]["status"], 409);
	assert_eq!(ref_event["fields"]["code"], "stale_generation");
	assert_eq!(
		ref_event["fields"]["trace_id"],
		"0123456789abcdef0123456789abcdef"
	);

	let typed = events
		.iter()
		.find(|v| v["fields"]["path"] == "/v3/task-pods/expand")
		.unwrap_or_else(|| panic!("missing POST /v3/task-pods/expand stderr record in:\n{stderr}"));
	assert_eq!(typed["fields"]["code"], "stale_generation");
	assert_eq!(
		typed["fields"]["pod"],
		"00000000-0000-0000-0000-000000000005"
	);
	assert_eq!(typed["fields"]["generation"], 7);
	assert_eq!(
		typed["fields"]["trace_id"],
		"0123456789abcdef0123456789abcdef"
	);
}

#[tokio::test]
async fn disconnect_after_accept_and_during_write() {
	let (addr, plane) = start(Auth::Loopback).await;
	let mut client = TcpStream::connect(addr).await.unwrap();
	let body = serde_json::json!({"instance":Uuid::nil(),"digest":"test"}).to_string();
	client
		.write_all(
			format!(
				"POST /v1/allocations/{}/ack HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
				Uuid::nil(),
				body.len()
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	timeout(Duration::from_secs(3), plane.accepted.notified())
		.await
		.unwrap();
	drop(client);
	tokio::time::sleep(Duration::from_millis(50)).await;
	plane.release.notify_one();
	timeout(Duration::from_secs(3), plane.done.notified())
		.await
		.unwrap();
	let mut client = TcpStream::connect(addr).await.unwrap();
	client
		.write_all(
			format!("GET {JOB}/artifacts/{FILE} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
		)
		.await
		.unwrap();
	let mut prefix = [0; 1024];
	client.read_exact(&mut prefix).await.unwrap();
	assert!(prefix.starts_with(b"HTTP/1.1 200"));
	drop(client);
	assert!(
		send(
			TcpStream::connect(addr).await.unwrap(),
			"GET /v1/health",
			b""
		)
		.await
		.starts_with("HTTP/1.1 200")
	);
}

fn ca() -> CertifiedIssuer<'static, KeyPair> {
	let mut params = CertificateParams::default();
	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}
fn leaf(
	ca: &CertifiedIssuer<'_, KeyPair>,
	role: &str,
	cell: &str,
) -> (rcgen::Certificate, KeyPair) {
	let mut dn = DistinguishedName::new();
	let suffix = if cell.is_empty() {
		String::new()
	} else {
		dn.push(DnType::OrganizationalUnitName, cell);
		format!(".{cell}")
	};
	dn.push(DnType::CommonName, role);
	let mut params =
		CertificateParams::new(vec![format!("{role}{suffix}.workload.aidash.internal")]).unwrap();
	params.distinguished_name = dn;
	let key = KeyPair::generate().unwrap();
	(params.signed_by(&key, ca).unwrap(), key)
}

#[tokio::test]
async fn workload_authorization_and_rotation() {
	let dir = tempfile::tempdir().unwrap();
	let install = |ca: &CertifiedIssuer<'_, KeyPair>| {
		let (cert, key) = leaf(ca, "runner", "blue");
		fs::write(dir.path().join("tls.crt"), cert.pem()).unwrap();
		fs::write(dir.path().join("tls.key"), key.serialize_pem()).unwrap();
		fs::write(dir.path().join("ca.pem"), ca.pem()).unwrap();
	};
	let first = ca();
	install(&first);
	let (addr, _) = start(Auth::Workload(dir.path().into())).await;
	let second = ca();
	for issuer in [&first, &second] {
		if std::ptr::eq(issuer, &second) {
			install(issuer);
		}
		for (role, cell, path, status) in [
			("activity", "blue", "/v1/activity", 200),
			("activity", "blue", "/v3/health", 403),
			("activity", "blue", "/unknown", 403),
			("activity", "red", "/v1/activity", 403),
			("worker", "blue", "/v1/health", 200),
			("worker", "red", "/v1/health", 403),
			("server", "red", "/v1/health", 403),
			("server", "", "/v1/health", 200),
			("server", "", "/v3/health", 200),
			("server", "", "/v1/allocations/receipts", 200),
			("server", "", "/v3/task-pods/observations", 200),
			("server", "red", "/v3/task-pods/observations", 403),
			("activity", "blue", "/v3/task-pods/observations", 403),
			("worker", "red", "/v2/storage-capacity", 403),
			("server", "", "/v2/document-jobs/limits", 200),
			("server", "red", "/v2/document-jobs/limits", 403),
			("activity", "blue", "/v2/document-jobs/limits", 403),
			("activity", "blue", "/v2/allocations", 403),
			("activity", "blue", "/v3/legacy-spaces/purge", 403),
			("worker", "red", "/v3/legacy-spaces/purge", 403),
			("server", "", "/v3/external-agent-jobs", 200),
			("server", "red", "/v3/external-agent-jobs", 403),
			("activity", "blue", "/v3/external-agent-jobs", 403),
			("activity", "blue", "/v2/pods/health", 403),
			("activity", "blue", "/v3/tasks/t/commands/submit", 403),
			("preview-gateway", "blue", "/v3/health", 403),
		] {
			let (cert, key) = leaf(issuer, role, cell);
			let mut roots = RootCertStore::empty();
			roots.add(issuer.der().clone()).unwrap();
			let config = ClientConfig::builder_with_provider(Arc::new(
				tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
			))
			.with_safe_default_protocol_versions()
			.unwrap()
			.with_root_certificates(roots)
			.with_client_auth_cert(
				vec![cert.der().clone()],
				PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
			)
			.unwrap();
			let stream = TlsConnector::from(Arc::new(config))
				.connect(
					"runner.blue.workload.aidash.internal".try_into().unwrap(),
					TcpStream::connect(addr).await.unwrap(),
				)
				.await
				.unwrap();
			let r = send(stream, &format!("GET {path}"), b"").await;
			assert!(
				r.starts_with(&format!("HTTP/1.1 {status}")),
				"{role} {cell} {path} {r}"
			);
			assert_eq!(status == 403, r.contains("runner_unavailable"), "{r}");
			if status == 200 && path == "/v3/health" {
				let v: serde_json::Value =
					serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap();
				assert_eq!(v["verified"], false);
				for peer in ["runner", "helper", "node_guard", "sandbox", "acp"] {
					assert_eq!(v[peer]["protocol_version"], "1.0.0");
				}
			}
		}
	}
}

#[tokio::test]
async fn bearer_is_required_even_on_localhost() {
	let (addr, _) = start(Auth::Bearer("local-token".into())).await;
	for (token, status) in [("wrong", 401), ("local-token", 200)] {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		stream.write_all(format!("GET /v1/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
		let mut r = String::new();
		stream.read_to_string(&mut r).await.unwrap();
		assert!(r.starts_with(&format!("HTTP/1.1 {status}")), "{r}");
		assert_eq!(status == 401, r.contains("runner_unavailable"), "{r}");
	}
}

#[tokio::test]
async fn a_rejected_body_cannot_be_reused_as_the_next_request() {
	let (addr, _) = start(Auth::Bearer("local-token".into())).await;
	for (token, status, sent) in [("wrong", 401, 0), ("local-token", 413, (2 << 20) + 1)] {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		// Leave the tail unsent and request HTTP/1.1 persistence. The refusal
		// and EOF must arrive without the client completing the request.
		let request = format!(
			"{TASK}/commands/submit HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: 3145728\r\n\r\n"
		);
		stream.write_all(request.as_bytes()).await.unwrap();
		if sent != 0 {
			let _ = stream.write_all(&vec![b' '; sent]).await;
		}
		let mut response = String::new();
		timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
			.await
			.unwrap()
			.unwrap();
		assert!(
			response.starts_with(&format!("HTTP/1.1 {status}")),
			"{response}"
		);
		assert!(
			response
				.to_ascii_lowercase()
				.contains("\r\nconnection: close\r\n"),
			"{response}"
		);
	}
}
