//! HTTP and worker entry points call the shared provisioning use cases.
use crate::{Result, authorization::access::Access, federation::Federation, registry::EntityRef};
use uuid::Uuid;

/// Resume durable generation work through the application-owned recovery flow.
pub async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<usize> {
	use aidash_application::ports::generation::provisioning::GenerationProvisioning as _;
	let repository = crate::bootstrap::generation_provisioning_repository(f);
	let validation = crate::bootstrap::registry_validation_for(&f.store);
	crate::apps::execution::models::subnode_journal::batch::scope(async {
		let remote =
			aidash_application::generation::provisioning::reconcile_remote(outside, &repository)
				.await;
		let jobs = match remote {
			Ok(()) => {
				crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
					async |outside| {
						aidash_application::generation::provisioning::reconcile_local(
							outside,
							&repository,
							&validation,
						)
						.await
					},
				))
				.await
			}
			Err(error) => Err(error),
		};
		let retirements = repository.reconcile_retirements().await;
		jobs.and_then(|count| retirements.map(|()| count))
			.map_err(Into::into)
	})
	.await
}

/// Retain the caller's inherited authority lease for every generation ancestor.
pub(crate) async fn require_live(
	access: &mut Access,
	node: &str,
	task: Uuid,
	agent: &EntityRef,
) -> Result<()> {
	aidash_application::generation::publication::require_live(
		&mut crate::bootstrap::generation_live_scope(access),
		node,
		task,
		agent,
	)
	.await
	.map_err(Into::into)
}
