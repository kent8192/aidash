//! The commands of a Task Pod, as the server calls them.
use super::*;
use crate::{
	ExecutionPodControl,
	refusal::unwritten,
	task_pods::{Bound, Gate},
};
use aidash_runner_protocol::{
	BackgroundProcesses, CommandRefusal, ExecutionPodErrorCode, LogChunk, LogRequest,
	job::JobResponse,
	task::AcpStart,
	task::{
		Active, AllocationHealth, BackgroundEnded, BackgroundEndedRequest, Cancelled, ChangeLog,
		ChangeRequest, OperationRequest, RefuseCommand, RunRequest, SpaceRequest, StopRun,
		TaskRequest, ViewerHeartbeat,
	},
};

/// How long a Background process stays listed after it ended.
const LISTED_SECONDS: f64 = 604800.;
/// How long a viewer keeps its Task Pod active.
const VIEWER_SECONDS: f64 = 60.;
const LOG_LIMIT: std::ops::RangeInclusive<u32> = 1..=262144;

impl Bound {
	pub(crate) async fn submit(
		&self,
		mut request: CommandRequest,
		start: Start,
	) -> Reply<CommandResult> {
		request.scratch_space_id.clone_from(&self.allocation);
		let _lock = self.scope.journal_lock.lock().await;
		let record = self.scope.accept_command(&self.pod, request, start).await?;
		self.reply(&record)
	}
	pub(crate) fn reply(&self, record: &Value) -> Reply<CommandResult> {
		reply(&self.space, record)
	}
	/// Refuse later sessions of a Run, or all its commands.
	async fn seal_run(&self, run: &str, all: bool) -> Reply<()> {
		named(run)?;
		let _lock = self.scope.journal_lock.lock().await;
		let path = self.scope.run_fence(&self.allocation, run);
		let sealed = path.try_exists().map_err(|_| unavailable())?
			&& read(&path).map_err(|_| unavailable())?["all_commands"] == true;
		save(
			&path,
			&json!({"scratch_space_id":self.allocation,"all_commands":all||sealed}),
		)
		.map_err(unwritten)
	}
	/// What to answer about an operation without a record. `command_not_found` says
	/// that it never started, so that the server may start it. That takes a journal
	/// which has been there since before the Pod could take a command.
	fn unrecorded(&self, operation: &str) -> Reply<Failure> {
		let expired = self
			.scope
			.command_file(canonical(operation)?)?
			.with_extension("expired");
		let started = if expired.try_exists().map_err(|_| unavailable())? {
			read(&expired).map_err(|_| unavailable())?["status"] != "refused"
		} else {
			let path = self.scope.space_file(&self.pod);
			!path.try_exists().map_err(|_| unavailable())?
				|| read(&path).map_err(|_| unavailable())?["journal_complete"] != true
		};
		Ok(if started {
			crate::refusal(
				StatusCode::CONFLICT,
				"command_conflict".into(),
				"The journal cannot tell whether this command ran",
			)
		} else {
			fail("command_not_found")
		})
	}
	/// A record that belongs to the Run a request names.
	fn record_of(&self, operation: &str, run: &str) -> Reply<Value> {
		let record = self.scope.record(operation)?;
		if record["run_id"] != run {
			return Err(fail("command_conflict"));
		}
		Ok(record)
	}
	fn background_record(&self, operation: &str) -> Reply<Value> {
		let record = self.scope.record(operation)?;
		if record["background"] != true {
			return Err(fail("not_background"));
		}
		Ok(record)
	}
}

