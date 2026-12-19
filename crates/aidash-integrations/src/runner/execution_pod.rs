use super::{MAX_RUNNER_RESPONSE_BYTES, PriorPod, RunnerHttp};
use aidash_application::ports::capabilities::execution_pod::*;
use aidash_application::upstream::Service;
use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;

/// How long a stop waits for the Runner to show the process ended.
const STOP_CONFIRMATION: Duration = Duration::from_secs(15);
const STOP_POLL: Duration = Duration::from_millis(300);

fn pod_timeout(path: &str, body: &Value) -> Duration {
	let seconds = match path {
		// The preview start waits 60 s (runner/execution_pod.py:2638).
		"/v2/previews/start" => 75,
		// The stdio process starts within a 300 s window (runner/execution_pod.py:2498).
		"/v2/mcp/start" => 315,
		// The Runner gives the exchange timeout + 10 s (runner/execution_pod.py:2535).
		"/v2/mcp/call" => body
			.get("timeout_seconds")
			.and_then(Value::as_u64)
			.unwrap_or(0)
			.saturating_add(15),
		// Starting a browser prepares a display and Chromium; a call may wait 30 s on a page.
		"/v2/browser/start" => 120,
		"/v2/browser/call" => 180,
		"/v2/browser/state" | "/v2/browser/stop" => 60,
		// These routes share the 60 s stop loop (runner/execution_pod.py:2287).
		"/v2/runs/stop" | "/v2/mcp/stop_run" | "/v2/runs/stop_sessions" | "/v2/python/stop" => 75,
		// Python start/cell cover Kubernetes lookup via kube() (runner/control.py:420).
		"/v2/python/start" | "/v2/python/cell" => 60,
		// Pod creation includes the 1800 s readiness wait (runner/execution_pod.py:1017, ADR 0113).
		"/v2/layer/checkpoint" | "/v2/layer/prune" | "/v2/files/usage" => 1900,
		path if path.starts_with("/v2/pods/") => 1900,
		// The default covers the 45 s kube() deadline (runner/control.py:420).
		_ => 60,
	};
	Duration::from_secs(seconds)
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
	Ok(json!({(field):replies.iter().all(|r|r[field]==true)}))
}

impl RunnerHttp {
	/// Read the byte stream from the Task Pod assigned to this Run.
	pub async fn change_log_for_run(
		&self,
		scratch_space_id: &str,
		run: uuid::Uuid,
		offset: u64,
		limit: u32,
	) -> Result<ChangeLogChunk> {
		self.pod_call(
			"/v2/changes",
			&json!({"scratch_space_id":scratch_space_id,"run_id":run,"offset":offset,"limit":limit}),
		)
		.await
	}

	/// Allocated bytes of the admitted Scratch Space volume, while its Pod is running.
	pub async fn scratch_bytes(&self, scratch_space_id: uuid::Uuid) -> Result<u64> {
		#[derive(serde::Deserialize)]
		struct Usage {
			bytes: u64,
		}
		let usage: Usage = self
			.pod_call(
				"/v2/files/usage",
				&json!({ "scratch_space_id": scratch_space_id }),
			)
			.await?;
		Ok(usage.bytes)
	}

