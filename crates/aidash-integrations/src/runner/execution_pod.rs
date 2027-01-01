//! Each Pod and Scratch Space belongs to a single Run or disposable isolated session.
//! The v3 Runner still expects a task envelope, with the execution generation on its fence.
use super::{MAX_RUNNER_RESPONSE_BYTES, RunnerHttp, refusal};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::tools::{SessionScope, TrialPlace},
	upstream::Service,
};
use aidash_domain::{ForbiddenReason, PodNeeds, RuntimeKind, scratch::execution_pod::PodCapacity};
use aidash_runner_protocol::{
	task::{BackgroundEnded, OperationRequest, Released, Stopped, Usage},
	*,
};
use chrono::{DateTime, Utc};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{num::NonZeroU64, time::Duration};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
#[error("Runner did not answer {route} within {seconds} seconds")]
pub struct RunnerTimeout {
	pub route: String,
	pub seconds: u64,
}

/// Issued from the server's authoritative row immediately before each request.
/// The Runner's layer, allocation and guest directory are private to this Run.
#[derive(Clone, Copy)]
pub struct PodLease {
	pub scope: SessionScope,
	pub pod_id: Uuid,
	pub pod_generation: NonZeroU64,
	pub capacity: PodCapacity,
	pub expires_at: DateTime<Utc>,
}

impl PodLease {
	fn envelope(&self, path: &str, body: &Value) -> Result<(String, Value)> {
		let id = self.scope.id();
		let place = match self.scope.place() {
			TrialPlace::Tenant(tenant) => tenant.get(),
			TrialPlace::Workspace(workspace) => workspace.get(),
		};
		let (task_id, generation) = match self.scope {
			SessionScope::Run(auth) => (auth.task_id.get(), auth.generation.get() as u64),
			SessionScope::Trial { .. } => (id, 1),
		};
		if id.is_nil()
			|| place.is_nil()
			|| task_id.is_nil()
			|| self.pod_id.is_nil()
			|| generation == 0
			|| body.get("duty_thread_id").is_some()
			|| self.pod_generation.get() > i64::MAX as u64
			|| ["scratch_space_id", "run_id"]
				.iter()
				.any(|name| body.get(name).is_some_and(|value| value != &json!(id)))
			|| body.get("node").is_some_and(|value| value != &json!(place))
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		let now = Utc::now().timestamp();
		let deadline = self.expires_at.timestamp().min(now + 30);
		if deadline <= now {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		let placement = task::Placement {
			fence: task::Fence {
				pod_id: self.pod_id,
				pod_generation: self.pod_generation.get(),
				task_id,
				task_generation: generation,
			},
			scratch_space_id: id,
			layer_id: id,
			capacity: task::Capacity {
				cpu_millis: self.capacity.cpu_millis,
				memory_bytes: self.capacity.memory_bytes,
				storage_bytes: self.capacity.storage_bytes,
			},
			// The wire requires the digest of an empty tree. Never import another Run.
			base_manifest: aidash_domain::digest::raw_hex_sha256(b"{}"),
			manifest_bytes: 2,
			patch: None,
			inherited: None,
		};
		let request = task::TaskRequest {
			placement,
			lease_expires_at: deadline,
			confirmed_layer_owner: None,
			request: body,
		};
		Ok((
			format!("/v3/tasks/{task_id}/{}", path.trim_start_matches("/v2/")),
			serde_json::to_value(request)?,
		))
	}
}

pub struct ExecutionPod<'a> {
	runner: &'a RunnerHttp,
	lease: &'a PodLease,
}

impl RunnerHttp {
	pub fn pod<'a>(&'a self, lease: &'a PodLease) -> ExecutionPod<'a> {
		ExecutionPod {
			runner: self,
			lease,
		}
	}
}

/// How long a stop waits for the Runner to show the process ended.
const STOP_CONFIRMATION: Duration = Duration::from_secs(15);
const STOP_POLL: Duration = Duration::from_millis(300);

