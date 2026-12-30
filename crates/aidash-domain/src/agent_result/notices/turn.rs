//! What a Run reads between two turns about its Task (ADR 0290).

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::message::Author;
use crate::notice::{BoardSummary, Interrupt, NoticeKind, TurnNotice};
use crate::{agent_code, statement};
use chrono::SecondsFormat;
use serde_json::json;

fn said(author: Author, words: &str) -> Quote {
	let author = match author {
		Author::Person(_) => QuoteAuthor::Person,
		Author::Run(_) => QuoteAuthor::Agent,
		Author::System => QuoteAuthor::Records,
	};
	Quote::new(author, words)
}

impl Notify for NoticeKind {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Interrupt { cause } => AgentNotice::new(
				agent_code!("run_interrupted"),
				match cause {
					Interrupt::Stopped => {
						statement!("A person stopped the Task. This Run takes no further step.")
					}
					Interrupt::AccessLost => statement!(
						"This Run lost its access to the Workspace. It takes no further step."
					),
					Interrupt::BudgetExhausted => statement!(
						"The Budget of the Task or of its Workspace is used up. Nothing that costs money starts until there is room again."
					),
				},
			),
			Self::Mention {
				message_id,
				author,
				excerpt,
			} => AgentNotice::new(
				agent_code!("mentioned"),
				statement!(
					"Message {message} names this Run or answers one of its Messages. Its beginning is quoted here.",
					message = *message_id
				),
			)
			.quoting(said(*author, excerpt)),
			Self::Question {
				message_id,
				author,
				excerpt,
			} => AgentNotice::new(
				agent_code!("question_open"),
				statement!(
					"Message {message} puts a question to every participant of the Task. Its beginning is quoted here.",
					message = *message_id
				),
			)
			.quoting(said(*author, excerpt)),
			Self::StallWarning { reclaimed_at } => AgentNotice::new(
				agent_code!("stall_warning"),
				statement!(
					"This Run has made no progress for a while. If no step finishes and no running command advances before the time named here, it leaves the Task."
				),
			)
			.quoting(named(
				json!({"leaves_at": reclaimed_at.to_rfc3339_opts(SecondsFormat::Secs, true)}),
			)),
			Self::GoalRevised {
				message_id,
				excerpt,
			} => AgentNotice::new(
				agent_code!("goal_revised"),
				statement!(
					"The Requester agreed to a new Goal in Message {message}, whose beginning is quoted here. A submission for the earlier Goal is no longer judged.",
					message = *message_id
				),
			)
			.quoting(Quote::new(QuoteAuthor::Records, excerpt)),
		}
	}
}

impl Notify for BoardSummary {
	fn notice(&self) -> AgentNotice {
		AgentNotice::new(
			agent_code!("board_changed"),
			statement!(
				"The Board has new entries that this Run has not been shown. Their number by kind and the Message ids of the newest are named here."
			),
		)
		.quoting(named(
			json!({"entries": self.by_kind, "newest": self.latest}),
		))
	}
}

impl TurnNotice {
	/// The text of the message to the model. No part of it is the result of a call.
	pub fn render(&self) -> String {
		self.notices
			.iter()
			.map(|notice| notice.kind.notice().render())
			.chain(self.board.iter().map(|board| board.notice().render()))
			.collect::<Vec<_>>()
			.join("\n\n")
	}
}
