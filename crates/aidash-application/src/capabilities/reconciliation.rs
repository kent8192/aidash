//! Operation procedures authorize the worker, journal dispatch, and reconcile committed effects.
use crate::{
	Error, Result,
	ports::capabilities::{
		reconciliation::{Loaded, OperationReconciliationRepository, OperationReconciliationScope},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::operations::runner::{RunnerEffect, RunnerFact};
use aidash_domain::capabilities::operations::{
	MountedFile, OperationEvent, OperationState, lost_area_state,
	reconciliation::{Area, Limits, Snapshot},
	request_validation_failure, undelivered_refusal,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn drive(
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	id: Uuid,
) -> Result<()> {
	let snapshot = repository.snapshot(id).await?;
	let outcome = if snapshot.kind == aidash_domain::external_agent::TOOL {
		Box::pin(crate::external_agent::reconcile(
			repository, runner, &snapshot, id,
		))
		.await
	} else {
		Box::pin(reconcile(repository, runner, &snapshot, id)).await
	};
	match outcome {
		Err(Error::Forbidden | Error::Unauthorized | Error::NotFound(_)) => {
			repository.withdraw(&snapshot).await
		}
		other => other,
	}
}

pub(crate) use aidash_domain::capabilities::operations::reconciliation::state_matches;
fn build_dispatch_request(operation: &Snapshot, area: &Area, files: &[MountedFile]) -> Value {
	let files = files
		.iter()
		.map(|file| {
			json!({
				"file_id": file.file_id,
				"path": file.path,
				"digest": file.digest,
				"scope": file.scope,
				"size": file.size
			})
		})
		.collect::<Vec<_>>();
	let mut input = json!({
		"operation_id": operation.id,
		"area_id": area.id,
		"epoch": operation.epoch,
		"digest": operation.digest,
		"kind": match operation.kind.as_str() { "code_interpreter" => "python", _ => "shell" },
		"code": operation.input["command"],
		"seconds": operation.input["seconds"],
		"files": files,
		"usage_tenant": operation.tenant,
	});
	if operation.kind == "code_interpreter" {
		input["session_id"] = operation.input["session_id"].clone();
	}
	input
}

async fn validate_and_authorize(
	scope: &mut dyn OperationReconciliationScope,
	id: Uuid,
	run_id: Uuid,
) -> Result<Option<(Loaded, Limits, bool)>> {
	let loaded = scope.load(id, run_id).await?;
	if !loaded.operation.active() {
		return Ok(None);
	}
	if !loaded.operation.writer_matches(&loaded.area) {
		return Err(Error::Forbidden);
	}
	let limits = scope.limits();
	let cancelling = loaded.operation.cancelling(limits, &loaded.run);
	if !cancelling {
		let config = scope.configuration().await?;
		let capability = &loaded.operation.kind;
		if !config.permits(capability) {
			return Err(Error::Forbidden);
		}
		scope.require_builtin(capability).await?;
	}
	Ok(Some((loaded, limits, cancelling)))
}

async fn reconcile(
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	id: Uuid,
) -> Result<()> {
	let mut scope = repository.begin(snapshot).await?;
	let mut plan = None;
	let read_outcome = async {
		let Some((loaded, _, cancelling)) =
			validate_and_authorize(&mut *scope, id, snapshot.run_id).await?
		else {
			return Ok(());
		};
		let mut operation = loaded.operation;
		if cancelling && operation.state == OperationState::Prepared {
			operation.state = operation.state.next(OperationEvent::Cancel)?.state;
			operation.result =
				json!({"termination_confirmed":true,"effects_may_have_occurred":false});
			scope.set_area("active").await?;
			return scope.persist(&operation).await;
		}
		plan = Some((operation, cancelling));
		Ok(())
	}
	.await;
	scope.finish(read_outcome).await?;
	let Some((expected, cancelling)) = plan else {
		return Ok(());
	};

	let health = if cancelling {
		runner.request("GET", "/v1/health", None).await?
	} else {
		super::runner::verified_health(runner, &repository.health_profile()?, false).await?
	};
	let instance = health["instance"].as_str().ok_or_else(|| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"read runner identity",
			"invalid runner identity",
		)
	})?;
	// Health can stall long enough for cancellation or a different worker to win.
	// Re-authorize the exact operation before sending any command.
	let mut scope = repository.begin(snapshot).await?;
	let mut send = None;
	let outcome = async {
		let Some((loaded, limits, current_cancelling)) =
			validate_and_authorize(&mut *scope, id, snapshot.run_id).await?
		else {
			return Ok(());
		};
		let mut operation = loaded.operation;
		if !state_matches(&operation, &expected, current_cancelling, cancelling) {
			return Ok(());
		}
		if operation.runner_changed(instance, cancelling) {
			operation.state = operation
				.state
				.observed(OperationState::Uncertain, cancelling)?;
			operation.result = json!({"error":"runner journal identity changed"});
			scope
				.set_area(lost_area_state(&operation.kind, true))
				.await?;
			return scope.persist(&operation).await;
		}
		let prepared = operation.state == OperationState::Prepared;
		// Older pending rows only recorded the intent. Freeze their body once too.
		if prepared
			|| (!cancelling
				&& operation.result["dispatch_pending"] == true
				&& operation.result["dispatch_request"].is_null())
		{
			let files = scope.dispatch_files(&operation).await?;
			if let Some((code, message)) = request_validation_failure(limits.working_bytes, &files)
			{
				operation.state = operation
					.state
					.observed(OperationState::Failed, cancelling)?;
				operation.result = json!({
					"error":{"code":code,"message":message},
					"termination_confirmed":true,
					"effects_may_have_occurred":false,
					"runner_acknowledged":true
				});
				scope.set_area("active").await?;
				return scope.persist(&operation).await;
			}
			// The dispatching phase stays visible to the existing submitted-operation
			// sweep and cancellation protocol until acceptance replaces this result.
			let input = build_dispatch_request(&operation, &loaded.area, &files);
			operation.runner_instance = Some(instance.into());
			if prepared {
				operation.state = operation
					.writer()
					.next(
						loaded.area.writer(),
						operation.state,
						OperationEvent::Dispatch,
					)?
					.state;
			}
			operation.result = json!({"dispatch_pending":true,"dispatch_request":input});
			scope.persist(&operation).await?;
			if prepared {
				return Ok(());
			}
		}
		send = Some(operation);
		Ok(())
	}
	.await;
	scope.finish(outcome).await?;
	let Some(expected) = send else {
		return Ok(());
	};

	let observed = if cancelling {
		let refusal = undelivered_refusal(
			&expected.result,
			&expected.digest,
			expected.runner_instance.as_deref(),
		);
		runner
			.request(
				"POST",
				&format!("/v1/operations/{id}/cancel"),
				refusal.as_ref(),
			)
			.await?
	} else if expected.result["dispatch_pending"] == true {
		let mut request = expected.result["dispatch_request"].clone();
		if request["operation_id"] != json!(id) || request["digest"] != expected.digest {
			return Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into()));
		}
		// JSONB may reorder object keys between the initial commit and a retry.
		request.sort_all_objects();
		runner
			.request("POST", "/v1/operations", Some(&request))
			.await?
	} else {
		runner
			.request("GET", &format!("/v1/operations/{id}"), None)
			.await?
	};

	if let Some(observed_id) = observed.get("operation_id")
		&& *observed_id != json!(id)
	{
		return Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into()));
	}
	if observed["status"] == "awaiting_files" {
		if cancelling || !Box::pin(upload_inputs(repository, runner, &expected)).await? {
			return Ok(());
		}
		runner
			.request("POST", &format!("/v1/operations/{id}/start"), None)
			.await?;
	}

	let mut scope = repository.begin(snapshot).await?;
	let outcome = async {
		let Some((loaded, limits, current_cancelling)) =
			validate_and_authorize(&mut *scope, id, snapshot.run_id).await?
		else {
			return Ok(());
		};
		let area = loaded.area;
		let operation = loaded.operation;
		if !state_matches(&operation, &expected, current_cancelling, cancelling) {
			return Ok(());
		}
		apply_observation(
			&mut *scope,
			&observed,
			operation,
			limits,
			cancelling,
			area.id,
		)
		.await
	}
	.await;
	scope.finish(outcome).await
}

