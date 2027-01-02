//! What a Run reads between two turns about its Task (ADR 0290).

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::message::Author;
use crate::notice::{BoardSummary, Interrupt, Notice, NoticeKind, TurnNotice, UrgentIndicator};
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
					Interrupt::Paused => statement!(
						"A person paused this Run. It saves its work and yields until resumed."
					),
					Interrupt::ImageRevoked => statement!(
						"The Run's base image was revoked. Execution and network access stopped immediately."
					),
					Interrupt::ImageMalware => statement!(
						"Malware was detected in the Run's base image. Execution stopped and automatic recovery is disabled."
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
			Self::Broadcast { message_id,author,excerpt } => AgentNotice::new(
				agent_code!("task_message"),
				statement!("Message {message} addresses the Task.", message = *message_id),
			).quoting(said(*author,excerpt)),
			Self::Question {
				message_id,
				author,
				excerpt,
			} => AgentNotice::new(
				agent_code!("question"),
				statement!(
					"Message {message} asks a question. Its beginning is quoted here.",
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
				goal_revision,
				excerpt,
			} => AgentNotice::new(
				agent_code!("goal_revised"),
				statement!(
					"The Requester agreed to a new Goal in Message {message}, whose beginning is quoted here. A submission for the earlier Goal is no longer judged.",
					message = *message_id
				),
			)
			.quoting(named(json!({"goal_revision":goal_revision})))
			.quoting(Quote::new(QuoteAuthor::Records, excerpt)),
			Self::ImageReplaced {
				from_digest,
				to_digest,
				image,
				reason,
			} => AgentNotice::new(
				agent_code!("image_replaced"),
				statement!(
					"The Run's base image was replaced with an approved successor after revocation. Check installed tools and rebuild dependencies if needed."
				),
			)
			.quoting(named(json!({
				"image": image,
				"from_digest": from_digest,
				"to_digest": to_digest,
				"reason": reason,
			}))),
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
			json!({"entries": self.by_kind, "newest": self.latest, "latest_questions": self.latest_question_ids}),
		))
	}
}

impl Notice {
	pub fn render(&self) -> String {
		let mut notice = self.kind.notice();
		if self.priority == crate::NoticePriority::Urgent {
			notice = notice.quoting(named(
				json!({"priority":self.priority, "notice_id": self.id}),
			));
		}
		if let Some(reason) = &self.reason
			&& let NoticeKind::Mention { author, .. }
			| NoticeKind::Question { author, .. }
			| NoticeKind::Broadcast { author, .. } = &self.kind
		{
			notice = notice.quoting(said(*author, reason));
		}
		notice.render()
	}
}

impl Notify for UrgentIndicator {
	fn notice(&self) -> AgentNotice {
		AgentNotice::new(
			agent_code!("urgent_pending"),
			statement!(
				"Urgent information remains unread. Read the Messages or Notices named here."
			),
		)
		.quoting(named(json!(self)))
	}
}

impl BoardSummary {
	pub fn render(&self) -> String {
		self.notice().render()
	}
}

impl TurnNotice {
	/// The text of the message to the model. No part of it is the result of a call.
	pub fn render(&self) -> String {
		self.notices
			.iter()
			.map(Notice::render)
			.chain(self.urgent_indicator.iter().map(|i| i.notice().render()))
			.chain(self.board.iter().map(|board| board.notice().render()))
			.collect::<Vec<_>>()
			.join("\n\n")
	}
}
