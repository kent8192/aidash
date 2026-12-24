//! Native journal compatibility functions adapt to portable retry and recovery use cases.
use super::{Binding, Operation};
pub(crate) use crate::apps::knowledge::repositories::remote_journal::Record;
use crate::{Result, store::Store};
use aidash_application::tenancy::TenancyScope;
#[cfg(test)]
pub(crate) use aidash_domain::semantic::remote::journal::retry_delay;
use uuid::Uuid;
pub(crate) async fn prepare(
	store: &Store,
	scope: &TenancyScope,
	operation: &Operation,
	binding: &Binding,
) -> Result<Record> {
	use crate::apps::knowledge::repositories::remote_journal;
	remote_journal::run_settlement(
		"remote_journal_prepare",
		remote_journal::SETTLE_POLICY,
		|deadline| {
			let store = store.clone();
			let scope = scope.clone();
			let operation = operation.clone();
			let binding = binding.clone();
			async move {
				let output =
					crate::database::provider_io::try_isolated_root_scoped(move |outside| {
						Box::pin(async move {
							let repository =
								crate::bootstrap::semantic_journal_repository(&store, scope)
									.with_deadline(deadline);
							aidash_application::semantic::remote_journal::prepare(
								&repository,
								outside,
								&operation,
								&binding,
							)
							.await
							.map(Into::into)
							.map_err(crate::Error::from)
						})
					})
					.await
					.map_err(|error| crate::Error::Conflict(error.to_string()))?;
				output.apply_refusal_note();
				output.value
			}
		},
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn bound(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	operation: &Operation,
	binding: &Binding,
) -> Result<Record> {
	aidash_application::semantic::remote_journal::bound(
		outside,
		&crate::bootstrap::semantic_journal_repository(store, scope.clone()),
		operation,
		binding,
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
pub(crate) async fn resume_in(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	grant: Uuid,
	admission: Uuid,
	thread: Uuid,
	actor: &str,
) -> Result<()> {
	aidash_application::semantic::remote_journal::resume(
		&mut crate::bootstrap::semantic_journal_scope(store, tx),
		grant,
		admission,
		thread,
		actor,
	)
	.await
	.map_err(Into::into)
}
#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn retry_schedule_is_bounded_without_resetting_failed_attempts() {
		assert_eq!(
			(1..=6).map(retry_delay).collect::<Vec<_>>(),
			vec![Some(2), Some(4), Some(8), Some(16), Some(32), None]
		);
		assert_eq!(retry_delay(0), None);
		assert_eq!(retry_delay(i32::MAX), None);
	}
}
