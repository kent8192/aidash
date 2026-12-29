//! Bounded interleavings at the call-key and Run boundaries (ADR 0226).
use crate::fixtures::{at, task, working};
use aidash_domain::{
	capabilities::operations::{OperationEvent as O, OperationState as Operation},
	invocation::{InvocationEvent as I, InvocationState as Call},
};
use chrono::Duration;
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
		let resume = I::Reenter { replay_safe: false };
		match a {
			Send if s.call == Call::Started => {
				let (mut run, original) = working(&task(), 1, at(0));
				let mut now = at(0);
				if s.changed_owner {
					now = run.lease_expires_at.unwrap();
					run.acquire("worker-2", Duration::minutes(1), now).unwrap();
				}
				run.admits(&original, now).ok()?;
				s.op = s.op.next(O::Dispatch).ok()?.state;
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
				s.call != Call::Unrecorded || s.call.next(I::Reenter { replay_safe: true }).is_err()
			}),
			Property::<Self>::sometimes("a new owner reconciles an unknown outcome", |_, s| {
				s.changed_owner && s.op == Operation::Uncertain && s.call == Call::Completed
			}),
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
