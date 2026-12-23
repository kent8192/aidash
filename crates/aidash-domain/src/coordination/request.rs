//! Why a Conductor Request or human question tool refused a call before it took effect.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestRefusal {
	NotAwaitingPerson { words: String },
	AlreadyConfirmed { words: String },
	AlreadyAsked { words: String },
	CardEnding { words: String },
	CardInactive { words: String },
	NotSupported { words: String },
	ItemParticipantCannotPropose,
	ContradictoryDispositions { words: String },
	NotAnApproval { words: String },
	RequestNotListed { words: String },
	OpenedRequestNotListed { words: String },
	ItemMoveNotApproved,
	SettlesOtherRequests { words: String },
	Ledger { words: String },
	CardHasOpenRequests { words: String },
}

impl Explain for RequestRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::{FailsAgain, MaySucceed};
		match self {
			Self::NotAwaitingPerson { words } => quoting(
				agent_code!("call_not_awaiting_person"),
				statement!(
					"The call quoted here is no call of this Card that waits for a person. migrate_item lists each uncertain_call by its exact name."
				),
				FailsAgain,
				words,
			),
			Self::AlreadyConfirmed { words } => quoting(
				agent_code!("call_already_confirmed"),
				statement!("A person already confirmed what became of the call quoted here."),
				FailsAgain,
				words,
			),
			Self::AlreadyAsked { words } => quoting(
				agent_code!("call_already_asked"),
				statement!(
					"A person is already asked what became of the call quoted here, and has not answered."
				),
				MaySucceed,
				words,
			),
			Self::CardEnding { words } => quoting(
				agent_code!("card_ending"),
				statement!(
					"The Card is ending, so it takes no new request. The reason is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::CardInactive { words } => quoting(
				agent_code!("card_inactive"),
				statement!("The Card does not take this request; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::NotSupported { words } => quoting(
				agent_code!("request_not_supported"),
				statement!("This request is not supported here; the reason is quoted here."),
				FailsAgain,
				words,
			),
			Self::ItemParticipantCannotPropose => plain(
				agent_code!("work_queue_item_cannot_propose"),
				statement!(
					"A Work Queue item Participant cannot propose a Task Plan. A topology_request with the reason reaches the Conductor."
				),
				FailsAgain,
			),
			Self::ContradictoryDispositions { words } => quoting(
				agent_code!("contradictory_dispositions"),
				statement!(
					"One Work Queue item attempt continues or migrates as a whole, and the requests quoted here decide it both ways."
				),
				FailsAgain,
				words,
			),
			Self::NotAnApproval { words } => quoting(
				agent_code!("question_is_not_approval"),
				statement!(
					"The Conductor Question quoted here is not approval for a change. request_reply answers it; resolves lists it."
				),
				FailsAgain,
				words,
			),
			Self::RequestNotListed { words } => quoting(
				agent_code!("request_not_listed"),
				statement!("The request names one that resolves does not list; it is quoted here."),
				FailsAgain,
				words,
			),
			Self::OpenedRequestNotListed { words } => quoting(
				agent_code!("opened_request_not_listed"),
				statement!(
					"A Topology Request message opened a request that resolves does not list; both are quoted here."
				),
				FailsAgain,
				words,
			),
			Self::ItemMoveNotApproved => plain(
				agent_code!("item_move_not_approved"),
				statement!(
					"The requester decides migrations on this Card, and no approval covers moving an in-flight Work Queue item. continue_item keeps it on its revision."
				),
				FailsAgain,
			),
			Self::SettlesOtherRequests { words } => quoting(
				agent_code!("migration_settles_unlisted_requests"),
				statement!(
					"Migrating the Work Queue item also settles requests that resolves does not list; they are quoted here."
				),
				FailsAgain,
				words,
			),
			Self::Ledger { words } => quoting(
				agent_code!("conductor_request_ledger_refused"),
				statement!(
					"The Conductor Request ledger did not accept the change; the reason is quoted here."
				),
				FailsAgain,
				words,
			),
			Self::CardHasOpenRequests { words } => quoting(
				agent_code!("card_has_open_conductor_requests"),
				statement!(
					"The Card has open Conductor Requests that the other Conductor version cannot answer; they are quoted here."
				),
				MaySucceed,
				words,
			),
		}
	}
}

impl RequestRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Request(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::not_awaiting_person(
		RequestRefusal::NotAwaitingPerson { words: "w".into() },
		"call_not_awaiting_person",
		"The call quoted here is no call of this Card that waits for a person. migrate_item lists each uncertain_call by its exact name."
	)]
	#[case::already_confirmed(
		RequestRefusal::AlreadyConfirmed { words: "w".into() },
		"call_already_confirmed",
		"A person already confirmed what became of the call quoted here."
	)]
	#[case::already_asked(
		RequestRefusal::AlreadyAsked { words: "w".into() },
		"call_already_asked",
		"A person is already asked what became of the call quoted here, and has not answered."
	)]
	#[case::card_ending(
		RequestRefusal::CardEnding { words: "w".into() },
		"card_ending",
		"The Card is ending, so it takes no new request. The reason is quoted here."
	)]
	#[case::card_inactive(
		RequestRefusal::CardInactive { words: "w".into() },
		"card_inactive",
		"The Card does not take this request; the reason is quoted here."
	)]
	#[case::not_supported(
		RequestRefusal::NotSupported { words: "w".into() },
		"request_not_supported",
		"This request is not supported here; the reason is quoted here."
	)]
	#[case::item_participant_cannot_propose(
		RequestRefusal::ItemParticipantCannotPropose,
		"work_queue_item_cannot_propose",
		"A Work Queue item Participant cannot propose a Task Plan. A topology_request with the reason reaches the Conductor."
	)]
	#[case::contradictory_dispositions(
		RequestRefusal::ContradictoryDispositions { words: "w".into() },
		"contradictory_dispositions",
		"One Work Queue item attempt continues or migrates as a whole, and the requests quoted here decide it both ways."
	)]
	#[case::not_an_approval(
		RequestRefusal::NotAnApproval { words: "w".into() },
		"question_is_not_approval",
		"The Conductor Question quoted here is not approval for a change. request_reply answers it; resolves lists it."
	)]
	#[case::request_not_listed(
		RequestRefusal::RequestNotListed { words: "w".into() },
		"request_not_listed",
		"The request names one that resolves does not list; it is quoted here."
	)]
	#[case::opened_request_not_listed(
		RequestRefusal::OpenedRequestNotListed { words: "w".into() },
		"opened_request_not_listed",
		"A Topology Request message opened a request that resolves does not list; both are quoted here."
	)]
	#[case::item_move_not_approved(
		RequestRefusal::ItemMoveNotApproved,
		"item_move_not_approved",
		"The requester decides migrations on this Card, and no approval covers moving an in-flight Work Queue item. continue_item keeps it on its revision."
	)]
	#[case::settles_other_requests(
		RequestRefusal::SettlesOtherRequests { words: "w".into() },
		"migration_settles_unlisted_requests",
		"Migrating the Work Queue item also settles requests that resolves does not list; they are quoted here."
	)]
	#[case::ledger(
		RequestRefusal::Ledger { words: "w".into() },
		"conductor_request_ledger_refused",
		"The Conductor Request ledger did not accept the change; the reason is quoted here."
	)]
	#[case::card_has_open_requests(
		RequestRefusal::CardHasOpenRequests { words: "w".into() },
		"card_has_open_conductor_requests",
		"The Card has open Conductor Requests that the other Conductor version cannot answer; they are quoted here."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: RequestRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
