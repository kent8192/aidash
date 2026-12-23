use super::{ConductorRequestId, ItemScope, ReaderRun, RequestOrigin, RequestRecipient};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorRequestKind {
	/// A structural change to a Subnode's Topology or the Root Task's Task
	/// Plan: `topology_request`, a Task Plan proposal, or an admitted Graph
	/// View edit.
	TopologyRequest,
	/// Clarification, guidance or missing context without a Topology change
	/// (`conductor_ask`).
	ConductorQuestion,
}

/// How the Conductor (or the host on its behalf) decided a request. The set
/// is closed (ADR 0240 §2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestResolutionOutcome {
	/// `request_reply` answered a Conductor Question.
	Answered { message: String },
	/// `request_reply` declined a Topology Request, or a Proposal was rejected.
	Declined { reason: String },
	/// `topology_apply` / `task_plan_apply` named the request in `resolves`, or
	/// adopted its Proposal.
	ResolvedByChange { change: String },
	/// ADR 0213 `migrate_item`: responsibility moved to the successor attempt.
	MigratedToSuccessor {
		successor: ItemScope,
		migration: String,
	},
	/// The Proposal was withdrawn, or the request was cancelled with its Task.
	Cancelled { reason: String },
	/// The requesting Participant or item ended before a decision.
	OriginEnded { reason: String },
}

/// A formal end of delivery that is not a normal reply to a live Run.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalClosure {
	/// The origin is a person; the outcome is published to the parent Thread.
	PersonOrigin { message: Uuid },
	/// Responsibility moved to a successor item attempt; the old Run is not woken.
	Transferred { successor: ItemScope },
	/// The request was cancelled.
	Cancelled,
	/// The origin ended, so nobody can receive the outcome.
	OriginEnded,
}

/// Where the decided outcome is on its way to the recipient.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
	/// The host owes delivery: no authorized Run can take the reply yet.
	PendingDelivery,
	/// An active wake RunInput carries the reply to the authorized Run.
	/// `observed` records that the Run has read that input (ADR 0221).
	Delivered {
		task: Uuid,
		run: Uuid,
		input: Uuid,
		observed: bool,
	},
	TerminalClosure(TerminalClosure),
}

/// Decision and delivery together, so delivery cannot exist without a decision.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestLifecycle {
	Open,
	Resolved {
		outcome: RequestResolutionOutcome,
		delivery: DeliveryState,
	},
}

/// The intake wake owed to the Conductor while a request is undecided.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConductorWake {
	/// A durable pending wake record: no Conductor Run could take the input.
	Pending,
	/// An active wake RunInput sits in this Conductor Run's inbox.
	Delivered { run: Uuid, input: Uuid },
}

/// The opening Subnode Journal event of a Participant-originated request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JournalLink {
	pub subnode: Uuid,
	pub sequence: u64,
}

/// The part of the lifecycle a Subnode Journal mirrors so `finished()` and
/// item settlement can read it without the Card ledger.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStage {
	Open,
	PendingDelivery,
	/// The reply is in this Run's inbox and the Run has not read it yet. If
	/// the Run ends first, the reply is owed to its successor.
	Delivered {
		run: Uuid,
	},
	/// The Run read the reply.
	Observed {
		run: Uuid,
	},
	Closed,
}

impl RequestStage {
	/// A decision, a delivery or the reading of the reply is still owed: the
	/// Subnode is not Finished, and a Run that ends now still waits.
	pub fn is_outstanding(&self) -> bool {
		matches!(
			self,
			Self::Open | Self::PendingDelivery | Self::Delivered { .. }
		)
	}

	/// Whether the Journal may move a reference from `self` to `next`. A
	/// closed request never changes and nothing reopens a decided one; a
	/// delivery to a Run that ended unread returns to `PendingDelivery`.
	pub fn may_become(&self, next: &Self) -> bool {
		match (self, next) {
			(Self::Closed, next) => *next == Self::Closed,
			// A reply that was read is never owed again.
			(Self::Observed { .. }, next) => *next == *self || *next == Self::Closed,
			(_, Self::Open) => *self == Self::Open,
			_ => true,
		}
	}
}

/// Who takes a decided reply that nobody has read yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwedReply {
	/// The seat's current Run: the host delivers and redelivers by itself.
	LiveRun,
	/// The seat's next Run. The host cannot deliver before that Run exists.
	NextRun,
}

