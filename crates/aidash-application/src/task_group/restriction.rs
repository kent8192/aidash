//! A limit on what the current work may do, kept by every child that does part
//! of that work (ADR 0234).
//!
//! A task local does not follow work to another task. For a label that only
//! loses a name, but a check that reads its limit from a task local finds none
//! in the child and lets the work through. So the limit lives here, where every
//! spawn hands it on, and no adapter can forget it. Only work spawned as
//! detached starts without one: it is not part of the caller's work.
use std::{any::Any, future::Future, sync::Arc};

/// The limit itself is the adapter's own type.
#[derive(Clone)]
pub(super) struct Restriction(Arc<dyn Any + Send + Sync>);

tokio::task_local! {
	static CURRENT: Restriction;
}

/// Run `work`, and every child it waits for, under `limit`. An inner limit
/// replaces an outer one.
pub async fn restricted<F: Future>(limit: impl Any + Send + Sync, work: F) -> F::Output {
	CURRENT.scope(Restriction(Arc::new(limit)), work).await
}

/// The limit of type `T` on the work running now.
pub fn restriction<T: Any + Send + Sync>() -> Option<Arc<T>> {
	inherited().and_then(|limit| limit.0.downcast().ok())
}

pub(super) fn inherited() -> Option<Restriction> {
	CURRENT.try_with(Clone::clone).ok()
}

pub(super) async fn under<F: Future>(limit: Option<Restriction>, work: F) -> F::Output {
	match limit {
		Some(limit) => CURRENT.scope(limit, work).await,
		None => work.await,
	}
}
