//! One authority lease that several children of a step work under (ADR 0010,
//! ADR 0234).
//!
//! The step's task opened the lease, but its children read and write under the
//! locks it holds. Joining a child ends its future, not its transaction: the
//! rollback of a cancelled transaction reaches the database later. The lease
//! therefore has to outlast that rollback, whoever ends the lease and however.
use std::{any::Any, future::Future, sync::Arc};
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
	static CURRENT: SharedLease;
}

/// The lease the current task works under, for the database adapter.
pub fn current_shared_lease() -> Option<SharedLease> {
	CURRENT.try_with(Clone::clone).ok()
}

pub(super) async fn under<F: Future>(lease: Option<SharedLease>, work: F) -> F::Output {
	match lease {
		Some(lease) => CURRENT.scope(lease, work).await,
		None => work.await,
	}
}
