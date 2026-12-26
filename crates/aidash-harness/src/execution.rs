//! Lease supervision and terminal-outbox polling share the listener-free worker driver.
use aidash_application::{
	Error, OutsideTx, Result, TaskGroup,
	authorization::refusal_note,
	ports::{
		activation::ActivationRepository,
		execution::{
			terminal::TerminalRepository,
			worker::{TaskScope, WorkerLeases, WorkerStep},
		},
	},
	recovery::{ExecutionFailure, StepFailure},
	repeats::{Repeats, Report},
	task_group::{AdmittedRun, ChildContext, DrainSupervisor, RunDrains},
};
use futures_util::FutureExt as _;
use std::{
	future::Future,
	panic::{AssertUnwindSafe, resume_unwind},
	pin::Pin,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::sync::{RwLock, watch};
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

/// Losing the lease cancels the in-flight operation before any recovery or finish write.
///
/// `work` and the heartbeat run in separate isolated tasks (ADR 0234, ADR 0255
/// section 4), so a step that blocks or stalls its own task cannot stop
/// renewals, and a renewal waiting on a row lock the step holds cannot stop the
/// step from committing and releasing it.
///
/// - Lease loss, a permanent renewal error or a panic ends the heartbeat and
///   aborts the step. An ended heartbeat decides the outcome even when the step
///   finished at the same moment.
/// - The loser is joined, and the Run's drain supervisor, which owns every
///   isolated task the step and the renewals started, is drained before this
///   returns or a panic goes on. Recovery and settlement therefore never
///   overlap a renewal, a progress write or the physical rollback of one.
#[allow(clippy::too_many_arguments)]
async fn keepalive<T>(
	outside: &mut OutsideTx,
	admitted: AdmittedRun,
	task_scope: Box<dyn TaskScope>,
	work: impl for<'a> FnOnce(
		&'a mut OutsideTx,
	) -> std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
	+ Send
	+ 'static,
	leases: Arc<dyn WorkerLeases>,
	run: Uuid,
	token: Uuid,
	seconds: i32,
) -> Result<Completion<T>>
where
	T: Send + 'static,
{
	enum Race<T> {
		Completed(Result<T>),
		HeartbeatEnded,
	}
	let supervisor = admitted.supervisor().clone();
	let step_times = timings::share();
	let (started, running) = tokio::sync::oneshot::channel();
	let ended = Arc::new(Mutex::new(None));
	let mut group = TaskGroup::new();
	if group
		.try_spawn_root_with_context(
			outside,
			ChildContext::new().abort_under(supervisor.clone()),
			move |child| {
				Box::pin(async move {
					// Start the step only once the heartbeat runs: a step that
					// blocks its worker thread could otherwise keep the freshly
					// spawned heartbeat from its first poll.
					let _ = running.await;
					let slot = Arc::new(Mutex::new(None));
					let out = slot.clone();
					task_scope
						.run(Box::pin(async {
							let result = step_times.during(work(child)).await;
							*out.lock()
								.unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
						}))
						.await;
					let result = slot
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner)
						.take()
						.expect("keepalive work task completed without storing outcome");
					Race::Completed(result)
				})
			},
		)
		.is_err()
	{
		return Ok(Completion::Lost);
	}
	let heartbeat_ended = ended.clone();
	if group
		.try_spawn_with_context(
			outside,
			ChildContext::new().abort_under(supervisor),
			async move {
				let _ = started.send(());
				let result = heartbeat(leases, run, token, seconds).await;
				*heartbeat_ended
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
				Race::HeartbeatEnded
			},
		)
		.is_err()
	{
		group.abort_and_join().await;
		admitted.drain_if_current().await;
		return Ok(Completion::Lost);
	}
	let winner = AssertUnwindSafe(group.join_first_unless_draining())
		.catch_unwind()
		.await;
	admitted.drain_if_current().await;
	let winner = winner.unwrap_or_else(|panic| resume_unwind(panic));
	let ended = ended
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.take();
	if let Some(ended) = ended {
		return ended.map(|()| Completion::Lost);
	}
	let Some(winner) = winner else {
		return Ok(Completion::Lost);
	};
	winner.apply_refusal_note();
	match winner.value {
		Race::Completed(result) => Ok(Completion::Completed(result)),
		Race::HeartbeatEnded => unreachable!("an ended heartbeat stores its result first"),
	}
}

