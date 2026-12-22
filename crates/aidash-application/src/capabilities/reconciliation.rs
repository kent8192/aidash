//! Operation procedures authorize the worker, journal dispatch, and reconcile committed effects.
use crate::{
	Error, Result,
	ports::capabilities::{
		reconciliation::{
			Loaded, OperationReconciliationRepository, OperationReconciliationScope, in_scope,
		},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::operations::{
	MountedFile, lost_area_state,
	reconciliation::{Area, Limits, Snapshot},
	request_validation_failure, undelivered_refusal,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

pub async fn drive(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	id: Uuid,
) -> Result<()> {
	let snapshot = repository.snapshot(id).await?;
	let outcome = if snapshot.kind == aidash_domain::external_agent::TOOL {
		Box::pin(crate::external_agent::reconcile(
			outside, repository, runner, &snapshot, id,
		))
		.await
	} else {
		Box::pin(reconcile(outside, repository, runner, &snapshot, id)).await
	};
	match outcome {
		Err(Error::Forbidden | Error::Unauthorized | Error::NotFound(_)) => {
			repository.withdraw(outside, &snapshot).await
		}
		other => other,
	}
}

pub(crate) fn state_matches(
	current: &Snapshot,
	expected: &Snapshot,
	current_cancelling: bool,
	expected_cancelling: bool,
) -> bool {
	current.active()
		&& current_cancelling == expected_cancelling
		&& current.id == expected.id
		&& current.area_id == expected.area_id
		&& current.run_id == expected.run_id
		&& current.digest == expected.digest
		&& current.policy_revision == expected.policy_revision
		&& current.state == expected.state
		&& current.generation == expected.generation
		&& current.revision == expected.revision
		&& current.epoch == expected.epoch
		&& current.runner_instance == expected.runner_instance
		&& current.result == expected.result
}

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
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	snapshot: &Snapshot,
	id: Uuid,
) -> Result<()> {
	let plan = in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, _, cancelling)) =
				validate_and_authorize(scope, id, snapshot.run_id).await?
			else {
				return Ok(None);
			};
			let mut operation = loaded.operation;
			if cancelling && operation.state == "prepared" {
				operation.state = "cancelled".into();
				operation.result =
					json!({"termination_confirmed":true,"effects_may_have_occurred":false});
				scope.set_area("active").await?;
				scope.persist(&operation).await?;
				return Ok(None);
			}
			Ok(Some((operation, cancelling)))
		})
	})
	.await?;
	let Some((expected, cancelling)) = plan else {
		return Ok(());
	};

	let health = if cancelling {
		runner.request(outside, "GET", "/v1/health", None).await?
	} else {
		super::runner::verified_health(outside, runner, &repository.health_profile()?, false)
			.await?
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
	let send = in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, limits, current_cancelling)) =
				validate_and_authorize(scope, id, snapshot.run_id).await?
			else {
				return Ok(None);
			};
			let mut operation = loaded.operation;
			if !state_matches(&operation, &expected, current_cancelling, cancelling) {
				return Ok(None);
			}
			if operation.runner_changed(instance, cancelling) {
				operation.state = "uncertain".into();
				operation.result = json!({"error":"runner journal identity changed"});
				scope
					.set_area(lost_area_state(&operation.kind, true))
					.await?;
				scope.persist(&operation).await?;
				return Ok(None);
			}
			let prepared = operation.state == "prepared";
			// Older pending rows only recorded the intent. Freeze their body once too.
			if prepared
				|| (!cancelling
					&& operation.result["dispatch_pending"] == true
					&& operation.result["dispatch_request"].is_null())
			{
				let files = scope.dispatch_files(&operation).await?;
				if let Some((code, message)) =
					request_validation_failure(limits.working_bytes, &files)
				{
					operation.state = "failed".into();
					operation.result = json!({
						"error":{"code":code,"message":message},
						"termination_confirmed":true,
						"effects_may_have_occurred":false,
						"runner_acknowledged":true
					});
					scope.set_area("active").await?;
					scope.persist(&operation).await?;
					return Ok(None);
				}
				// The dispatching phase stays visible to the existing submitted-operation
				// sweep and cancellation protocol until acceptance replaces this result.
				let input = build_dispatch_request(&operation, &loaded.area, &files);
				operation.runner_instance = Some(instance.into());
				operation.state = "submitted".into();
				operation.result = json!({"dispatch_pending":true,"dispatch_request":input});
				scope.persist(&operation).await?;
				if prepared {
					return Ok(None);
				}
			}
			Ok(Some(operation))
		})
	})
	.await?;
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
				outside,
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
			.request(outside, "POST", "/v1/operations", Some(&request))
			.await?
	} else {
		runner
			.request(outside, "GET", &format!("/v1/operations/{id}"), None)
			.await?
	};

	if let Some(observed_id) = observed.get("operation_id")
		&& *observed_id != json!(id)
	{
		return Err(Error::Conflict("IDEMPOTENCY_CONFLICT".into()));
	}
	if observed["status"] == "awaiting_files" {
		if cancelling || !Box::pin(upload_inputs(outside, repository, runner, &expected)).await? {
			return Ok(());
		}
		runner
			.request(outside, "POST", &format!("/v1/operations/{id}/start"), None)
			.await?;
	}

	in_scope(repository, outside, snapshot, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, limits, current_cancelling)) =
				validate_and_authorize(scope, id, snapshot.run_id).await?
			else {
				return Ok(());
			};
			let area = loaded.area;
			let mut operation = loaded.operation;
			if !state_matches(&operation, &expected, current_cancelling, cancelling) {
				return Ok(());
			}
			if cancelling {
				operation.state = "cancelling".into();
			}
			match observed["status"].as_str() {
				Some("awaiting_files") => {
					operation.state = "submitted".into();
					operation.result = json!({});
				}
				Some("absent") => {
					operation.state = "uncertain".into();
					operation.result =
						json!({"error":"runner lost a previously accepted operation"});
					// A lost journal cannot prove a shell writer stopped.
					scope
						.set_area(lost_area_state(&operation.kind, true))
						.await?;
				}
				Some("completed" | "cancelled" | "failed")
					if observed["termination_confirmed"] == true =>
				{
					if observed["executed"] == false {
						operation.state = observed["status"].as_str().unwrap().into();
						operation.result = json!({"termination_confirmed":true,"effects_may_have_occurred":false,"runner_acknowledged":false});
						if !observed["error"].is_null() {
							operation.result["error"] = observed["error"].clone();
						}
						scope.set_area("active").await?;
						return scope.persist(&operation).await;
					}

					// Agent commands and Python cells now run in Execution Pods.

					scope.set_area("active").await?;
					operation.state = "failed".into();
					operation.result = json!({"termination_confirmed":true,"runner_acknowledged":false,
						"error":{"code":"EXECUTION_PATH_REMOVED","message":"This command ran on the Runner's per-command path, which no longer publishes files.","retryable":false}});
				}
				Some("uncertain") => {
					// The runner holds the Area while the previous writer may still be running.
					let held = observed["termination_confirmed"] != true;
					operation.state = "uncertain".into();
					operation.result = json!({"error":observed["error"],"termination_confirmed":observed["termination_confirmed"]});
					scope
						.set_area(lost_area_state(&operation.kind, held))
						.await?;
				}
				// `cancelling` is the runner retrying a held writer's stop proof.
				Some("accepted" | "starting" | "running" | "finishing" | "cancelling") => {
					if observed["status"] == "cancelling" {
						operation.state = "cancelling".into();
					} else if operation.state != "cancelling" {
						operation.state = if matches!(
							observed["status"].as_str(),
							Some("accepted" | "starting")
						) {
							"submitted"
						} else {
							"running"
						}
						.into();
					}
					let bytes = STANDARD
						.decode(observed["stdout"].as_str().unwrap_or_default())
						.map_err(|_| Error::Invalid("invalid runner output preview".into()))?;
					if bytes.len() > 16384 {
						return Err(Error::Invalid("runner preview limit".into()));
					}
					let mut start = bytes.len().saturating_sub(limits.read_bytes);
					while !super::projection::boundary(&bytes, start) {
						start += 1;
					}
					let offset = observed["stdout_offset"]
						.as_u64()
						.unwrap_or(0)
						.checked_add(start as u64)
						.ok_or_else(|| Error::Invalid("invalid runner output offset".into()))?;
					let preview = &bytes[start..];
					operation.result = json!({"preview":String::from_utf8_lossy(preview),"preview_bytes":STANDARD.encode(preview),"preview_offset":offset,"truncated":observed["truncated"]});
					// The Time Limit counts from the command's start, which only the
					// runner knows. A Python cell's start is when it was dispatched.
					if let Some(started) = observed["started_at"]
						.as_f64()
						.or_else(|| observed["running_at"].as_f64())
					{
						operation.result["started_at"] = json!(started);
					}
					let error = if observed["status"] == "cancelling"
						&& observed["termination_confirmed"] != true
					{
						json!({"code":"STOP_UNCONFIRMED","message":"The command's stop is unconfirmed. Saved files can be read; new commands receive AREA_BUSY. You may decide what to do next.","retryable":true})
					} else {
						observed["error"].clone()
					};
					if !observed["output_fetched_at"].is_null() {
						operation.result["output_fetched_at"] =
							observed["output_fetched_at"].clone();
					}
					if observed["termination_confirmed"] == true {
						operation.result["termination_confirmed"] = json!(true);
					}
					if !error.is_null() {
						operation.result["error"] = error;
					}
				}
				_ => return Err(Error::Internal("invalid runner operation state".into())),
			}
			scope.persist(&operation).await?;
			scope
				.event(json!({"operation_id":id,"area_id":area.id,"status":operation.state}))
				.await
		})
	})
	.await
}

