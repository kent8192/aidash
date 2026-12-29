//! What a child doing part of its caller's work keeps of the caller's task
//! (ADR 0234). A task local does not follow work to another task.
//!
//! Kept, because the child stands in for the caller:
//! - the fair share: the caller may hold a connection while it waits, so the
//!   child continues the caller's admission and never queues behind it;
//! - the audit of the worker step, the work label of its transactions, and the
//!   operation that names them in lock reports;
//! - the lock limit of a sweep, so its child does not wait without one;
//! - the deadline of a settlement attempt, so that no part of it outlives it;
//! - the cover of the caller's distribution lock. Asking for the lock again
//!   would queue behind a writer that waits for the caller.
//!
//! Not kept here:
//! - transaction ownership: the child has no transaction to borrow, and a
//!   relaxation is never handed on;
//! - the exemption from the Visibility Epoch and the lifted statement limit:
//!   each covers one read or one statement, not a child;
//! - the epoch, the refusal note, the disposal hold and a caller's
//!   restriction: `aidash_application::task_group` hands those on itself.
use super::{contention, fair_share, labels, leased_settlement, native::distribution, sweep};
use std::{future::Future, pin::Pin};

#[derive(Clone)]
pub(crate) struct CapturedTaskScope {
	operation: fair_share::OperationScope,
	audit: crate::authorization::access::StepHandle,
	label: Option<&'static str>,
	contention: Option<&'static str>,
	bounded: bool,
	settlement: Option<leased_settlement::SettlementDeadline>,
	distribution: bool,
}

impl CapturedTaskScope {
	/// Read on the caller's task, before the child is spawned.
	pub(crate) fn capture() -> Self {
		Self {
			operation: fair_share::capture_operation(),
			audit: crate::authorization::access::StepHandle::capture(),
			label: labels::capture(),
			contention: contention::capture(),
			bounded: sweep::active(),
			settlement: leased_settlement::active(),
			distribution: distribution::caller_holds(),
		}
	}

	pub(crate) fn scope<'a, T: 'a>(
		self,
		work: impl Future<Output = T> + Send + 'a,
	) -> impl Future<Output = T> + Send + 'a {
		// Box before entering the async state machine so callers never embed `work` inline.
		let work: Pin<Box<dyn Future<Output = T> + Send + 'a>> = Box::pin(work);
		self.scope_boxed(work)
	}

	async fn scope_boxed<'a, T: 'a>(
		self,
		mut work: Pin<Box<dyn Future<Output = T> + Send + 'a>>,
	) -> T {
		// Boxed, so that a layer the caller did not have leaves no trace.
		if self.distribution {
			work = Box::pin(distribution::covered(work));
		}
		if self.bounded {
			work = Box::pin(sweep::bounded(work));
		}
		if let Some(deadline) = self.settlement {
			work = Box::pin(leased_settlement::within(deadline, work));
		}
		if let Some(label) = self.label {
			work = Box::pin(labels::work(label, work));
		}
		if let Some(operation) = self.contention {
			work = Box::pin(contention::operation(operation, work));
		}
		self.operation.scope(self.audit.scope(work)).await
	}
}

impl aidash_application::ports::execution::worker::TaskScope for CapturedTaskScope {
	fn run<'a>(
		&self,
		work: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
	) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
		Box::pin(self.clone().scope(work))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::provider_io::{
		blob_io, join_isolated_tasks_ordered, map_isolated_roots, search_isolated_tasks,
		try_isolated_root, try_isolated_task,
	};
	use std::ops::ControlFlow;

	/// One case per adapter that spawns a child for its caller.
	#[tokio::test]
	async fn every_child_of_the_server_keeps_the_callers_task_scope() {
		let seen = || async {
			(
				labels::capture(),
				contention::capture(),
				sweep::active(),
				leased_settlement::active().map(|deadline| deadline.deadline()),
				distribution::caller_holds(),
			)
		};
		let work = async {
			let mut found = vec![
				try_isolated_task(seen()).await.unwrap(),
				try_isolated_root(move |_| Box::pin(seen())).await.unwrap(),
				blob_io(move |_| Box::pin(seen())).await,
			];
			found.extend(join_isolated_tasks_ordered(vec![seen()], 1).await.unwrap());
			found.extend(
				map_isolated_roots([()], 1, |()| move |_| Box::pin(seen()))
					.await
					.into_iter()
					.map(Result::unwrap),
			);
			let first =
				search_isolated_tasks(vec![seen()], (), |_, found| ControlFlow::Break(found));
			found.push(first.await.unwrap().value.unwrap());
			found
		};

		let settlement =
			leased_settlement::SettlementDeadline::from_budget(std::time::Duration::from_secs(5));
		let deadline = Some(settlement.deadline());
		let work = leased_settlement::within(settlement, distribution::covered(work));
		let work = contention::operation("sweep", sweep::bounded(work));
		let found = labels::work("step", work).await;
		assert_eq!(
			found,
			[(Some("step"), Some("sweep"), true, deadline, true); 6]
		);
		assert_eq!(
			try_isolated_task(seen()).await.unwrap(),
			(None, None, false, None, false)
		);
	}
}
