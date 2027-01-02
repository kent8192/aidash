//! One durable history per Duty. Event contents are untrusted input.
use super::Duty;
use crate::ids::{DutyEventId, DutyId, RunId, WorkspaceId};
use crate::text::text_enum;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_EVENT_BYTES: usize = 256 * 1024;
pub const MAX_KEY_BYTES: usize = 256;

text_enum! {
	pub enum EventOutcome {
		Pending => "pending",
		Started => "started",
		Delivered => "delivered",
		Filtered => "filtered",
		Superseded => "superseded",
		Skipped => "skipped",
		Failed => "failed",
	}
}

/// The only information a poll or incoming webhook supplies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventInput {
	pub external_event_key: String,
	pub payload: Value,
}

impl EventInput {
	pub fn validate(&self) -> Result<()> {
		validate_key(&self.external_event_key)?;
		if serde_json::to_vec(&self.payload)?.len() > MAX_EVENT_BYTES {
			return Err(Error::Invalid(format!(
				"event payload exceeds {MAX_EVENT_BYTES} bytes"
			)));
		}
		Ok(())
	}
}

fn validate_key(key: &str) -> Result<()> {
	if key.trim().is_empty() || key.len() > MAX_KEY_BYTES || key.contains('\0') {
		return Err(Error::Invalid(format!(
			"an event key needs 1 to {MAX_KEY_BYTES} bytes without NUL"
		)));
	}
	Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DutyEvent {
	pub id: DutyEventId,
	pub workspace_id: WorkspaceId,
	pub duty_id: DutyId,
	pub external_event_key: String,
	pub coalesce_key: Option<String>,
	pub payload: Value,
	pub outcome: EventOutcome,
	pub reason: Option<String>,
	pub delivered_run_id: Option<RunId>,
	pub superseded_by_id: Option<DutyEventId>,
	pub attempts: i32,
	pub next_attempt_at: DateTime<Utc>,
	pub received_at: DateTime<Utc>,
	pub processed_at: Option<DateTime<Utc>>,
}

impl DutyEvent {
	pub(super) fn belongs_to(&self, duty: &Duty) -> bool {
		self.workspace_id == duty.workspace_id && self.duty_id == duty.id
	}

	/// Persist a failed attempt without opening an already processed event.
	pub fn retry(&mut self, now: DateTime<Utc>) -> Result<()> {
		self.require_pending()?;
		let delay = (1_i64 << self.attempts.clamp(0, 9)).min(300);
		self.attempts = self.attempts.saturating_add(1);
		self.next_attempt_at = now + Duration::seconds(delay);
		Ok(())
	}

	fn require_pending(&self) -> Result<()> {
		if self.outcome != EventOutcome::Pending {
			return Err(super::DutyRefusal::StaleDelivery.into());
		}
		Ok(())
	}

	pub fn end(&mut self, outcome: EventOutcome, reason: String, now: DateTime<Utc>) -> Result<()> {
		self.require_pending()?;
		if !matches!(outcome, EventOutcome::Skipped | EventOutcome::Failed)
			|| reason.trim().is_empty()
		{
			return Err(Error::Invalid(
				"a skipped or failed event requires a reason".into(),
			));
		}
		self.reason = Some(reason);
		self.finish(outcome, now);
		Ok(())
	}

	pub(super) fn finish(&mut self, outcome: EventOutcome, now: DateTime<Utc>) {
		self.outcome = outcome;
		self.processed_at = Some(now);
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intake {
	Recorded(DutyEventId),
	Duplicate(DutyEventId),
}

impl Duty {
	/// Persist this before acting on the event. Hold the Duty row lock and
	/// use the unique (duty_id, external_event_key) index for a competing insert.
	/// A retry never changes the first payload or supersedes a newer event.
	pub fn record(
		&self,
		history: &mut Vec<DutyEvent>,
		id: DutyEventId,
		input: EventInput,
		coalesce_key: Option<String>,
		now: DateTime<Utc>,
	) -> Result<Intake> {
		if let Some(prior) = history
			.iter()
			.find(|e| e.belongs_to(self) && e.external_event_key == input.external_event_key)
		{
			return Ok(Intake::Duplicate(prior.id));
		}
		if history.iter().any(|event| event.id == id) {
			return Err(Error::Conflict("the event id is already in use".into()));
		}
		input.validate()?;
		if let Some(key) = &coalesce_key {
			validate_key(key)?;
		}
		history.push(DutyEvent {
			id,
			workspace_id: self.workspace_id,
			duty_id: self.id,
			external_event_key: input.external_event_key,
			payload: input.payload,
			coalesce_key,
			outcome: EventOutcome::Pending,
			reason: None,
			delivered_run_id: None,
			superseded_by_id: None,
			attempts: 0,
			next_attempt_at: now,
			received_at: now,
			processed_at: None,
		});
		Ok(Intake::Recorded(id))
	}
}

/// The payload of a webhook body: JSON when it parses as JSON, else the text,
/// refused past [`MAX_EVENT_BYTES`] or when it is not UTF-8.
pub fn payload_of(body: &[u8]) -> Result<Value> {
	if body.len() > MAX_EVENT_BYTES {
		return Err(Error::Invalid(format!(
			"an event body may be at most {MAX_EVENT_BYTES} bytes"
		)));
	}
	if body.is_empty() {
		return Ok(Value::Null);
	}
	match serde_json::from_slice(body) {
		Ok(value) => Ok(value),
		Err(_) => std::str::from_utf8(body)
			.map(|text| Value::String(text.to_owned()))
			.map_err(|_| Error::Invalid("an event body must be UTF-8 text or JSON".into())),
	}
}

#[cfg(test)]
mod tests;