async fn upload_inputs(
	outside: &mut crate::OutsideTx,
	repository: &dyn OperationReconciliationRepository,
	runner: &dyn RunnerTransport,
	expected: &Snapshot,
) -> Result<bool> {
	let id = expected.id;
	let files = in_scope(repository, outside, expected, move |scope, _| {
		Box::pin(async move {
			let Some((loaded, _, current_cancelling)) =
				validate_and_authorize(scope, id, expected.run_id).await?
			else {
				return Ok(None);
			};
			if !state_matches(&loaded.operation, expected, current_cancelling, false) {
				return Ok(None);
			}
			let current = scope.upload_files(&loaded.operation).await?;
			if let Some(request) = expected.result.get("dispatch_request") {
				let manifest = build_dispatch_request(&loaded.operation, &loaded.area, &current);
				if manifest["files"] != request["files"] {
					return Err(Error::Conflict("FILE_CHANGED".into()));
				}
			}
			Ok(Some(current))
		})
	})
	.await?;
	let Some(files) = files else {
		return Ok(false);
	};

	for file in files {
		let mut offset = 0;
		loop {
			let file_ref = &file;
			let chunk = in_scope(repository, outside, expected, move |scope, _| {
				Box::pin(async move {
					let Some((loaded, _, current_cancelling)) =
						validate_and_authorize(scope, id, expected.run_id).await?
					else {
						return Ok(None);
					};
					if !state_matches(&loaded.operation, expected, current_cancelling, false) {
						return Ok(None);
					}
					Ok(Some(scope.read_chunk(file_ref, offset).await?))
				})
			})
			.await?;
			let Some(bytes) = chunk else {
				return Ok(false);
			};
			let length = bytes.len() as u64;
			if (length == 0 && offset < file.size) || length > file.size - offset {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			runner
				.request(
					outside,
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
	in_scope(repository, outside, expected, move |scope, _| {
		Box::pin(async move {
			if let Some((loaded, _, cancelling)) =
				validate_and_authorize(scope, id, expected.run_id).await?
			{
				Ok(state_matches(
					&loaded.operation,
					expected,
					cancelling,
					false,
				))
			} else {
				Ok(false)
			}
		})
	})
	.await
}

#[cfg(test)]
mod tests;