	/// Ask for proof that an adopted Background process can no longer run.
	pub async fn background_ended(
		&self,
		scratch_space_id: &str,
		run_id: &str,
		operation_id: &str,
		pod_uid: Option<&str>,
	) -> Result<bool> {
		#[derive(serde::Deserialize)]
		struct Evidence {
			ended: bool,
		}
		let evidence: Evidence = self
			.pod_call(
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
	pub async fn stop_sessions(&self, scratch_space_id: &str, run_id: &str) -> Result<()> {
		#[derive(serde::Deserialize)]
		struct Confirmation {
			#[serde(rename = "stopped")]
			_stopped: Vec<String>,
		}
		let _: Confirmation = self
			.pod_call(
				"/v2/runs/stop_sessions",
				&json!({
					"scratch_space_id": scratch_space_id, "run_id": run_id,
				}),
			)
			.await?;
		Ok(())
	}

	async fn pod_call<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T> {
		let body = serde_json::to_value(body).map_err(aidash_application::Error::from)?;
		let reply = if let Some(bound) = &self.placement {
			self.at_placement(path, &body, &bound.placement).await?
		} else if let Some(directory) = &self.directory {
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
			let placements = directory.placements(space, run, op).await?;
			let mut replies = Vec::new();
			for placement in placements {
				replies.push(self.at_placement(path, &body, &placement).await?);
			}
			aggregate(path, replies)?
		} else {
			// Allows standalone protocol fixtures to choose their wire version.
			self.pod_http(path, &body, pod_timeout(path, &body), None)
				.await?
		};
		serde_json::from_value(reply).map_err(|_| ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::RunnerProtocolMismatch,
			message: format!("Runner response for {path} does not match the expected protocol"),
			call: None,
		})
	}

	async fn at_placement(
		&self,
		path: &str,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<Value> {
		self.prepare_at_placement(path, body, binding).await?.await
	}

	async fn prepare_at_placement<'a>(
		&'a self,
		path: &str,
		body: &Value,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<impl Future<Output = Result<Value>> + use<'a>> {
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
			return Err(aidash_application::Error::Forbidden.into());
		}
		// Ownership comes only from the authoritative directory on this request.
		fields.remove("confirmed_layer_owner");
		let deadline_at =
			if let Some(directory) = &self.directory {
				let cleanup = matches!(
					path,
					"/v2/pods/delete"
						| "/v2/pods/stop" | "/v2/files/clear-status"
						| "/v2/runs/stop" | "/v2/runs/stop_sessions"
						| "/v2/background/ended"
						| "/v2/layer/checkpoint"
						| "/v2/layer/prior"
						| "/v2/layer/read" | "/v2/layer/manifest"
						| "/v2/layer/release"
						| "/v2/layer/prune"
						| "/v2/layer/prune-chunk"
						| "/v2/files/usage"
				);
				let expires = directory.expires_at(binding, cleanup).await?;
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
						| "/v2/layer/read" | "/v2/layer/release"
						| "/v2/layer/prior"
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
		let fence = binding.fence;
		Ok(async move { self.pod_http(&route, &body, deadline, Some(&fence)).await })
	}

	/// One Runner request inside its own `runner.call` span, whose context the
	/// Runner receives as `traceparent` and writes on its log line (#1428).
	async fn pod_http(
		&self,
		path: &str,
		body: &Value,
		deadline: Duration,
		fence: Option<&aidash_domain::scratch::execution_pod::ExecutionFence>,
	) -> Result<Value> {
		let span = tracing::info_span!(
			"runner.call",
			route = path,
			task_id = fence.map(|f| tracing::field::display(f.task_id)),
			pod_id = fence.map(|f| tracing::field::display(f.pod_id)),
			pod_generation = fence.map(|f| f.pod_generation.get()),
			task_generation = fence.map(|f| f.task_generation.get()),
			status = tracing::field::Empty,
		);
		tracing::Instrument::instrument(self.pod_http_in_span(path, body, deadline, fence), span)
			.await
	}

	async fn pod_http_in_span(
		&self,
		path: &str,
		body: &Value,
		deadline: Duration,
		fence: Option<&aidash_domain::scratch::execution_pod::ExecutionFence>,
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
			let code = value
				.get("code")
				.and_then(Value::as_str)
				.unwrap_or("invalid_error_response");
			let message = value
				.get("message")
				.and_then(Value::as_str)
				.unwrap_or("Runner returned an invalid error response");
			tracing::Span::current().record("status", status.as_u16());
			let call = RunnerCall {
				route: path.to_owned(),
				status: status.as_u16(),
				task_id: fence.map(|f| f.task_id.to_string()),
				pod_id: fence.map(|f| f.pod_id.to_string()),
				pod_generation: fence.map(|f| f.pod_generation.get()),
				task_generation: fence.map(|f| f.task_generation.get()),
				trace_id: trace.map(|trace| trace.trace_id),
				detail: value
					.get("detail")
					.filter(|detail| !detail.is_null())
					.cloned(),
			};
			tracing::debug!(code, %call, "Runner refused a request");
			return Err(ExecutionPodError::Remote {
				code: code.into(),
				message: message.into(),
				call: Some(Box::new(call)),
			});
		}
		tracing::Span::current().record("status", status.as_u16());
		Ok(value)
	}
	/// Stop a Background process through `path` and wait until the Runner shows
	/// it ended: a stop route answers `stopping` as soon as it signals the
	/// process, and a caller that took that as the end would drop the process's
	/// state (a preview's hold, a plugin's data) while it may still run.
	async fn stop_confirmed(&self, path: &str, operation_id: &str) -> Result<()> {
		let mut reply: CommandResult = self
			.pod_call(path, &json!({"operation_id":operation_id}))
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
			reply = self.result(operation_id).await?;
		}
	}
	async fn pod_effect(&self, path: &str, body: &impl Serialize, field: &str) -> Result<()> {
		let value: Value = self.pod_call(path, body).await?;
		if value.get(field) != Some(&Value::Bool(true)) {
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

	async fn ensure(&self, settings: &ExecutionPodSettings) -> Result<PodReceipt> {
		loop {
			match self.try_ensure(settings).await {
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

	async fn try_ensure(&self, settings: &ExecutionPodSettings) -> Result<PodReceipt> {
		self.stage_base().await?;
		let receipt: PodReceipt = self.pod_call("/v2/pods/ensure", settings).await?;
		let protocol = if self.placement.is_some() {
			"aidash-runner/3"
		} else {
			"aidash-runner/2"
		};
		if receipt.protocol != protocol {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::RunnerProtocolMismatch,
				message: format!("Waiting for the Runner rollout to support {protocol}"),
				call: None,
			});
		}
		Ok(receipt)
	}
	async fn execute(&self, request: &CommandRequest) -> Result<CommandResult> {
		self.pod_call("/v2/commands/submit", request).await
	}
	async fn result(&self, operation_id: &str) -> Result<CommandResult> {
		self.pod_call("/v2/commands/result", &json!({"operation_id":operation_id}))
			.await
	}
	async fn refuse_command(
		&self,
		operation_id: &str,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<CommandRefusal> {
		self.pod_call(
			"/v2/commands/refuse",
			&json!({"operation_id":operation_id,"scratch_space_id":scratch_space_id,"run_id":run_id}),
		)
		.await
	}
	async fn cancel_waiting(&self, scratch_space_id: &str, run_id: &str) -> Result<()> {
		self.pod_effect(
			"/v2/runs/cancel",
			&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			"cancelled_waiting",
		)
		.await
	}
	async fn stop_command(&self, operation_id: &str) -> Result<CommandResult> {
		self.pod_call("/v2/commands/stop", &json!({"operation_id":operation_id}))
			.await
	}
	async fn backgrounds(&self, scratch_space_id: &str) -> Result<BackgroundProcesses> {
		self.pod_call(
			"/v2/background/list",
			&json!({"scratch_space_id":scratch_space_id}),
		)
		.await
	}
	async fn stop_background(&self, operation_id: &str) -> Result<CommandResult> {
		self.pod_call("/v2/background/stop", &json!({"operation_id":operation_id}))
			.await
	}
	async fn python_start(&self, request: &PythonStartRequest) -> Result<PythonSession> {
		self.pod_call("/v2/python/start", request).await
	}
	async fn stop_run(
		&self,
		scratch_space_id: &str,
		run_id: &str,
		reason: RunStopReason,
	) -> Result<Vec<String>> {
		#[derive(serde::Deserialize)]
		struct Stopped {
			stopped: Vec<String>,
		}
		let result: Stopped = self
			.pod_call(
				"/v2/runs/stop",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id,"reason":reason}),
			)
			.await?;
		Ok(result.stopped)
	}
	async fn background_log(&self, request: &LogRequest) -> Result<LogChunk> {
		self.pod_call("/v2/background/log", request).await
	}
	async fn file_read(&self, request: &FileReadRequest) -> Result<FileChunk> {
		self.pod_call("/v2/files/read", request).await
	}
	async fn file_search(&self, request: &FileSearchRequest) -> Result<FileSearchResult> {
		self.pod_call("/v2/files/search", request).await
	}
	async fn file_patch(&self, request: &FilePatchRequest) -> Result<FilePatchResult> {
		self.pod_call("/v2/files/patch", request).await
	}
	async fn file_write(&self, request: &FileWriteRequest) -> Result<FileWriteResult> {
		self.pod_call("/v2/files/write", request).await
	}
	async fn clear_thread(
		&self,
		settings: &ExecutionPodSettings,
		thread: uuid::Uuid,
	) -> Result<()> {
		self.pod_effect(
			"/v2/files/clear-thread",
			&json!({"settings":settings,"thread_id":thread}),
			"cleared",
		)
		.await
	}

	async fn file_manifest(&self, request: &FileManifestRequest) -> Result<FileManifestResult> {
		self.pod_call("/v2/files/manifest", request).await
	}
	async fn preview_start(&self, request: &PreviewStartRequest) -> Result<PreviewTarget> {
		self.pod_call("/v2/previews/start", request).await
	}
	async fn mcp_start(&self, request: &McpStartRequest) -> Result<McpSession> {
		self.pod_call("/v2/mcp/start", request).await
	}
	async fn mcp_call(&self, request: &McpCallRequest) -> Result<McpCallResult> {
		self.pod_call("/v2/mcp/call", request).await
	}
	async fn preview_stop(&self, operation_id: &str) -> Result<()> {
		self.stop_confirmed("/v2/previews/stop", operation_id).await
	}
	async fn mcp_stop(&self, operation_id: &str) -> Result<()> {
		self.stop_confirmed("/v2/mcp/stop", operation_id).await
	}
	async fn mcp_stop_run(&self, scratch_space_id: &str, run_id: &str) -> Result<()> {
		let _: Value = self
			.pod_call(
				"/v2/mcp/stop_run",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			)
			.await?;
		Ok(())
	}
	async fn browser_start(&self, request: &BrowserStartRequest) -> Result<BrowserStarted> {
		self.pod_call("/v2/browser/start", request).await
	}
	async fn browser_address(&self, scratch_space_id: &str, run_id: &str) -> Result<String> {
		let answered: Value = self
			.pod_call(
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
	async fn browser_call(&self, request: &BrowserCallRequest) -> Result<BrowserCallResult> {
		self.pod_call("/v2/browser/call", request).await
	}
	async fn browser_state(&self, run_id: &str) -> Result<BrowserState> {
		self.pod_call("/v2/browser/state", &json!({"run_id": run_id}))
			.await
	}
	async fn browser_stop(&self, run_id: &str) -> Result<BrowserStopped> {
		self.pod_call("/v2/browser/stop", &json!({"run_id": run_id}))
			.await
	}
	async fn python_cell(&self, request: &CommandRequest) -> Result<CommandResult> {
		self.pod_call("/v2/python/cell", request).await
	}
	async fn python_stop(&self, scratch_space_id: &str, run_id: &str) -> Result<()> {
		let _: Value = self
			.pod_call(
				"/v2/python/stop",
				&json!({"scratch_space_id":scratch_space_id,"run_id":run_id}),
			)
			.await?;
		Ok(())
	}
	async fn change_log(
		&self,
		scratch_space_id: &str,
		offset: u64,
		limit: u32,
	) -> Result<ChangeLogChunk> {
		self.pod_call(
			"/v2/changes",
			&json!({"scratch_space_id":scratch_space_id,"offset":offset,"limit":limit}),
		)
		.await
	}
	async fn viewer_heartbeat(&self, scratch_space_id: &str, viewer_id: &str) -> Result<()> {
		self.pod_effect(
			"/v2/viewers/heartbeat",
			&json!({"scratch_space_id":scratch_space_id,"viewer_id":viewer_id}),
			"active",
		)
		.await
	}
	async fn stop(&self, scratch_space_id: &str) -> Result<()> {
		self.pod_effect(
			"/v2/pods/stop",
			&json!({"scratch_space_id":scratch_space_id}),
			"stopped",
		)
		.await
	}
	async fn delete(&self, scratch_space_id: &str) -> Result<()> {
		self.pod_effect(
			"/v2/pods/delete",
			&json!({"scratch_space_id":scratch_space_id}),
			"deleted",
		)
		.await
	}
}

impl RunnerHttp {
	/// Ask the background staging job whether the Space Base reached the Runner.
	/// The job runs off the processing sweep (ADR 0195); this call only reads it.
	async fn stage_base(&self) -> Result<()> {
		use super::space_base_staging::{Status, Target, Version, global};
		let Some(bound) = &self.placement else {
			return Ok(());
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
			Status::Complete => Ok(()),
			Status::Running => Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::SpaceBaseStaging,
				message: "The Space Base is being sent to the Runner".into(),
				call: None,
			}),
			Status::Stalled => Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
				message: "The Space Base made no progress to the Runner for 90 seconds".into(),
				call: None,
			}),
		}
	}
}