#[async_trait::async_trait]
impl ExecutionPodControl for Controller {
	async fn acp_start(&self, task: Uuid, call: TaskRequest<AcpStart>) -> Reply<JobResponse> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		at.start_acp(request).await
	}
	async fn acp_status(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<JobResponse> {
		let (at, request) = self.bind(task, call, Gate::Journal).await?;
		at.acp_operation(&request.operation_id, false).await
	}
	async fn acp_cancel(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<JobResponse> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		at.acp_operation(&request.operation_id, true).await
	}
	async fn submit(&self, task: Uuid, call: TaskRequest<CommandRequest>) -> Reply<CommandResult> {
		// A replay is answered also while admission is closed.
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let start = Start {
			kind: "shell",
			client_digest: None,
			session: None,
			staged: None,
		};
		at.submit(request, start).await
	}
	async fn result(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult> {
		let (at, request) = self.bind(task, call, Gate::Journal).await?;
		let operation = &request.operation_id;
		let mut record = match at.scope.settle(operation, None).await {
			Err(error) if *error.code() == ExecutionPodErrorCode::CommandNotFound => {
				return Err(at.unrecorded(operation)?);
			}
			settled => settled?,
		};
		at.scope.show_output(&mut record).await?;
		at.reply(&record)
	}
	async fn stop_command(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		let operation = &request.operation_id;
		let record = at.scope.record(operation)?;
		if record["background"] == true {
			return Err(bad());
		}
		let stop = Stop::with_left("stopped");
		let ended = at.scope.settle(operation, Some(stop)).await?;
		// The command may end by itself before its stop is recorded or arrives. The
		// stop is then for what it left running. Its follower repeats that after a
		// failure, and so does a repeated request.
		if (active(&record) || ended["stop_left"] == true)
			&& let Some(left) = ended["left_running"].as_str()
			&& active(&at.scope.settle(left, Some(stop)).await?)
		{
			return Err(fail("stop_failed"));
		}
		at.reply(&ended)
	}
	async fn refuse_command(
		&self,
		task: Uuid,
		call: TaskRequest<RefuseCommand>,
	) -> Reply<CommandRefusal> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let RefuseCommand {
			operation_id,
			run_id,
			..
		} = request;
		let path = at.scope.command_file(canonical(&operation_id)?)?;
		let _lock = at.scope.journal_lock.lock().await;
		if !path.try_exists().map_err(|_| unavailable())? {
			let expired = path.with_extension("expired");
			if expired.try_exists().map_err(|_| unavailable())? {
				let prior = read(&expired).map_err(|_| unavailable())?;
				if prior["status"] == "refused" {
					return Ok(CommandRefusal {
						refused: true,
						status: None,
					});
				}
				return Err(fail("command_not_found"));
			}
			let refused = json!({"operation_id":operation_id,"scratch_space_id":at.allocation,"run_id":named(&run_id)?,"status":"refused","terminal_at":now()});
			at.scope.persist(&refused)?;
		}
		let status = at.record_of(&operation_id, &run_id)?["status"]
			.as_str()
			.filter(|status| *status != "refused")
			.map(str::to_owned);
		Ok(CommandRefusal {
			refused: status.is_none(),
			status,
		})
	}
	async fn cancel_run(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Cancelled> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		at.scope
			.stop_matching(named(&request.run_id)?, "stopped", |r| {
				r["background"] != true
			})
			.await?;
		Ok(Cancelled {
			cancelled_waiting: true,
		})
	}
	async fn stop_run(&self, task: Uuid, call: TaskRequest<StopRun>) -> Reply<Stopped> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		at.seal_run(&request.run_id, true).await?;
		let reason = json!(request.reason);
		let reason = reason.as_str().ok_or_else(bad)?;
		at.scope
			.stop_matching(&request.run_id, reason, |_| true)
			.await
	}
	async fn stop_run_sessions(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		at.seal_run(&request.run_id, false).await?;
		at.scope
			.stop_matching(&request.run_id, "stopped", |r| {
				matches!(
					r["kind"].as_str(),
					Some("python_session" | "python_cell" | "mcp_session")
				)
			})
			.await
	}
	async fn background(
		&self,
		task: Uuid,
		call: TaskRequest<SpaceRequest>,
	) -> Reply<BackgroundProcesses> {
		let (at, _) = self.bind(task, call, Gate::Placement).await?;
		let mut processes = at
			.scope
			.records()?
			.iter()
			.filter(|r| {
				r["background"] == true
					&& r["kind"] != "python_session"
					&& r["terminal_at"]
						.as_f64()
						.is_none_or(|t| now() - t <= LISTED_SECONDS)
			})
			.map(|r| {
				let mut row = at.reply(r)?;
				// A list carries no output.
				row.stdout = None;
				row.stderr = None;
				row.output_tail = None;
				Ok(row)
			})
			.collect::<Reply<Vec<_>>>()?;
		processes.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));
		Ok(BackgroundProcesses { processes })
	}
	async fn background_log(&self, task: Uuid, call: TaskRequest<LogRequest>) -> Reply<LogChunk> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		let record = at.background_record(&request.operation_id)?;
		if !matches!(request.stream.as_str(), "stdout" | "stderr")
			|| !LOG_LIMIT.contains(&request.limit)
		{
			return Err(bad());
		}
		let offset = request
			.offset
			.map_or_else(|| "tail".to_owned(), |n| n.to_string());
		let pod = field(&record, "pod")?;
		let running = at.scope.pod(pod).await?.and_then(|p| p.metadata.uid);
		if running.as_deref() != record["pod_uid"].as_str() {
			return Err(fail("log_unavailable"));
		}
		let limit = request.limit.to_string();
		let args = [
			"output",
			&request.operation_id,
			&request.stream,
			&offset,
			&limit,
		];
		serde_json::from_value(at.scope.helper(pod, &args).await?).map_err(|_| unavailable())
	}
	async fn stop_background(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		let operation = &request.operation_id;
		at.background_record(operation)?;
		at.reply(
			&at.scope
				.settle(operation, Some(Stop::operation("stopped")))
				.await?,
		)
	}
	async fn background_ended(
		&self,
		task: Uuid,
		call: TaskRequest<BackgroundEndedRequest>,
	) -> Reply<BackgroundEnded> {
		let (at, request) = self.bind(task, call, Gate::Supervision).await?;
		let path = at.scope.command_file(&request.operation_id)?;
		if !path.try_exists().map_err(|_| unavailable())? {
			return Ok(BackgroundEnded { ended: false });
		}
		at.record_of(&request.operation_id, &request.run_id)?;
		let mut record = at.scope.settle(&request.operation_id, None).await?;
		let mut confirmed =
			record["status"] != "interrupted" || record["pod_stop_confirmed"] == true;
		if let Some(left) = record["left_running"].as_str() {
			record = at.scope.settle(left, None).await?;
			confirmed = confirmed
				&& (record["status"] != "interrupted" || record["pod_stop_confirmed"] == true);
		}
		let same_pod = request.pod_uid.is_none_or(|uid| record["pod_uid"] == uid);
		Ok(BackgroundEnded {
			ended: !active(&record) && confirmed && same_pod,
		})
	}
	async fn changes(&self, task: Uuid, call: TaskRequest<ChangeRequest>) -> Reply<ChangeLog> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		if !LOG_LIMIT.contains(&request.limit) {
			return Err(bad());
		}
		let (offset, limit) = (request.offset.to_string(), request.limit.to_string());
		let log = at
			.scope
			.helper(&at.pod, &["changes", &offset, &limit])
			.await;
		log.ok()
			.and_then(|log| serde_json::from_value(log).ok())
			.ok_or_else(|| fail("change_log_unavailable"))
	}
	async fn viewer_heartbeat(
		&self,
		task: Uuid,
		call: TaskRequest<ViewerHeartbeat>,
	) -> Reply<Active> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		named(&request.viewer_id)?;
		let _lock = at.scope.journal_lock.lock().await;
		let path = at.scope.space_file(&at.pod);
		let mut state = read(&path).map_err(|_| unavailable())?;
		let until = (now() + VIEWER_SECONDS).max(state["last_command_at"].as_f64().unwrap_or(0.));
		state["last_command_at"] = json!(until);
		save(&path, &state).map_err(unwritten)?;
		Ok(Active { active: true })
	}
	/// The one Task Pod of a Space, or an empty row when there is none or the
	/// Space alone does not say which one is meant.
	async fn pod_health(&self, space: Uuid) -> Reply<AllocationHealth> {
		let mut rows = self.allocation_health().await?;
		rows.retain(|row| row.scratch_space_id == space);
		if rows.len() == 1 {
			return Ok(rows.remove(0));
		}
		Ok(AllocationHealth {
			scratch_space_id: space,
			pod_uid: None,
			cause: None,
			asked: None,
			detail: None,
			memory_bytes: None,
			memory_limit: None,
			threads: None,
			process_limit: None,
			commands: None,
		})
	}
}
