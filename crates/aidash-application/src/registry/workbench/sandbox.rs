//! Sandbox management applies current draft authority for HTTP and background callers.
use crate::{
	Error, OutsideTx, Result,
	ports::registry::workbench::sandbox::{SandboxRepository, with_sandbox},
};
use aidash_domain::{
	identity::tenant_administration::{COLLECTION, TEST_LIMITS_UPDATE},
	registry::workbench::sandbox::{self, TenantTestLimits, TestLimits, TestSession},
};
use uuid::Uuid;
pub fn validate_limits(repository: &dyn SandboxRepository, limits: &TestLimits) -> Result<()> {
	repository.validate_limit_fields(limits)?;
	sandbox::validate_limits(limits)?;
	Ok(())
}
pub async fn get_limits(
	repository: &dyn SandboxRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<TestLimits> {
	with_sandbox(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.draft(id, false).await?;
			scope
				.authorize_draft(&draft, "agent_draft.test", true)
				.await?;
			scope.limits(&draft.tenant).await
		})
	})
	.await
}
/// A Tenant's limits as it set them, with the Deployment's ceilings, under
/// `workbench.test_limits.update` (#361).
pub async fn tenant_limits(
	repository: &dyn SandboxRepository,
	outside: &mut OutsideTx,
	tenant: String,
) -> Result<TenantTestLimits> {
	let ceilings = repository.ceilings();
	let limits = with_sandbox(repository, outside, |scope, _within| {
		Box::pin(async move {
			scope
				.authorize_tenant(&tenant, TEST_LIMITS_UPDATE, COLLECTION)
				.await?;
			scope.stored_limits(&tenant).await
		})
	})
	.await?;
	Ok(TenantTestLimits { limits, ceilings })
}
/// Sets a Tenant's limits within the Deployment's ceilings, under
/// `workbench.test_limits.update`, at the revision they were read at.
pub async fn set_limits(
	repository: &dyn SandboxRepository,
	outside: &mut OutsideTx,
	tenant: String,
	input: TestLimits,
) -> Result<TenantTestLimits> {
	if tenant != input.tenant {
		return Err(Error::Invalid("tenant mismatch".into()));
	}
	let ceilings = repository.ceilings();
	let limits = with_sandbox(repository, outside, |scope, _within| {
		Box::pin(async move {
			scope
				.authorize_tenant(&tenant, TEST_LIMITS_UPDATE, COLLECTION)
				.await?;
			validate_limits(repository, &input)?;
			ceilings.permits(&input)?;
			scope.save_limits(&input).await
		})
	})
	.await?;
	Ok(TenantTestLimits { limits, ceilings })
}
pub async fn sessions(
	repository: &dyn SandboxRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<Vec<TestSession>> {
	repository.purge(outside).await?;
	with_sandbox(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.draft(id, false).await?;
			scope
				.authorize_draft(&draft, "agent_draft.read", true)
				.await?;
			let mut rows = scope.sessions(id).await?;
			approval::reveal(scope, &draft, &mut rows).await?;
			Ok(rows)
		})
	})
	.await
}
pub async fn stop(
	repository: &dyn SandboxRepository,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<TestSession> {
	let mut result = with_sandbox(repository, outside, |scope, _within| {
		Box::pin(async move {
			let session = scope.session(id, false).await?;
			let draft = scope.draft(session.draft_id, false).await?;
			scope
				.authorize_draft(&draft, "agent_draft.test", true)
				.await?;
			scope.stop(id).await
		})
	})
	.await?;
	approval::conceal(&mut result);
	Ok(result)
}
#[cfg(test)]
mod tests;

pub mod approval;

pub mod dispatch;

pub mod execution;

pub mod admission;

mod deferred;

mod plugins;
