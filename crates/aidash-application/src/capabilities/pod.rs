//! Shell commands and Python cells run in the Execution Pod of the Run's
//! Scratch Space (#745). A tool call only admits the operation; the capability
//! worker starts the Pod, submits the command with the Run credential of
//! ADR 0136 and records what the Runner reports, so no Runner call waits inside
//! an authority transaction. The rows stay in `core_operations`, which keeps
//! them visible to the Read Recheck and to `shell_poll` and `shell_cancel`.
use crate::{
	Error, Result,
	ports::capabilities::{
		AcceptedOperation, OperationAdmissionScope,
		execution_pod::{
			CommandRequest, CommandResult, ExecutionPodError, ExecutionPodErrorCode,
			ExecutionPodErrorRecovery, PodOutage, RunStopReason, WaitClass,
		},
		pod_operations::{PodContext, PodOperation, PodOperationRepository},
	},
};
use aidash_domain::agent_result::{Notify, PodNotice};
use aidash_domain::capabilities::faults::PodFault;
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	RunMetadata,
	capabilities::{
		errors::{CapabilityError, TimedOut},
		operations::{POD_EPOCH, POD_RUNTIME, ShellRequest},
	},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

pub mod files;
mod patterns;
pub mod previews;
pub mod processes;
pub mod version;

pub const SHELL: &str = "shell";
pub const PYTHON: &str = "code_interpreter";

/// Admit a command or Python cell in the Run’s Scratch Space directory.
/// Timed Background processes use the Deployment’s separate time ceiling.
pub async fn accept<O: Send>(
	scope: &mut dyn OperationAdmissionScope<O>,
	run: &RunMetadata,
	input: ShellRequest,
	expected_session_id: Option<Uuid>,
	kind: &str,
	scratch_space_id: &str,
	working_directory: &str,
) -> Result<Value> {
	let mut limits = scope.limits();
	if input.background && kind != SHELL || input.notify_on_exit && !input.background {
		return Err(PodFault::InvalidBackgroundOptions.into());
	}
	let mut extra = json!({"runtime": POD_RUNTIME, "scratch_space_id": scratch_space_id, "working_directory": working_directory});
	if let Some(session_id) = expected_session_id {
		extra["expected_session_id"] = json!(session_id);
	}
	let digest = input.digest(kind, run.id, &extra);
	let key = input.key(run.id);
	if let Some((previous, previous_digest)) = scope.previous(&key).await? {
		if previous_digest != digest {
			return Err(PodFault::IdempotencyConflict.into());
		}
		return scope.result(&previous, 0).await;
	}
	if input.background {
		limits.maximum_seconds = scope.background_maximum_seconds().await?;
		let requested = input
			.timeout_seconds
			.ok_or(PodFault::BackgroundTimeLimitRequired)?;
		if requested > limits.maximum_seconds {
			return Err(PodFault::BackgroundTimeLimitExceeded {
				maximum: limits.maximum_seconds,
			}
			.into());
		}
	}
	let seconds = input.seconds(limits)?;
	if !limits.admission {
		return Err(PodFault::CapabilitiesDisabled.into());
	}
	if run.phase.is_terminal() || run.control != aidash_domain::RunControl::Active {
		return Err(PodFault::RunNotActive.into());
	}
	scope.require_write().await?;
	scope.admit_sandboxed_tool().await?;
	let id = scope.operation_id();
	let mut value = json!({
		"command": input.command,
		"background": input.background,
		"notify_on_exit": input.notify_on_exit,
		"seconds": seconds,
		"maximum_seconds": limits.maximum_seconds,
		"revision": scope.area().revision,
	});
	// Persist the hint with the admitted operation. Old operations replay
	// without it and keep their original command identity.
	if working_directory.starts_with("duties/") {
		value["duty_thread_id"] = json!(run.thread_id);
	}
	value
		.as_object_mut()
		.expect("object literal")
		.extend(extra.as_object().expect("object literal").clone());
	let operation = scope
		.accept(AcceptedOperation {
			id,
			key,
			digest,
			kind: kind.into(),
			epoch: POD_EPOCH,
			input: value,
		})
		.await?;
	scope.result(&operation, 0).await
}

/// The request a Pod operation sends. Built the same way on every retry
/// except the Run Credential, which the Runner leaves out of a command's
/// identity, so it accepts a repeat as the same command (#1822).
pub fn command_request(operation: &PodOperation, context: &PodContext) -> Result<CommandRequest> {
	let seconds = operation.input["seconds"]
		.as_u64()
		.ok_or_else(|| Error::Invalid("Pod operation has no time limit".into()))?;
	Ok(CommandRequest {
		operation_id: operation.id.to_string(),
		scratch_space_id: context.scratch_space_id().to_owned(),
		run_id: operation.run_id.to_string(),
		code: aidash_runner_protocol::CommandCode::Script(
			operation.input["command"]
				.as_str()
				.ok_or_else(|| Error::Invalid("Pod operation has no command".into()))?
				.to_owned(),
		),
		expected_session_id: serde_json::from_value(
			operation.input["expected_session_id"].clone(),
		)?,
		duty_thread_id: serde_json::from_value(operation.input["duty_thread_id"].clone())?,
		cwd: operation.input["working_directory"]
			.as_str()
			.map(str::to_owned),
		timeout_seconds: Some(u32::try_from(seconds).unwrap_or(u32::MAX)),
		background: operation.input["background"] == true,
		notify_on_exit: operation.input["notify_on_exit"] == true,
		proxy_credential: context.credential.clone(),
	})
}