/// Visibility must resume before recovery can read and update the committed run.
/// Failures of worker steps in this process, for [`Repeats`] (#1428).
static STEP_FAILURES: std::sync::LazyLock<std::sync::Mutex<Repeats>> =
	std::sync::LazyLock::new(|| std::sync::Mutex::new(Repeats::new()));

pub async fn advance(
	outside: &mut OutsideTx,
	scope: Box<dyn WorkerStep>,
	leases: Arc<dyn WorkerLeases>,
	token: Uuid,
	seconds: i32,
) -> Result<()> {
	let metadata = scope.metadata();
	let Some(admitted) = leases
		.try_claim_run(metadata.id, metadata.revision, token)
		.await
	else {
		return Ok(());
	};
	advance_admitted(outside, admitted, scope, leases, token, seconds).await
}

/// Advance a Run whose committed claim revision already won monotonic
/// admission on `RunDrains`, passing the single [`AdmittedRun`] handle straight
/// into `keepalive` without re-acquiring or draining a successor generation.
pub async fn advance_admitted(
	outside: &mut OutsideTx,
	admitted: AdmittedRun,
	mut scope: Box<dyn WorkerStep>,
	leases: Arc<dyn WorkerLeases>,
	token: Uuid,
	seconds: i32,
) -> Result<()> {
	// Every line logged during the step names the Run and its Tenant, so an
	// administrator can name both in a Safety Stop (ADR 0101).
	let tenant = scope.tenant(outside).await.unwrap_or_default();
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
			advance_step(outside, admitted, &STEP_GATE, scope, leases, token, seconds),
		)
		.instrument(span),
	)
	.await
}

async fn advance_step(
	outside: &mut OutsideTx,
	admitted: AdmittedRun,
	gate: &'static RwLock<()>,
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
	let task_scope = scope.capture_task_scope();
	let Completion::Completed(outcome) = keepalive(
		outside,
		admitted,
		task_scope,
		move |child| {
			Box::pin(async move {
				scope.rebind_visibility();
				let result = step_with_gate(gate, isolated, async {
					if isolated {
						// Charged only after the gate is held: a claim that merely waited
						// behind another Isolated Step does not count toward the bound.
						scope.charge_isolated_step(token).await?;
					}
					worker::advance(child, scope.as_mut(), token).await
				})
				.await;
				Ok((scope, result))
			})
		},
		leases.clone(),
		run,
		token,
		seconds,
	)
	.await?
	else {
		timings::outcome("lease_lost");
		return Ok(());
	};
	let (mut scope, result) = outcome?;
	scope.rebind_visibility();
	// A step that failed on a database outage or an expired lease fence stopped renewing when it
	// returned, and the lease may have expired meanwhile. Renew it first, waiting
	// for the database, so the worker keeps its Run and records the failure itself
	// instead of leaving it for a Lease Recovery (#786). The step has finished its
	// authority, so no lock of its own holds this renewal up.
	let fence_conflict = matches!(&result, Err(Error::Conflict(message)) if message.starts_with("worker lease lost"));
	let observed_sqlstate = result
		.as_ref()
		.err()
		.and_then(|error| leases.database_sqlstate(error));
	let sqlstate = observed_sqlstate.as_deref().unwrap_or("unavailable");
	let placement = result.as_ref().err().and_then(Error::placement_contention);
	let lease_renewal = if placement.is_none()
		&& (result.as_ref().is_err_and(|error| leases.transient(error)) || fence_conflict)
	{
		if renew(leases.as_ref(), run, token, seconds).await? {
			"renewed"
		} else {
			timings::outcome("lease_lost");
			tracing::info!(
				run_id = %run,
				fence_conflict,
				lease_renewal = "refused",
				lease_lost = true,
				lease_loss_reason = "unknown",
				sqlstate,
				"worker step failed and lease renewal was refused"
			);
			return Ok(());
		}
	} else {
		"not_attempted"
	};
	// A commit during the step has already failed it with Stale, or is reported
	// here: either way the step's own result says what happened, and its
	// recovery below must run from the fresh epoch (ADR 0153).
	match scope.resume_visibility(outside).await {
		Ok(()) | Err(Error::VisibilityChanged) => {}
		Err(error) => return Err(error),
	}
	if let Some(busy) = placement {
		scope.defer_placement(outside, token, busy.space).await?;
		timings::outcome("placement_wait");
		metrics::counter!("aidash_worker_steps_total", "outcome" => "placement_wait").increment(1);
		return Ok(());
	}
	metrics::counter!("aidash_worker_steps_total", "outcome" => if result.is_ok() { "success" } else { "error" }).increment(1);
	if let Err(error) = result {
		timings::outcome("recovery");
		let metadata = scope.metadata();
		// A Run that keeps failing the same way logs it once, then a count (#1428).
		let subject = format!(
			"{} {} {fence_conflict} {sqlstate}",
			metadata.id,
			error.repeat_key()
		);
		match STEP_FAILURES
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.failed("worker_step", &subject, std::time::Instant::now())
		{
			Report::First => {
				tracing::warn!(run = %metadata.id, fence_conflict, lease_renewal, lease_lost = false, sqlstate, phase = metadata.phase().as_str(), error = ?error, "worker step requires recovery")
			}
			Report::Summary { repeats, since } => {
				tracing::warn!(run = %metadata.id, fence_conflict, lease_renewal, lease_lost = false, sqlstate, phase = metadata.phase().as_str(), repeats, seconds = since.as_secs(), %error, "worker step still requires recovery")
			}
			Report::Quiet => {
				tracing::debug!(run = %metadata.id, fence_conflict, lease_renewal, lease_lost = false, sqlstate, %error, "worker step requires recovery")
			}
		}
		let failure = if fence_conflict {
			ExecutionFailure::DatabaseUnavailable.into()
		} else {
			StepFailure {
				boundary: aidash_application::settlement_mappers::map_application_error(&error),
				failure: scope.classify_failure(error),
			}
		};
		if crate::recovery::recover(
			outside,
			scope.recovery_store(),
			token,
			failure,
			chrono::Utc::now(),
		)
		.await?
		{
			metrics::counter!("aidash_worker_retries_total").increment(1);
		}
	}
	Ok(())
}

