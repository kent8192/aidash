//! Conductor Requests: what wakes the Conductor, and what the requester reads (ADR 0240).

use super::super::{AgentNotice, Notify, Quote, QuoteAuthor, named};
use crate::conductor_request::{
	ConductorRequest, ConductorRequestKind, RequestOrigin, RequestResolutionOutcome,
};
use crate::{agent_code, statement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Who wrote a request or its outcome, as the ledger records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestAuthor {
	Person,
	Agent,
	/// The ledger names no deciding Run.
	Host,
}

impl RequestAuthor {
	fn quote(self, words: &str) -> Quote {
		let author = match self {
			Self::Person => QuoteAuthor::Person,
			Self::Agent => QuoteAuthor::Agent,
			Self::Host => QuoteAuthor::Node,
		};
		Quote::new(author, words)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorNotice {
	Opened {
		id: String,
		kind: ConductorRequestKind,
		from: Value,
		proposal: Option<String>,
		text: String,
		author: RequestAuthor,
	},
	Reply {
		id: String,
		kind: ConductorRequestKind,
		reply: ConductorReply,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorReply {
	/// The request is still open.
	Open,
	Decided {
		outcome: RequestResolutionOutcome,
		author: RequestAuthor,
	},
}

impl ConductorNotice {
	/// The wake a Conductor reads for an open request.
	pub fn opened(request: &ConductorRequest) -> Self {
		let (from, author) = match request.origin() {
			RequestOrigin::TeamMember { participant, .. } => {
				(json!({"participant": participant}), RequestAuthor::Agent)
			}
			RequestOrigin::WorkQueueParticipant {
				participant,
				queue,
				item_id,
				attempt,
				..
			} => (
				json!({"participant": participant, "queue": queue, "item": item_id, "attempt": attempt}),
				RequestAuthor::Agent,
			),
			RequestOrigin::Person { .. } => {
				(json!({"person": "Graph View"}), RequestAuthor::Person)
			}
		};
		Self::Opened {
			id: request.id().to_string(),
			kind: request.kind(),
			from,
			proposal: request.proposal().map(ToString::to_string),
			text: request.text().to_owned(),
			author,
		}
	}

	/// The reply a requester reads.
	pub fn reply(request: &ConductorRequest) -> Self {
		let author = match request.decided_by() {
			Some(_) => RequestAuthor::Agent,
			None => RequestAuthor::Host,
		};
		Self::Reply {
			id: request.id().to_string(),
			kind: request.kind(),
			reply: request.outcome().map_or(ConductorReply::Open, |outcome| {
				ConductorReply::Decided {
					outcome: outcome.clone(),
					author,
				}
			}),
		}
	}
}

impl Notify for ConductorNotice {
	fn notice(&self) -> AgentNotice {
		match self {
			Self::Opened {
				id,
				kind,
				from,
				proposal,
				text,
				author,
			} => {
				let message = match (kind, proposal) {
					(ConductorRequestKind::TopologyRequest, Some(_))
					| (ConductorRequestKind::ConductorQuestion, Some(_)) => statement!(
						"A Task Plan proposal waits for the Conductor. The requester waits until it is decided. task_plan_apply with the proposal argument adopts it; task_plan_reject with proposal and reason rejects it."
					),
					(ConductorRequestKind::ConductorQuestion, None) => statement!(
						"A Conductor Question is open. The requester waits until it is decided. request_reply with request_id and message answers it; a change that names it in resolves also settles it."
					),
					(ConductorRequestKind::TopologyRequest, None) => statement!(
						"A Topology Request is open. The requester waits until it is decided. A topology_apply or task_plan_apply change that names it in resolves settles it; request_reply with request_id and a reason as message declines it."
					),
				};
				AgentNotice::new(agent_code!("conductor_request_opened"), message)
					.quoting(named(
						json!({"request_id": id, "kind": kind, "from": from, "proposal": proposal}),
					))
					.quoting(author.quote(text))
			}
			Self::Reply { id, kind, reply } => {
				let request = named(json!({"request_id": id, "kind": kind}));
				let (code, message, words) = match reply {
					ConductorReply::Open => (
						agent_code!("conductor_request_open"),
						statement!("The request to the Conductor is still open."),
						None,
					),
					ConductorReply::Decided { outcome, author } => {
						let said = |words: &str| Some(author.quote(words));
						match outcome {
							RequestResolutionOutcome::Answered { message } => (
								agent_code!("conductor_answered"),
								statement!("The Conductor answered the request."),
								said(message),
							),
							RequestResolutionOutcome::Declined { reason } => (
								agent_code!("conductor_declined"),
								statement!("The Conductor declined the request."),
								said(reason),
							),
							RequestResolutionOutcome::ResolvedByChange { change } => (
								agent_code!("conductor_resolved_by_change"),
								statement!("The Conductor resolved the request with a change."),
								said(change),
							),
							RequestResolutionOutcome::MigratedToSuccessor { .. } => (
								agent_code!("conductor_request_migrated"),
								statement!(
									"The request moved to the successor attempt of its Work Queue item."
								),
								None,
							),
							RequestResolutionOutcome::Cancelled { reason } => (
								agent_code!("conductor_request_cancelled"),
								statement!("The request was cancelled."),
								said(reason),
							),
							RequestResolutionOutcome::OriginEnded { reason } => (
								agent_code!("conductor_request_closed"),
								statement!("The request closed because its requester ended."),
								said(reason),
							),
						}
					}
				};
				let notice = AgentNotice::new(code, message).quoting(request);
				match words {
					Some(words) => notice.quoting(words),
					None => notice,
				}
			}
		}
	}
}
