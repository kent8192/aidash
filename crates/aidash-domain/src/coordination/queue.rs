//! Why a Work Queue tool refused a call before it took effect.
use super::Refusal;
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::tool::ReceiptRefusal;
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};

/// `words` are kept as a quote of the Node's own code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueRefusal {
	NotAccepted { words: String },
	EnqueueFromItem,
	FinalWithoutWork,
	FinalWithOpenAsk,
	ItemEnded,
	AskAcrossQueues,
	FileRecipientNotLocal,
	PassCarriesAskOut { words: String },
	ReadingBeforeRouting,
	ReadingSourceUnstructured,
	ReadingNotAssigned,
	PageImageNotViewed,
	PageImageOutdated,
	ItemAlreadyOnRevision { revision: i64, words: String },
	QueueNotInRevision { revision: i64, words: String },
	SeatNotSettled { words: String },
	UncertainCalls { words: String },
	SeatNotInQueue { words: String },
	SeatAgentChanged { words: String },
}

impl Explain for QueueRefusal {
	fn explain(&self) -> Explanation {
		let plain = |code, message, same_call| Explanation::new(code, message, same_call);
		let quoting = |code, message, same_call, words: &str| {
			Explanation::new(code, message, same_call).quoting(Quote::new(QuoteAuthor::Node, words))
		};
		use SameCall::{FailsAgain, MaySucceed, Unknown};
		match self {
			Self::NotAccepted { words } => quoting(
				agent_code!("work_queue_refused"),
				statement!("The Work Queue did not accept the action; the reason is quoted here."),
				Unknown,
				words,
			),
			Self::EnqueueFromItem => plain(
				agent_code!("enqueue_from_work_queue_item"),
				statement!("A Participant inside a Work Queue item cannot call queue_enqueue."),
				FailsAgain,
			),
			Self::FinalWithoutWork => plain(
				agent_code!("final_without_delivered_work"),
				statement!("final: true relinquishes delivered work, and the caller holds none."),
				FailsAgain,
			),
			Self::FinalWithOpenAsk => plain(
				agent_code!("final_with_open_ask"),
				statement!("An outstanding Ask is unanswered, so a final wave is not accepted."),
				MaySucceed,
			),
			Self::ItemEnded => plain(
				agent_code!("work_queue_item_ended"),
				statement!("The Work Queue item has ended."),
				FailsAgain,
			),
			Self::AskAcrossQueues => plain(
				agent_code!("ask_across_work_queues"),
				statement!("An ask does not cross Work Queue boundaries; pass does."),
				FailsAgain,
			),
			Self::FileRecipientNotLocal => plain(
				agent_code!("file_recipient_not_local"),
				statement!("Files require a local Agent recipient."),
				FailsAgain,
			),
			Self::PassCarriesAskOut { words } => quoting(
				agent_code!("pass_carries_open_ask_out"),
				statement!(
					"The Pass would hand an open Ask to a holder outside the Work Queue item, so its answer could not return. The holder and item are quoted here."
				),
				FailsAgain,
				words,
			),
			Self::ReadingBeforeRouting => plain(
				agent_code!("first_reading_not_submitted"),
				statement!(
					"The private first reading is not yet submitted, so work is not routed."
				),
				FailsAgain,
			),
			Self::ReadingSourceUnstructured => plain(
				agent_code!("first_reading_source_not_assigned"),
				statement!("The source of this page is the structured source assigned to it."),
				FailsAgain,
			),
			Self::ReadingNotAssigned => plain(
				agent_code!("first_reading_not_assigned"),
				statement!("A first reading is assigned and submitted exactly once."),
				FailsAgain,
			),
			Self::PageImageNotViewed => plain(
				agent_code!("page_image_not_viewed"),
				statement!(
					"The assigned page image is not yet viewed, so its transcription is not accepted."
				),
				MaySucceed,
			),
			Self::PageImageOutdated => plain(
				agent_code!("page_image_outdated"),
				statement!(
					"The assigned page changed after its image was viewed, so this transcription is not accepted until file_read shows the current version."
				),
				MaySucceed,
			),
			Self::ItemAlreadyOnRevision { revision, words } => quoting(
				agent_code!("item_already_on_revision"),
				statement!(
					"The item quoted here already runs on Topology revision {revision}. continue_item keeps it there.",
					revision = *revision
				),
				FailsAgain,
				words,
			),
			Self::QueueNotInRevision { revision, words } => quoting(
				agent_code!("queue_not_in_revision"),
				statement!(
					"The Work Queue quoted here is not in Topology revision {revision}. continue_item keeps the item on its revision.",
					revision = *revision
				),
				FailsAgain,
				words,
			),
			Self::SeatNotSettled { words } => quoting(
				agent_code!("item_seat_not_settled"),
				statement!(
					"A seat's operation, question or stop has not settled, so the item does not move yet; the seat is quoted here. continue_item keeps the item on its revision."
				),
				MaySucceed,
				words,
			),
			Self::UncertainCalls { words } => quoting(
				agent_code!("item_has_uncertain_calls"),
				statement!(
					"The item does not move: only a person can say what became of calls whose answers were lost, quoted here."
				),
				MaySucceed,
				words,
			),
			Self::SeatNotInQueue { words } => quoting(
				agent_code!("item_seat_not_in_queue"),
				statement!(
					"A seat of the item is not in the Work Queue of the new revision; both are quoted here. continue_item keeps the item on its revision."
				),
				FailsAgain,
				words,
			),
			Self::SeatAgentChanged { words } => quoting(
				agent_code!("item_seat_names_other_agent"),
				statement!(
					"A seat of the item names a different Agent in the new revision; both are quoted here. continue_item keeps the item on its revision."
				),
				FailsAgain,
				words,
			),
		}
	}
}

