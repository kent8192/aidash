//! Bounded interleavings at the call-key and Run boundaries (ADR 0226).
use aidash_domain::{
	capabilities::{
		approvals::{ApprovalEvent as A, ApprovalState as Approval},
		operations::{
			OperationEvent as O, OperationState as Operation, reconciliation::WriterFence,
		},
	},
	invocation::{InvocationEvent as I, InvocationState as Call},
};
use chrono::{DateTime, Duration};
use stateright::{Checker, Model, Property};

struct ExternalCall;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Dispatch {
	op: Operation,
	call: Call,
	changed_owner: bool,
	sent: bool,
	replayed: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
	Send,
	Crash,
	Cancel,
	StopConfirmed,
	ChangeOwner,
	Resume,
	Abandon,
	Reconcile,
}
impl Model for ExternalCall {
	type State = Dispatch;
	type Action = Delivery;
	fn init_states(&self) -> Vec<Dispatch> {
		vec![Dispatch {
			op: Operation::Prepared,
			call: Call::Started,
			changed_owner: false,
			sent: false,
			replayed: false,
		}]
	}
	fn actions(&self, _: &Dispatch, out: &mut Vec<Delivery>) {
		use Delivery::*;
		out.extend([
			Send,
			Crash,
			Cancel,
			StopConfirmed,
			ChangeOwner,
			Resume,
			Abandon,
			Reconcile,
		]);
	}
	fn next_state(&self, old: &Dispatch, a: Delivery) -> Option<Dispatch> {
		use Delivery::*;
		let mut s = *old;
		let resume = I::Reenter {
			replay_safe: false,
			not_delivered: false,
		};
		match a {
			Send if s.call == Call::Started => {
				let original = WriterFence {
					epoch: 1,
					generation: 1,
					revision: 1,
				};
				let current = if s.changed_owner {
					WriterFence {
						epoch: 2,
						..original
					}
				} else {
					original
				};
				s.op = original.next(current, s.op, O::Dispatch).ok()?.state;
				s.replayed |= s.changed_owner;
				s.replayed |= s.sent;
				s.sent = true;
			}
			Send => return None,
			Crash if s.sent => s.op = s.op.next(O::JournalLost).ok()?.state,
			Crash => return None,
			Cancel => s.op = s.op.next(O::Cancel).ok()?.state,
			StopConfirmed if s.op == Operation::Cancelling => {
				s.op = s.op.next(O::Stopped).ok()?.state
			}
			StopConfirmed => return None,
			ChangeOwner => {
				s.changed_owner = true;
			}
			Resume => {
				s.call = s.call.next(resume).ok()?;
				s.replayed |= s.sent && s.call == Call::Started;
			}
			Abandon => s.call = s.call.next(I::Abandon).ok()?,
			Reconcile => s.call = s.call.next(I::Reconcile).ok()?,
		}
		Some(s)
	}
	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always(
				"no second dispatch or replay permission after a possible send",
				|_, s| !s.replayed && (!s.sent || s.op.next(O::Dispatch).is_err()),
			),
			Property::<Self>::always("abandoned keys cannot be reopened", |_, s| {
				s.call != Call::Unrecorded
					|| s.call
						.next(I::Reenter {
							replay_safe: true,
							not_delivered: true,
						})
						.is_err()
			}),
			Property::<Self>::sometimes("a new owner reconciles an unknown outcome", |_, s| {
				s.changed_owner && s.op == Operation::Uncertain && s.call == Call::Completed
			}),
		]
	}
}

struct ApprovedCall;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Run {
	approval: Approval,
	expired: bool,
	stopped: bool,
	revoked: bool,
	refused: Option<Approval>,
	uses: u8,
	invalid: bool,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Race {
	Allow,
	Expire,
	Revoke,
	LoseGrant,
	Stop,
	Resume,
}
impl Model for ApprovedCall {
	type State = Run;
	type Action = Race;
	fn init_states(&self) -> Vec<Run> {
		vec![Run {
			approval: Approval::Pending,
			expired: false,
			stopped: false,
			revoked: false,
			refused: None,
			uses: 0,
			invalid: false,
		}]
	}
	fn actions(&self, _: &Run, out: &mut Vec<Race>) {
		use Race::*;
		out.extend([Allow, Expire, Revoke, LoseGrant, Stop, Resume]);
	}
	fn next_state(&self, old: &Run, a: Race) -> Option<Run> {
		let mut r = *old;
		match a {
			Race::Allow if !r.expired && !r.stopped => {
				r.approval = r.approval.next(A::Allow).ok()?
			}
			Race::Allow => return None,
			Race::Stop => {
				r.stopped = true;
				if let Ok(closed) = r.approval.next(A::Close) {
					r.approval = closed;
				}
			}
			Race::Expire => r.expired = true,
			Race::LoseGrant => r.revoked = true,
			Race::Revoke => {
				r.revoked = true;
				r.approval = r.approval.next(A::Revoke).ok()?;
			}
			Race::Resume => {
				let at = DateTime::UNIX_EPOCH + Duration::seconds(1);
				let outcome = r
					.approval
					.next(A::Consume {
						now: if r.expired { at } else { DateTime::UNIX_EPOCH },
						expires_at: Some(at),
						authorized: !r.revoked,
					})
					.ok()?;
				if outcome == Approval::Consumed {
					r.uses = (r.uses + 1).min(2);
					r.invalid |= r.revoked || r.expired || r.stopped;
					r.approval = outcome;
				} else {
					r.refused = Some(outcome);
					r.invalid |= if r.expired {
						outcome != Approval::Expired
					} else {
						!r.revoked || outcome != Approval::Revoked
					};
				}
			}
		}
		Some(r)
	}
	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always(
				"one consumption before expiry, revocation and stop",
				|_, r| r.uses <= 1 && !r.invalid,
			),
			Property::<Self>::sometimes("expiry refuses an approved call", |_, r| {
				r.refused == Some(Approval::Expired) && !r.stopped && r.uses == 0
			}),
			Property::<Self>::sometimes("a lost grant refuses an approved call", |_, r| {
				r.refused == Some(Approval::Revoked) && !r.stopped && r.uses == 0
			}),
			Property::<Self>::sometimes("a timely approval resumes its call", |_, r| r.uses == 1),
		]
	}
}

#[test]
fn operation_by_invocation() {
	ExternalCall
		.checker()
		.spawn_bfs()
		.join()
		.assert_properties();
}
#[test]
fn approval_by_run() {
	ApprovedCall
		.checker()
		.spawn_bfs()
		.join()
		.assert_properties();
}
