//! Isolated transport for a previously admitted Journal cell.
use crate::{Error, Result, ports::capabilities::runner::RunnerTransport};
use aidash_runner_protocol::isolated::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

/// Persist this identity and the export digest before making any Runner request.
pub struct Cell<'a> {
	pub operation: Uuid,
	pub area: Uuid,
	pub session: Uuid,
	pub runner_instance: &'a str,
	pub epoch: i64,
	pub tenant: &'a str,
	pub code: &'a str,
	pub seconds: u64,
	pub export: &'a [u8],
}

pub const SESSIONS: &str = "/v2/journal-eval/sessions";

pub async fn create(transport: &dyn RunnerTransport, run_id: Uuid, instance: &str) -> Result<Uuid> {
	let body = json!(CreateJournalSession {
		profile: JournalProfile::JournalEval,
		run_id
	});
	let session: JournalSession =
		serde_json::from_value(transport.request("POST", SESSIONS, Some(&body)).await?)?;
	if session.run_id != run_id || session.instance.to_string() != instance {
		return Err(Error::Forbidden);
	}
	Ok(session.session_id)
}

pub async fn stop(transport: &dyn RunnerTransport, id: Uuid, data: &Value) -> Result<bool> {
	let body = json!(StopJournalSession {
		run_id: serde_json::from_value(data["run"].clone())?,
		instance: serde_json::from_value(data["runner_instance"].clone())?
	});
	let reply: JournalStopped = serde_json::from_value(
		transport
			.request("POST", &format!("{SESSIONS}/{id}/stop"), Some(&body))
			.await?,
	)?;
	Ok(reply.termination_confirmed)
}

pub async fn query(
	transport: &dyn RunnerTransport,
	cell: &Cell<'_>,
	chunk: Option<InputChunk>,
) -> Result<Value> {
	let body = json!(JournalQuery {
		profile: JournalProfile::JournalEval,
		run_id: cell.area,
		instance: cell.runner_instance.parse().map_err(|_| Error::Forbidden)?,
		operation_id: cell.operation,
		usage_tenant: cell.tenant.into(),
		epoch: u32::try_from(cell.epoch)
			.ok()
			.and_then(std::num::NonZeroU32::new)
			.ok_or(Error::Forbidden)?,
		seconds: u32::try_from(cell.seconds.min(600))
			.ok()
			.and_then(std::num::NonZeroU32::new)
			.ok_or(Error::Forbidden)?,
		code: cell.code.into(),
		input: IsolatedInput {
			path: ExportPath::Journal,
			size: cell.export.len() as u64,
			digest: format!("{:x}", Sha256::digest(cell.export))
		},
		chunk
	});
	let reply = transport
		.request(
			"POST",
			&format!("{SESSIONS}/{}/query", cell.session),
			Some(&body),
		)
		.await?;
	let receipt: IsolatedReceipt = serde_json::from_value(reply.clone())?;
	if receipt.operation_id != cell.operation
		|| receipt.profile != IsolatedProfile::JournalEval
		|| receipt.acknowledged
		|| (receipt.writer_frozen && receipt.result_digest.is_none())
	{
		return Err(Error::Forbidden);
	}
	Ok(reply)
}

pub async fn submit(transport: &dyn RunnerTransport, cell: &Cell<'_>) -> Result<Value> {
	let mut offset = 0;
	loop {
		let end = (offset + 4194304).min(cell.export.len());
		let reply = query(
			transport,
			cell,
			Some(InputChunk {
				offset: offset as u64,
				data: STANDARD.encode(&cell.export[offset..end]),
			}),
		)
		.await?;
		if reply["status"] != "awaiting_files" {
			return Ok(reply);
		}
		if end == cell.export.len() {
			return Err(Error::Conflict("JOURNAL_UPLOAD_INCOMPLETE".into()));
		}
		offset = end;
	}
}

/// Decode only completed, frozen cells, with a strict total output bound.
pub fn output(observed: &Value, maximum: usize) -> Result<Value> {
	if !matches!(observed["status"].as_str(), Some("completed" | "failed"))
		|| observed["writer_frozen"] != true
	{
		return Err(Error::Conflict("JOURNAL_CELL_NOT_SETTLED".into()));
	}
	let bytes = STANDARD
		.decode(observed["stdout"].as_str().ok_or(Error::Forbidden)?)
		.map_err(|_| Error::Invalid("invalid Journal Query output".into()))?;
	let text = String::from_utf8_lossy(&bytes);
	let end = text
		.char_indices()
		.map(|(i, _)| i)
		.take_while(|i| *i <= maximum)
		.last()
		.unwrap_or(0);
	let end = if text.len() <= maximum {
		text.len()
	} else {
		end
	};
	let mut result = json!({"contract":"aidash.journal.query/1", "stdout": &text[..end], "truncated": observed["truncated"] == true || end < text.len()});
	if observed["status"] == "failed" {
		result["error"] = json!({"message":observed["error"]["message"].as_str().unwrap_or("Cell failed").chars().take(256).collect::<String>()});
	}
	Ok(result)
}

#[cfg(test)]
mod tests;
