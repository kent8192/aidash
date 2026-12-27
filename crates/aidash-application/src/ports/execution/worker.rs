//! Worker scopes retain live authority, visibility and the already committed lease.
use crate::{
	Error, Result,
	ports::ExecutionRecoveryStore,
	recovery::ExecutionFailure,
	task_group::{AdmittedRun, DrainSupervisor},
};
use aidash_domain::{RunControl, RunMetadata};
use async_trait::async_trait;
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

/// Captures caller-side task-local context so an isolated child task running a
/// step or terminal delivery retains logging labels, fair-share accounting, and
/// audit batching across the task boundary (ADR 0234).
pub trait TaskScope: Send + Sync {
	fn run<'a>(
		&self,
		work: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
	) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

struct NoopTaskScope;
impl TaskScope for NoopTaskScope {
	fn run<'a>(
		&self,
		work: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
	) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
		work
	}
}

pub fn noop_task_scope() -> Box<dyn TaskScope> {
	Box::new(NoopTaskScope)
}

/// Run `work` inside a captured [`TaskScope`] so isolated child tasks inherit
/// the caller's task scope (fair share, logging label, audit batching) while
/// leaving ownership relaxations and exceptions unset (ADR 0234).
pub async fn run_in_task_scope<T: Send>(
	scope: Arc<dyn TaskScope>,
	work: impl Future<Output = T> + Send,
) -> T {
	let slot = Arc::new(std::sync::Mutex::new(None));
	let target = Arc::clone(&slot);
	scope
		.run(Box::pin(async move {
			let value = work.await;
			*target
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
		}))
		.await;
	slot.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.take()
		.expect("TaskScope::run must poll the wrapped future to completion")
}

#[async_trait]
pub trait WorkerLeases: Send + Sync {
	async fn current_id(&self, token: Uuid) -> Result<Uuid>;
	async fn renew(&self, run: Uuid, token: Uuid, seconds: i32) -> Result<bool>;
	fn transient(&self, error: &Error) -> bool;
	/// Operator diagnostics only. No inferred code for connection loss or
	/// a lease fence without an observed database response.
	fn database_sqlstate(&self, _error: &Error) -> Option<String> {
		None
	}
	/// Read committed control independently of the current authority transaction.
	async fn control(&self, run: Uuid) -> Result<RunControl>;
	/// Atomically admit `(claim_revision, claim_token)` for `run` only when
	/// `claim_revision` strictly exceeds the last admitted claim for `run`
	/// (ADR 0234, #1967). Returns `None` for stale entrants without touching
	/// the live supervisor.
	async fn try_claim_run(
		&self,
		run: Uuid,
		claim_revision: i64,
		claim_token: Uuid,
	) -> Option<AdmittedRun>;
	/// Surviving cleanup supervisor slot for a named process-level background
	/// service (`"activation"`, `"terminal_delivery"`).
	fn service_drain(&self, name: &'static str) -> Arc<tokio::sync::Mutex<DrainSupervisor>>;
	/// Surviving cleanup supervisor slot isolated to one activation worker slot
	/// so aborting or replacing one slot never aborts its siblings.
	fn worker_slot_drain(&self, slot: usize) -> Arc<tokio::sync::Mutex<DrainSupervisor>>;
	/// Surviving cleanup supervisor slot for worker-level background loops.
	fn worker_drain(&self) -> Arc<tokio::sync::Mutex<DrainSupervisor>>;
}

#[async_trait]
pub trait WorkerStep: Send {
	fn metadata(&self) -> RunMetadata;
	/// Consecutive Lease Recoveries determine whether the step must be isolated.
	fn lease_recoveries(&self) -> u32 {
		0
	}
	/// Durably charge one Lease Recovery once an Isolated Step holds the gate,
	/// before it runs, so only a step that actually ran can exhaust the bound.
	async fn charge_isolated_step(&mut self, _token: Uuid) -> Result<()> {
		Ok(())
	}
	/// The Tenant that owns the Run, for log context only. A Deployment
	/// Administrator who finds a runaway `run_id` in the logs needs it to name
	/// the Run in a Safety Stop (ADR 0101).
	async fn tenant(&mut self) -> Option<String> {
		None
	}
	fn recovery_store(&self) -> &dyn ExecutionRecoveryStore;
	fn classify_failure(&self, error: Error) -> ExecutionFailure;
	async fn cancel_scoped(&mut self, token: Uuid) -> Result<bool>;
	async fn admit(&mut self) -> Result<()>;
	/// Reconcile an already-frozen remote completion receipt when Home ended the
	/// grant on the first commit and only the reply was lost.
	async fn recover_terminal_completion(&mut self, _token: Uuid, _error: &Error) -> Result<bool> {
		Ok(false)
	}
	async fn invoke(&mut self, outside: &mut crate::OutsideTx, token: Uuid) -> Result<()>;
	/// Finish the retained authority boundary with the original operation outcome.
	async fn finish_authority(&mut self, result: Result<()>) -> Result<()>;
	/// Called after authority has ended and ordinary visibility has resumed.
	/// Re-read the fenced Run and release the lease with its placement intent.
	async fn defer_placement(&mut self, _token: Uuid, _space: Uuid) -> Result<()> {
		Err(Error::Invalid("placement recovery unavailable".into()))
	}
	async fn resume_visibility(&mut self) -> Result<()>;
	/// Capture task-local context before entering an isolated keepalive child.
	fn capture_task_scope(&self) -> Box<dyn TaskScope> {
		noop_task_scope()
	}
	/// Rebind this step's Visibility Epoch holder to the current Tokio task.
	fn rebind_visibility(&mut self) {}
}
