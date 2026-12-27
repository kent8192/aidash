//! Isolated transport for a previously admitted Journal cell.
use crate::{Error, Result, ports::capabilities::runner::RunnerTransport};
use aidash_domain::ForbiddenReason;
use aidash_domain::tool::{KnowledgeRefusal, Settlement};
use aidash_runner_protocol::{ExecutionPodErrorCode, isolated::*};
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

impl<'a> Cell<'a> {
	/// Digest the export once for one invocation. Every chunk and receipt
	/// poll of that invocation sends this same manifest; none rereads the
	/// export.
	pub fn prepare(&'a self) -> Prepared<'a> {
		Prepared {
			cell: self,
			input: IsolatedInput {
				path: ExportPath::Journal,
				size: self.export.len() as u64,
				digest: format!("{:x}", Sha256::digest(self.export)),
			},
		}
	}
}

/// A [`Cell`] with its immutable input manifest, built by [`Cell::prepare`].
pub struct Prepared<'a> {
	cell: &'a Cell<'a>,
	input: IsolatedInput<ExportPath>,
}

pub const SESSIONS: &str = "/v2/journal-eval/sessions";

pub async fn create(
	outside: &mut crate::OutsideTx,
	transport: &dyn RunnerTransport,
	run_id: Uuid,
	instance: &str,
) -> Result<Uuid> {
	let body = json!(CreateJournalSession {
		profile: JournalProfile::JournalEval,
		run_id
	});
	let session: JournalSession = serde_json::from_value(
		transport
			.request(outside, "POST", SESSIONS, Some(&body))
			.await?,
	)
	.map_err(|error| unreadable("journal Runner session reply", &error))?;
	if session.run_id != run_id || session.instance.to_string() != instance {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(session.session_id)
}

/// What the Runner or the stored record says is not the Agent's input. `Error::Json`
/// would become the receipt that calls the Agent's input unreadable.
fn unreadable(what: &str, error: &serde_json::Error) -> Error {
	Error::Internal(format!("{what} is unreadable: {error}"))
}

/// Whether the Runner has no record of the session or its operation.
pub fn lost(error: &Error) -> bool {
	error.runner_code() == Some(&ExecutionPodErrorCode::OperationNotFound)
}

pub async fn stop(
	outside: &mut crate::OutsideTx,
	transport: &dyn RunnerTransport,
	id: Uuid,
	data: &Value,
) -> Result<bool> {
	let body = json!(StopJournalSession {
		run_id: serde_json::from_value(data["run"].clone())
			.map_err(|error| unreadable("stored journal session Run", &error))?,
		instance: serde_json::from_value(data["runner_instance"].clone())
			.map_err(|error| unreadable("stored journal session Runner instance", &error))?
	});
	let reply = match transport
		.request(
			outside,
			"POST",
			&format!("{SESSIONS}/{id}/stop"),
			Some(&body),
		)
		.await
	{
		// The Runner may have closed the session, but this reply does not say so. The
		// caller stops it again with the next call.
		Ok(reply) => serde_json::from_value::<JournalStopped>(reply)
			.map_err(|_| Error::Conflict(super::TERMINATION_UNCONFIRMED.into()))?,
		// A Runner without the session runs nothing for it. A Pod left behind
		// has no network and reads only its own copy of the export (ADR 0237).
		Err(error) if lost(&error) => return Ok(true),
		Err(error) => return Err(error),
	};
	Ok(reply.termination_confirmed)
}

pub async fn query(
	outside: &mut crate::OutsideTx,
	transport: &dyn RunnerTransport,
	prepared: &Prepared<'_>,
	chunk: Option<InputChunk>,
) -> Result<Value> {
	let cell = prepared.cell;
	let body = json!(JournalQuery {
		profile: JournalProfile::JournalEval,
		run_id: cell.area,
		instance: cell.runner_instance.parse().map_err(|_| Error::Internal(
			"stored journal cell holds an unreadable Runner instance".into()
		))?,
		operation_id: cell.operation,
		usage_tenant: cell.tenant.into(),
		epoch: u32::try_from(cell.epoch)
			.ok()
			.and_then(std::num::NonZeroU32::new)
			.ok_or_else(|| Error::Internal("stored journal cell holds no epoch".into()))?,
		seconds: u32::try_from(cell.seconds.min(600))
			.ok()
			.and_then(std::num::NonZeroU32::new)
			.ok_or_else(|| Error::Internal("stored journal cell holds no time limit".into()))?,
		code: cell.code.into(),
		input: prepared.input.clone(),
		chunk
	});
	let reply = transport
		.request(
			outside,
			"POST",
			&format!("{SESSIONS}/{}/query", cell.session),
			Some(&body),
		)
		.await?;
	let receipt: IsolatedReceipt = serde_json::from_value(reply.clone())
		.map_err(|error| unreadable("journal Runner receipt", &error))?;
	if receipt.operation_id != cell.operation
		|| receipt.profile != IsolatedProfile::JournalEval
		|| receipt.acknowledged
		|| (receipt.writer_frozen && receipt.result_digest.is_none())
	{
		return Err(Error::Internal(
			"journal Runner receipt does not match its operation".into(),
		));
	}
	Ok(reply)
}

pub async fn submit(
	outside: &mut crate::OutsideTx,
	transport: &dyn RunnerTransport,
	prepared: &Prepared<'_>,
) -> Result<Value> {
	let cell = prepared.cell;
	let mut offset = 0;
	loop {
		let end = (offset + 4194304).min(cell.export.len());
		let reply = query(
			outside,
			transport,
			prepared,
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
			return Err(Error::ToolRefused(
				KnowledgeRefusal::JournalUploadIncomplete.boxed(),
			));
		}
		offset = end;
	}
}

/// Decode only completed, frozen cells, with a strict total output bound.
pub fn output(observed: &Value, maximum: usize) -> Result<Value> {
	if !matches!(observed["status"].as_str(), Some("completed" | "failed"))
		|| observed["writer_frozen"] != true
	{
		return Err(Error::ToolRefused(
			KnowledgeRefusal::JournalCellNotSettled.boxed(),
		));
	}
	let bytes = STANDARD
		.decode(
			observed["stdout"]
				.as_str()
				.ok_or_else(|| Error::Internal("journal Runner reply holds no stdout".into()))?,
		)
		.map_err(|_| Error::ToolRefused(KnowledgeRefusal::JournalOutputInvalid.boxed()))?;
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
	let result = json!({"contract":"aidash.journal.query/1", "stdout": &text[..end], "truncated": observed["truncated"] == true || end < text.len()});
	if observed["status"] == "failed" {
		return Ok(KnowledgeRefusal::JournalCellFailed {
			error: observed["error"]["message"]
				.as_str()
				.or_else(|| observed["error"].as_str())
				.unwrap_or_default()
				.chars()
				.take(256)
				.collect(),
			stdout: text[..end].to_owned(),
		}
		.receipt(Settlement::Failed));
	}
	Ok(result)
}

#[cfg(test)]
mod tests;
