use super::{MAX_RUNNER_RESPONSE_BYTES, RunnerHttp};
use aidash_application::ports::capabilities::execution_pod::*;
use aidash_application::upstream::Service;
use aidash_runner_protocol::task::{
	BackgroundEnded, OperationRequest, Released, Stopped, ThreadWipe, ThreadWipePrecondition,
	ThreadWipeProbe, Usage,
};
use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;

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
		// Pod creation includes the 1800 s readiness wait (ADR 0113).
		"/v2/layer/checkpoint" | "/v2/layer/prune" | "/v2/files/usage" => 1900,
		path if path.starts_with("/v2/pods/") => 1900,
		// The default covers the 45 s kube() deadline.
		_ => 60,
	};
	Duration::from_secs(seconds)
}

/// The typed error of a Runner refusal.
fn refusal(
	path: &str,
	status: u16,
	value: &Value,
	fence: &aidash_domain::scratch::execution_pod::ExecutionFence,
	trace: Option<crate::telemetry::TraceParent>,
) -> ExecutionPodError {
	let code = value
		.get("code")
		.and_then(Value::as_str)
		.unwrap_or("invalid_error_response");
	let message = value
		.get("message")
		.and_then(Value::as_str)
		.unwrap_or("Runner returned an invalid error response");
	tracing::Span::current().record("status", status);
	let call = RunnerCall {
		route: path.to_owned(),
		status,
		task_id: Some(fence.task_id.to_string()),
		pod_id: Some(fence.pod_id.to_string()),
		pod_generation: Some(fence.pod_generation.get()),
		task_generation: Some(fence.task_generation.get()),
		trace_id: trace.map(|trace| trace.trace_id),
		detail: value
			.get("detail")
			.filter(|detail| !detail.is_null())
			.cloned(),
	};
	tracing::debug!(code, %call, "Runner refused a request");
	ExecutionPodError::Remote {
		code: code.into(),
		message: message.into(),
		call: Some(Box::new(call)),
	}
}

/// Whether the Runner may have refused an ensure because staged files are gone:
/// it names a missing one with this code. A refusal made in this process, such
/// as the wait for the first claim, says nothing about the Runner's files.
fn may_lack_space_base(error: &ExecutionPodError) -> bool {
	matches!(
		error,
		ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::PodUnavailable,
			call: Some(_),
			..
		}
	)
}

fn confirmed(path: &str, field: &str, reply: &Value) -> bool {
	reply[field] == true
		|| (matches!(path, "/v2/pods/delete" | "/v2/pods/stop") && reply["gone"] == true)
}

fn aggregate(path: &str, mut replies: Vec<Value>) -> Result<Value> {
	if replies.len() == 1 {
		return Ok(replies.pop().unwrap());
	}
	let field = match path {
		"/v2/pods/delete" => "deleted",
		"/v2/files/clear-thread" => "cleared",
		"/v2/pods/stop" => "stopped",
		"/v2/runs/cancel" => "cancelled_waiting",
		"/v2/background/ended" => "ended",
		"/v2/runs/stop" | "/v2/runs/stop_sessions" | "/v2/mcp/stop_run" => {
			let mut stopped = Vec::new();
			for reply in replies {
				stopped.extend(
					reply["stopped"]
						.as_array()
						.ok_or_else(|| {
							aidash_application::Error::upstream(
								Service::Runner,
								"call Runner",
								"missing stop confirmations",
							)
						})?
						.iter()
						.cloned(),
				);
			}
			return Ok(json!({"stopped":stopped}));
		}
		"/v2/files/usage" => {
			let mut total = 0u64;
			for reply in replies {
				total = total
					.checked_add(reply["bytes"].as_u64().ok_or_else(|| {
						aidash_application::Error::upstream(
							Service::Runner,
							"call Runner",
							"missing usage",
						)
					})?)
					.ok_or_else(|| aidash_application::Error::Invalid("usage overflow".into()))?;
			}
			return Ok(json!({"bytes":total}));
		}
		_ => {
			return Err(aidash_application::Error::Conflict(
				"a single assigned Task Pod is required".into(),
			)
			.into());
		}
	};
	// No Task Pod answered, so nothing proves a Background process ended.
	if field == "ended" && replies.is_empty() {
		return Ok(json!({"ended": false}));
	}
	Ok(json!({(field):replies.iter().all(|r| confirmed(path, field, r))}))
}

