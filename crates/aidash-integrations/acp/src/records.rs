//! Task-scoped ACP records. These payloads may contain the person's materials.

use std::{
	io::{self, Write},
	sync::atomic::{AtomicU64, Ordering},
	time::{SystemTime, UNIX_EPOCH},
};

use agent_client_protocol::v1::schema::{SessionId, SessionUpdate};
use serde::Serialize;
use serde_json::Value;

use crate::TurnEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordSource {
	Client,
	Live,
	Replayed,
}

/// A record belongs to one ACP exchange. The caller associates the exchange
/// with its Task and controls access to the saved payload.
#[derive(Serialize)]
pub struct ExternalAgentRecord {
	actor: &'static str,
	pub source: RecordSource,
	pub sequence: u64,
	pub observed_at_unix_ms: Option<u64>,
	pub session_id: SessionId,
	pub method: &'static str,
	pub payload: Value,
}

impl ExternalAgentRecord {
	/// Append the record as one JSON Lines entry to the caller's Task history.
	pub fn write_json_line(&self, mut writer: impl Write) -> io::Result<()> {
		serde_json::to_writer(&mut writer, self)?;
		writer.write_all(b"\n")
	}
}

#[derive(Default)]
pub(crate) struct RecordSequence(AtomicU64);

impl RecordSequence {
	pub(crate) fn emit(
		&self,
		observe: &impl Fn(TurnEvent),
		session: &SessionId,
		source: RecordSource,
		method: &'static str,
		payload: Value,
	) {
		let sequence = self.0.fetch_add(1, Ordering::Relaxed) + 1;
		let observed_at_unix_ms = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.ok()
			.and_then(|duration| u64::try_from(duration.as_millis()).ok());
		observe(TurnEvent::ExternalAgent(ExternalAgentRecord {
			actor: "external_agent",
			source,
			sequence,
			observed_at_unix_ms,
			session_id: session.clone(),
			method,
			payload,
		}));
	}
}

pub(crate) fn update_payload(update: &SessionUpdate, replayed: bool) -> Option<Value> {
	match update {
		SessionUpdate::UserMessageChunk(_) if replayed => {}
		SessionUpdate::AgentMessageChunk(_)
		| SessionUpdate::AgentThoughtChunk(_)
		| SessionUpdate::ToolCall(_)
		| SessionUpdate::ToolCallUpdate(_)
		| SessionUpdate::Plan(_)
		| SessionUpdate::PlanUpdate(_)
		| SessionUpdate::PlanRemoved(_)
		| SessionUpdate::UsageUpdate(_)
		| SessionUpdate::CompactionUpdate(_)
		| SessionUpdate::CompactionSummaryChunk(_)
		| SessionUpdate::SubagentUpdate(_)
		| SessionUpdate::SessionMessage(_)
		| SessionUpdate::SessionMessageChunk(_) => {}
		_ => return None,
	}
	let mut payload = payload_without_meta(update)?;
	if let SessionUpdate::ToolCall(call) = update {
		// ACP omits defaults when serializing a new tool call.
		payload["kind"] = serde_json::to_value(call.kind).ok()?;
		payload["status"] = serde_json::to_value(call.status).ok()?;
	}
	Some(payload)
}

pub(crate) fn payload_without_meta(value: &impl Serialize) -> Option<Value> {
	let mut value = serde_json::to_value(value).ok()?;
	value.as_object_mut()?.remove("_meta");
	Some(value)
}
