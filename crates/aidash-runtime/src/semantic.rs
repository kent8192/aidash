//! Periodic semantic indexing remains alive while execution workers drain.
use aidash_application::{
	Error, Result,
	ports::{VectorIndex, semantic::SemanticIndexingRepository},
};
use std::{sync::Arc, time::Duration};

/// The process supervisor owns and cancels this loop on shutdown. It ends only
/// when `outside` may not start another operation.
pub async fn run(
	outside: &mut aidash_application::OutsideTx,
	repository: Arc<dyn SemanticIndexingRepository>,
	vector: Arc<dyn VectorIndex>,
) -> Result<()> {
	loop {
		let swept =
			aidash_application::semantic::sweep(outside, repository.as_ref(), vector.as_ref())
				.await;
		if !outside.is_usable() {
			return swept.map(drop);
		}
		match swept {
			Ok(_) | Err(Error::TransactionPending) => {}
			Err(error) => tracing::warn!(%error, "semantic indexing sweep failed"),
		}
		tokio::time::sleep(Duration::from_secs(1)).await;
	}
}