/// Streaming archive response holding an exclusive borrow of [`aidash_application::OutsideTx`]
/// until consumption completes or the stream is dropped (ADR 0234).
///
/// ```compile_fail,E0499
/// use aidash_application::{OutsideTx, scratch::space_base::TaskPlacement};
/// use aidash_integrations::runner::{RunnerHttp, SnapshotStream};
/// async fn bad(
///     runner: &RunnerHttp,
///     outside: &mut OutsideTx,
///     body: &serde_json::Value,
///     placement: &TaskPlacement,
/// ) {
///     let stream: SnapshotStream<'_> = runner.snapshot_stream(outside, body, placement).await.unwrap();
///     outside.exclusive(async || {}).await;
///     drop(stream);
/// }
/// ```
pub struct SnapshotStream<'a> {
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
		tenant: &str,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		use aidash_application::ports::blob_store::FencedBlobs as _;
		blobs.stage_stream(self.outside, tenant, self.reader).await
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

impl RunnerHttp {
	/// Read the byte stream from the Task Pod assigned to this Run.
	pub async fn change_log_for_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scratch_space_id: &str,
		run: uuid::Uuid,
		offset: u64,
		limit: u32,
	) -> Result<ChangeLogChunk> {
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
		outside: &mut aidash_application::OutsideTx,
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
		outside: &mut aidash_application::OutsideTx,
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
		outside: &mut aidash_application::OutsideTx,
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

	async fn pod_call<T: DeserializeOwned>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &impl Serialize,
	) -> Result<T> {
		let body = serde_json::to_value(body).map_err(aidash_application::Error::from)?;
		let reply = if let Some(bound) = &self.placement {
			self.at_placement(outside, path, &body, &bound.placement)
				.await?
		} else {
			let directory = self.directory.as_ref().ok_or_else(|| {
				aidash_application::Error::Invalid("a Runner call needs a Task Pod".into())
			})?;
			let parse = |value: Option<&Value>| -> Result<Option<uuid::Uuid>> {
				value
					.filter(|v| !v.is_null())
					.map(|v| {
						v.as_str().and_then(|s| s.parse().ok()).ok_or_else(|| {
							aidash_application::Error::Invalid("invalid Task Pod lookup".into())
								.into()
						})
					})
					.transpose()
			};
			let space = parse(
				body.get("scratch_space_id")
					.or_else(|| body.pointer("/settings/scratch_space_id")),
			)?;
			let run = parse(body.get("run_id"))?;
			let op = parse(body.get("operation_id"))?;
			let placements = directory.placements(outside, space, run, op).await?;
			let mut replies = Vec::new();
			for placement in placements {
				replies.push(self.at_placement(outside, path, &body, &placement).await?);
			}
			aggregate(path, replies)?
		};
		serde_json::from_value(reply).map_err(|_| ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::RunnerProtocolMismatch,
			message: format!("Runner response for {path} does not match the expected protocol"),
			call: None,
		})
	}

	async fn at_placement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<Value> {
		let (route, body, deadline, fence) =
			self.placement_request(outside, path, body, binding).await?;
		self.pod_http(outside, &route, &body, deadline, &fence)
			.await
	}

	/// The route, body and wait limit of a call at `binding`'s placement.
	async fn placement_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<(
		String,
		Value,
		Duration,
		aidash_domain::scratch::execution_pod::ExecutionFence,
	)> {
		let deadline = pod_timeout(path, body);
		let mut body = body.clone();
		let fields = body
			.as_object_mut()
			.ok_or_else(|| aidash_application::Error::Invalid("invalid Task Pod request".into()))?;
		if fields
			.get("scratch_space_id")
			.and_then(Value::as_str)
			.is_some_and(|s| s != binding.scratch_space_id.to_string())
		{
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			)
			.into());
		}
		// Ownership comes only from the authoritative directory on this request.
		fields.remove("confirmed_layer_owner");
		if matches!(path, "/v2/pods/delete" | "/v2/pods/stop") {
			fields
				.entry("pod_generation")
				.or_insert_with(|| json!(binding.fence.pod_generation));
		}
		let deadline_at =
			if let Some(directory) = &self.directory {
				let cleanup =
					matches!(
						path,
						"/v2/pods/delete"
							| "/v2/pods/stop" | "/v2/files/clear-status"
							| "/v2/runs/stop" | "/v2/runs/stop_sessions"
							| script::STOP_PATH | "/v2/background/ended"
							| "/v2/layer/checkpoint"
							| "/v2/layer/release" | "/v2/layer/prune"
							| "/v2/layer/prune-chunk"
							| "/v2/files/usage"
					);
				let (expires, claim) = directory.lease(outside, binding, cleanup).await?;
				// Workers hold a placement, which predates the first claim observation.
				// Only the lifecycle command may authorize creating a new volume.
				if path == "/v2/pods/ensure" && !fields.contains_key("pod_generation") {
					let Some(uid) = claim else {
						let refusal = directory.first_start_refusal(outside, binding).await?;
						return Err(refusal.map_or_else(
							|| ExecutionPodError::Remote {
								code: ExecutionPodErrorCode::UnconfirmedLayerVolume,
								message: "Waiting for the Task Layer claim identity".into(),
								call: None,
							},
							|refusal| ExecutionPodError::Remote {
								code: refusal.code,
								message: refusal.message,
								call: refusal.call,
							},
						));
					};
					fields.insert("pod_generation".into(), json!(binding.fence.pod_generation));
					fields.insert(
						"task_generation".into(),
						json!(binding.fence.task_generation),
					);
					fields.insert("claim_uid".into(), json!(uid));
					fields.insert("fresh".into(), json!(false));
				}
				// An ended handed-over Layer is pruned and its replaced Pods are
				// searched with the same confirmed owner (#1710).
				if matches!(
					path,
					"/v2/pods/ensure"
						| "/v2/pods/delete"
						| "/v2/runs/stop" | "/v2/runs/stop_sessions"
						| "/v2/layer/checkpoint"
						| "/v2/layer/quiesce"
						| "/v2/layer/prune"
						| "/v2/layer/prune-chunk"
				) {
					fields.insert(
						"confirmed_layer_owner".into(),
						json!({
							"fence": binding.fence,
							"layer_id": binding.layer_id,
							"scratch_space_id": binding.scratch_space_id,
							"expires_at": expires,
						}),
					);
				}
				expires
			} else {
				(chrono::Utc::now() + chrono::Duration::seconds(30)).timestamp()
			};
		fields.insert("lease_expires_at".into(), json!(deadline_at));
		fields.insert(
			"placement".into(),
			serde_json::to_value(binding).map_err(aidash_application::Error::from)?,
		);
		let route = format!(
			"/v3/tasks/{}/{}",
			binding.fence.task_id,
			path.trim_start_matches("/v2/")
		);
		Ok((route, body, deadline, binding.fence))
	}

	/// One Runner request inside its own `runner.call` span, whose context the
	/// Runner receives as `traceparent` and writes on its log line (#1428).
	async fn pod_http(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &Value,
		deadline: Duration,
		fence: &aidash_domain::scratch::execution_pod::ExecutionFence,
	) -> Result<Value> {
		let span = tracing::info_span!(
			"runner.call",
			route = path,
			task_id = %fence.task_id,
			pod_id = %fence.pod_id,
			pod_generation = fence.pod_generation.get(),
			task_generation = fence.task_generation.get(),
			status = tracing::field::Empty,
		);
		tracing::Instrument::instrument(
			outside.exclusive(async || self.pod_http_in_span(path, body, deadline, fence).await),
			span,
		)
		.await
	}

	async fn pod_http_in_span(
		&self,
		path: &str,
		body: &Value,
		deadline: Duration,
		fence: &aidash_domain::scratch::execution_pod::ExecutionFence,
	) -> Result<Value> {
		let client = self.tls.client(&self.endpoint).await?;

		let trace = crate::telemetry::traceparent();
		let (status, value): (_, Value) = tokio::time::timeout(deadline, async {
			let mut request = client.post(format!("{}{path}", self.endpoint.trim_end_matches('/')));
			if let Some(trace) = &trace {
				request = request.header("traceparent", &trace.header);
			}
			let response = request
				.json(&body)
				.send()
				.await
				.map_err(crate::http_error)?;
			let status = response.status();
			let value = crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
			Ok::<_, aidash_application::Error>((status, value))
		})
		.await
		.map_err(|_| {
			aidash_application::Error::Port(Box::new(RunnerTimeout {
				route: path.to_owned(),
				seconds: deadline.as_secs(),
			}))
		})??;
		if !status.is_success() {
			return Err(refusal(path, status.as_u16(), &value, fence, trace));
		}
		tracing::Span::current().record("status", status.as_u16());
		Ok(value)
	}

	/// A call whose answer is a byte stream, such as a Task Layer snapshot
	/// (#1731): only the response head has a wait limit.
	async fn pod_stream(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &Value,
		deadline: Duration,
		fence: &aidash_domain::scratch::execution_pod::ExecutionFence,
	) -> Result<aidash_application::ports::blob_store::BlobReader> {
		use futures_util::TryStreamExt as _;
		let client = self.tls.client(&self.endpoint).await?;
		let trace = crate::telemetry::traceparent();
		let response = outside
			.exclusive(async || {
				let response = tokio::time::timeout(deadline, async {
					let mut request =
						client.post(format!("{}{path}", self.endpoint.trim_end_matches('/')));
					if let Some(trace) = &trace {
						request = request.header("traceparent", &trace.header);
					}
					request.json(&body).send().await.map_err(crate::http_error)
				})
				.await
				.map_err(|_| {
					aidash_application::Error::Port(Box::new(RunnerTimeout {
						route: path.to_owned(),
						seconds: deadline.as_secs(),
					}))
				})??;
				let status = response.status();
				if !status.is_success() {
					let value = crate::response::json(response, MAX_RUNNER_RESPONSE_BYTES).await?;
					return Err(refusal(path, status.as_u16(), &value, fence, trace));
				}
				Ok(response)
			})
			.await?;
		let stream = response.bytes_stream().map_err(std::io::Error::other);
		Ok(Box::pin(tokio_util::io::StreamReader::new(stream)))
	}
	/// Stop a Background process through `path` and wait until the Runner shows
	/// it ended: a stop route answers `stopping` as soon as it signals the
	/// process, and a caller that took that as the end would drop the process's
	/// state (a preview's hold, a plugin's data) while it may still run.
	async fn stop_confirmed(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
			if ended {
				return Ok(());
			}
			if tokio::time::Instant::now() >= deadline {
				return Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::TerminationUnconfirmed,
					message: format!("the process is still {}", reply.status),
					call: None,
				});
			}
			tokio::time::sleep(STOP_POLL).await;
			reply = self.result(outside, operation_id).await?;
		}
	}
	async fn pod_effect(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &impl Serialize,
		field: &str,
	) -> Result<()> {
		let value: Value = self.pod_call(outside, path, body).await?;
		if !confirmed(path, field, &value) {
			return Err(ExecutionPodError::Transport(
				aidash_application::Error::upstream(
					Service::Runner,
					"call Runner",
					format!("Runner did not confirm {field}"),
				),
			));
		}
		Ok(())
	}
}
#[async_trait]
impl ExecutionPodRuntime for RunnerHttp {
	fn execution_fence(&self) -> Option<aidash_domain::scratch::execution_pod::ExecutionFence> {
		self.placement.as_ref().map(|p| p.placement.fence)
	}