fn pod_timeout(path: &str, body: &Value) -> Duration {
	let seconds = match path {
		// The preview start waits 60 s.
		"/v2/previews/start" => 75,
		// The stdio process starts within a 300 s window.
		"/v2/mcp/start" => 315,
		// The Runner gives the exchange timeout + 10 s.
		"/v2/mcp/call" => body
			.get("timeout_seconds")
			.and_then(Value::as_u64)
			.unwrap_or(0)
			.saturating_add(15),
		// Starting a browser prepares a display and Chromium; a call may wait 30 s on a page.
		"/v2/browser/start" => 120,
		"/v2/browser/call" => 180,
		"/v2/browser/state" | "/v2/browser/stop" => 60,
		// These routes share the 60 s stop loop.
		"/v2/runs/stop" | "/v2/mcp/stop_run" | "/v2/runs/stop_sessions" | "/v2/python/stop" => 75,
		script::STOP_PATH => 75,
		// Python start/cell cover Kubernetes lookup via kube().
		"/v2/python/start" | "/v2/python/cell" => 60,
		"/v2/pods/suspend" => 30,
		"/v2/pods/renew" => 15,
		// Pod creation includes the 1800 s readiness wait (ADR 0113).
		"/v2/layer/checkpoint" | "/v2/files/usage" => 1900,
		path if path.starts_with("/v2/pods/") => 1900,
		// The default covers the 45 s kube() deadline.
		_ => 60,
	};
	Duration::from_secs(seconds)
}

/// Streaming archive response holding an exclusive borrow of [`aidash_application::OutsideTx`]
/// until consumption completes or the stream is dropped (ADR 0234).
///
/// ```compile_fail,E0499
/// use aidash_application::{OutsideTx};
/// use aidash_integrations::runner::{ExecutionPod, SnapshotStream};
/// async fn bad(
///     runner: &ExecutionPod<'_>,
///     outside: &mut OutsideTx,
/// ) {
///     let stream: SnapshotStream<'_> = runner.snapshot_stream(outside, "claim").await.unwrap();
///     outside.exclusive(async || {}).await;
///     drop(stream);
/// }
/// ```
pub struct SnapshotStream<'a> {
	workspace_id: aidash_domain::WorkspaceId,
	reader: aidash_application::ports::blob_store::BlobReader,
	outside: &'a mut aidash_application::OutsideTx,
}

impl SnapshotStream<'_> {
	/// Upload the whole archive to a temporary object. The upload holds the
	/// capability that the stream borrows, so no transaction opens before the
	/// Runner's answer is read or dropped.
	pub async fn stage_into<B: aidash_application::ports::blob_store::BlobStore + ?Sized>(
		self,
		blobs: &B,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		use aidash_application::ports::blob_store::FencedBlobs as _;
		blobs
			.stage_stream(self.outside, self.workspace_id, self.reader)
			.await
	}
}

impl tokio::io::AsyncRead for SnapshotStream<'_> {
	fn poll_read(
		self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &mut tokio::io::ReadBuf<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		let this = self.get_mut();
		if let Err(refusal) = this.outside.require_disposed("SnapshotStream::poll_read") {
			return std::task::Poll::Ready(Err(std::io::Error::other(refusal)));
		}
		this.outside
			.assert_current_task("SnapshotStream::poll_read");
		std::pin::Pin::new(&mut this.reader).poll_read(cx, buf)
	}
}

