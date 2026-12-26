//! Durable semantic retry planning never treats an expired dispatch lease as an unsent request.
use super::super::{Failure, PENDING_REPLAY_SECONDS};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;
/// Failed ends the current retry cycle. PAUSED is the original storage
/// spelling for remote manual recovery (ADR 0057), independent of Run control.

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum OperationState {
	#[serde(rename = "PENDING")]
	Pending,
	#[serde(rename = "ACTIVE")]
	Active,
	#[serde(rename = "WAITING")]
	Waiting,
	#[serde(rename = "READY")]
	Ready,
	#[serde(rename = "PAUSED")]
	Failed,
	#[serde(rename = "INVALIDATED")]
	Invalidated,
	#[serde(rename = "CANCELLED")]
	Cancelled,
}
impl OperationState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "PENDING",
			Self::Active => "ACTIVE",
			Self::Waiting => "WAITING",
			Self::Ready => "READY",
			Self::Failed => "PAUSED",
			Self::Invalidated => "INVALIDATED",
			Self::Cancelled => "CANCELLED",
		}
	}
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum RemoteAttempt {
	#[serde(rename = "RESERVING")]
	Reserving,
	#[serde(rename = "DISPATCHED")]
	Dispatched,
	#[serde(rename = "COMPLETED")]
	Completed,
	#[serde(rename = "ABORTED")]
	Aborted,
	#[serde(rename = "UNCERTAIN")]
	Uncertain,
}
impl RemoteAttempt {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Reserving => "RESERVING",
			Self::Dispatched => "DISPATCHED",
			Self::Completed => "COMPLETED",
			Self::Aborted => "ABORTED",
			Self::Uncertain => "UNCERTAIN",
		}
	}
}

impl OperationState {
	pub fn after_failure(delay: Option<i64>) -> Self {
		if delay.is_some() {
			Self::Waiting
		} else {
			Self::Failed
		}
	}
	pub fn can_retry(self) -> bool {
		matches!(self, Self::Failed | Self::Waiting)
	}
}
impl RemoteAttempt {
	pub fn interrupted(self) -> Self {
		match self {
			Self::Reserving => Self::Aborted,
			Self::Dispatched => Self::Uncertain,
			other => other,
		}
	}
}
#[derive(Debug, Clone)]
pub struct Record {
	pub id: Uuid,
	pub home_node: String,
	pub grant_id: Uuid,
	pub admission_id: Uuid,
	pub digest: String,
	pub binding: Value,
	pub state: OperationState,
	pub cycle: i32,
	pub failures: i32,
	pub attempt_id: Option<Uuid>,
	pub fence: i64,
	pub lease_until: Option<DateTime<Utc>>,
	pub next_attempt: Option<DateTime<Utc>>,
	pub error: Option<String>,
	pub receipt: Option<Value>,
}
#[derive(Debug, Clone)]
pub struct Attempt {
	pub operation_id: Uuid,
	pub id: Uuid,
	pub fence: i64,
	/// The operation's Retry Cycle when the attempt was claimed (ADR 0057).
	pub cycle: i32,
}
pub enum Claim {
	Attempt(Attempt),
	Ready {
		receipt: Box<super::Receipt>,
		/// The fence of the attempt that stored the receipt.
		fence: i64,
	},
}
pub fn reason(value: Option<&str>) -> Failure {
	value
		// A future permanent cause must not become an outage or an unchanged retry.
		.map(|s| serde_json::from_value(json!(s)).unwrap_or(Failure::ContextBudget))
		.unwrap_or(Failure::Unavailable)
}
/// Five automatic retries follow the initial attempt. This counter is stored
/// on the operation, not in an in-memory worker or an HTTP transport loop.
pub fn retry_delay(failures: i32) -> Option<i64> {
	(1..=5).contains(&failures).then(|| 1_i64 << failures)
}
pub enum ClaimPlan {
	Ready,
	Rejected(Failure),
	Expired { failures: i32, delay: Option<i64> },
	Fresh,
}
pub fn claim_plan(record: &Record, now: DateTime<Utc>) -> ClaimPlan {
	match record.state {
		OperationState::Ready => return ClaimPlan::Ready,
		OperationState::Failed => return ClaimPlan::Rejected(reason(record.error.as_deref())),
		OperationState::Invalidated => return ClaimPlan::Rejected(Failure::Invalidated),
		OperationState::Cancelled => return ClaimPlan::Rejected(Failure::Authority),
		OperationState::Pending | OperationState::Active | OperationState::Waiting => {}
	}
	if record.next_attempt.is_some_and(|due| due > now)
		|| record.lease_until.is_some_and(|until| until > now)
	{
		return ClaimPlan::Rejected(Failure::Pending);
	}
	if record.state == OperationState::Active {
		let failures = record.failures.saturating_add(1);
		ClaimPlan::Expired {
			failures,
			delay: retry_delay(failures),
		}
	} else {
		ClaimPlan::Fresh
	}
}
pub struct Retry {
	pub failures: i32,
	pub delay: Option<i64>,
	pub failure: Failure,
	pub state: OperationState,
}
pub fn retry(record: &Record, failure: Failure) -> Retry {
	// An earlier call may still answer, such as a native memory model attempt
	// inside its call deadline. The operation waits and spends none of its
	// outage retries (#233). Every fresh claim repeats the charged thread
	// embedding, so, as a worker does, only the first wait is a second and a
	// repeated one is `PENDING_REPLAY_SECONDS`.
	if failure == Failure::Pending {
		let repeated = reason(record.error.as_deref()) == Failure::Pending;
		return Retry {
			failures: record.failures,
			delay: Some(if repeated { PENDING_REPLAY_SECONDS } else { 1 }),
			failure,
			state: OperationState::Waiting,
		};
	}
	let failures = record
		.failures
		.saturating_add(i32::from(failure.transient()));
	let delay = failure.transient().then(|| retry_delay(failures)).flatten();
	let failure = if failure.transient() && delay.is_none() {
		Failure::RetriesExhausted
	} else {
		failure
	};
	let state = if failure == Failure::Invalidated {
		OperationState::Invalidated
	} else if delay.is_some() {
		OperationState::Waiting
	} else {
		OperationState::Failed
	};
	Retry {
		failures,
		delay,
		failure,
		state,
	}
}
#[cfg(test)]
mod tests;