	async fn ensure(
		&self,
		outside: &mut aidash_application::OutsideTx,
		settings: &ExecutionPodSettings,
	) -> Result<PodReceipt> {
		loop {
			match self.try_ensure(outside, settings).await {
				Err(ExecutionPodError::Remote {
					code:
						ExecutionPodErrorCode::NodeCacheFull | ExecutionPodErrorCode::SpaceBaseStaging,
					..
				}) => {
					tokio::time::sleep(Duration::from_secs(2)).await;
				}
				result => return result,
			}
		}
	}

	async fn try_ensure(
		&self,
		outside: &mut aidash_application::OutsideTx,
		settings: &ExecutionPodSettings,
	) -> Result<PodReceipt> {
		let ensure = self.pod_call(outside, "/v2/pods/ensure", settings);
		let receipt: PodReceipt = self.with_space_base(ensure).await?;
		let protocol = "aidash-runner/3";
		if receipt.protocol != protocol {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::RunnerProtocolMismatch,
				message: format!("Waiting for the Runner rollout to support {protocol}"),
				call: None,
			});
		}
		Ok(receipt)
	}
	async fn started(&self, outside: &mut aidash_application::OutsideTx) -> Result<bool> {
		use aidash_application::scratch::space_base::PodStart;
		let (Some(directory), Some(bound)) = (&self.directory, &self.placement) else {
			return Ok(true);
		};
		match directory.pod_start(outside, &bound.placement).await? {
			PodStart::Running => Ok(true),
			PodStart::Starting => Ok(false),
			PodStart::Replaced => Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::StaleGeneration,
				message: "The Task Pod was replaced before it started".into(),
				call: None,
			}),
		}
	}
	async fn execute(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult> {
		self.pod_call(outside, "/v2/commands/submit", request).await
	}
	async fn result(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn refuse_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn script_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &script::ScriptRun,
	) -> Result<script::ScriptReceipt> {
		self.pod_call(outside, script::RUN_PATH, request).await
	}
	async fn script_stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &script::ScriptStop,
	) -> Result<script::ScriptReceipt> {
		self.pod_call(outside, script::STOP_PATH, request).await
	}
	async fn cancel_waiting(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn stop_command(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn backgrounds(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scratch_space_id: &str,
	) -> Result<BackgroundProcesses> {
		self.pod_call(
			outside,
			"/v2/background/list",
			&json!({"scratch_space_id":scratch_space_id}),
		)
		.await
	}
	async fn stop_background(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn python_start(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &PythonStartRequest,
	) -> Result<PythonSession> {
		self.pod_call(outside, "/v2/python/start", request).await
	}
	async fn stop_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn background_log(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &LogRequest,
	) -> Result<LogChunk> {
		self.pod_call(outside, "/v2/background/log", request).await
	}
	async fn file_read(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &FileReadRequest,
	) -> Result<FileChunk> {
		self.pod_call(outside, "/v2/files/read", request).await
	}
	async fn file_search(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &FileSearchRequest,
	) -> Result<FileSearchResult> {
		self.pod_call(outside, "/v2/files/search", request).await
	}
	async fn file_patch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &FilePatchRequest,
	) -> Result<FilePatchResult> {
		self.pod_call(outside, "/v2/files/patch", request).await
	}
	async fn file_write(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &FileWriteRequest,
	) -> Result<FileWriteResult> {
		self.pod_call(outside, "/v2/files/write", request).await
	}
	async fn clear_thread(
		&self,
		outside: &mut aidash_application::OutsideTx,
		settings: &ExecutionPodSettings,
		thread: uuid::Uuid,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/files/clear-thread",
			&json!({"settings":settings,"thread_id":thread}),
			"cleared",
		)
		.await
	}

	async fn file_manifest(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &FileManifestRequest,
	) -> Result<FileManifestResult> {
		self.pod_call(outside, "/v2/files/manifest", request).await
	}
	async fn preview_start(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &PreviewStartRequest,
	) -> Result<PreviewTarget> {
		self.pod_call(outside, "/v2/previews/start", request).await
	}
	async fn mcp_start(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &McpStartRequest,
	) -> Result<McpSession> {
		self.pod_call(outside, "/v2/mcp/start", request).await
	}
	async fn mcp_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &McpCallRequest,
	) -> Result<McpCallResult> {
		self.pod_call(outside, "/v2/mcp/call", request).await
	}
	async fn preview_stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation_id: &str,
	) -> Result<()> {
		self.stop_confirmed(outside, "/v2/previews/stop", operation_id)
			.await
	}
	async fn mcp_stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		operation_id: &str,
	) -> Result<()> {
		self.stop_confirmed(outside, "/v2/mcp/stop", operation_id)
			.await
	}
	async fn mcp_stop_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn browser_start(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &BrowserStartRequest,
	) -> Result<BrowserStarted> {
		self.pod_call(outside, "/v2/browser/start", request).await
	}
	async fn browser_address(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
				aidash_application::Error::upstream(
					Service::Runner,
					"call Runner",
					"the Runner returned no browser address",
				)
				.into()
			})
	}
	async fn browser_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &BrowserCallRequest,
	) -> Result<BrowserCallResult> {
		self.pod_call(outside, "/v2/browser/call", request).await
	}
	async fn browser_state(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run_id: &str,
	) -> Result<BrowserState> {
		self.pod_call(outside, "/v2/browser/state", &json!({"run_id": run_id}))
			.await
	}
	async fn browser_stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run_id: &str,
	) -> Result<BrowserStopped> {
		self.pod_call(outside, "/v2/browser/stop", &json!({"run_id": run_id}))
			.await
	}
	async fn python_cell(
		&self,
		outside: &mut aidash_application::OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult> {
		self.pod_call(outside, "/v2/python/cell", request).await
	}
	async fn python_stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn change_log(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scratch_space_id: &str,
		offset: u64,
		limit: u32,
	) -> Result<ChangeLogChunk> {
		self.pod_call(
			outside,
			"/v2/changes",
			&json!({"scratch_space_id":scratch_space_id,"offset":offset,"limit":limit}),
		)
		.await
	}
	async fn viewer_heartbeat(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
	async fn stop(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scratch_space_id: &str,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/pods/stop",
			&json!({"scratch_space_id":scratch_space_id}),
			"stopped",
		)
		.await
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scratch_space_id: &str,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/pods/delete",
			&json!({"scratch_space_id":scratch_space_id}),
			"deleted",
		)
		.await
	}
}

