//! Lease supervision and terminal-outbox polling share the listener-free worker driver.
use aidash_application::repeats::{Repeats, Report};
use aidash_application::{
	Error, Result,
	authorization::refusal_note,
	ports::{
		activation::ActivationRepository,
		execution::{
			terminal::TerminalRepository,
			worker::{WorkerLeases, WorkerStep},
		},
	},
	recovery::{ExecutionFailure, StepFailure},
	task_group::{
		CleanupOwner, DrainSupervisor, try_spawn_independent_root, under_drain_supervisor,
	},
};
use futures_util::{
	FutureExt as _,
	future::{AbortHandle, Abortable, Aborted},
};
use std::{
	future::Future,
	panic::{AssertUnwindSafe, resume_unwind},
	sync::Arc,
	time::Duration,
};
use tokio::{
	sync::{RwLock, watch},
	task::JoinSet,
};
use tracing::Instrument as _;
use uuid::Uuid;

// Shared by every worker in the process: an Isolated Step excludes all others.
static STEP_GATE: RwLock<()> = RwLock::const_new(());

async fn step_with_gate<T>(gate: &RwLock<()>, isolated: bool, work: impl Future<Output = T>) -> T {
	if isolated {
		let _guard = gate.write().await;
		work.await
	} else {
		let _guard = gate.read().await;
		work.await
	}
}

enum Completion<T> {
	Completed(Result<T>),
	Lost,
}

async fn renew(leases: &dyn WorkerLeases, run: Uuid, token: Uuid, seconds: i32) -> Result<bool> {
	let mut delay = Duration::from_millis(250);
	loop {
		match leases.renew(run, token, seconds).await {
			Ok(renewed) => return Ok(renewed),
			Err(error) if leases.transient(&error) => {
				tracing::warn!(%error, run_id = %run, "retrying worker lease renewal after transient database error");
				tokio::time::sleep(delay).await;
				delay = delay.saturating_mul(2).min(Duration::from_secs(2));
			}
			Err(error) => return Err(error),
		}
	}
}

/// Renew the lease every third of its duration until a renewal reports it lost
/// (`Ok`) or fails permanently (`Err`).
async fn heartbeat(
	leases: Arc<dyn WorkerLeases>,
	run: Uuid,
	token: Uuid,
	seconds: i32,
) -> Result<()> {
	let mut heartbeat = tokio::time::interval(Duration::from_secs((seconds / 3).max(1) as u64));
	heartbeat.tick().await;
	loop {
		heartbeat.tick().await;
		if !renew(leases.as_ref(), run, token, seconds).await? {
			return Ok(());
		}
	}
}