pub async fn failure_once(
	outside: &mut OutsideTx,
	repository: &dyn TerminalRepository,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
) -> Result<bool> {
	let token = Uuid::new_v4();
	let Some(mut scope) = repository.claim_failure(outside, token, seconds).await? else {
		return Ok(false);
	};
	if terminal::finish_cancelled(outside, scope.as_mut()).await? {
		return Ok(true);
	}
	let metadata = scope.metadata();
	let run = metadata.id;
	let Some(admitted) = leases.try_claim_run(run, metadata.revision, token).await else {
		return Ok(true);
	};
	let task_scope = scope.capture_task_scope();
	refusal_note::within(async {
		if let Completion::Completed(outcome) = keepalive(
			outside,
			admitted,
			task_scope,
			move |child| {
				Box::pin(async move {
					scope.rebind_visibility();
					let result = terminal::deliver(child, scope.as_mut()).await;
					Ok((scope, result))
				})
			},
			leases,
			run,
			token,
			seconds,
		)
		.await?
		{
			let (mut scope, result) = outcome?;
			scope.rebind_visibility();
			terminal::settle(scope.as_mut(), result).await?;
		}
		Ok(true)
	})
	.await
}

async fn terminal_once(
	outside: &mut OutsideTx,
	repository: &dyn TerminalRepository,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
) -> Result<bool> {
	if failure_once(outside, repository, leases.clone(), seconds).await? {
		return Ok(true);
	}
	terminal::pending(outside, repository).await
}

