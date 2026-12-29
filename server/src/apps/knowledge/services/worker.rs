//! Adapt native indexing entry points to application workflows and runtime supervision.
use crate::{Result, federation::Federation, store::Store};
use std::sync::Arc;

pub async fn run(f: Federation) -> Result<()> {
	loop {
		let ended: Result<()> = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				aidash_runtime::semantic::run(
					outside,
					Arc::new(crate::bootstrap::semantic_indexing_repository(&f.store)),
					Arc::new(crate::bootstrap::semantic_transport(&f.store)),
				)
				.await
				.map_err(Into::into)
			}),
		)
		.await;
		// Indexing ends only when a database session ended unconfirmed. A new
		// owner waits for that session before it works again.
		let Err(error) = ended else {
			return Ok(());
		};
		tracing::warn!(%error, "semantic indexing starts over");
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
}
pub async fn sweep(store: &Store) -> Result<usize> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			aidash_application::semantic::sweep(
				outside,
				&crate::bootstrap::semantic_indexing_repository(store),
				&crate::bootstrap::semantic_transport(store),
			)
			.await
			.map_err(Into::into)
		},
	))
	.await
}

pub async fn run_reembedding(store: Store) -> Result<()> {
	let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
	interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		interval.tick().await;
		if let Err(error) = crate::database::run_owner(crate::database::run_root(async |outside| {
			Box::pin(crate::apps::knowledge::repositories::reembedding::sweep(
				outside, &store,
			))
			.await
		}))
		.await
		{
			tracing::warn!(%error, "tenant re-embedding sweep unavailable");
		}
	}
}