fn decode(value: Option<&str>) -> Vec<u8> {
	value
		.and_then(|encoded| STANDARD.decode(encoded).ok())
		.unwrap_or_default()
}

/// A Runner error code as an Agent reads it, such as `PYTHON_UNAVAILABLE`.
fn agent_code(code: &str) -> String {
	code.to_ascii_uppercase()
}

/// A stored error an Agent reads from the operation result.
fn error_value(code: &str, message: &str) -> Value {
	serde_json::to_value(CapabilityError {
		code: code.to_owned(),
		message: message.to_owned(),
		retryable: false,
		details: None,
	})
	.expect("serializable error")
}

fn terminal_background_notice(operation: &PodOperation, status: &str) -> bool {
	operation.input["notify_on_exit"] == true && !matches!(status, "queued" | "running")
}

/// The state and result a Runner report gives a Pod operation. `now` is
/// seconds since the epoch, used as the start when the Runner first reports
/// the command running; the Runner's `CommandResult` has no start time.
pub fn observe(
	operation: &PodOperation,
	reply: &CommandResult,
	now: f64,
) -> (OperationState, Value) {
	let mut result = operation.result.clone();
	if !result.is_object() {
		result = json!({});
	}
	let python = operation.kind == PYTHON;
	let status = reply.status.as_str();
	let object = result.as_object_mut().expect("object result");
	object.remove("dispatch_pending");
	object.remove("pod_admission_pending");
	// The Runner admitted the command, so nothing is waited for any more.
	object.remove("waiting_reason");
	object.remove("placement_stale_since");
	// The Runner's journal holds the output; there is no `/v1` receipt to ACK.
	object.insert("runner_acknowledged".into(), json!(true));
	object.insert("pod_status".into(), json!(status));
	if status != "queued" && !object.contains_key("started_at") {
		object.insert("started_at".into(), json!(now));
	}
	if let Some(uid) = &reply.pod_uid {
		object.insert("pod_uid".into(), json!(uid));
	}
	if let Some(reason) = &reply.stop_reason {
		object.insert("stop_reason".into(), json!(reason));
	}
	if terminal_background_notice(operation, status) {
		let mut tail = decode(reply.output_tail.as_deref());
		if tail.is_empty() {
			tail = decode(reply.stdout.as_deref());
			tail.extend(decode(reply.stderr.as_deref()));
		}
		let tail = String::from_utf8_lossy(&tail[tail.len().saturating_sub(4096)..]);
		let tail = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(4096))..];
		object.insert(
			"background_exit".into(),
			json!({
				"operation_id": operation.id,
				"status": status,
				"exit_code": reply.exit_code,
				"stop_reason": reply.stop_reason,
				"output_tail": tail,
			}),
		);
	}
	if let Some(left) = &reply.left_running {
		object.insert("left_running".into(), json!(left));
	}
	if python && let Some(session_id) = reply.session_id {
		object.insert("session_id".into(), json!(session_id));
	}
	let terminal = !matches!(status, "queued" | "running");
	let mut output = Vec::new();
	let mut error = Value::Null;
	let mut failed = false;
	if python && let Some(cell) = &reply.python_result {
		output.extend_from_slice(cell["stdout"].as_str().unwrap_or_default().as_bytes());
		if cell["truncated"] == true {
			object.insert("truncated".into(), json!(true));
		}
		if cell["status"] == "failed" {
			failed = true;
			error = match cell["code"].as_str() {
				Some(code) => error_value(
					&agent_code(code),
					cell["message"]
						.as_str()
						.unwrap_or("The Python session failed"),
				),
				None => error_value(
					"PYTHON_ERROR",
					"The cell raised an exception; the traceback is in the output.",
				),
			};
		}
	} else if python && status == "completed" {
		// The cell helper ended without a cell result: the interpreter exited or
		// crashed (os._exit, a closed socket). Its diagnostic is the output.
		failed = true;
		output = decode(reply.stdout.as_deref());
		let stderr = decode(reply.stderr.as_deref());
		if !stderr.is_empty() {
			if !output.is_empty() && !output.ends_with(b"\n") {
				output.push(b'\n');
			}
			output.extend_from_slice(&stderr);
		}
		error = error_value(
			"PYTHON_SESSION_ENDED",
			&format!(
				"The Python interpreter ended before the cell finished (exit code {}); its variables are gone.",
				reply
					.exit_code
					.map_or_else(|| "unknown".to_owned(), |code| code.to_string())
			),
		);
	} else if !python {
		output = decode(reply.stdout.as_deref());
		// While the command runs only stdout grows, so offsets stay valid;
		// stderr follows it once the command has ended.
		if terminal {
			let stderr = decode(reply.stderr.as_deref());
			if !stderr.is_empty() {
				if !output.is_empty() && !output.ends_with(b"\n") {
					output.push(b'\n');
				}
				output.extend_from_slice(&stderr);
			}
		}
		if reply.truncated == Some(true) {
			object.insert("truncated".into(), json!(true));
		}
	}
	if python && reply.session_replaced == Some(true) {
		// The cell ran in a new interpreter: say so before its output (#745).
		object.insert("session_reset".into(), json!(true));
		let mut notice = format!("{}\n", PodNotice::SessionReset.notice().render()).into_bytes();
		notice.extend_from_slice(&output);
		output = notice;
	}
	// A Runner that could not read the output of a running command says nothing
	// about it, and an Agent keeps what it could read before.
	if terminal || python || reply.stdout.is_some() || !object.contains_key("preview_bytes") {
		object.insert("preview_bytes".into(), json!(STANDARD.encode(&output)));
		object.remove("preview");
	}
	if let Some(code) = reply.exit_code {
		object.insert("exit_code".into(), json!(code));
	}
	let state = match status {
		"queued" => OperationState::Submitted,
		"running" => OperationState::Running,
		"completed" if failed => OperationState::Failed,
		"completed" => OperationState::Completed,
		"timed_out" => {
			let seconds = operation.input["seconds"].as_u64().unwrap_or_default();
			error = serde_json::to_value(CapabilityError::command_timed_out_in_pod(&TimedOut {
				limit_seconds: seconds,
				maximum_seconds: operation.input["maximum_seconds"]
					.as_u64()
					.unwrap_or(seconds),
				revision: operation.input["revision"].as_i64().unwrap_or_default(),
				python,
			}))
			.expect("serializable error");
			object.insert("deadline_expired".into(), json!(true));
			OperationState::Failed
		}
		"stopped" | "cancelled" => OperationState::Cancelled,
		"interrupted" => {
			error = error_value(
				"EXECUTION_UNVERIFIED",
				"The command stopped before its result was saved; its effects are unknown. Inspect the Scratch Space before running it again.",
			);
			OperationState::Uncertain
		}
		_ => {
			if let Some(code) = &reply.error_code {
				error = error_value(
					&agent_code(code),
					reply.message.as_deref().unwrap_or("The command failed"),
				);
			}
			OperationState::Failed
		}
	};
	if terminal {
		// A deadline is shown only while the command runs (#756).
		object.remove("started_at");
		// A `failed` Background start whose watcher never ran still owes its
		// stop until the Runner clears `stop_pending`.
		object.insert(
			"termination_confirmed".into(),
			json!(
				(state != OperationState::Uncertain || reply.stop_reason.is_some())
					&& reply.stop_pending != Some(true)
			),
		);
		object.insert(
			"effects_may_have_occurred".into(),
			json!(reply.outcome.as_deref() != Some("not_started")),
		);
	}
	if !error.is_null() {
		object.insert("error".into(), error);
	}
	(state, result)
}