/// Whether a waiting Participant Run may continue past its
/// `AwaitingConductorDecision` gate (ADR 0240 §2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeEligibility {
	/// The reply was delivered to this Run and is in its readable inputs.
	Resume,
	/// No decision yet.
	AwaitDecision,
	/// Decided, but the reply has not reached this Run.
	AwaitDelivery,
	/// Delivered to this Run, but not yet among the inputs it has read.
	AwaitObservation,
	/// Delivery ended formally; the Run takes its own terminal transition.
	Terminal(TerminalClosure),
	/// This Run is not the authorized recipient.
	NotRecipient,
}

/// What a Participant Run may commit when it is about to wait on a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitCommit {
	/// Undecided: commit the blocking decision wait.
	Wait,
	/// Decided with delivery still owed: wait only on the pending-delivery
	/// resolver, never on the decision.
	ParkOnPendingDelivery,
	/// The reply already reached this Run (reverse race): do not wait.
	AlreadyDelivered,
	/// Delivery ended formally: do not wait.
	Closed(TerminalClosure),
	NotRecipient,
}

/// One Conductor Request on the Card ledger. Only the ledger changes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConductorRequest {
	pub(super) id: ConductorRequestId,
	pub(super) admission_key: String,
	pub(super) kind: ConductorRequestKind,
	pub(super) origin: RequestOrigin,
	pub(super) recipient: RequestRecipient,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) proposal: Option<Uuid>,
	pub(super) text: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) journal: Option<JournalLink>,
	pub(super) conductor_wake: ConductorWake,
	pub(super) lifecycle: RequestLifecycle,
	/// The Run whose decision resolved the request, so the outcome keeps that
	/// Run's provenance however late it is delivered (ADR 0221). `None` while
	/// undecided, and for an outcome the host or a person decided.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) decided_by: Option<Uuid>,
}

impl ConductorRequest {
	pub fn id(&self) -> ConductorRequestId {
		self.id
	}
	pub fn kind(&self) -> ConductorRequestKind {
		self.kind
	}
	pub fn origin(&self) -> &RequestOrigin {
		&self.origin
	}
	pub fn recipient(&self) -> &RequestRecipient {
		&self.recipient
	}
	/// The Proposal whose transitions alone may close this request.
	pub fn proposal(&self) -> Option<Uuid> {
		self.proposal
	}
	pub fn text(&self) -> &str {
		&self.text
	}
	pub fn journal(&self) -> Option<&JournalLink> {
		self.journal.as_ref()
	}
	pub fn conductor_wake(&self) -> &ConductorWake {
		&self.conductor_wake
	}
	pub fn lifecycle(&self) -> &RequestLifecycle {
		&self.lifecycle
	}
	/// The Run that decided the outcome, if a Run did.
	pub fn decided_by(&self) -> Option<Uuid> {
		self.decided_by
	}

	pub fn is_open(&self) -> bool {
		self.lifecycle == RequestLifecycle::Open
	}

	pub fn outcome(&self) -> Option<&RequestResolutionOutcome> {
		match &self.lifecycle {
			RequestLifecycle::Open => None,
			RequestLifecycle::Resolved { outcome, .. } => Some(outcome),
		}
	}

	pub fn delivery(&self) -> Option<&DeliveryState> {
		match &self.lifecycle {
			RequestLifecycle::Open => None,
			RequestLifecycle::Resolved { delivery, .. } => Some(delivery),
		}
	}

	pub fn stage(&self) -> RequestStage {
		match &self.lifecycle {
			RequestLifecycle::Open => RequestStage::Open,
			RequestLifecycle::Resolved { delivery, .. } => match delivery {
				DeliveryState::PendingDelivery => RequestStage::PendingDelivery,
				DeliveryState::Delivered {
					run,
					observed: false,
					..
				} => RequestStage::Delivered { run: *run },
				DeliveryState::Delivered {
					run,
					observed: true,
					..
				} => RequestStage::Observed { run: *run },
				DeliveryState::TerminalClosure(_) => RequestStage::Closed,
			},
		}
	}

	/// Whom the host still owes the decided reply. `None` when it is read,
	/// closed, or sits with a replaced Run and so is on its way to nobody.
	/// Owing it is not the same as being able to deliver it: with a vacant
	/// seat the host waits for a Run that something else has to start.
	pub fn owed_reply(&self) -> Option<OwedReply> {
		match self.delivery() {
			Some(DeliveryState::PendingDelivery) => Some(match self.recipient.run() {
				Some(_) => OwedReply::LiveRun,
				None => OwedReply::NextRun,
			}),
			Some(DeliveryState::Delivered {
				task,
				run,
				observed: false,
				..
			}) if self.recipient.run() == Some((*task, *run)) => Some(OwedReply::LiveRun),
			_ => None,
		}
	}