impl RunnerHttp {
	pub async fn thread_wipe_confirmed(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		thread: uuid::Uuid,
		ticket: &str,
	) -> Result<bool> {
		let reply = self
			.at_placement(
				"/v2/files/clear-status",
				&json!({"thread_id": thread, "wipe_ticket": ticket}),
				binding,
			)
			.await?;
		reply.as_bool().ok_or_else(|| {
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
		settings: &ExecutionPodSettings,
		thread: uuid::Uuid,
		ticket: &str,
	) -> Result<()> {
		self.pod_effect(
			"/v2/files/clear-thread",
			&json!({"settings":settings,"thread_id":thread,"wipe_ticket":ticket}),
			"cleared",
		)
		.await
	}

	/// Checkpoint operations address the original Pod and Task generations throughout.
	pub async fn checkpoint(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
		base: uuid::Uuid,
		inherited: Option<uuid::Uuid>,
	) -> Result<Value> {
		self.at_placement(
			"/v2/layer/checkpoint",
			&json!({
				"stint_id":stint, "versions":{"base":base,"inherited":inherited}
			}),
			binding,
		)
		.await
	}

	/// Inspect both sidecars even if the PVC vanished. Never start a reader.
	pub async fn inspect_checkpoint(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
	) -> Result<Value> {
		self.at_placement(
			"/v2/layer/checkpoint",
			&json!({"stint_id":stint,"inspect_only":true}),
			binding,
		)
		.await
	}

	/// Only the typed refusal confirms absence. A successful prune response is
	/// insufficient, including from a Runner that does not support this check.
	pub async fn confirm_missing_layer(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<bool> {
		match self
			.at_placement("/v2/layer/prune", &json!({"confirm_missing":true}), binding)
			.await
		{
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::LayerGone,
				..
			}) => Ok(true),
			Err(ExecutionPodError::Remote {
				code:
					ExecutionPodErrorCode::LayerPresent | ExecutionPodErrorCode::UnconfirmedLayerVolume,
				..
			}) => Ok(false),
			result => result.map(|_| false),
		}
	}

	/// A missing volume still needs preservation and a second check.
	pub async fn prune_layer(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		receipt: &Value,
	) -> Result<bool> {
		use base64::{Engine as _, engine::general_purpose::STANDARD};
		use sha2::{Digest as _, Sha256};
		let bytes = serde_json::to_vec(receipt).map_err(aidash_application::Error::from)?;
		let digest = format!("{:x}", Sha256::digest(&bytes));
		let mut offset = 0;
		for chunk in bytes.chunks(1 << 20).chain(std::iter::once(&[][..])) {
			self.at_placement("/v2/layer/prune-chunk",
                &json!({"digest": digest, "offset":offset, "data":STANDARD.encode(chunk),"complete":chunk.is_empty()}),binding).await?;
			offset += chunk.len();
		}
		match self
			.at_placement("/v2/layer/prune", &json!({"digest": digest}), binding)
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
		binding: &aidash_application::scratch::space_base::TaskPlacement,
	) -> Result<bool> {
		let reply = self
			.at_placement("/v2/layer/quiesce", &json!({}), binding)
			.await?;
		Ok(reply["quiescent"] == true)
	}

	pub async fn layer_snapshot(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		snapshot: uuid::Uuid,
	) -> Result<Value> {
		let body = json!({"stint_id":snapshot, "snapshot":true});
		let result = self
			.at_placement("/v2/layer/checkpoint", &body, binding)
			.await;
		if matches!(
			&result,
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::StaleGeneration,
				..
			})
		) {
			// The offline reader may take a lease interval to schedule. Revalidate the
			// same placement and resume that exact reader instead of leaving it behind.
			return self
				.at_placement("/v2/layer/checkpoint", &body, binding)
				.await;
		}
		result
	}

	pub async fn layer_manifest(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		snapshot: uuid::Uuid,
		offset: u64,
	) -> Result<Value> {
		self.at_placement(
			"/v2/layer/manifest",
			&json!({"stint_id":snapshot, "offset":offset}),
			binding,
		)
		.await
	}

	pub async fn checkpoint_chunk(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
		offset: u64,
	) -> Result<Vec<u8>> {
		self.layer_chunk(binding, stint, offset, 1 << 20).await
	}

	pub async fn layer_chunk(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
		offset: u64,
		limit: u64,
	) -> Result<Vec<u8>> {
		self.read_capture(binding, stint, offset, limit, false)
			.await
	}

	pub async fn marker_chunk(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
		offset: u64,
	) -> Result<Vec<u8>> {
		self.read_capture(binding, stint, offset, 1 << 20, true)
			.await
	}

	async fn read_capture(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
		offset: u64,
		limit: u64,
		marker: bool,
	) -> Result<Vec<u8>> {
		use base64::{Engine as _, engine::general_purpose::STANDARD};
		let r = self
			.at_placement(
				"/v2/layer/read",
				&json!({"stint_id":stint,"offset":offset,"limit":limit,"marker":marker}),
				binding,
			)
			.await?;
		STANDARD
			.decode(r["data"].as_str().ok_or_else(|| {
				aidash_application::Error::upstream(
					Service::Runner,
					"call Runner",
					"missing checkpoint bytes",
				)
			})?)
			.map_err(|_| {
				aidash_application::Error::upstream(
					Service::Runner,
					"call Runner",
					"invalid checkpoint encoding",
				)
				.into()
			})
	}

	/// Inspect a replaced Pod's Runner archive of the same Task Layer (#1710).
	/// The Runner answers `{"pod":"absent"}` when that Pod's folder is gone.
	pub async fn inspect_prior_checkpoint(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		prior: PriorPod,
		stint: uuid::Uuid,
	) -> Result<Value> {
		self.at_placement(
			"/v2/layer/prior",
			&json!({"action":"inspect","pod_id":prior.pod_id,"pod_generation":prior.pod_generation,"stint_id":stint}),
			binding,
		)
		.await
	}

	/// One chunk of a replaced Pod's archive or its marker (#1710).
	pub async fn prior_chunk(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		prior: PriorPod,
		stint: uuid::Uuid,
		offset: u64,
		marker: bool,
	) -> Result<Vec<u8>> {
		use base64::{Engine as _, engine::general_purpose::STANDARD};
		let r = self
			.at_placement(
				"/v2/layer/prior",
				&json!({"action":"read","pod_id":prior.pod_id,"pod_generation":prior.pod_generation,"stint_id":stint,"offset":offset,"limit":1 << 20,"marker":marker}),
				binding,
			)
			.await?;
		let invalid = |detail: &str| -> ExecutionPodError {
			aidash_application::Error::upstream(Service::Runner, "call Runner", detail).into()
		};
		STANDARD
			.decode(
				r["data"]
					.as_str()
					.ok_or_else(|| invalid("missing checkpoint bytes"))?,
			)
			.map_err(|_| invalid("invalid checkpoint encoding"))
	}

	pub async fn release_checkpoint(
		&self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
	) -> Result<()> {
		self.prepare_checkpoint_release(binding, stint).await?.await
	}

	/// Validate the cleanup lease while the placement is still visible.
	/// Poll the returned request only after committing the saved Layer.
	pub async fn prepare_checkpoint_release<'a>(
		&'a self,
		binding: &aidash_application::scratch::space_base::TaskPlacement,
		stint: uuid::Uuid,
	) -> Result<impl Future<Output = Result<()>> + use<'a>> {
		let request = self
			.prepare_at_placement("/v2/layer/release", &json!({"stint_id":stint}), binding)
			.await?;
		Ok(async move {
			let r = request.await?;
			if r["released"] != true {
				return Err(aidash_application::Error::upstream(
					Service::Runner,
					"call Runner",
					"checkpoint cleanup unconfirmed",
				)
				.into());
			}
			Ok(())
		})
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