/// A refusal the Runner answered before running anything.
fn refused(operation: &PodOperation, code: &str, message: &str) -> Value {
	let mut result = operation.result.clone();
	if !result.is_object() {
		result = json!({});
	}
	let object = result.as_object_mut().expect("object result");
	object.remove("dispatch_pending");
	object.remove("pod_admission_pending");
	object.remove("waiting_reason");
	object.remove("placement_stale_since");
	object.insert("runner_acknowledged".into(), json!(true));
	object.insert("termination_confirmed".into(), json!(true));
	object.insert("effects_may_have_occurred".into(), json!(false));
	object.insert("error".into(), error_value(&agent_code(code), message));
	result
}

fn now() -> f64 {
	chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// An Execution Pod error as the tool layer reports it. A Runner answer the Agent reads
/// keeps its own typed fault.
pub fn tool_error(error: ExecutionPodError) -> Error {
	match error {
		ExecutionPodError::Remote { code, message, .. } => {
			let WaitClass::Agent(answer) = code.wait_class() else {
				return Error::Port(Box::new(PodOutage {
					code,
					message,
					may_have_run: true,
				}));
			};
			let fault = PodFault::Runner {
				answer,
				code: agent_code(&code.to_string()),
				words: message,
			};
			if !answer.left_effects() {
				return fault.into();
			}
			// The Runner may have changed something, so this cannot say that nothing ran.
			// `apply_patch` turns these into a receipt before they reach here.
			if code == ExecutionPodErrorCode::FileHelperFailed {
				Error::Conflict(fault.to_string())
			} else {
				Error::Invalid(fault.to_string())
			}
		}
		ExecutionPodError::Transport(error) => error,
	}
}

/// One admission attempt that waits out a running Space Base transfer. For
/// callers that are not durable operations and cannot yield to the sweep: the
/// transfer runs in its own job (#1424), so they poll it. A stalled or failed
/// transfer ends the wait.
pub async fn try_ensure_staged(
	outside: &mut crate::OutsideTx,
	runtime: &dyn crate::ports::capabilities::execution_pod::ExecutionPodRuntime,
	settings: &crate::ports::capabilities::execution_pod::ExecutionPodSettings,
) -> std::result::Result<crate::ports::capabilities::execution_pod::PodReceipt, ExecutionPodError> {
	loop {
		match runtime.try_ensure(outside, settings).await {
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::SpaceBaseStaging,
				..
			}) => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
			result => return result,
		}
	}
}

/// Start the Pod if needed. Never call this inside an authority transaction:
/// a first start waits for the Pod to become ready.
pub async fn ensure(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
) -> std::result::Result<(), ExecutionPodError> {
	context.ensure(outside).await.map(|_| ())
}

