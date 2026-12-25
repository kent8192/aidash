//! Adapt durable dispatch use cases to the shared native bootstrap.
use super::Finalization;
use crate::{Result, federation::Federation};
use aidash_application::generation::dispatch;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};

pub(crate) use aidash_domain::generation::dispatch::{FinalizeInput, Input};

pub(crate) async fn finish(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	input: &Input,
	result: Finalization,
) -> Result<()> {
	let scope = f
		.store
		.remote_tenancy(outside, input.usage.admission_id, input.usage.grant_id)
		.await?;
	dispatch::finish(
		outside,
		&crate::bootstrap::generation_dispatch_repository(&f.store, scope),
		&crate::bootstrap::generation_dispatch_settlement(f),
		input,
		result,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<()> {
	dispatch::reconcile(
		outside,
		&crate::bootstrap::generation_dispatch_repository(
			&f.store,
			TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile),
		),
		&crate::bootstrap::generation_dispatch_settlement(f),
	)
	.await
	.map_err(Into::into)
}
