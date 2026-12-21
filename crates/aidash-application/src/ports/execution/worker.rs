//! Worker scopes retain live authority, visibility and the already committed lease.
use crate::{Error, Result, ports::ExecutionRecoveryStore, recovery::ExecutionFailure};
use aidash_domain::{RunControl, RunMetadata};
use async_trait::async_trait;
use uuid::Uuid;

#[async_trait]
pub trait WorkerLeases: Send + Sync {
	async fn current_id(&self, token: Uuid) -> Result<Uuid>;
	async fn renew(&self, run: Uuid, token: Uuid, seconds: i32) -> Result<bool>;
	fn transient(&self, error: &Error) -> bool;
	/// Read committed control independently of the current authority transaction.
	async fn control(&self, run: Uuid) -> Result<RunControl>;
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
	async fn invoke(&mut self, token: Uuid) -> Result<()>;
	/// Finish the retained authority boundary with the original operation outcome.
	async fn finish_authority(&mut self, result: Result<()>) -> Result<()>;
	/// Called after authority has ended and ordinary visibility has resumed.
	/// Re-read the fenced Run and release the lease with its placement intent.
	async fn defer_placement(&mut self, _token: Uuid, _space: Uuid) -> Result<()> {
		Err(Error::Invalid("placement recovery unavailable".into()))
	}
	async fn resume_visibility(&mut self) -> Result<()>;
}