pub async fn deliver_terminal_until(
	outside: &mut OutsideTx,
	repository: Arc<dyn TerminalRepository>,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	while !*stopping.borrow() && stopping.has_changed().is_ok() {
		let delivered = terminal_once(outside, repository.as_ref(), leases.clone(), seconds).await;
		if !outside.is_usable() {
			return delivered.map(drop);
		}
		match delivered {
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
		if wait_stopped(&mut stopping, TERMINAL_IDLE).await {
			break;
		}
	}
	Ok(())
}

const TERMINAL_IDLE: Duration = Duration::from_millis(250);

/// A failed committed-state observation never cancels an inference request.
pub async fn wait_for_cancellation(
	outside: &mut aidash_application::OutsideTx,
	leases: &dyn WorkerLeases,
	run: Uuid,
) -> Result<()> {
	loop {
		match worker::cancellation_requested(outside, leases, run).await {
			Ok(true) => return Ok(()),
			Ok(false) => {}
			Err(error) => {
				tracing::warn!(run_id = %run, %error, "inference cancellation poll failed; retrying");
				outside.continue_after(error)?;
			}
		}
		tokio::time::sleep(Duration::from_millis(250)).await;
	}
}

/// Own all background tasks and the worker slot under distinct surviving
/// `DrainSupervisor` slots while physical database cleanup drains on shutdown.
pub async fn run_worker(
	outside: &mut OutsideTx,
	activation: Arc<crate::activation::Runtime>,
	repository: Arc<dyn ActivationRepository>,
	terminal: Arc<dyn TerminalRepository>,
	leases: Arc<dyn WorkerLeases>,
	seconds: i32,
	stopping: watch::Receiver<bool>,
) -> Result<()> {
	let activation_drain = leases.service_drain("activation");
	let terminal_drain = leases.service_drain("terminal_delivery");
	let slot_drain = leases.worker_slot_drain(0);
	let activation_sup = RunDrains::drain_and_advance(&activation_drain).await;
	let terminal_sup = RunDrains::drain_and_advance(&terminal_drain).await;
	let mut background = TaskGroup::new();
	let run_activation = activation.clone();
	let run_stopping = stopping.clone();
	if let Err(error) = background.try_spawn_root_with_context(
		outside,
		ChildContext::new().abort_under(activation_sup.clone()),
		restarting(activation_sup.clone(), move |child| {
			Box::pin(run_activation.clone().run(child, run_stopping.clone()))
		}),
	) {
		RunDrains::drain_if_current(&activation_drain, &activation_sup).await;
		RunDrains::drain_if_current(&terminal_drain, &terminal_sup).await;
		return Err(Error::Conflict(error.to_string()));
	}
	let term_stopping = stopping.clone();
	if let Err(error) = background.try_spawn_root_with_context(
		outside,
		ChildContext::new().abort_under(terminal_sup.clone()),
		restarting(terminal_sup.clone(), move |child| {
			Box::pin(deliver_terminal_until(
				child,
				terminal.clone(),
				leases.clone(),
				seconds,
				term_stopping.clone(),
			))
		}),
	) {
		background.abort_and_join().await;
		RunDrains::drain_if_current(&activation_drain, &activation_sup).await;
		RunDrains::drain_if_current(&terminal_drain, &terminal_sup).await;
		return Err(Error::Conflict(error.to_string()));
	}
	let result = aidash_application::task_group::run_loop_under_drain_slot(
		outside,
		&slot_drain,
		move |child| {
			Box::pin(
				activation
					.clone()
					.worker(child, repository.clone(), stopping.clone()),
			)
		},
	)
	.await
	.unwrap_or(Ok(()));
	background.abort_and_join().await;
	RunDrains::drain_if_current(&activation_drain, &activation_sup).await;
	RunDrains::drain_if_current(&terminal_drain, &terminal_sup).await;
	result
}

/// Child work that starts over on a task and token of its own when a database
/// session of the last one ended unconfirmed. Each task is under `supervisor`,
/// which the caller drains.
fn restarting(
	supervisor: DrainSupervisor,
	work: impl for<'a> Fn(&'a mut OutsideTx) -> ChildWork<'a, Result<()>> + Send + Sync + 'static,
) -> impl for<'a> FnOnce(&'a mut OutsideTx) -> ChildWork<'a, Result<()>> + Send + 'static {
	let work = Arc::new(work);
	move |outside| {
		Box::pin(async move {
			loop {
				let work = Arc::clone(&work);
				let mut group = TaskGroup::new();
				group
					.try_spawn_root_with_context(
						outside,
						ChildContext::new().abort_under(supervisor.clone()),
						move |child| {
							Box::pin(async move {
								let ended = work(&mut *child).await;
								(ended, child.is_usable())
							})
						},
					)
					.map_err(|error| Error::Conflict(error.to_string()))?;
				let Some(output) = group.join_first_unless_draining().await else {
					return Ok(());
				};
				output.apply_refusal_note();
				match output.value {
					(Err(error), false) => {
						tracing::warn!(%error, "a database session ended unconfirmed; its loop starts over");
						tokio::time::sleep(Duration::from_secs(1)).await;
					}
					(ended, _) => return ended,
				}
			}
		})
	}
}

type ChildWork<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

async fn stopped(receiver: &mut watch::Receiver<bool>) {
	while !*receiver.borrow_and_update() {
		if receiver.changed().await.is_err() {
			return;
		}
	}
}

async fn wait_stopped(receiver: &mut watch::Receiver<bool>, duration: Duration) -> bool {
	if *receiver.borrow_and_update() {
		return true;
	}
	tokio::time::timeout(duration, stopped(receiver))
		.await
		.is_ok()
}

#[cfg(test)]
mod tests;

pub mod terminal;
pub mod timings;
pub mod worker;