impl ExecutionPod<'_> {
	pub fn run_id(&self) -> Uuid {
		self.lease.scope.id()
	}

	async fn pod_call<T: DeserializeOwned>(
		&self,
		outside: &mut OutsideTx,
		path: &str,
		body: &impl Serialize,
	) -> Result<T> {
		let body = serde_json::to_value(body)?;
		let (route, request_body) = self.lease.envelope(path, &body)?;
		let deadline = pod_timeout(path, &body);
		let span = tracing::info_span!("runner.call", route, run_id = %self.run_id(), pod_id = %self.lease.pod_id);
		tracing::Instrument::instrument(
			outside.exclusive(async || {
				let trace = crate::telemetry::traceparent();
				let client = self.runner.tls.client(&self.runner.endpoint).await?;
				let mut request = client.post(format!(
					"{}{route}",
					self.runner.endpoint.trim_end_matches('/')
				));
				if let Some(trace) = &trace {
					request = request.header("traceparent", &trace.header);
				}
				let (status, value) = tokio::time::timeout(deadline, async {
					let response = request
						.json(&request_body)
						.send()
						.await
						.map_err(crate::http_error)?;
					Ok::<_, Error>((
						response.status(),
						crate::response::json::<Value>(response, MAX_RUNNER_RESPONSE_BYTES).await?,
					))
				})
				.await
				.map_err(|_| {
					Error::Port(Box::new(RunnerTimeout {
						route: route.clone(),
						seconds: deadline.as_secs(),
					}))
				})??;
				if !status.is_success() {
					return Err(refusal(&route, status.as_u16(), &value, trace));
				}
				serde_json::from_value(value)
					.map_err(|error| Error::upstream(Service::Runner, "decode Pod response", error))
			}),
			span,
		)
		.await
	}

	pub async fn ensure(
		&self,
		outside: &mut OutsideTx,
		image: &str,
		slots: u32,
		claim_uid: Option<String>,
		tenant_id: &str,
	) -> Result<PodReceipt> {
		self.ensure_with_needs(
			outside,
			image,
			slots,
			claim_uid,
			&PodNeeds::default(),
			tenant_id,
		)
		.await
	}

	pub async fn ensure_with_needs(
		&self,
		outside: &mut OutsideTx,
		image: &str,
		slots: u32,
		claim_uid: Option<String>,
		needs: &PodNeeds,
		tenant_id: &str,
	) -> Result<PodReceipt> {
		let tenant_id = tenant_id.trim();
		if tenant_id.is_empty() {
			return Err(Error::Invalid("missing tenant_id for Execution Pod".into()));
		}
		let capacity = self.lease.capacity;
		let runtime = match needs.runtime {
			RuntimeKind::Gvisor => task::RuntimeKind::Gvisor,
			RuntimeKind::MicroVm => task::RuntimeKind::MicroVm,
		};
		let accelerators = needs
			.accelerators
			.iter()
			.map(|req| task::AcceleratorRequest {
				resource: req.resource.clone(),
				count: req.count,
			})
			.collect();
		let settings = task::EnsurePod {
			scratch_space_id: self.run_id().to_string(),
			image: image.into(),
			command_slots: slots,
			cpu: capacity.cpu_millis.div_ceil(1000),
			cpu_millis: Some(capacity.cpu_millis),
			memory_bytes: capacity.memory_bytes,
			capacity_bytes: capacity.storage_bytes,
			docker_enabled: false,
			runtime,
			accelerators,
			tenant_id: Some(tenant_id.to_owned()),
			task_reservation: None,
			incarnation: Some(task::Incarnation {
				pod_generation: self.lease.pod_generation.get(),
				task_generation: match self.lease.scope {
					SessionScope::Run(auth) => auth.generation.get() as u64,
					SessionScope::Trial { .. } => 1,
				},
				fresh: claim_uid.is_none(),
				claim_uid: claim_uid.clone(),
				restore: None,
			}),
		};
		let receipt: PodReceipt = self.pod_call(outside, "/v2/pods/ensure", &settings).await?;
		if receipt.protocol != "aidash-runner/3"
			|| receipt.pod_uid.trim().is_empty()
			|| receipt.node.trim().is_empty()
			|| (claim_uid.is_some() && receipt.claim_uid != claim_uid)
		{
			return Err(Error::upstream(
				Service::Runner,
				"ensure Pod",
				"unexpected Pod or protocol",
			));
		}
		Ok(receipt)
	}

	/// Terminate every guest process in the Pod and fence new starts/writes while keeping the volume.
	pub async fn suspend(&self, outside: &mut OutsideTx) -> Result<task::PodSuspended> {
		self.pod_call(
			outside,
			"/v2/pods/suspend",
			&task::SuspendPod {
				scratch_space_id: self.run_id(),
				pod_generation: self.lease.pod_generation.get(),
				run_id: self.run_id(),
			},
		)
		.await
	}

	/// Extend the Pod's execution lease while the Worker still holds the Run.
	pub async fn renew(&self, outside: &mut OutsideTx) -> Result<task::PodRenewed> {
		self.pod_call(
			outside,
			"/v2/pods/renew",
			&task::RenewPod {
				scratch_space_id: self.run_id(),
				pod_generation: self.lease.pod_generation.get(),
			},
		)
		.await
	}

	pub async fn snapshot_stream<'a>(
		&self,
		outside: &'a mut OutsideTx,
		claim_uid: &str,
	) -> Result<SnapshotStream<'a>> {
		use futures_util::TryStreamExt as _;
		let SessionScope::Run(auth) = self.lease.scope else {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		};
		let generation = auth.generation.get() as u64;
		let body = task::SnapshotRequest::Layer {
			checkpoint: task::Checkpoint::Final(generation),
			claim_uid: Some(claim_uid.into()),
			task_generation: generation,
			versions: task::Versions {
				base: None,
				inherited: None,
			},
		};
		let (route, body) = self
			.lease
			.envelope("/v2/layer/checkpoint", &serde_json::to_value(body)?)?;
		let response = outside
			.exclusive(async || {
				let client = self.runner.tls.client(&self.runner.endpoint).await?;
				let trace = crate::telemetry::traceparent();
				let mut request = client.post(format!(
					"{}{route}",
					self.runner.endpoint.trim_end_matches('/')
				));
				if let Some(trace) = &trace {
					request = request.header("traceparent", &trace.header);
				}
				let limit = pod_timeout("/v2/layer/checkpoint", &body);
				let response = tokio::time::timeout(limit, request.json(&body).send())
					.await
					.map_err(|_| {
						Error::Port(Box::new(RunnerTimeout {
							route: route.clone(),
							seconds: limit.as_secs(),
						}))
					})?
					.map_err(crate::http_error)?;
				let status = response.status();
				if !status.is_success() {
					let value = crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
					return Err(refusal(&route, status.as_u16(), &value, trace));
				}
				Ok(response)
			})
			.await?;
		let stream = response.bytes_stream().map_err(std::io::Error::other);
		Ok(SnapshotStream {
			workspace_id: auth.workspace_id,
			reader: Box::pin(tokio_util::io::StreamReader::new(stream)),
			outside,
		})
	}

	pub async fn release(&self, outside: &mut OutsideTx, claim_uid: Option<String>) -> Result<()> {
		let generation = match self.lease.scope {
			SessionScope::Run(auth) => auth.generation.get() as u64,
			SessionScope::Trial { .. } => 1,
		};
		let receipt: Released = self
			.pod_call(
				outside,
				"/v2/layer/release",
				&task::LayerRelease {
					scratch_space_id: self.run_id(),
					claim_uid,
					task_generation: generation,
				},
			)
			.await?;
		if receipt.gone == receipt.released {
			return Err(Error::upstream(
				Service::Runner,
				"release Pod",
				"unconfirmed volume release",
			));
		}
		Ok(())
	}
	/// Read the byte stream from the Pod assigned to this Run.
	pub async fn change_log_for_run(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run: uuid::Uuid,
		offset: u64,
		limit: u32,
	) -> Result<task::ChangeLog> {
		self.pod_call(
			outside,
			"/v2/changes",
			&json!({"scratch_space_id":scratch_space_id,"run_id":run,"offset":offset,"limit":limit}),
		)
		.await
	}

	/// Allocated bytes of the admitted Scratch Space volume, while its Pod is running.
	pub async fn scratch_bytes(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: uuid::Uuid,
	) -> Result<u64> {
		let usage: Usage = self
			.pod_call(
				outside,
				"/v2/files/usage",
				&json!({ "scratch_space_id": scratch_space_id }),
			)
			.await?;
		Ok(usage.bytes)
	}

	/// Ask for proof that an adopted Background process can no longer run.
	pub async fn background_ended(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
		operation_id: &str,
		pod_uid: Option<&str>,
	) -> Result<bool> {
		let evidence: BackgroundEnded = self
			.pod_call(
				outside,
				"/v2/background/ended",
				&json!({
					"scratch_space_id": scratch_space_id, "run_id": run_id,
					"operation_id": operation_id, "pod_uid": pod_uid,
				}),
			)
			.await?;
		Ok(evidence.ended)
	}

	/// Fence future starts and wait for this Run's Python and stdio sessions to stop.
	pub async fn stop_sessions(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()> {
		let _: Stopped = self
			.pod_call(
				outside,
				"/v2/runs/stop_sessions",
				&json!({
					"scratch_space_id": scratch_space_id, "run_id": run_id,
				}),
			)
			.await?;
		Ok(())
	}

	/// Stop a Background process through `path` and wait until the Runner shows
	/// it ended: a stop route answers `stopping` as soon as it signals the
	/// process, and a caller that took that as the end would drop the process's
	/// state (a preview's hold, a plugin's data) while it may still run.
	async fn stop_confirmed(
		&self,
		outside: &mut OutsideTx,
		path: &str,
		operation_id: &str,
	) -> Result<()> {
		let mut reply: CommandResult = self
			.pod_call(
				outside,
				path,
				&OperationRequest {
					operation_id: operation_id.to_owned(),
				},
			)
			.await?;
		let deadline = tokio::time::Instant::now() + STOP_CONFIRMATION;
		loop {
			// `failed` ends the command only once the Runner has no stop pending.
			let ended = match reply.status.as_str() {
				"completed" | "stopped" | "cancelled" | "timed_out" => true,
				"failed" => reply.stop_pending != Some(true),
				_ => false,
			};
			if reply.operation_id != operation_id {
				return Err(Error::Conflict(
					"Runner answered a different command".into(),
				));
			}
			if ended {
				return Ok(());
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(Error::upstream(
					Service::Runner,
					"stop process",
					"termination unconfirmed",
				));
			}
			tokio::time::sleep(STOP_POLL).await;
			reply = self.result(outside, operation_id).await?;
		}
	}
	async fn pod_effect(
		&self,
		outside: &mut OutsideTx,
		path: &str,
		body: &Value,
		field: &str,
	) -> Result<()> {
		let value: Value = self.pod_call(outside, path, body).await?;
		if value[field] != true
			&& !(matches!(path, "/v2/pods/delete" | "/v2/pods/stop") && value["gone"] == true)
		{
			return Err(Error::upstream(
				Service::Runner,
				"call Runner",
				format!("Runner did not confirm {field}"),
			));
		}
		Ok(())
	}
	pub async fn execute(
		&self,
		outside: &mut OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult> {
		self.pod_call(outside, "/v2/commands/submit", request).await
	}
	pub async fn result(
		&self,
		outside: &mut OutsideTx,
		operation_id: &str,
	) -> Result<CommandResult> {
		self.pod_call(
			outside,
			"/v2/commands/result",
			&OperationRequest {
				operation_id: operation_id.to_owned(),
			},
		)
		.await
	}
	pub async fn refuse_command(
		&self,
		outside: &mut OutsideTx,
		operation_id: &str,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<CommandRefusal> {
		self.pod_call(
			outside,
			"/v2/commands/refuse",
			&json!({"operation_id":operation_id,"scratch_space_id":scratch_space_id,"run_id":run_id}),
		)
		.await
	}
	pub(crate) async fn script_run(
		&self,
		outside: &mut OutsideTx,
		request: &script::ScriptRun,
	) -> Result<script::ScriptReceipt> {
		self.pod_call(outside, script::RUN_PATH, request).await
	}
	pub(crate) async fn script_stop(
		&self,
		outside: &mut OutsideTx,
		request: &script::ScriptStop,
	) -> Result<script::ScriptReceipt> {
		self.pod_call(outside, script::STOP_PATH, request).await
	}
	pub async fn cancel_waiting(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/runs/cancel",
			&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			"cancelled_waiting",
		)
		.await
	}
	pub async fn stop_command(
		&self,
		outside: &mut OutsideTx,
		operation_id: &str,
	) -> Result<CommandResult> {
		self.pod_call(
			outside,
			"/v2/commands/stop",
			&OperationRequest {
				operation_id: operation_id.to_owned(),
			},
		)
		.await
	}
	pub async fn backgrounds(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
	) -> Result<BackgroundProcesses> {
		self.pod_call(
			outside,
			"/v2/background/list",
			&json!({"scratch_space_id":scratch_space_id}),
		)
		.await
	}
	pub async fn stop_background(
		&self,
		outside: &mut OutsideTx,
		operation_id: &str,
	) -> Result<CommandResult> {
		self.pod_call(
			outside,
			"/v2/background/stop",
			&OperationRequest {
				operation_id: operation_id.to_owned(),
			},
		)
		.await
	}
	pub async fn python_start(
		&self,
		outside: &mut OutsideTx,
		request: &PythonStartRequest,
	) -> Result<PythonSession> {
		self.pod_call(outside, "/v2/python/start", request).await
	}
	pub async fn stop_run(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
		reason: RunStopReason,
	) -> Result<Vec<String>> {
		let result: Stopped = self
			.pod_call(
				outside,
				"/v2/runs/stop",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id,"reason":reason}),
			)
			.await?;
		Ok(result.stopped)
	}
	pub async fn background_log(
		&self,
		outside: &mut OutsideTx,
		request: &LogRequest,
	) -> Result<LogChunk> {
		self.pod_call(outside, "/v2/background/log", request).await
	}
	pub async fn file_read(
		&self,
		outside: &mut OutsideTx,
		request: &FileReadRequest,
	) -> Result<FileChunk> {
		self.pod_call(outside, "/v2/files/read", request).await
	}
	pub async fn file_search(
		&self,
		outside: &mut OutsideTx,
		request: &FileSearchRequest,
	) -> Result<FileSearchResult> {
		self.pod_call(outside, "/v2/files/search", request).await
	}
	pub async fn file_patch(
		&self,
		outside: &mut OutsideTx,
		request: &FilePatchRequest,
	) -> Result<FilePatchResult> {
		self.pod_call(outside, "/v2/files/patch", request).await
	}
	pub async fn file_write(
		&self,
		outside: &mut OutsideTx,
		request: &FileWriteRequest,
	) -> Result<FileWriteResult> {
		self.pod_call(outside, "/v2/files/write", request).await
	}
	pub async fn file_manifest(
		&self,
		outside: &mut OutsideTx,
		request: &FileManifestRequest,
	) -> Result<FileManifestResult> {
		self.pod_call(outside, "/v2/files/manifest", request).await
	}
	pub async fn preview_start(
		&self,
		outside: &mut OutsideTx,
		request: &PreviewStartRequest,
	) -> Result<PreviewTarget> {
		self.pod_call(outside, "/v2/previews/start", request).await
	}
	pub async fn mcp_start(
		&self,
		outside: &mut OutsideTx,
		request: &McpStartRequest,
	) -> Result<McpSession> {
		self.pod_call(outside, "/v2/mcp/start", request).await
	}
	pub async fn mcp_call(
		&self,
		outside: &mut OutsideTx,
		request: &McpCallRequest,
	) -> Result<McpCallResult> {
		self.pod_call(outside, "/v2/mcp/call", request).await
	}
	pub async fn preview_stop(&self, outside: &mut OutsideTx, operation_id: &str) -> Result<()> {
		self.stop_confirmed(outside, "/v2/previews/stop", operation_id)
			.await
	}
	pub async fn mcp_stop(&self, outside: &mut OutsideTx, operation_id: &str) -> Result<()> {
		self.stop_confirmed(outside, "/v2/mcp/stop", operation_id)
			.await
	}
	pub async fn mcp_stop_run(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()> {
		let _: Value = self
			.pod_call(
				outside,
				"/v2/mcp/stop_run",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			)
			.await?;
		Ok(())
	}
	pub async fn browser_start(
		&self,
		outside: &mut OutsideTx,
		request: &BrowserStartRequest,
	) -> Result<BrowserStarted> {
		self.pod_call(outside, "/v2/browser/start", request).await
	}
	pub async fn browser_address(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<String> {
		let answered: Value = self
			.pod_call(
				outside,
				"/v2/browser/address",
				&json!({"scratch_space_id": scratch_space_id, "run_id": run_id}),
			)
			.await?;
		answered
			.get("address")
			.and_then(Value::as_str)
			.map(str::to_owned)
			.ok_or_else(|| {
				Error::upstream(
					Service::Runner,
					"call Runner",
					"the Runner returned no browser address",
				)
			})
	}
	pub async fn browser_call(
		&self,
		outside: &mut OutsideTx,
		request: &BrowserCallRequest,
	) -> Result<BrowserCallResult> {
		self.pod_call(outside, "/v2/browser/call", request).await
	}
	pub async fn browser_state(
		&self,
		outside: &mut OutsideTx,
		run_id: &str,
	) -> Result<BrowserState> {
		self.pod_call(outside, "/v2/browser/state", &json!({"run_id": run_id}))
			.await
	}
	pub async fn browser_stop(
		&self,
		outside: &mut OutsideTx,
		run_id: &str,
	) -> Result<BrowserStopped> {
		self.pod_call(outside, "/v2/browser/stop", &json!({"run_id": run_id}))
			.await
	}
	pub async fn python_cell(
		&self,
		outside: &mut OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult> {
		self.pod_call(outside, "/v2/python/cell", request).await
	}
	pub async fn python_stop(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()> {
		let _: Value = self
			.pod_call(
				outside,
				"/v2/python/stop",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			)
			.await?;
		Ok(())
	}
	pub async fn change_log(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		offset: u64,
		limit: u32,
	) -> Result<task::ChangeLog> {
		self.pod_call(
			outside,
			"/v2/changes",
			&json!({"scratch_space_id":scratch_space_id,"offset":offset,"limit":limit}),
		)
		.await
	}
	pub async fn viewer_heartbeat(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		viewer_id: &str,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/viewers/heartbeat",
			&json!({"scratch_space_id":scratch_space_id,"viewer_id":viewer_id}),
			"active",
		)
		.await
	}
	pub async fn stop(&self, outside: &mut OutsideTx, scratch_space_id: &str) -> Result<()> {
		self.stop_with_reason(outside, scratch_space_id, Some("stopped"))
			.await
	}
	pub async fn stop_with_reason(
		&self,
		outside: &mut OutsideTx,
		scratch_space_id: &str,
		reason: Option<&str>,
	) -> Result<()> {
		let reason = reason
			.map(str::trim)
			.filter(|r| !r.is_empty())
			.unwrap_or("stopped");
		let body = json!({
			"scratch_space_id": scratch_space_id,
			"pod_generation": self.lease.pod_generation,
			"reason": reason,
		});
		self.pod_effect(outside, "/v2/pods/stop", &body, "stopped")
			.await
	}
	/// End what is left of this Run's Pods up to the generation `through`, in one request.
	pub async fn retire(&self, outside: &mut OutsideTx, through: NonZeroU64) -> Result<()> {
		self.retire_with_reason(outside, through, Some("replaced"))
			.await
	}
	pub async fn retire_with_reason(
		&self,
		outside: &mut OutsideTx,
		through: NonZeroU64,
		reason: Option<&str>,
	) -> Result<()> {
		let reason = reason
			.map(str::trim)
			.filter(|r| !r.is_empty())
			.unwrap_or("replaced")
			.to_owned();
		let retired: task::PodsRetired = self
			.pod_call(
				outside,
				"/v2/pods/retire",
				&task::RetirePods {
					scratch_space_id: self.run_id(),
					through_generation: through.get(),
					reason,
				},
			)
			.await?;
		tracing::debug!(run_id = %self.run_id(), stopped = ?retired.stopped, "retired Pods");
		Ok(())
	}
	pub async fn delete(&self, outside: &mut OutsideTx, scratch_space_id: &str) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/pods/delete",
			&json!({
				"scratch_space_id": scratch_space_id,
				"pod_generation": self.lease.pod_generation,
				"reason": "deleted",
			}),
			"deleted",
		)
		.await
	}
}
#[cfg(test)]
mod timeout_tests {
	use super::*;

	#[test]
	fn each_pod_route_uses_its_required_wait_limit() {
		for (path, body, seconds) in [
			("/v2/previews/start", json!({}), 75),
			("/v2/mcp/start", json!({}), 315),
			("/v2/mcp/call", json!({"timeout_seconds": 42}), 57),
			("/v2/mcp/call", json!({"timeout_seconds": 0}), 15),
			("/v2/runs/stop", json!({}), 75),
			("/v2/mcp/stop_run", json!({}), 75),
			("/v2/runs/stop_sessions", json!({}), 75),
			("/v2/python/start", json!({}), 60),
			("/v2/python/cell", json!({}), 60),
			("/v2/python/stop", json!({}), 75),
			("/v2/commands/submit", json!({}), 60),
			("/v2/commands/refuse", json!({}), 60),
			("/v2/pods/ensure", json!({}), 1900),
		] {
			assert_eq!(
				pod_timeout(path, &body),
				Duration::from_secs(seconds),
				"{path}"
			);
		}
	}
}

#[cfg(test)]
mod contracts;
