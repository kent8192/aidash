//! Provider-neutral durable invocation summaries, including the bounded diagnostic preview.
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;
#[derive(Debug, Clone)]
pub struct InvocationSummary {
	pub idempotency_key: String,
	pub run_id: Uuid,
	pub tool: String,
	pub input: Value,
	pub status: String,
	pub result: Option<Value>,
	pub replay_safe: bool,
	pub created_at: DateTime<Utc>,
}

/// This is the lifetime of the call key, not the operation it may have submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum InvocationState {
	Started,
	Completed,
	Refused,
	Uncertain,
	Unrecorded,
}

#[derive(Clone, Copy, Debug)]
pub enum InvocationEvent {
	Reenter {
		replay_safe: bool,
		not_delivered: bool,
	},
	RefuseBeforeDispatch,
	Abandon,
	Complete,
	Reconcile,
	Decline,
}

impl InvocationState {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Started => "STARTED",
			Self::Completed => "COMPLETED",
			Self::Refused => "REFUSED",
			Self::Uncertain => "UNCERTAIN",
			Self::Unrecorded => "UNRECORDED",
		}
	}
	/// Both completion paths commit one receipt with the same compare-and-set.
	pub fn completion_sources() -> impl Iterator<Item = Self> {
		[
			(Self::Started, InvocationEvent::Complete),
			(Self::Uncertain, InvocationEvent::Reconcile),
		]
		.into_iter()
		.filter_map(|(state, event)| {
			matches!(state.next(event), Ok(Self::Completed)).then_some(state)
		})
	}
	pub fn next(self, event: InvocationEvent) -> crate::Result<Self> {
		use InvocationEvent as E;
		use InvocationState as S;
		Ok(match (self, event) {
			(
				S::Started,
				E::Reenter {
					replay_safe: false,
					not_delivered: false,
				},
			) => S::Uncertain,
			(S::Refused | S::Started, E::Reenter { .. }) => S::Started,
			(S::Completed | S::Uncertain, E::Reenter { .. }) => self,
			(S::Started, E::RefuseBeforeDispatch) => S::Refused,
			(S::Started, E::Abandon) => S::Unrecorded,
			(S::Started, E::Complete) | (S::Uncertain, E::Reconcile) | (S::Refused, E::Decline) => {
				S::Completed
			}
			_ => {
				return Err(crate::Error::Conflict(format!(
					"invalid invocation transition {self:?} via {event:?}"
				)));
			}
		})
	}
}
impl std::str::FromStr for InvocationState {
	type Err = crate::Error;
	fn from_str(value: &str) -> crate::Result<Self> {
		serde_json::from_value(Value::String(value.into()))
			.map_err(|_| crate::Error::Invalid("invalid invocation state".into()))
	}
}
