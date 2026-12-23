//! Elapsed time at worker boundaries. One scope per leased step. Concurrent
//! calls in the same phase contribute their union, including cancelled calls.
//! Different phases can overlap (e.g. a Read Recheck during a Tool Call).
use aidash_application::Result;
use aidash_domain::RunPhase;
use std::{
	future::Future,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	time::Duration,
};
use tokio::time::Instant;

tokio::task_local! {
	static LEASE: Duration;
	static CURRENT: Arc<Mutex<Step>>;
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

impl Timer {
	fn elapsed(&self) -> Duration {
		self.elapsed + self.started.map_or(Duration::ZERO, |at| at.elapsed())
	}
}

#[derive(Default)]
struct Step {
	context: Timer,
	reads: Timer,
	model: Timer,
	tool: Timer,
	outcome: Option<&'static str>,
}

fn lock(step: &Mutex<Step>) -> MutexGuard<'_, Step> {
	step.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn outcome(reason: &'static str) {
	let _ = CURRENT.try_with(|step| lock(step).outcome = Some(reason));
}

/// Holds the step it entered, so a cancelled future that is dropped outside
/// the scope that polled it never decrements another step's timer.
struct Timing {
	owner: Option<Arc<Mutex<Step>>>,
	field: fn(&mut Step) -> &mut Timer,
}

fn enter(field: fn(&mut Step) -> &mut Timer) -> Timing {
	let owner = CURRENT.try_with(Arc::clone).ok();
	if let Some(owner) = &owner {
		let mut step = lock(owner);
		let timer = field(&mut step);
		timer.calls += 1;
		timer.active += 1;
		timer.started.get_or_insert_with(Instant::now);
	}
	Timing { owner, field }
}

impl Drop for Timing {
	fn drop(&mut self) {
		let Some(owner) = &self.owner else { return };
		let mut step = lock(owner);
		let timer = (self.field)(&mut step);
		timer.active -= 1;
		if timer.active == 0
			&& let Some(started) = timer.started.take()
		{
			timer.elapsed += started.elapsed();
		}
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

/// The step the current task works for, to hand to its child tasks (ADR 0234).
/// Parent and children time into the same step, so overlapping calls count
/// once and a child that is aborted keeps what it measured.
pub(crate) struct Share(Option<Arc<Mutex<Step>>>);

pub(crate) fn share() -> Share {
	Share(CURRENT.try_with(Arc::clone).ok())
}

impl Share {
	pub(crate) async fn during<T>(self, work: impl Future<Output = T>) -> T {
		match self.0 {
			Some(step) => CURRENT.scope(step, work).await,
			None => work.await,
		}
	}
}

pub(super) async fn record(
	phase: RunPhase,
	step: i32,
	work: impl Future<Output = Result<()>>,
) -> Result<()> {
	let shared = Arc::<Mutex<Step>>::default();
	CURRENT
		.scope(shared.clone(), async {
			let started = Instant::now();
			let result = work.await;
			let mut times = lock(&shared);
			if result.is_err() {
				times.outcome = Some("error");
			}
			tracing::info!(
				phase = phase.as_str(),
				step,
				outcome = times.outcome.unwrap_or("completed"),
				lease_ms = LEASE.try_with(|time| time.as_millis() as u64).ok(),
				step_ms = started.elapsed().as_millis() as u64,
				context_build_ms = times.context.elapsed().as_millis() as u64,
				read_recheck_ms = times.reads.elapsed().as_millis() as u64,
				model_call_ms = times.model.elapsed().as_millis() as u64,
				tool_call_ms = times.tool.elapsed().as_millis() as u64,
				model_calls = times.model.calls,
				tool_calls = times.tool.calls,
				no_model_reason = times.without_model(phase),
				"worker step timings"
			);
			result
		})
		.await
}
