//! The existing response and owner columns are the journal. Migration moves
//! ownership without losing a concurrent answer or reopening a closed request.
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HumanRequestState {
	Pending,
	Answered,
	Expired,
	Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
	pub run: Uuid,
	pub state: HumanRequestState,
}

impl HumanRequestState {
	pub fn read(response: Option<&Value>, by: Option<&str>) -> Self {
		match response {
			None => Self::Pending,
			Some(v) if by == Some("system") && v["reason"] == "run_ended" => Self::Closed,
			Some(v)
				if by == Some("system")
					&& (v["reason"] == "answer_deadline" || v["expired"] == true) =>
			{
				Self::Expired
			}
			Some(_) => Self::Answered,
		}
	}
	pub fn transfer(self, successor: Uuid) -> Option<Transfer> {
		(self != Self::Closed).then_some(Transfer {
			run: successor,
			state: self,
		})
	}
	pub fn deadline_response() -> Value {
		json!({"answered":false,"reason":"answer_deadline"})
	}
	pub fn close_response() -> Value {
		json!({"answered":false,"reason":"run_ended"})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn transfer_preserves_the_answer_and_only_the_system_can_close_a_question() {
		let successor = Uuid::from_u128(1);
		let closed = HumanRequestState::close_response();
		for (response, by, state) in [
			(None, None, HumanRequestState::Pending),
			(
				Some(closed.clone()),
				Some("person"),
				HumanRequestState::Answered,
			),
			(
				Some(HumanRequestState::deadline_response()),
				Some("system"),
				HumanRequestState::Expired,
			),
		] {
			assert_eq!(
				HumanRequestState::read(response.as_ref(), by).transfer(successor),
				Some(Transfer {
					run: successor,
					state
				})
			);
		}
		assert!(
			HumanRequestState::read(Some(&closed), Some("system"))
				.transfer(successor)
				.is_none()
		);
	}
}