/// Return whether a submitted Pod command was refused prior to Runner dispatch
/// and may still wait before sending.
pub fn is_pre_dispatch_refused(operation: &PodOperation) -> bool {
	operation.state == OperationState::Submitted
		&& operation.result["dispatch_pending"] == true
		&& (operation.result["pod_admission_pending"] == true
			|| !operation.result["admission_wait_since"].is_null())
}

/// Record why the command waits. #1384 bounds the wait with the Deployment's
/// capacity wait limit; storage holds keep the existing pre-dispatch state.
async fn waiting_for_capacity(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	operation: &PodOperation,
	reason: &str,
) -> Result<()> {
	let mut result = operation.result.as_object().cloned().unwrap_or_default();
	if result.contains_key("placement_wait")
		|| result.get("waiting_reason").and_then(Value::as_str) != Some(reason)
	{
		result.insert("waiting_reason".into(), json!(reason));
		repository
			.save_attempt(outside, operation, operation.state, &Value::Object(result))
			.await?;
	}
	Ok(())
}

/// Wait for the background Space Base transfer. The 600 s placement clock does
/// not run meanwhile: a lapsed lease during staging is re-placed at once and the
/// transfer resumes (#1424).
async fn waiting_for_space_base(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	operation: &PodOperation,
) -> Result<()> {
	const REASON: &str = "Space Base staging";
	let mut result = operation.result.as_object().cloned().unwrap_or_default();
	let had_clock = result.remove("placement_stale_since").is_some();
	if had_clock
		|| result.contains_key("placement_wait")
		|| result.get("waiting_reason").and_then(Value::as_str) != Some(REASON)
	{
		result.insert("waiting_reason".into(), json!(REASON));
		repository
			.save_attempt(
				outside,
				operation,
				OperationState::Prepared,
				&Value::Object(result),
			)
			.await?;
	}
	Ok(())
}

/// How long a command that was never sent waits for a stale Task Pod placement.
/// A stopped Pod is replaced once the Runner reports its end and the server
/// places a new generation, which takes a few lease intervals. A placement still
/// stale after this will not heal by waiting (#1376).
const STALE_PLACEMENT_SECONDS: f64 = 600.0;

/// Wait for the server to place a new Task Pod generation, or end the command
/// unsent once the wait has lasted [`STALE_PLACEMENT_SECONDS`]. Only for a
/// command the Runner has not admitted, so ending it has no effects.
async fn stale_placement(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	operation: &PodOperation,
) -> Result<()> {
	let current = now();
	match operation.result["placement_stale_since"].as_f64() {
		Some(since) if current - since >= STALE_PLACEMENT_SECONDS => repository
			.save_attempt(
				outside,
				operation,
				OperationState::Failed,
				&refused(
					operation,
					"TASK_POD_PLACEMENT_CHANGED",
					"The Task Pod was replaced and no new Pod became available, so the command did not run. Submit it again.",
				),
			)
			.await
			.map(|_| ()),
		Some(_) if operation.state == OperationState::Prepared && operation.result.get("placement_wait").is_none() => Ok(()),
		_ => {
			let mut result = operation.result.as_object().cloned().unwrap_or_default();
			result
				.entry("placement_stale_since")
				.or_insert_with(|| json!(current));
			for field in [
				"dispatch_pending",
				"runner_acknowledged",
				"pod_admission_pending",
				"execution_fence",
			] {
				result.remove(field);
			}
			repository
				.save_attempt(
					outside,
					operation,
					OperationState::Prepared,
					&Value::Object(result),
				)
				.await
				.map(|_| ())
		}
	}
}

/// Whether a submit could follow an earlier send of the same operation id.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dispatch {
	/// The `prepared` → `submitted` save just won: nothing was sent before.
	First,
	/// `dispatch_pending` was already saved, so an earlier send may have
	/// reached the Runner and lost its reply.
	Resend,
}

