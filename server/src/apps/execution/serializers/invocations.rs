//! Durable invocation summaries exposed by the API.
use crate::apps::execution::models::{Invocation as InvocationRecord, states::InvocationStatus};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Invocation {
	pub idempotency_key: String,
	pub run_id: Uuid,
	pub tool: String,
	pub input: Value,
	pub status: String,
	pub result: Option<Value>,
	pub replay_safe: bool,
	#[serde(skip)]
	#[schemars(skip)]
	pub delivery_failures: i32,
	#[serde(skip)]
	#[schemars(skip)]
	pub delivery_pending: bool,
	#[serde(skip)]
	#[schemars(skip)]
	pub agent_refusal: bool,
	#[serde(skip)]
	#[schemars(skip)]
	pub uncertain_reason: Option<String>,
	pub created_at: DateTime<Utc>,
}
crate::native_record!(Invocation {
	idempotency_key,
	run_id,
	tool,
	input,
	status,
	result,
	replay_safe,
	delivery_failures,
	agent_refusal,
	delivery_pending,
	uncertain_reason,
	created_at
});

impl From<InvocationRecord> for Invocation {
	fn from(record: InvocationRecord) -> Self {
		Self {
			run_id: record.run_id(),
			idempotency_key: record.idempotency_key,
			tool: record.tool,
			input: record.input.into_inner(),
			status: match record.status {
				InvocationStatus::Started => "STARTED",
				InvocationStatus::Completed => "COMPLETED",
				InvocationStatus::Uncertain => "UNCERTAIN",
				InvocationStatus::Refused => "REFUSED",
				InvocationStatus::Unrecorded => "UNRECORDED",
			}
			.into(),
			result: record.result.map(|value| value.into_inner()),
			replay_safe: record.replay_safe,
			delivery_failures: record.delivery_failures,
			agent_refusal: record.agent_refusal,
			delivery_pending: record.delivery_pending,
			uncertain_reason: record.uncertain_reason,
			created_at: record.created_at,
		}
	}
}

impl From<Invocation> for aidash_domain::invocation::InvocationSummary {
	fn from(value: Invocation) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
			run_id: value.run_id,
			tool: value.tool,
			input: value.input,
			status: value.status,
			result: value.result,
			replay_safe: value.replay_safe,
			created_at: value.created_at,
		}
	}
}
impl From<aidash_domain::invocation::InvocationSummary> for Invocation {
	fn from(value: aidash_domain::invocation::InvocationSummary) -> Self {
		Self {
			idempotency_key: value.idempotency_key,
			run_id: value.run_id,
			tool: value.tool,
			input: value.input,
			status: value.status,
			result: value.result,
			replay_safe: value.replay_safe,
			delivery_failures: 0,
			agent_refusal: false,
			delivery_pending: false,
			uncertain_reason: None,
			created_at: value.created_at,
		}
	}
}
