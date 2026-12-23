//! Conductor Requests (ADR 0240 §1, §2, §5): the Card-scoped lifecycle of
//! every request a Participant or a person directs to the Card's Conductor.
//!
//! The [`ConductorRequestLedger`] is keyed by the local Card, never by the
//! federation trace, and is the single source of truth the Card Writer
//! mutates. A request moves through three separate stages:
//!
//! 1. its decision (`Open` until a [`RequestResolutionOutcome`]),
//! 2. the delivery of that decision (`PendingDelivery`, `Delivered`, or a
//!    formal [`TerminalClosure`]), and
//! 3. whether the requesting Participant may resume ([`ResumeEligibility`]),
//!    which needs the reply delivered to its authorized Run *and* present in
//!    that Run's readable inputs (ADR 0221).
//!
//! Every reducer step returns the next ledger together with the
//! [`ConductorRequestEffect`]s the Card Writer must commit in the same
//! transaction (ADR 0218). Opening a request always wakes the Conductor or
//! records a durable pending wake; resolving one always delivers the reply,
//! records durable delivery responsibility, or closes the request formally.
//! A Send Hold (ADR 0197) is not part of this lifecycle: it lives in the
//! Subnode Journal and only restricts later sends.
mod id;
mod ledger;
mod lifecycle;
mod origin;
mod wait;

pub use id::ConductorRequestId;
pub use ledger::{
	ClaimedInput, ConductorRequestEffect, ConductorRequestLedger, ConductorSeat, LedgerCommand,
	LedgerRefusal, NotifyRun, OpenRequest, ProposalTransition, Reply,
};
pub use lifecycle::{
	ConductorRequest, ConductorRequestKind, ConductorWake, DeliveryState, JournalLink, OwedReply,
	RequestLifecycle, RequestResolutionOutcome, RequestStage, ResumeEligibility, TerminalClosure,
	WaitCommit,
};
pub use origin::{
	ItemScope, ReaderRun, RecipientSeat, RequestOrigin, RequestRecipient, SeatHolder,
};
pub use wait::{ConductorRefusals, ConductorRequestGate, REFUSALS_BEFORE_INTERVENTION};

#[cfg(test)]
mod tests;