impl RunnerHttp {
	/// Send `ensure` once the Space Base reached the Runner. The background job
	/// that sends it runs off the processing sweep (ADR 0195); this only reads
	/// the job. When the Runner may have lost the files since, the next ensure
	/// has them checked and sent again.
	async fn with_space_base<T>(&self, ensure: impl Future<Output = Result<T>>) -> Result<T> {
		use super::space_base_staging::{Status, Target, Version, global};
		let Some(bound) = &self.placement else {
			return ensure.await;
		};
		let versions: Vec<Version> = [(
			&bound.placement.base_manifest,
			bound.placement.manifest_bytes,
		)]
		.into_iter()
		.chain(
			[&bound.placement.patch, &bound.placement.inherited]
				.into_iter()
				.flatten()
				.map(|patch| (&patch.digest, patch.manifest_bytes)),
		)
		.map(|(digest, size)| Version {
			digest: digest.clone(),
			size,
		})
		.collect();
		let target = Target {
			endpoint: self.endpoint.clone(),
			tls: self.tls.clone(),
			tenant: bound.tenant.clone(),
			space: bound.placement.scratch_space_id,
			blobs: bound.blobs.clone(),
			directory: self.directory.clone(),
		};
		match global().status(&target, &versions).await? {
			Status::Complete => {}
			Status::Running => {
				return Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::SpaceBaseStaging,
					message: "The Space Base is being sent to the Runner".into(),
					call: None,
				});
			}
			Status::Stalled => {
				return Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
					message: "The Space Base made no progress to the Runner for 90 seconds".into(),
					call: None,
				});
			}
		}
		let answer = ensure.await;
		if answer.as_ref().is_err_and(may_lack_space_base) {
			global().invalidate(&target, &versions);
		}
		answer
	}
}

