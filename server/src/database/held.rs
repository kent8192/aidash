//! Which flows of work hold an open transaction (#1847, ADR 0220).
//!
//! A flow is a Tokio task, or a future run through [`flow`] inside one, such
//! as one of several tool calls joined in a single task. Each open
//! transaction counts against the flow that opened it until it ends. A flow
//! that opens a second transaction without an explicit protocol, or waits on
//! external I/O, while it still holds one can stall the rows it holds behind
//! a resource PostgreSQL cannot see. That is reported here as a warning and a
//! metric. Code that borrows a transaction is already refused a second one by
//! the ownership rules in `native::ownership`. These reports cover owners
//! that hold a transaction directly.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

tokio::task_local! {
	static FLOW: u64;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Flow {
	Task(tokio::task::Id),
	Scoped(u64),
}

fn current() -> Option<Flow> {
	FLOW.try_with(|id| Flow::Scoped(*id))
		.ok()
		.or_else(|| tokio::task::try_id().map(Flow::Task))
}

fn open_counts() -> std::sync::MutexGuard<'static, HashMap<Flow, u32>> {
	static OPEN: OnceLock<Mutex<HashMap<Flow, u32>>> = OnceLock::new();
	OPEN.get_or_init(|| Mutex::new(HashMap::new()))
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Run `work` as a flow of its own, so the transactions it opens are not
/// mistaken for those of other futures polled by the same task. Boxed and
/// not an `async fn`, like [`super::contention::operation`].
#[cfg_attr(
	not(test),
	expect(
		dead_code,
		reason = "#1847 PR 1b runs each joined tool call in its own flow"
	)
)]
pub(crate) fn flow<F: Future>(work: F) -> impl Future<Output = F::Output> {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	FLOW.scope(NEXT.fetch_add(1, Ordering::Relaxed), Box::pin(work))
}

/// One open transaction of a flow, released when dropped.
pub(crate) struct Held(Option<Flow>);

impl Held {
	pub(crate) fn open() -> Self {
		let flow = current();
		if let Some(flow) = flow {
			*open_counts().entry(flow).or_default() += 1;
		}
		Self(flow)
	}
}

impl Drop for Held {
	fn drop(&mut self) {
		let Some(flow) = self.0 else {
			return;
		};
		let mut open = open_counts();
		if let Some(count) = open.get_mut(&flow) {
			*count -= 1;
			if *count == 0 {
				open.remove(&flow);
			}
		}
	}
}

fn holds() -> bool {
	current().is_some_and(|flow| open_counts().get(&flow).is_some_and(|count| *count > 0))
}

/// Before opening a transaction: report a flow that already holds one,
/// unless an explicit ownership protocol (audit, lease, another Cell) applies.
pub(crate) fn before_open() {
	if matches!(super::native::ownership::independent(), Ok(false)) && holds() {
		report("second_transaction");
	}
}

/// Before external I/O such as a runner call, an upload or an HTTP request:
/// report a flow that still holds a transaction.
pub(crate) fn check_released(what: &'static str) {
	if holds() {
		report(what);
	}
}

fn report(what: &'static str) {
	let operation = super::contention::current();
	metrics::counter!(
		"aidash_waits_under_transaction_total",
		"what" => what,
		"operation" => operation,
	)
	.increment(1);
	tracing::warn!(
		target: "aidash::contention",
		what,
		operation,
		"waiting on another resource while holding a transaction"
	);
}

/// Whether the running flow holds an open transaction.
#[cfg(test)]
pub(crate) fn held_now() -> bool {
	holds()
}

#[cfg(test)]
mod tests;