async fn submit(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	operation: &PodOperation,
	context: &PodContext,
	dispatch: Dispatch,
) -> Result<()> {
	let request = command_request(operation, context)?;
	// A withdrawal or cancel may have moved the row since it was read; such a
	// row is never sent.
	let current = repository.load(outside, operation.id).await?;
	if current.state != operation.state
		|| current.result["dispatch_pending"] != true
		|| current.run_finished
		|| current.run_cancelled
	{
		return Ok(());
	}
	let reply = if operation.kind == PYTHON {
		// The Runner selects the interpreter and queues the cell together.
		// The credential authorizes a fresh interpreter (ADR 0136).
		context.runtime.python_cell(outside, &request).await
	} else {
		context.runtime.execute(outside, &request).await
	};
	match reply {
		Ok(reply) => {
			let (state, result) = observe(operation, &reply, now());
			repository
				.save(outside, operation.id, operation.state, state, &result)
				.await?;
			Ok(())
		}
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandRefused,
			..
		}) => {
			// A cancel or withdrawal refused this id first; it never ran.
			let mut result = refused(
				operation,
				"CANCELLED",
				"The command was cancelled before it started.",
			);
			result["termination_confirmed"] = json!(true);
			repository
				.save(
					outside,
					operation.id,
					operation.state,
					OperationState::Cancelled,
					&result,
				)
				.await?;
			Ok(())
		}
		// The Runner refuses a stale generation before it journals the command,
		// so only a first send is known unsent and may move to a new placement.
		// A resend may follow a send that ran and lost its reply; it polls the
		// receipt below and ends uncertain if the generation moved.
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::StaleGeneration,
			..
		}) if dispatch == Dispatch::First => stale_placement(outside, repository, &current).await,
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandConflict,
			..
		}) => {
			// The Runner already holds a request under this id, so an earlier
			// send arrived and may have run. Its record decides, never "no
			// effects" (#1822).
			let (state, result) = match context
				.runtime
				.result(outside, &operation.id.to_string())
				.await
			{
				Ok(reply) => observe(operation, &reply, now()),
				Err(_) => {
					let mut result = operation.result.clone();
					if !result.is_object() {
						result = json!({});
					}
					let object = result.as_object_mut().expect("object result");
					object.remove("dispatch_pending");
					object.remove("pod_admission_pending");
					object.insert("termination_confirmed".into(), json!(false));
					object.insert("effects_may_have_occurred".into(), json!(true));
					object.insert(
						"error".into(),
						error_value(
							"EXECUTION_UNVERIFIED",
							"The Runner already holds this command identity, and its record could not be read; its effects are unknown. Inspect the Scratch Space before running it again.",
						),
					);
					(OperationState::Uncertain, result)
				}
			};
			repository
				.save(outside, operation.id, operation.state, state, &result)
				.await?;
			Ok(())
		}
		Err(ExecutionPodError::Remote { code, message, .. })
			if !matches!(code.wait_class(), WaitClass::Agent(_))
				&& code != ExecutionPodErrorCode::SessionReset =>
		{
			// Pre-dispatch refusals can retry the existing operation id. For
			// any other failure, poll the receipt before another dispatch.
			let unsent = matches!(
				code,
				ExecutionPodErrorCode::QueueFull
					| ExecutionPodErrorCode::PodUnavailable
					| ExecutionPodErrorCode::RunnerDiskFull
					| ExecutionPodErrorCode::AdmissionUnverified
					| ExecutionPodErrorCode::PodUpdating
					| ExecutionPodErrorCode::SessionInterrupted
					| ExecutionPodErrorCode::TerminationUnconfirmed
					| ExecutionPodErrorCode::PurgeInProgress
			);
			if code == ExecutionPodErrorCode::QueueFull {
				// Command Admission has its own deadline, starting at the first refusal.
				let now = chrono::Utc::now();
				let mut current = current;
				// The Agent sees the reason while the command waits; re-save when it changes.
				if current.result["admission_wait_since"].is_null()
					|| current.result["waiting_reason"].as_str() != Some(message.as_str())
				{
					let mut result = current.result.clone();
					if current.result["admission_wait_since"].is_null() {
						result["admission_wait_since"] =
							json!(now.timestamp_millis() as f64 / 1000.0);
					}
					result["waiting_reason"] = json!(message);
					repository
						.save(outside, operation.id, current.state, current.state, &result)
						.await?;
					current = repository.load(outside, operation.id).await?;
				}
				let started_at = current.result["admission_wait_since"]
					.as_f64()
					.and_then(|seconds| {
						chrono::DateTime::from_timestamp_millis((seconds * 1000.0).round() as i64)
					})
					.unwrap_or(now);
				return Err(Error::Port(Box::new(crate::recovery::DependencyWait {
					outage_id: None,
					probes: true,
					service: "Scratch Space".into(),
					reason: message,
					asked: None,
					started_at,
					next_try: now + chrono::Duration::seconds(10),
				})));
			}
			if code == ExecutionPodErrorCode::PodUnavailable {
				let mut result = current.result.clone();
				result["pod_admission_pending"] = json!(true);
				repository
					.save(outside, operation.id, current.state, current.state, &result)
					.await?;
			} else if !unsent {
				let mut result = current.result.clone();
				let object = result.as_object_mut().expect("submitted operation");
				object.remove("dispatch_pending");
				object.remove("pod_admission_pending");
				repository
					.save(
						outside,
						operation.id,
						operation.state,
						OperationState::Submitted,
						&result,
					)
					.await?;
			}
			if let Some(wait) = context.refused(&code, &message).await {
				return Err(Error::Port(Box::new(wait)));
			}
			Err(Error::Port(Box::new(PodOutage {
				code,
				message,
				may_have_run: !unsent,
			})))
		}
		Err(ExecutionPodError::Remote { code, message, .. }) => {
			// The Runner answered, so it holds nothing for this operation.
			let mut result = refused(operation, &code.to_string(), &message);
			if code == ExecutionPodErrorCode::SessionReset {
				result["session_reset"] = json!(true);
			}
			repository
				.save(
					outside,
					operation.id,
					operation.state,
					OperationState::Failed,
					&result,
				)
				.await?;
			Ok(())
		}
		// Unknown outcome: the next pass sends the same request again, which
		// the Runner answers from its journal if it already holds it.
		Err(ExecutionPodError::Transport(error)) => Err(error),
	}
}