impl RunnerHttp {
	pub async fn thread_wipe_probe(
		&self,
		outside: &mut aidash_application::OutsideTx,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		thread: uuid::Uuid,
		ticket: &str,
	) -> Result<ThreadWipeProbe> {
		let reply = self
			.at_placement(
				outside,
				"/v2/files/clear-status",
				&json!({"thread_id": thread, "wipe_ticket": ticket, "include_precondition": true}),
				binding,
			)
			.await?;
		serde_json::from_value(reply).map_err(|_| {
			aidash_application::Error::upstream(
				Service::Runner,
				"call Runner",
				"invalid Thread wipe receipt",
			)
			.into()
		})
	}

	pub async fn wipe_thread_layer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		settings: &ExecutionPodSettings,
		thread: uuid::Uuid,
		ticket: &str,
		expected: &ThreadWipePrecondition,
	) -> Result<()> {
		self.pod_effect(
			outside,
			"/v2/files/clear-thread",
			&json!({
				"settings": settings, "thread_id": thread,
				"wipe_ticket": ThreadWipe { ticket: ticket.to_owned(), expected: expected.clone() },
			}),
			"cleared",
		)
		.await
	}

	/// A missing volume still needs preservation and a second check.
	pub async fn prune_layer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		receipt: &Value,
	) -> Result<bool> {
		use base64::{Engine as _, engine::general_purpose::STANDARD};
		use sha2::{Digest as _, Sha256};
		let bytes = serde_json::to_vec(receipt).map_err(aidash_application::Error::from)?;
		let digest = format!("{:x}", Sha256::digest(&bytes));
		let mut offset = 0;
		for chunk in bytes.chunks(1 << 20).chain(std::iter::once(&[][..])) {
			self.at_placement(outside, "/v2/layer/prune-chunk",
                &json!({"digest": digest, "offset":offset, "data":STANDARD.encode(chunk),"complete":chunk.is_empty()}),binding).await?;
			offset += chunk.len();
		}
		match self
			.at_placement(
				outside,
				"/v2/layer/prune",
				&json!({"digest": digest}),
				binding,
			)
			.await
		{
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::LayerGone,
				..
			}) => Ok(false),
			result => result.map(|_| true),
		}
	}

	pub async fn quiesce_layer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<bool> {
		let reply = self
			.at_placement(outside, "/v2/layer/quiesce", &json!({}), binding)
			.await?;
		Ok(reply["quiescent"] == true)
	}

	/// A Task Layer lifecycle command at the Task's placement (#1731 contract:
	/// `ensure`, `stop` and `delete` of `/v3/tasks/{task}/pods/` and
	/// `/v3/tasks/{task}/layer/release`). The binding carries the generations
	/// the command is about and the placement and capacity the server holds.
	pub async fn lifecycle_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		path: &str,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<Value> {
		let receipt = self.at_placement(outside, path, body, binding).await?;
		// The outbox relinquishes ownership of the volume on success.
		if path == "/v2/layer/release"
			&& !serde_json::from_value::<Released>(receipt.clone())
				.is_ok_and(|r| r.gone ^ r.released)
		{
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::RunnerProtocolMismatch,
				message: "Runner did not confirm Task Layer release".into(),
				call: None,
			});
		}
		Ok(receipt)
	}

	/// `EnsurePod` at the bound placement (#1731): once the Space Base reached
	/// the Runner, ask for the incarnation the body names.
	pub async fn ensure_at_placement(
		&self,
		outside: &mut aidash_application::OutsideTx,
		body: &Value,
	) -> Result<Value> {
		let bound = self.placement.as_ref().ok_or_else(|| {
			aidash_application::Error::Invalid("an EnsurePod needs a placement".into())
		})?;
		let ensure = self.at_placement(outside, "/v2/pods/ensure", body, &bound.placement);
		self.with_space_base(ensure).await
	}

	/// Take a snapshot of the Task Layer's volume: the response body is the
	/// archive, streamed without staging on the Runner (#1731). The returned
	/// [`SnapshotStream`] borrows `outside` exclusively until EOF or drop.
	pub async fn snapshot_stream<'a>(
		&'a self,
		outside: &'a mut aidash_application::OutsideTx,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<SnapshotStream<'a>> {
		let (route, body, deadline, fence) = self
			.placement_request(outside, "/v2/layer/checkpoint", body, binding)
			.await?;
		let reader = self
			.pod_stream(outside, &route, &body, deadline, &fence)
			.await?;
		Ok(SnapshotStream { reader, outside })
	}
}