impl QueueRefusal {
	pub fn refused(self) -> Box<ReceiptRefusal> {
		Refusal::Queue(self).refused()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::not_accepted(
		QueueRefusal::NotAccepted { words: "w".into() },
		"work_queue_refused",
		"The Work Queue did not accept the action; the reason is quoted here."
	)]
	#[case::enqueue_from_item(
		QueueRefusal::EnqueueFromItem,
		"enqueue_from_work_queue_item",
		"A Participant inside a Work Queue item cannot call queue_enqueue."
	)]
	#[case::final_without_work(
		QueueRefusal::FinalWithoutWork,
		"final_without_delivered_work",
		"final: true relinquishes delivered work, and the caller holds none."
	)]
	#[case::final_with_open_ask(
		QueueRefusal::FinalWithOpenAsk,
		"final_with_open_ask",
		"An outstanding Ask is unanswered, so a final wave is not accepted."
	)]
	#[case::item_ended(
		QueueRefusal::ItemEnded,
		"work_queue_item_ended",
		"The Work Queue item has ended."
	)]
	#[case::ask_across_queues(
		QueueRefusal::AskAcrossQueues,
		"ask_across_work_queues",
		"An ask does not cross Work Queue boundaries; pass does."
	)]
	#[case::file_recipient_not_local(
		QueueRefusal::FileRecipientNotLocal,
		"file_recipient_not_local",
		"Files require a local Agent recipient."
	)]
	#[case::pass_carries_ask_out(
		QueueRefusal::PassCarriesAskOut { words: "w".into() },
		"pass_carries_open_ask_out",
		"The Pass would hand an open Ask to a holder outside the Work Queue item, so its answer could not return. The holder and item are quoted here."
	)]
	#[case::reading_before_routing(
		QueueRefusal::ReadingBeforeRouting,
		"first_reading_not_submitted",
		"The private first reading is not yet submitted, so work is not routed."
	)]
	#[case::reading_source_unstructured(
		QueueRefusal::ReadingSourceUnstructured,
		"first_reading_source_not_assigned",
		"The source of this page is the structured source assigned to it."
	)]
	#[case::reading_not_assigned(
		QueueRefusal::ReadingNotAssigned,
		"first_reading_not_assigned",
		"A first reading is assigned and submitted exactly once."
	)]
	#[case::page_image_not_viewed(
		QueueRefusal::PageImageNotViewed,
		"page_image_not_viewed",
		"The assigned page image is not yet viewed, so its transcription is not accepted."
	)]
	#[case::page_image_outdated(
		QueueRefusal::PageImageOutdated,
		"page_image_outdated",
		"The assigned page changed after its image was viewed, so this transcription is not accepted until file_read shows the current version."
	)]
	#[case::item_already_on_revision(
		QueueRefusal::ItemAlreadyOnRevision { revision: 1, words: "w".into() },
		"item_already_on_revision",
		"The item quoted here already runs on Topology revision 1. continue_item keeps it there."
	)]
	#[case::queue_not_in_revision(
		QueueRefusal::QueueNotInRevision { revision: 1, words: "w".into() },
		"queue_not_in_revision",
		"The Work Queue quoted here is not in Topology revision 1. continue_item keeps the item on its revision."
	)]
	#[case::seat_not_settled(
		QueueRefusal::SeatNotSettled { words: "w".into() },
		"item_seat_not_settled",
		"A seat's operation, question or stop has not settled, so the item does not move yet; the seat is quoted here. continue_item keeps the item on its revision."
	)]
	#[case::uncertain_calls(
		QueueRefusal::UncertainCalls { words: "w".into() },
		"item_has_uncertain_calls",
		"The item does not move: only a person can say what became of calls whose answers were lost, quoted here."
	)]
	#[case::seat_not_in_queue(
		QueueRefusal::SeatNotInQueue { words: "w".into() },
		"item_seat_not_in_queue",
		"A seat of the item is not in the Work Queue of the new revision; both are quoted here. continue_item keeps the item on its revision."
	)]
	#[case::seat_agent_changed(
		QueueRefusal::SeatAgentChanged { words: "w".into() },
		"item_seat_names_other_agent",
		"A seat of the item names a different Agent in the new revision; both are quoted here. continue_item keeps the item on its revision."
	)]
	fn a_refusal_has_its_own_code_and_text(
		#[case] refusal: QueueRefusal,
		#[case] code: &str,
		#[case] message: &str,
	) {
		let explanation = refusal.explain();

		assert_eq!(explanation.code().as_str(), code);
		assert_eq!(explanation.message().as_str(), message);
	}
}
