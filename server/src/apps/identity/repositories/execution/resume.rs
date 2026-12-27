//! Native worker scopes discard failed refresh transactions before giving up the lease.
use crate::{
	apps::identity::services::execution::{ToolBatchLease, WorkerAuthority, authorize_guard},
	domain::{Run, RunMetadata},
	federation::Federation,
};
use aidash_application::{
	Error, Result,
	authorization::execution::guard::AuthorizedRunTarget,
	ports::authorization::resume::{WorkerResumeRepository, WorkerResumeScope},
};
use async_trait::async_trait;
use std::time::Duration;
use tokio::sync::OwnedRwLockWriteGuard;
pub(crate) struct Resume<'a> {
	pub(crate) scratch_space_id: uuid::Uuid,
	pub(crate) federation: &'a Federation,
	pub(crate) authority: &'a WorkerAuthority,
	pub(crate) run: &'a Run,
	pub(crate) target: &'a AuthorizedRunTarget,
}
struct Scope<'a> {
	scratch_space_id: uuid::Uuid,
	federation: &'a Federation,
	authority: &'a WorkerAuthority,
	lease: OwnedRwLockWriteGuard<ToolBatchLease>,
	run: &'a Run,
	target: &'a AuthorizedRunTarget,
}
#[async_trait]
impl WorkerResumeRepository for Resume<'_> {
	fn remote(&self) -> bool {
		self.authority.remote().is_some()
	}
	async fn refresh_remote(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		// The guard below reads it; the step then keeps or ends it.
		self.authority.take_back(outside).await.map_err(Into::into)
	}
	async fn guard_remote_scratch(&self) -> Result<()> {
		let lease = self.authority.exclusive().await;
		let access = lease.access()?;
		let current = super::entry::resolve_scratch_space(self.federation, access, self.run)
			.await
			.map_err(aidash_application::authorization::worker_entry::scratch_refusal)?;
		if current != self.scratch_space_id {
			return Err(
				aidash_application::authorization::worker_entry::scratch_refusal(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged),
				),
			);
		}
		Ok(())
	}
	async fn lease(&self) -> Result<Box<dyn WorkerResumeScope + '_>> {
		Ok(Box::new(Scope {
			scratch_space_id: self.scratch_space_id,
			federation: self.federation,
			authority: self.authority,
			lease: self.authority.exclusive().await,
			run: self.run,
			target: self.target,
		}))
	}
	async fn wait(&self, delay: Duration) {
		tokio::time::sleep(delay).await;
	}
}
#[async_trait]
impl WorkerResumeScope for Scope<'_> {
	async fn refresh(&mut self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		self.authority
			.retake(outside, &mut self.lease)
			.await
			.map_err(Into::into)
	}
	async fn guard(&mut self) -> Result<()> {
		let access = self.lease.access_mut()?;
		authorize_guard(self.federation, &RunMetadata::from(self.run), access, true).await?;
		let current = super::entry::resolve_scratch_space(self.federation, access, self.run)
			.await
			.map_err(aidash_application::authorization::worker_entry::scratch_refusal)?;
		if current != self.scratch_space_id {
			return Err(
				aidash_application::authorization::worker_entry::scratch_refusal(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged),
				),
			);
		}
		Ok(())
	}
	async fn inference(&mut self) -> Result<()> {
		let access = self.lease.access_mut()?;
		match self.target {
			AuthorizedRunTarget::Internal(agent) => {
				aidash_application::authorization::inference::authorize(
					&mut crate::bootstrap::inference_approval_scope(access, self.run, false),
					&self.run.metadata(),
					agent,
				)
				.await
			}
			// Direct External Agent seats run zero Aidash LLM inference calls (ADR 0252).
			AuthorizedRunTarget::External(_) => Ok(()),
		}
	}
	fn retryable(&self, error: &Error) -> bool {
		matches!(
			error,
			Error::TransactionPending | Error::TemporaryDatabase(_)
		)
	}
	async fn discard_failed_refresh(&mut self) {
		// The refresh keeps the error it failed with; the lease only has to end unwritten.
		self.lease
			.discard(crate::Error::Internal(
				"the authority refresh failed".into(),
			))
			.await;
	}
}