/// Advance one Pod operation by one step.
pub async fn drive(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	id: Uuid,
) -> Result<()> {
	let operation = repository.load(outside, id).await?;
	if !operation.state.active() {
		if operation.run_cancelled
			&& operation.result["left_running"].is_string()
			&& operation.result["run_stop_confirmed"] != true
		{
			let context = repository.context(outside, &operation).await?;
			context
				.runtime
				.stop_run(
					outside,
					context.scratch_space_id(),
					&operation.run_id.to_string(),
					RunStopReason::RunCancelled,
				)
				.await
				.map_err(tool_error)?;
			let mut result = operation.result.clone();
			result["run_stop_confirmed"] = json!(true);
			repository
				.save_attempt(outside, &operation, operation.state, &result)
				.await?;
		}
		return Ok(());
	}
	if operation.state == OperationState::Prepared
		&& (operation.run_finished || operation.run_cancelled || operation.admission_disabled)
	{
		let mut result = if operation.admission_disabled
			&& !(operation.run_finished || operation.run_cancelled)
		{
			refused(
				&operation,
				"CAPABILITIES_DISABLED",
				"Capability admission was turned off before the command started.",
			)
		} else {
			refused(
				&operation,
				"RUN_NOT_ACTIVE",
				"The Run finished before the command started.",
			)
		};
		result["termination_confirmed"] = json!(true);
		repository
			.save_attempt(outside, &operation, OperationState::Cancelled, &result)
			.await?;
		return Ok(());
	}
	let defer_for_capacity = !operation.run_finished
		&& !operation.run_cancelled
		&& !operation.admission_disabled
		&& (operation.state == OperationState::Prepared || is_pre_dispatch_refused(&operation));
	if operation.state == OperationState::Prepared
		&& !repository.placement_ready(outside, &operation).await?
	{
		return Ok(());
	}
	let context = match repository.context(outside, &operation).await {
		Err(error)
			if operation.state == OperationState::Prepared && error.is_placement_contention() =>
		{
			let busy = error
				.placement_contention()
				.expect("typed placement failure");
			return repository
				.defer_placement(outside, &operation, busy.space)
				.await;
		}
		Ok(context) => context,
		Err(Error::TaskPodCapacityPending(pending)) if defer_for_capacity => {
			return waiting_for_capacity(outside, repository, &operation, &pending.reason).await;
		}
		// The Task waited longer than the Deployment allows (#1384 decision 11).
		// The command was never sent, so it ends without effects.
		Err(Error::Conflict(message))
			if operation.state == OperationState::Prepared
				&& message.starts_with("TASK_CAPACITY_EXHAUSTED") =>
		{
			let detail = message
				.trim_start_matches("TASK_CAPACITY_EXHAUSTED")
				.trim_start_matches(':')
				.trim();
			repository
				.save_attempt(
					outside,
					&operation,
					OperationState::Failed,
					&refused(&operation, "TASK_CAPACITY_EXHAUSTED", detail),
				)
				.await?;
			return Ok(());
		}
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::Unauthorized)
			if operation.state == OperationState::Prepared =>
		{
			repository
				.save_attempt(
					outside,
					&operation,
					OperationState::Failed,
					&refused(
						&operation,
						"SCRATCH_SPACE_UNAVAILABLE",
						"The Run's Scratch Space cannot run commands now, or the Run's authority was revoked.",
					),
				)
				.await?;
			return Ok(());
		}
		// A row the Runner may already hold can no longer be observed or stopped
		// through this Run: its authority was revoked (the Read Recheck stops the
		// Run's processes) or its Scratch Space is gone. Retrying would keep it
		// active forever, so it ends with an unknown outcome.
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::Unauthorized) => {
			if operation.input["background"] == true
				&& let Some(reply) = repository
					.background_after_context_lost(outside, &operation)
					.await?
			{
				if !matches!(reply.status.as_str(), "queued" | "running") {
					let (state, result) = observe(&operation, &reply, now());
					repository
						.save_attempt(outside, &operation, state, &result)
						.await?;
				}
				return Ok(());
			}
			let mut result = operation.result.clone();
			if !result.is_object() {
				result = json!({});
			}
			result["termination_confirmed"] = json!(false);
			result["error"] = error_value(
				"EXECUTION_UNVERIFIED",
				"The Run's authority or its Scratch Space ended while this command was active; its effects are unknown.",
			);
			repository
				.save_attempt(outside, &operation, OperationState::Uncertain, &result)
				.await?;
			return Ok(());
		}
		Err(error) => return Err(error),
	};
	if operation.state != OperationState::Prepared
		&& let Some(fence) = context.runtime.execution_fence()
		&& operation.result.get("execution_fence") != Some(&json!(fence))
	{
		let mut result = operation.result.clone();
		if !result.is_object() {
			result = json!({});
		}
		result["outcome"] = json!("unknown");
		result["error"] = error_value(
			"POD_INTERRUPTED",
			"The Task Pod generation changed while the command was in flight. Its effects are unknown.",
		);
		repository
			.save_attempt(outside, &operation, OperationState::Uncertain, &result)
			.await?;
		return Ok(());
	}
	let dispatch_pending = operation.result["dispatch_pending"] == true;
	match operation.state {
		OperationState::Prepared => {
			if let Err(error) = context.runtime.try_ensure(outside, &context.settings).await {
				return match error {
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::StaleGeneration,
						..
					} => stale_placement(outside, repository, &operation).await,
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::NodeCacheFull,
						..
					} => {
						waiting_for_capacity(outside, repository, &operation, "node cache full")
							.await
					}
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::SpaceBaseStaging,
						..
					} => waiting_for_space_base(outside, repository, &operation).await,
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
						..
					} => repository
						.save_attempt(
							outside,
							&operation,
							OperationState::Failed,
							&refused(
								&operation,
								"SPACE_BASE_STAGING_STALLED",
								"The Space Base could not reach the Runner, so the command did not run. Submit it again.",
							),
						)
						.await
						.map(|_| ()),
					// A pre-dispatch admission refusal is definite: the command never
					// reached the Runner, so it is never sent again. Ending the operation
					// with the Runner's code tells the Agent now. Waiting instead would
					// leave the row pending with only a sweep warning, because no sweep
					// records an outage for a command that was never admitted.
					ExecutionPodError::Remote { code, message, .. }
						if code == ExecutionPodErrorCode::AdmissionFailed =>
					{
						repository
							.save_attempt(
								outside,
								&operation,
								OperationState::Failed,
								&refused(&operation, &code.to_string(), &message),
							)
							.await
							.map(|_| ())
					}
					ExecutionPodError::Remote { code, message, .. }
						if !matches!(code.wait_class(), WaitClass::Agent(_)) =>
					{
						Err(Error::Port(Box::new(PodOutage {
							code,
							message,
							may_have_run: false,
						})))
					}
					ExecutionPodError::Remote { code, message, .. } => repository
						.save_attempt(
							outside,
							&operation,
							OperationState::Failed,
							&refused(&operation, &code.to_string(), &message),
						)
						.await
						.map(|_| ()),
					ExecutionPodError::Transport(error) => Err(error),
				};
			}
			// A command runs only on a Pod the server saw Running (#1731). The
			// Runner answered the ensure; the server's observation may lag it.
			match context.runtime.started(outside).await {
				Ok(true) => {}
				Ok(false) => {
					return waiting_for_capacity(
						outside,
						repository,
						&operation,
						"Task Pod starting",
					)
					.await;
				}
				Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::StaleGeneration,
					..
				}) => return stale_placement(outside, repository, &operation).await,
				Err(ExecutionPodError::Transport(error)) => return Err(error),
				Err(other) => return Err(tool_error(other)),
			}
			// Record the intent to send before sending, so a lost reply is
			// retried with the same request rather than treated as never sent.
			let mut pending = operation.result.clone();
			if !pending.is_object() {
				pending = json!({});
			}
			if let Some(fence) = context.runtime.execution_fence() {
				pending["execution_fence"] = json!(fence);
			}
			let fields = pending.as_object_mut().expect("object");
			fields.remove("waiting_reason");
			fields.remove("placement_wait");
			fields.remove("placement_recheck");
			pending["dispatch_pending"] = json!(true);
			pending["runner_acknowledged"] = json!(true);
			if !repository
				.save_attempt(outside, &operation, OperationState::Submitted, &pending)
				.await?
			{
				return Ok(());
			}
			let submitted = PodOperation {
				state: OperationState::Submitted,
				result: pending,
				..operation
			};
			submit(outside, repository, &submitted, &context, Dispatch::First).await
		}
		OperationState::Submitted
			if dispatch_pending
				&& !operation.run_finished
				&& !operation.run_cancelled
				&& !operation.admission_disabled =>
		{
			// A confirmed pre-dispatch refusal can restart admission on the same
			// fenced placement. A lost dispatch reply still follows Runner idempotency.
			if operation.result["pod_admission_pending"] == true
				&& let Err(error) = context.runtime.try_ensure(outside, &context.settings).await
			{
				return match error {
					// The Runner refused admission before this command reached it.
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::StaleGeneration,
						..
					} => stale_placement(outside, repository, &operation).await,
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::SpaceBaseStaging,
						..
					} => Ok(()),
					// A previous send may still arrive. Fence it before declaring no effects.
					ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
						..
					} => {
						Box::pin(refuse_unsent(
							outside,
							repository,
							&operation,
							&context,
							RefusalReason::Stalled,
						))
						.await
					}
					ExecutionPodError::Remote { code, message, .. }
						if !matches!(code.wait_class(), WaitClass::Agent(_)) =>
					{
						Err(Error::Port(Box::new(PodOutage {
							code,
							message,
							may_have_run: false,
						})))
					}
					other => Err(tool_error(other)),
				};
			}
			submit(outside, repository, &operation, &context, Dispatch::Resend).await
		}
		OperationState::Cancelling | OperationState::Submitted | OperationState::Running => {
			// Admission turned off stops active work too (the rollback contract).
			let stopping = operation.state == OperationState::Cancelling
				|| operation.run_cancelled
				|| operation.admission_disabled
				|| (operation.run_finished && operation.input["background"] != true);
			if operation.run_cancelled {
				context
					.runtime
					.stop_run(
						outside,
						context.scratch_space_id(),
						&operation.run_id.to_string(),
						RunStopReason::RunCancelled,
					)
					.await
					.map_err(tool_error)?;
			} else if stopping && operation.run_finished && operation.input["background"] != true {
				// The Run ended: stop all its foreground work, leaving its
				// Background processes and previews running.
				context
					.runtime
					.cancel_waiting(
						outside,
						context.scratch_space_id(),
						&operation.run_id.to_string(),
					)
					.await
					.map_err(tool_error)?;
			} else if stopping {
				// An explicit cancel stops only this command: a Run may have
				// several foreground commands running at once.
				let operation_id = operation.id.to_string();
				let stop = if operation.input["background"] == true {
					context
						.runtime
						.stop_background(outside, &operation_id)
						.await
				} else {
					context.runtime.stop_command(outside, &operation_id).await
				};
				match stop {
					Ok(_)
					| Err(ExecutionPodError::Remote {
						code: ExecutionPodErrorCode::CommandNotFound,
						..
					}) => {}
					Err(error) => return Err(tool_error(error)),
				}
			}
			match context
				.runtime
				.result(outside, &operation.id.to_string())
				.await
			{
				Ok(reply) => {
					let (mut state, result) = observe(&operation, &reply, now());
					state = operation.state.observed(state, stopping)?;
					if state != operation.state || result != operation.result {
						repository
							.save(outside, operation.id, operation.state, state, &result)
							.await?;
					}
					Ok(())
				}
				Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::CommandNotFound,
					..
				}) if dispatch_pending => {
					Box::pin(refuse_unsent(
						outside,
						repository,
						&operation,
						&context,
						RefusalReason::Missing { stopping },
					))
					.await
				}
				Err(ExecutionPodError::Remote {
					code: ExecutionPodErrorCode::CommandNotFound,
					..
				}) => {
					let mut result = operation.result.clone();
					result["termination_confirmed"] = json!(false);
					result["error"] = error_value(
						"EXECUTION_UNVERIFIED",
						"The Runner no longer knows this command; its effects are unknown.",
					);
					repository
						.save(
							outside,
							operation.id,
							operation.state,
							OperationState::Uncertain,
							&result,
						)
						.await
						.map(|_| ())
				}
				Err(error) => Err(tool_error(error)),
			}
		}
		_ => Ok(()),
	}
}

