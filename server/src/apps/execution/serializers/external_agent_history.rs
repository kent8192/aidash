//! Reports written by the ACP adapter and read from an execution's history.

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{Error, Result};

pub(crate) const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ExternalAgentSource")]
pub enum Source {
	Client,
	Live,
	Replayed,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ExternalAgentActorKind")]
pub enum ActorKind {
	ExternalAgent,
}

#[derive(Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ExternalAgentRecord")]
pub struct Record {
	pub actor: ActorKind,
	pub source: Source,
	pub sequence: u64,
	pub observed_at_unix_ms: Option<u64>,
	pub session_id: String,
	pub method: String,
	pub payload: Value,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "ExternalAgentReport")]
pub struct Report {
	pub records: Vec<Record>,
}

impl Report {
	pub(crate) fn validate(&self) -> Result<()> {
		if self.records.is_empty() || self.records.len() > 4096 {
			return Err(Error::Invalid("expected 1 to 4096 ACP records".into()));
		}
		for (index, record) in self.records.iter().enumerate() {
			if record.sequence != index as u64 + 1
				|| record.session_id.is_empty()
				|| record.session_id.len() > 1024
				|| !record.payload.is_object()
				|| !matches!(
					record.method.as_str(),
					"session/prompt"
						| "session/update" | "session/request_permission"
						| "terminal/create"
						| "terminal/output"
						| "terminal/wait_for_exit"
						| "terminal/kill" | "terminal/release"
				) {
				return Err(Error::Invalid(
					"invalid ACP history record or sequence".into(),
				));
			}
		}
		if serde_json::to_vec(self)?.len() > MAX_REPORT_BYTES {
			return Err(Error::Invalid("ACP history report exceeds 4 MiB".into()));
		}
		Ok(())
	}
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[schemars(rename = "ExternalAgentExchangeDetail")]
pub struct ExchangeDetail {
	pub records: Vec<Record>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub findings: Option<aidash_application::external_agent::findings::Findings>,
}

#[derive(Deserialize, JsonSchema)]
pub struct HistoryQuery {
	pub before: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ExternalAgentExchange")]
pub struct Exchange {
	pub exchange_id: Uuid,
	pub captured_at: DateTime<Utc>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub started_at: Option<DateTime<Utc>>,
	pub record_count: i32,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub delegation_id: Option<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub previous_exchange_id: Option<Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub harness: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub status: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub history_recovery: Option<String>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub history_truncated: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub adapter_version: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub stop_reason: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub first_response_ms: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub turn_ms: Option<u64>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub recovered: bool,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "ExternalAgentPage")]
pub struct Page {
	pub exchanges: Vec<Exchange>,
	pub next_before: Option<Uuid>,
}