	/// Whether `reader` may see the reply (ADR 0221): only the authorized Run
	/// the reply was delivered to.
	pub fn reply_visible_to(&self, reader: &ReaderRun<'_>) -> bool {
		self.recipient.authorizes(reader)
			&& matches!(self.delivery(), Some(DeliveryState::Delivered { run, .. }) if *run == reader.run)
	}

	/// Resume eligibility of `reader`. `observed_in_run` reports whether an
	/// input is among the inputs this Run has read. A Run woken by another
	/// Ask, a person, an unrelated notice or the wait ceiling resumes only
	/// once the reply is delivered to it and readable.
	pub fn resume_eligibility(
		&self,
		reader: &ReaderRun<'_>,
		observed_in_run: impl FnOnce(Uuid) -> bool,
	) -> ResumeEligibility {
		if !self.recipient.holds_seat(reader) {
			return ResumeEligibility::NotRecipient;
		}
		// A formal end reaches every Run of the seat. Otherwise a Run another
		// one replaced takes no reply here, so it never waits for one.
		if self.recipient.supersedes(reader)
			&& !matches!(self.delivery(), Some(DeliveryState::TerminalClosure(_)))
		{
			return ResumeEligibility::NotRecipient;
		}
		match &self.lifecycle {
			RequestLifecycle::Open => ResumeEligibility::AwaitDecision,
			RequestLifecycle::Resolved { delivery, .. } => match delivery {
				DeliveryState::PendingDelivery => ResumeEligibility::AwaitDelivery,
				DeliveryState::TerminalClosure(closure) => {
					ResumeEligibility::Terminal(closure.clone())
				}
				DeliveryState::Delivered {
					run,
					input,
					observed,
					..
				} => {
					// Delivered elsewhere while this seat has no live Run.
					if *run != reader.run || !self.recipient.authorizes(reader) {
						ResumeEligibility::AwaitDelivery
					} else if *observed || observed_in_run(*input) {
						ResumeEligibility::Resume
					} else {
						ResumeEligibility::AwaitObservation
					}
				}
			},
		}
	}

	/// Normal resumption: delivered to this authorized Run and readable there.
	pub fn can_origin_resume(
		&self,
		reader: &ReaderRun<'_>,
		observed_in_run: impl FnOnce(Uuid) -> bool,
	) -> bool {
		self.resume_eligibility(reader, observed_in_run) == ResumeEligibility::Resume
	}

	/// What `reader` may commit when it is about to wait on this request. A
	/// reply that already reached the Run is never waited on (reverse race);
	/// a decided reply still in transit parks only on delivery.
	pub fn participant_wait_commit(&self, reader: &ReaderRun<'_>) -> WaitCommit {
		if !self.recipient.holds_seat(reader) {
			return WaitCommit::NotRecipient;
		}
		match &self.lifecycle {
			RequestLifecycle::Resolved {
				delivery: DeliveryState::TerminalClosure(closure),
				..
			} => return WaitCommit::Closed(closure.clone()),
			RequestLifecycle::Resolved {
				delivery: DeliveryState::Delivered { run, .. },
				..
			} if *run == reader.run => return WaitCommit::AlreadyDelivered,
			_ => {}
		}
		// A replaced Run (a replayed receipt, a late wake) gets no reply, so
		// nothing would ever end its wait.
		if self.recipient.supersedes(reader) {
			return WaitCommit::NotRecipient;
		}
		match &self.lifecycle {
			RequestLifecycle::Open => WaitCommit::Wait,
			// The Run before this one read the reply, so it is not sent again.
			RequestLifecycle::Resolved {
				delivery: DeliveryState::Delivered { observed: true, .. },
				..
			} => WaitCommit::AlreadyDelivered,
			RequestLifecycle::Resolved { .. } => WaitCommit::ParkOnPendingDelivery,
		}
	}

	/// The resolver of `reader`'s wait on this request, if it may wait at all:
	/// the Conductor's decision while the request is open, or the host's
	/// pending delivery once it is decided (ADR 0240 §2, §6). A reply that
	/// already reached the Run, a formal closure or a foreign reader gives none.
	pub fn participant_wait_resolver(
		&self,
		reader: &ReaderRun<'_>,
	) -> Option<crate::run_state::WaitResolver> {
		use crate::run_state::WaitResolver;
		match self.participant_wait_commit(reader) {
			WaitCommit::Wait => Some(WaitResolver::AwaitingConductorDecision {
				request_id: self.id,
			}),
			WaitCommit::ParkOnPendingDelivery => Some(WaitResolver::PendingConductorDelivery {
				request_id: self.id,
			}),
			WaitCommit::AlreadyDelivered | WaitCommit::Closed(_) | WaitCommit::NotRecipient => None,
		}
	}
}
