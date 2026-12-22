//! Reading a stored result back.

use super::AgentStatus;
use serde::Deserialize;
use serde_json::Value;

/// What a reader may ask of a stored result. It cannot be turned back into an
/// [`Explanation`](super::Explanation), so stored text never becomes a
/// [`Statement`](super::Statement) again.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Recorded<'a> {
	status: AgentStatus,
	/// The `data` of `done` and `waiting`.
	data: Option<&'a Value>,
	/// The `error.code` of the other three.
	code: Option<&'a str>,
}

impl<'a> Recorded<'a> {
	/// `None` when `value` is not an Agent result: its `status` is not one of the five, or the
	/// status's `data` or `error.code` is missing.
	pub fn read(value: &'a Value) -> Option<Self> {
		let status = AgentStatus::deserialize(value.get("status")?).ok()?;
		let (data, code) = match status {
			AgentStatus::Done | AgentStatus::Waiting => (Some(value.get("data")?), None),
			AgentStatus::Rejected | AgentStatus::Failed | AgentStatus::Uncertain => {
				(None, Some(value.get("error")?.get("code")?.as_str()?))
			}
		};
		Some(Self { status, data, code })
	}

	pub fn status(self) -> AgentStatus {
		self.status
	}

	pub fn data(self) -> Option<&'a Value> {
		self.data
	}

	pub fn code(self) -> Option<&'a str> {
		self.code
	}
}