#[cfg(test)]
mod timeout_tests {
	use super::*;

	#[test]
	fn no_task_pod_does_not_prove_a_background_process_ended() {
		assert_eq!(
			aggregate("/v2/background/ended", Vec::new()).unwrap(),
			json!({"ended": false})
		);
		assert_eq!(
			aggregate(
				"/v2/background/ended",
				vec![json!({"ended":true}), json!({"ended":true})]
			)
			.unwrap(),
			json!({"ended": true})
		);
	}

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

#[cfg(test)]
#[test]
fn only_an_unavailable_answer_of_the_runner_may_mean_missing_files() {
	use ExecutionPodErrorCode::*;
	let refusal = |code, call| ExecutionPodError::Remote {
		code,
		message: String::new(),
		call,
	};
	let answered = || Some(Box::new(RunnerCall::default()));
	for (error, expected) in [
		(refusal(PodUnavailable, answered()), true),
		(refusal(PodUnavailable, None), false),
		// The wait for the first claim, which the outbox's ensure ends (#2794).
		(refusal(UnconfirmedLayerVolume, None), false),
		(refusal(UnconfirmedLayerVolume, answered()), false),
		(refusal(NodeCacheFull, answered()), false),
		(refusal(StaleGeneration, answered()), false),
		(
			ExecutionPodError::Transport(aidash_application::Error::Conflict("closed".into())),
			false,
		),
	] {
		assert_eq!(may_lack_space_base(&error), expected, "{error:?}");
	}
}

#[cfg(test)]
#[test]
fn cleanup_requires_confirmation_from_every_placement() {
	let path = "/v2/pods/delete";
	let gone = json!({"gone":true});
	for deleted in [false, true] {
		let replies = vec![gone.clone(), json!({"deleted":deleted})];
		assert_eq!(aggregate(path, replies).unwrap()["deleted"], deleted);
	}
}
