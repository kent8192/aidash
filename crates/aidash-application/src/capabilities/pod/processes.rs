//! Background processes of a Run in its Execution Pod: what a foreground
//! command left running when it ended (F32), and Live previews (#745). A Run
//! sees and stops only its own.
use super::files::in_pod;
use crate::{
	Error, Result,
	ports::capabilities::{
		execution_pod::{CommandResult, LogRequest},
		pod_operations::PodContext,
	},
};
use aidash_domain::capabilities::faults::PodFault;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

/// The most log bytes one read returns, as the Runner allows.
pub const LOG_BYTES: u32 = 262_144;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessLog {
	pub operation_id: String,
	/// `stdout` unless given.
	pub stream: Option<String>,
	pub offset: Option<u64>,
	pub limit: Option<u32>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessStop {
	pub operation_id: String,
}

fn view(process: &CommandResult) -> Value {
	json!({
		"operation_id": process.operation_id,
		"status": process.status,
		"exit_code": process.exit_code,
		"stop_reason": process.stop_reason,
	})
}

async fn owned(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
) -> Result<Vec<CommandResult>> {
	let listed = in_pod!(
		outside,
		context,
		context
			.runtime
			.backgrounds(outside, context.scratch_space_id())
	)?;
	Ok(listed
		.processes
		.into_iter()
		.filter(|process| process.run_id.as_deref() == Some(run_id))
		.collect())
}

/// This Run's Background processes in the Scratch Space's Pod.
pub async fn list(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
) -> Result<Value> {
	let processes = owned(outside, context, run_id).await?;
	Ok(json!({"processes": processes.iter().map(view).collect::<Vec<_>>()}))
}

async fn require_owned(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	operation_id: &str,
) -> Result<()> {
	if owned(outside, context, run_id)
		.await?
		.iter()
		.any(|process| process.operation_id == operation_id)
	{
		Ok(())
	} else {
		Err(PodFault::ProcessUnavailable {
			id: operation_id.into(),
		}
		.into())
	}
}

/// Read a bounded part of a Background process's output. Without `offset` it
/// returns the last `limit` bytes.
pub async fn log(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	input: ProcessLog,
) -> Result<Value> {
	let stream = input.stream.unwrap_or_else(|| "stdout".into());
	if !matches!(stream.as_str(), "stdout" | "stderr") {
		return Err(PodFault::InvalidLogStream.into());
	}
	let limit = input.limit.unwrap_or(65_536);
	if limit == 0 || limit > LOG_BYTES {
		return Err(PodFault::InvalidLogLimit {
			maximum: LOG_BYTES as u64,
		}
		.into());
	}
	require_owned(outside, context, run_id, &input.operation_id).await?;
	let request = LogRequest {
		operation_id: input.operation_id.clone(),
		stream,
		offset: input.offset,
		limit,
	};
	let chunk = in_pod!(
		outside,
		context,
		context.runtime.background_log(outside, &request)
	)?;
	let bytes = STANDARD.decode(&chunk.data).map_err(|_| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"decode log",
			"invalid Runner log encoding",
		)
	})?;
	Ok(json!({
		"operation_id": input.operation_id,
		"content": String::from_utf8_lossy(&bytes),
		"next_offset": chunk.next_offset,
		"eof": chunk.eof,
		"size": chunk.size,
	}))
}

/// Stop one of this Run's Background processes.
pub async fn stop(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	input: ProcessStop,
) -> Result<Value> {
	require_owned(outside, context, run_id, &input.operation_id).await?;
	let stopped = in_pod!(
		outside,
		context,
		context
			.runtime
			.stop_background(outside, &input.operation_id)
	)?;
	Ok(view(&stopped))
}

#[cfg(test)]
mod tests;
