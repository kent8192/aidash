//! Elapsed time at worker boundaries. One scope per leased step. Concurrent
//! calls in the same phase contribute their union, including cancelled calls.
//! Different phases can overlap (e.g. a Read Recheck during a Tool Call).
use aidash_application::Result;
use aidash_domain::RunPhase;
use std::{cell::RefCell, future::Future, sync::Arc, time::Duration};
use tokio::time::Instant;

tokio::task_local! {
	static LEASE: Duration;
	static CURRENT: RefCell<Step>;
}

/// Carry the time to acquire a committed lease across the adapter that starts
/// the step. Time waiting for work or acknowledging the message is excluded.
pub fn with_lease<T>(elapsed: Duration, work: impl Future<Output = T>) -> impl Future<Output = T> {
	LEASE.scope(elapsed, work)
}

#[derive(Clone, Copy, Default)]
struct Timer {
	active: usize,
	started: Option<Instant>,
	elapsed: Duration,
	calls: u64,
}

#[derive(Default)]
struct Step {
	identity: Arc<()>,
	context: Timer,
	reads: Timer,
	model: Timer,
	tool: Timer,
	outcome: Option<&'static str>,
}

pub(crate) fn outcome(reason: &'static str) {
	let _ = CURRENT.try_with(|slot| slot.borrow_mut().outcome = Some(reason));
}

struct Timing {
	owner: Option<Arc<()>>,
	field: fn(&mut Step) -> &mut Timer,
}

fn enter(field: fn(&mut Step) -> &mut Timer) -> Timing {
	let owner = CURRENT
		.try_with(|slot| {
			let mut step = slot.borrow_mut();
			let timer = field(&mut step);
			timer.calls += 1;
			timer.active += 1;
			timer.started.get_or_insert_with(Instant::now);
			step.identity.clone()
		})
		.ok();
	Timing { owner, field }
}

impl Drop for Timing {
	fn drop(&mut self) {
		// A cancelled future can be dropped outside the scope that polled
		// it. Never decrement another step's timer, even in a nested scope.
		let Some(owner) = &self.owner else { return };
		let _ = CURRENT.try_with(|slot| {
			let mut step = slot.borrow_mut();
			if !Arc::ptr_eq(owner, &step.identity) {
				return;
			}
			let timer = (self.field)(&mut step);
			timer.active -= 1;
			if timer.active == 0
				&& let Some(started) = timer.started.take()
			{
				timer.elapsed += started.elapsed();
			}
		});
	}
}

/// Measure a walk of the recorded read dependencies, including its remote
/// checks. Outside a worker (e.g. an HTTP read) this does no accounting.
#[must_use]
pub fn read_recheck() -> impl Drop {
	enter(|step| &mut step.reads)
}

pub(crate) fn context() -> impl Drop {
	enter(|step| &mut step.context)
}

pub(crate) async fn model<T>(call: impl Future<Output = T>) -> T {
	let _timer = enter(|step| &mut step.model);
	call.await
}

pub(crate) async fn tool<T>(call: impl Future<Output = T>) -> T {
	let _timer = enter(|step| &mut step.tool);
	call.await
}

impl Step {
	fn without_model(&self, phase: RunPhase) -> Option<&'static str> {
		if self.model.calls != 0 {
			return None;
		}
		if let Some(outcome) = self.outcome {
			return Some(outcome);
		}
		Some(match phase {
			_ if self.tool.calls > 0 => "tool_execution",
			RunPhase::Ready => "prepare_run",
			RunPhase::Waiting => "wait_or_resume",
			RunPhase::ToolCall => "process_tool_result",
			RunPhase::Thinking => "before_inference",
			RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled => "terminal",
		})
	}
}

/// Snapshot of a child task's step timings, merged back into the parent task's
/// `CURRENT` scope once the child finishes (ADR 0234).
pub(crate) struct Snapshot(Step);

impl Timer {
	fn merge(&mut self, other: Timer) {
		self.calls += other.calls;
		self.elapsed += other.elapsed;
	}
}

pub(crate) async fn capture<T>(work: impl Future<Output = T>) -> (T, Snapshot) {
	CURRENT
		.scope(RefCell::default(), async {
			let value = work.await;
			let snapshot = CURRENT.with(RefCell::take);
			(value, Snapshot(snapshot))
		})
		.await
}

pub(crate) fn merge(snapshot: Snapshot) {
	let Snapshot(child) = snapshot;
	let _ = CURRENT.try_with(|slot| {
		let mut step = slot.borrow_mut();
		step.context.merge(child.context);
		step.reads.merge(child.reads);
		step.model.merge(child.model);
		step.tool.merge(child.tool);
		if step.outcome.is_none() {
			step.outcome = child.outcome;
		}
	});
}

pub(super) async fn record(
	phase: RunPhase,
	step: i32,
	work: impl Future<Output = Result<()>>,
) -> Result<()> {
	CURRENT
		.scope(RefCell::default(), async {
			let started = Instant::now();
			let result = work.await;
			let mut times = CURRENT.with(RefCell::take);
			if result.is_err() {
				times.outcome = Some("error");
			}
			tracing::info!(
				phase = phase.as_str(),
				step,
				outcome = times.outcome.unwrap_or("completed"),
				lease_ms = LEASE.try_with(|time| time.as_millis() as u64).ok(),
				step_ms = started.elapsed().as_millis() as u64,
				context_build_ms = times.context.elapsed.as_millis() as u64,
				read_recheck_ms = times.reads.elapsed.as_millis() as u64,
				model_call_ms = times.model.elapsed.as_millis() as u64,
				tool_call_ms = times.tool.elapsed.as_millis() as u64,
				model_calls = times.model.calls,
				tool_calls = times.tool.calls,
				no_model_reason = times.without_model(phase),
				"worker step timings"
			);
			result
		})
		.await
}
