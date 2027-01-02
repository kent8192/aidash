//! Port from the execution harness to the Run's Execution Pod lifecycle (ADR 0295).

use aidash_application::{OutsideTx, Result};
pub use aidash_domain::PodLeave;
use aidash_domain::RunAuthority;
use async_trait::async_trait;

/// Execution Pod replacement and base image facts attached to a recovery report (ADR 0295).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PodRecoveryFacts {
	pub pod_replaced: bool,
	pub replacement_reason: Option<String>,
	pub current_image: Option<String>,
}

/// Execution Pod lease renewal, suspension, and release hooks for the harness loop.
#[async_trait]
pub trait ExecutionPods: Send + Sync {
	/// Extend the Pod's execution lease while the Worker still holds the Run.
	/// Must be a no-op when the Run has no live Pod.
	async fn renew(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<()>;

	/// Stop all guest processes and fence new starts/writes before checkpointing or ending.
	/// Idempotent; a discarded or absent Pod is `Ok(false)`. Returns `Ok(true)` when a live
	/// Pod was suspended.
	async fn suspend(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool>;

	/// Record the Pod's post-lease state (`Idle` after a committed save, or immediate `Release`).
	async fn leave(&self, outside: &mut OutsideTx, auth: RunAuthority, how: PodLeave)
	-> Result<()>;

	/// Inspect durable Pod state to enrich the resume [`aidash_domain::RecoveryReport`].
	async fn recovery_facts(
		&self,
		_outside: &mut OutsideTx,
		_auth: RunAuthority,
	) -> Result<PodRecoveryFacts> {
		Ok(PodRecoveryFacts::default())
	}
}

/// Test/default implementation for Runs without Execution Pods.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopExecutionPods;

#[async_trait]
impl ExecutionPods for NoopExecutionPods {
	async fn renew(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<()> {
		Ok(())
	}

	async fn suspend(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<bool> {
		Ok(false)
	}

	async fn leave(&self, _: &mut OutsideTx, _: RunAuthority, _: PodLeave) -> Result<()> {
		Ok(())
	}
}