async fn apply_observation(
	scope: &mut dyn OperationReconciliationScope,
	observed: &Value,
	mut operation: Snapshot,
	limits: Limits,
	cancelling: bool,
	area_id: Uuid,
) -> Result<()> {
	let id = operation.id;
	let invalid = || Error::Internal("invalid runner operation state".into());
	let fact: RunnerFact =
		serde_json::from_value(observed["status"].clone()).map_err(|_| invalid())?;
	let (next, effect) = fact
		.reconcile(
			operation.state,
			cancelling,
			observed["termination_confirmed"] == true,
			observed["executed"].as_bool(),
		)
		.map_err(|_| invalid())?;
	operation.state = next;
	match effect {
		RunnerEffect::Files => operation.result = json!({}),
		RunnerEffect::Lost => {
			operation.result = json!({"error":"runner lost a previously accepted operation"});
			scope
				.set_area(lost_area_state(&operation.kind, true))
				.await?;
		}
		RunnerEffect::NeverRan => {
			operation.result = json!({"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":false});
			if !observed["error"].is_null() {
				operation.result["error"] = observed["error"].clone();
			}
			scope.set_area("active").await?;
			return scope.persist(&operation).await;
		}
		RunnerEffect::LegacyOutput => {
			scope.set_area("active").await?;
			operation.result = json!({
				"termination_confirmed": true,
				"runner_acknowledged": false,
				"error": {
					"code": "EXECUTION_PATH_REMOVED",
					"message": "This command ran on the Runner's per-command path, which no longer publishes files.",
					"retryable": false,
				}
			});
		}
		RunnerEffect::Uncertain { writer_held } => {
			operation.result = json!({"error":observed["error"],"termination_confirmed":observed["termination_confirmed"]});
			scope
				.set_area(lost_area_state(&operation.kind, writer_held))
				.await?;
		}
		RunnerEffect::Preview { stop_unconfirmed } => {
			operation.result = preview(observed, limits.read_bytes)?;
			// The Time Limit counts from the command's start, which only the
			// runner knows. A Python cell's start is when it was dispatched.
			if let Some(started) = observed["started_at"]
				.as_f64()
				.or_else(|| observed["running_at"].as_f64())
			{
				operation.result["started_at"] = json!(started);
			}
			let error = if stop_unconfirmed {
				json!({"code":"STOP_UNCONFIRMED","message":"The command's stop is unconfirmed. Saved files can be read; new commands receive AREA_BUSY. You may decide what to do next.","retryable":true})
			} else {
				observed["error"].clone()
			};
			if !observed["output_fetched_at"].is_null() {
				operation.result["output_fetched_at"] = observed["output_fetched_at"].clone();
			}
			if observed["termination_confirmed"] == true {
				operation.result["termination_confirmed"] = json!(true);
			}
			if !error.is_null() {
				operation.result["error"] = error;
			}
		}
	}
	scope.persist(&operation).await?;
	scope
		.event(json!({"operation_id":id, "area_id":area_id, "status":operation.state}))
		.await
}

