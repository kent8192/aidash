//! Provider refresh remains bounded and retries a failed pass after its interval.
use aidash_application::{
	OutsideTx, Result, TaskGroup, authorization::dashboard::DashboardAuthority,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};

pub async fn refresh_active(
	outside: &mut OutsideTx,
	authority: Arc<DashboardAuthority>,
	mut stopping: watch::Receiver<bool>,
	pool_size: usize,
) -> Result<()> {
	if !authority.configured() {
		return Ok(());
	}
	// Keep half the database pool available while accounts refresh.
	let semaphore = Arc::new(Semaphore::new((pool_size / 2).max(1)));
	loop {
		match authority.active(outside).await {
			Ok(accounts) => {
				let mut group = TaskGroup::new();
				for account in accounts {
					let authority = Arc::clone(&authority);
					let semaphore = Arc::clone(&semaphore);
					group.spawn_root(outside, move |child| {
						Box::pin(async move {
							let _permit = semaphore
								.acquire_owned()
								.await
								.expect("OIDC refresh semaphore remains open");
							let _ = authority.refresh(child, account).await;
						})
					});
				}
				let _ = group.join_all_ordered().await;
			}
			Err(error) => {
				tracing::warn!(%error, "OIDC refresh pass failed; retrying after interval")
			}
		}
		outside.require_disposed("the next pass")?;
		if tokio::time::timeout(Duration::from_secs(60), stopping.changed())
			.await
			.is_ok() && *stopping.borrow()
		{
			return Ok(());
		}
	}
}