enum RefusalReason {
	Missing { stopping: bool },
	Stalled,
}

/// The Runner refuses the id, so a delayed send can never start it: then
/// it never ran. If the Runner had accepted it meanwhile, its reported state
/// is followed. Without an answer nothing is proven and it ends uncertain.
async fn refuse_unsent(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	operation: &PodOperation,
	context: &PodContext,
	reason: RefusalReason,
) -> Result<()> {
	let refusal = context
		.runtime
		.refuse_command(
			outside,
			&operation.id.to_string(),
			context.scratch_space_id(),
			&operation.run_id.to_string(),
		)
		.await;
	match refusal {
		Ok(refusal) if refusal.refused => {
			let (state, code, message) = match reason {
				RefusalReason::Missing { .. } => (
					OperationState::Cancelled,
					"CANCELLED",
					"The command was cancelled before it started.",
				),
				RefusalReason::Stalled => (
					OperationState::Failed,
					"SPACE_BASE_STAGING_STALLED",
					"The Space Base could not reach the Runner, so the command did not run. Submit it again.",
				),
			};
			let result = refused(operation, code, message);
			repository
				.save_attempt(outside, operation, state, &result)
				.await
				.map(|_| ())
		}
		Ok(_) => {
			// Accepted after all: the next answer about it decides.
			let reply = context
				.runtime
				.result(outside, &operation.id.to_string())
				.await
				.map_err(tool_error)?;
			let (mut state, result) = observe(operation, &reply, now());
			state = operation.state.observed(
				state,
				matches!(reason, RefusalReason::Missing { stopping: true }),
			)?;
			repository
				.save_attempt(outside, operation, state, &result)
				.await
				.map(|_| ())
		}
		Err(_) => {
			let mut result = operation.result.clone();
			if let Some(object) = result.as_object_mut() {
				object.remove("dispatch_pending");
				object.remove("pod_admission_pending");
				object.remove("runner_acknowledged");
			}
			result["termination_confirmed"] = json!(false);
			result["effects_may_have_occurred"] = json!(true);
			result["error"] = error_value(
				"EXECUTION_UNVERIFIED",
				"The command may not have reached the Runner, and a delayed send could still start it; its effects are unknown.",
			);
			repository
				.save_attempt(outside, operation, OperationState::Uncertain, &result)
				.await
				.map(|_| ())
		}
	}
}

/// End the commands in `ids` that still wait for their first Pod, because the
/// Runner refused to admit it. Such a Pod makes no volume, so a worker that
/// waits for the volume's claim never sees this answer itself (#2810). The
/// commands never reached the Runner and end without effects.
pub async fn refuse_waiting(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
	ids: Vec<Uuid>,
	code: ExecutionPodErrorCode,
	message: &str,
) -> Result<()> {
	for id in ids {
		let operation = repository.load(outside, id).await?;
		if operation.state == OperationState::Prepared {
			repository
				.save_attempt(
					outside,
					&operation,
					OperationState::Failed,
					&refused(&operation, &code.to_string(), message),
				)
				.await?;
		}
	}
	Ok(())
}

/// One pass over active Pod operations. A failing operation never holds up
/// another.
pub async fn sweep(
	outside: &mut crate::OutsideTx,
	repository: &dyn PodOperationRepository,
) -> Result<()> {
	for id in repository.pending(outside).await? {
		if let Err(error) = Box::pin(drive(outside, repository, id)).await {
			tracing::warn!(%id, %error, "pod operation pending");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