fn preview(observed: &Value, read_bytes: usize) -> Result<Value> {
	let bytes = STANDARD
		.decode(observed["stdout"].as_str().unwrap_or_default())
		.map_err(|_| Error::Invalid("invalid runner output preview".into()))?;
	if bytes.len() > 16384 {
		return Err(Error::Invalid("runner preview limit".into()));
	}
	let mut start = bytes.len().saturating_sub(read_bytes);
	while !super::projection::boundary(&bytes, start) {
		start += 1;
	}
	let offset = observed["stdout_offset"]
		.as_u64()
		.unwrap_or(0)
		.checked_add(start as u64)
		.ok_or_else(|| Error::Invalid("invalid runner output offset".into()))?;
	let preview = &bytes[start..];
	Ok(json!({
	"preview": String::from_utf8_lossy(preview),
	"preview_bytes": STANDARD.encode(preview),
	"preview_offset": offset,
	"truncated": observed["truncated"],
	}))
}

async fn upload_inputs(
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	expected: &Snapshot,
) -> Result<bool> {
	let id = expected.id;
	let mut scope = repository.begin(expected).await?;
	let mut files = None;
	let outcome = async {
		let Some((loaded, _, current_cancelling)) =
			validate_and_authorize(&mut *scope, id, expected.run_id).await?
		else {
			return Ok(());
		};
		if !state_matches(&loaded.operation, expected, current_cancelling, false) {
			return Ok(());
		}
		let current = scope.upload_files(&loaded.operation).await?;
		if let Some(request) = expected.result.get("dispatch_request") {
			let manifest = build_dispatch_request(&loaded.operation, &loaded.area, &current);
			if manifest["files"] != request["files"] {
				return Err(Error::Conflict("FILE_CHANGED".into()));
			}
		}
		files = Some(current);
		Ok(())
	}
	.await;
	scope.finish(outcome).await?;
	let Some(files) = files else {
		return Ok(false);
	};

	for file in files {
		let mut offset = 0;
		loop {
			let mut scope = repository.begin(expected).await?;
			let mut chunk = None;
			let outcome = async {
				let Some((loaded, _, current_cancelling)) =
					validate_and_authorize(&mut *scope, id, expected.run_id).await?
				else {
					return Ok(());
				};
				if !state_matches(&loaded.operation, expected, current_cancelling, false) {
					return Ok(());
				}
				chunk = Some(scope.read_chunk(&file, offset).await?);
				Ok(())
			}
			.await;
			scope.finish(outcome).await?;
			let Some(bytes) = chunk else {
				return Ok(false);
			};
			let length = bytes.len() as u64;
			if (length == 0 && offset < file.size) || length > file.size - offset {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			runner
				.request(
					"POST",
					&format!(
						"/v1/operations/{id}/inputs/{}?offset={offset}",
						file.file_id
					),
					Some(&json!({"data": STANDARD.encode(bytes)})),
				)
				.await?;
			offset += length;
			if offset == file.size {
				break;
			}
		}
	}
	// The last upload may also have raced a cancellation.
	let mut scope = repository.begin(expected).await?;
	let mut start = false;
	let outcome = async {
		if let Some((loaded, _, cancelling)) =
			validate_and_authorize(&mut *scope, id, expected.run_id).await?
		{
			start = state_matches(&loaded.operation, expected, cancelling, false);
		}
		Ok(())
	}
	.await;
	scope.finish(outcome).await?;
	Ok(start)
}

#[cfg(test)]
mod tests;
