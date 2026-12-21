//! Worker scopes retain live authority, visibility and the already committed lease.
use crate::{
	Error, Result, ports::ExecutionRecoveryStore, recovery::ExecutionFailure,
	task_group::DrainSupervisor,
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

#[async_trait]
pub trait WorkerLeases: Send + Sync {
	async fn current_id(&self, token: Uuid) -> Result<Uuid>;
	async fn renew(&self, run: Uuid, token: Uuid, seconds: i32) -> Result<bool>;
	fn transient(&self, error: &Error) -> bool;
	/// Read committed control independently of the current authority transaction.
	async fn control(&self, run: Uuid) -> Result<RunControl>;
	/// Surviving cleanup supervisor slot tied to `run`'s execution generation
	/// (ADR 0234, #1967). Cancellation keeps the recovery fence held until the
	/// step, renewal child, and nested bridges finish physical DB disposal.
	fn run_drain(&self, run: Uuid) -> Arc<tokio::sync::Mutex<DrainSupervisor>>;
	/// Surviving cleanup supervisor slot for worker-level background loops
	/// (`activation.run` and `deliver_terminal_until`).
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
