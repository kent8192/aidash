//! One authority lease that several children of a step work under (ADR 0010,
//! ADR 0234).
//!
//! The step's task opened the lease, but its children read and write under the
//! locks it holds. Joining a child ends its future, not its transaction: the
//! rollback of a cancelled transaction reaches the database later. The lease
//! therefore has to outlast that rollback, whoever ends the lease and however.
use super::drain::{self, DisposalHold, WeakHold};
use std::{
	any::Any,
	future::Future,
	sync::{Arc, Weak},
};
use tokio::sync::watch;

/// How many transactions under the lease are ending now. The owner of the lease
/// waits on it before the lease may end.
#[derive(Clone, Debug)]
pub struct LeaseUse(Arc<watch::Sender<usize>>);

impl Default for LeaseUse {
	fn default() -> Self {
		Self(Arc::new(watch::Sender::new(0)))
	}
}

impl LeaseUse {
	/// Wait until every transaction that began to end under the lease has
	/// physically ended.
	pub async fn ended(&self) {
		let mut ending = self.0.subscribe();
		// The sender lives in `self`, so the channel cannot close here.
		let _ = ending.wait_for(|count| *count == 0).await;
	}
}

/// A child's part in the lease. It keeps the owner of the lease alive, so the
/// lease survives a step that is cancelled while its children still hold it.
#[derive(Clone)]
pub struct SharedLease {
	uses: LeaseUse,
	owner: Arc<dyn Any + Send + Sync>,
}

impl std::fmt::Debug for SharedLease {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("SharedLease")
			.field("uses", &self.uses)
			.finish_non_exhaustive()
	}
}

impl SharedLease {
	pub fn new(uses: LeaseUse, owner: Arc<dyn Any + Send + Sync>) -> Self {
		Self { uses, owner }
	}

	/// The database adapter takes this when a transaction under the lease starts
	/// to end, and drops it once the backend has ended the transaction.
	pub fn ending(self) -> LeaseEnding {
		self.uses.0.send_modify(|count| *count += 1);
		LeaseEnding {
			uses: self.uses,
			owner: Some(self.owner),
		}
	}
}

/// One transaction that is ending under a [`SharedLease`].
pub struct LeaseEnding {
	uses: LeaseUse,
	owner: Option<Arc<dyn Any + Send + Sync>>,
}

impl Drop for LeaseEnding {
	fn drop(&mut self) {
		// Let the owner go first: once the count is zero, the step may take the
		// owner apart to end the lease.
		drop(self.owner.take());
		self.uses.0.send_modify(|count| *count -= 1);
	}
}

/// The lease as the step lends it. A normal child may not start while its
/// parent holds a transaction. This is the one exception: while the step keeps
/// this value, the adapter does not count the lease, and only the lease, as a
/// transaction of the step's task.
pub struct LentLease {
	lease: SharedLease,
	_uncounted: Box<dyn Any + Send + Sync>,
}

impl LentLease {
	pub fn new(lease: SharedLease, uncounted: impl Any + Send + Sync) -> Self {
		Self {
			lease,
			_uncounted: Box::new(uncounted),
		}
	}

	/// What an authority that holds no transaction lends.
	pub fn unheld() -> Self {
		Self::new(SharedLease::new(LeaseUse::default(), Arc::new(())), ())
	}

	pub(super) fn share(&self) -> SharedLease {
		self.lease.clone()
	}
}

tokio::task_local! {
	static CURRENT: Option<SharedLease>;
}

/// The lease the current task works under, for the database adapter.
pub fn current_shared_lease() -> Option<SharedLease> {
	CURRENT.try_with(Clone::clone).ok().flatten()
}

/// Whose transaction it is that several tasks use in turn, such as the lease
/// itself: what surrounded the task it was made for. A child that takes the
/// lease again opens it here. As the child's own, the transaction would keep
/// the child's drain barrier closed after the child, and keep alive the very
/// lease that holds it, which could then never end.
///
/// It only names the task. A Run's stdio session keeps the authority of the
/// step that used it last (ADR 0073), so an owner can outlive its task. Were it
/// to hold the task's barrier, that step would never finish draining.
#[derive(Clone)]
pub struct TransactionOwner {
	lease: Option<WeakLease>,
	hold: Option<WeakHold>,
}

#[derive(Clone)]
struct WeakLease {
	uses: LeaseUse,
	owner: Weak<dyn Any + Send + Sync>,
}

/// What surrounded the owner's task, held only while its work is opened.
type Surroundings = (Option<SharedLease>, Option<DisposalHold>);

impl TransactionOwner {
	/// The current task as the owner.
	pub fn current() -> Self {
		Self {
			lease: current_shared_lease().map(|lease| WeakLease {
				uses: lease.uses,
				owner: Arc::downgrade(&lease.owner),
			}),
			hold: drain::current_disposal_hold().map(|hold| hold.downgrade()),
		}
	}

	/// `None` once the owner's task has ended.
	fn surroundings(&self) -> Option<Surroundings> {
		let lease = match &self.lease {
			Some(lease) => Some(SharedLease::new(lease.uses.clone(), lease.owner.upgrade()?)),
			None => None,
		};
		let hold = match &self.hold {
			Some(hold) => Some(hold.upgrade()?),
			None => None,
		};
		Some((lease, hold))
	}

	/// Whether the owner's task has ended. What is opened for it then belongs to
	/// the task that opens it.
	pub fn has_ended(&self) -> bool {
		self.surroundings().is_none()
	}

	/// Run `work`, whose transactions belong to this owner.
	pub async fn open<F: Future>(&self, work: F) -> F::Output {
		match self.surroundings() {
			Some((lease, hold)) => CURRENT.scope(lease, drain::held_by(hold, work)).await,
			None => work.await,
		}
	}
}

pub(super) async fn under<F: Future>(lease: Option<SharedLease>, work: F) -> F::Output {
	match lease {
		Some(lease) => CURRENT.scope(Some(lease), work).await,
		None => work.await,
	}
}