/// Root check for the heartbeat child. The child is a fresh task that holds
/// none of the step's transactions; each renewal opens and closes its own
/// isolated transaction (the server's `WorkerLeases::renew` runs under
/// `provider_io::try_isolated_task`, #1983). The harness cannot name the server's
/// transaction check across the crate boundary (ADR 0234).
fn heartbeat_root(_operation: &'static str) {}

/// Cancels the step whenever the heartbeat task ends, also by a panic: a step
/// must not go on without renewals.
struct CancelStep(AbortHandle);

impl Drop for CancelStep {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// Losing the lease cancels the in-flight operation before any recovery or finish write.
async fn keepalive<T>(
	work: impl Future<Output = Result<T>>,
	leases: Arc<dyn WorkerLeases>,
	run: Uuid,
	token: Uuid,
	seconds: i32,
) -> Result<Completion<T>> {
	keepalive_under(&DrainSupervisor::new(1), work, leases, run, token, seconds).await
}

/// The heartbeat runs on its own isolated task registered under `supervisor`
/// (ADR 0255 section 4), so a step that blocks or stalls its own task cannot
/// stop renewals, and a renewal waiting on a row lock the step holds cannot
/// stop the step from committing and releasing it. The step stays on the
/// caller's task because it borrows the caller's scope.
///
/// - Lease loss, a permanent renewal error or a panic ends the heartbeat and
///   aborts the step in place. An ended heartbeat decides the outcome even when
///   the step's last poll finished at the same moment.
/// - When the step ends first, the heartbeat is cancelled. `supervisor` also
///   owns every isolated task the step and the renewals started, and it is
///   drained before this returns or a panic goes on. Recovery and settlement
///   therefore never overlap a renewal, a progress write, a control poll, or
///   the physical rollback of one.
/// - Dropping this future drops the child's handle, which aborts the child
///   and lets `supervisor.drain()` prove it has finished.
async fn keepalive_under<T>(
	supervisor: &DrainSupervisor,
	work: impl Future<Output = Result<T>>,
	leases: Arc<dyn WorkerLeases>,
	run: Uuid,
	token: Uuid,
	seconds: i32,
) -> Result<Completion<T>> {
	let (cancel_step, step_registration) = AbortHandle::new_pair();
	let (stop_heartbeat, heartbeat_registration) = AbortHandle::new_pair();
	let (started, running) = tokio::sync::oneshot::channel();
	let renewal = try_spawn_independent_root(
		heartbeat_root,
		CleanupOwner::AbortUnder(supervisor.clone()),
		None,
		move |_outside| {
			Box::pin(async move {
				let _cancel_step = CancelStep(cancel_step);
				let _ = started.send(());
				Abortable::new(
					heartbeat(leases, run, token, seconds),
					heartbeat_registration,
				)
				.await
			})
		},
	)
	.map_err(|error| Error::Internal(format!("worker heartbeat was not admitted: {error}")))?;
	// Start the step only once the heartbeat runs: a step that blocks this
	// worker thread could otherwise keep the freshly spawned child from its
	// first poll.
	let _ = running.await;
	let step = AssertUnwindSafe(under_drain_supervisor(
		supervisor.clone(),
		Abortable::new(work, step_registration),
	))
	.catch_unwind()
	.await;
	stop_heartbeat.abort();
	let ended = AssertUnwindSafe(renewal.try_join()).catch_unwind().await;
	supervisor.abort_and_drain().await;
	let step = step.unwrap_or_else(|panic| resume_unwind(panic));
	let ended = ended
		.unwrap_or_else(|panic| resume_unwind(panic))
		.map_err(|cancelled| Error::Internal(format!("worker heartbeat: {cancelled}")))?
		.value;
	match (step, ended) {
		(_, Ok(Ok(()))) => Ok(Completion::Lost),
		(_, Ok(Err(error))) => Err(error),
		(Ok(result), Err(Aborted)) => Ok(Completion::Completed(result)),
		(Err(Aborted), Err(Aborted)) => Err(Error::Internal(
			"worker step was cancelled while its heartbeat was still running".into(),
		)),
	}
}

/// Visibility must resume before recovery can read and update the committed run.
/// Failures of worker steps in this process, for [`Repeats`] (#1428).
static STEP_FAILURES: std::sync::LazyLock<std::sync::Mutex<Repeats>> =
	std::sync::LazyLock::new(|| std::sync::Mutex::new(Repeats::new()));

pub async fn advance(
	mut scope: Box<dyn WorkerStep>,
	leases: Arc<dyn WorkerLeases>,
	token: Uuid,
	seconds: i32,
) -> Result<()> {
	// Every line logged during the step names the Run and its Tenant, so an
	// administrator can name both in a Safety Stop (ADR 0101).
	let tenant = scope.tenant().await.unwrap_or_default();
	let (run_id, task_id, phase, step) = {
		let metadata = scope.metadata();
		(
			metadata.id,
			metadata.task_id,
			metadata.phase(),
			metadata.step,
		)
	};
	let span = tracing::info_span!("worker_step", %run_id, %task_id, %tenant);
	// One refusal note covers the step and its recovery, so a check that refuses outside a tool
	// call can be named when the Run pauses.
	refusal_note::within(
		timings::record(
			phase,
			step,
			advance_step(&STEP_GATE, scope, leases, token, seconds),
		)
		.instrument(span),
	)
	.await
}

async fn advance_step(
	gate: &RwLock<()>,
	mut scope: Box<dyn WorkerStep>,
	leases: Arc<dyn WorkerLeases>,
	token: Uuid,
	seconds: i32,
) -> Result<()> {
	// The step can durably clear its owner before its authority future returns.
	// Renew the claimed run directly so that normal lease release is handled by
	// the existing false-renewal cancellation path, rather than a failed lookup.
	let run = scope.metadata().id;
	let isolated = scope.lease_recoveries() > 0;
	let work = step_with_gate(gate, isolated, async {
		if isolated {
			// Charged only after the gate is held: a claim that merely waited
			// behind another Isolated Step does not count toward the bound.
			scope.charge_isolated_step(token).await?;
		}
		worker::advance(scope.as_mut(), token).await
	});
	let Completion::Completed(result) =
		keepalive(work, leases.clone(), run, token, seconds).await?
	else {
		timings::outcome("lease_lost");
		return Ok(());
	};
	// A step that failed on a database outage or an expired lease fence stopped renewing when it
	// returned, and the lease may have expired meanwhile. Renew it first, waiting
	// for the database, so the worker keeps its Run and records the failure itself
	// instead of leaving it for a Lease Recovery (#786). The step has finished its
	// authority, so no lock of its own holds this renewal up.
	let lease_lost = matches!(&result, Err(Error::Conflict(message)) if message.starts_with("worker lease lost"));
	let placement = result.as_ref().err().and_then(Error::placement_contention);
	if placement.is_none()
		&& (result.as_ref().is_err_and(|error| leases.transient(error)) || lease_lost)
		&& !renew(leases.as_ref(), run, token, seconds).await?
	{
		timings::outcome("lease_lost");
		tracing::info!(run_id = %run, "worker step failed after another worker took its Run");
		return Ok(());
	}
	// A commit during the step has already failed it with Stale, or is reported
	// here: either way the step's own result says what happened, and its
	// recovery below must run from the fresh epoch (ADR 0153).
	match scope.resume_visibility().await {
		Ok(()) | Err(Error::VisibilityChanged) => {}
		Err(error) => return Err(error),
	}
	if let Some(busy) = placement {
		scope.defer_placement(token, busy.space).await?;
		timings::outcome("placement_wait");
		metrics::counter!("aidash_worker_steps_total", "outcome" => "placement_wait").increment(1);
		return Ok(());
	}
	metrics::counter!("aidash_worker_steps_total", "outcome" => if result.is_ok() { "success" } else { "error" }).increment(1);
	if let Err(error) = result {
		timings::outcome("recovery");
		let metadata = scope.metadata();
		// A Run that keeps failing the same way logs it once, then a count (#1428).
		let subject = format!("{} {}", metadata.id, error.repeat_key());
		match STEP_FAILURES
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.failed("worker_step", &subject, std::time::Instant::now())
		{
			Report::First => {
				tracing::warn!(run = %metadata.id, phase = metadata.phase().as_str(), error = ?error, "worker step requires recovery")
			}
			Report::Summary { repeats, since } => {
				tracing::warn!(run = %metadata.id, phase = metadata.phase().as_str(), repeats, seconds = since.as_secs(), %error, "worker step still requires recovery")
			}
			Report::Quiet => {
				tracing::debug!(run = %metadata.id, %error, "worker step requires recovery")
			}
		}
		let failure = if lease_lost {
			ExecutionFailure::DatabaseUnavailable.into()
		} else {
			StepFailure {
				boundary: aidash_application::settlement_mappers::map_application_error(&error),
				failure: scope.classify_failure(error),
			}
		};
		if crate::recovery::recover(scope.recovery_store(), token, failure, chrono::Utc::now())
			.await?
		{
			metrics::counter!("aidash_worker_retries_total").increment(1);
		}
	}
	Ok(())
}

pub async fn failure_once(
	repository: &dyn TerminalRepository,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
) -> Result<bool> {
	let token = Uuid::new_v4();
	let Some(mut scope) = repository.claim_failure(token, seconds).await? else {
		return Ok(false);
	};
	if terminal::finish_cancelled(scope.as_mut()).await? {
		return Ok(true);
	}
	let run = scope.metadata().id;
	refusal_note::within(async {
		if let Completion::Completed(result) = keepalive(
			terminal::deliver(scope.as_mut()),
			leases,
			run,
			token,
			seconds,
		)
		.await?
		{
			terminal::settle(scope.as_mut(), result).await?;
		}
		Ok(true)
	})
	.await
}

async fn terminal_once(
	repository: &dyn TerminalRepository,
	leases: &Arc<dyn WorkerLeases>,
	seconds: i32,
) -> Result<bool> {
	if failure_once(repository, leases.clone(), seconds).await? {
		return Ok(true);
	}
	terminal::pending(repository).await
}

pub async fn deliver_terminal_until(
	repository: Arc<dyn TerminalRepository>,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	while !*stopping.borrow() && stopping.has_changed().is_ok() {
		match terminal_once(repository.as_ref(), &leases, seconds).await {
			Ok(true) => continue,
			Ok(false) => {}
			// An Atomic Transaction committed mid-delivery (ADR 0153); the claim's
			// lease expires and the next pass delivers again.
			Err(Error::VisibilityChanged) => {
				tracing::debug!(
					"an atomic transaction committed during terminal delivery; next pass"
				)
			}
			Err(error) => tracing::warn!(%error, "terminal remote input delivery deferred"),
		}
		tokio::select! {
			_ = tokio::time::sleep(TERMINAL_IDLE) => {},
			_ = stopped(&mut stopping) => break,
		}
	}
	Ok(())
}

const TERMINAL_IDLE: Duration = Duration::from_millis(250);

/// A failed committed-state observation never cancels an inference request.
pub async fn wait_for_cancellation(leases: &dyn WorkerLeases, run: Uuid) -> Result<()> {
	loop {
		match worker::cancellation_requested(leases, run).await {
			Ok(true) => return Ok(()),
			Ok(false) => {}
			Err(error) => {
				tracing::warn!(run_id = %run, %error, "inference cancellation poll failed; retrying")
			}
		}
		tokio::time::sleep(Duration::from_millis(250)).await;
	}
}

/// Own all background tasks while the current committed step drains on shutdown.
pub async fn run_worker(
	activation: Arc<crate::activation::Runtime>,
	repository: Arc<dyn ActivationRepository>,
	terminal: Arc<dyn TerminalRepository>,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
	stopping: watch::Receiver<bool>,
) -> Result<()> {
	let mut background = JoinSet::new();
	background.spawn(activation.clone().run(stopping.clone()));
	background.spawn(deliver_terminal_until(
		terminal,
		leases,
		seconds,
		stopping.clone(),
	));
	let result = activation.worker(repository, stopping).await;
	background.abort_all();
	while background.join_next().await.is_some() {}
	result
}

async fn stopped(receiver: &mut watch::Receiver<bool>) {
	while !*receiver.borrow_and_update() {
		if receiver.changed().await.is_err() {
			return;
		}
	}
}

#[cfg(test)]
mod tests;

pub mod terminal;
pub mod timings;
pub mod worker;
