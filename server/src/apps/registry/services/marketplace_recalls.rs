//! Bounded background synchronization, owned by the process Supervisor.
use crate::{Result, federation::Federation};
use aidash_application::tenancy::TenancyScope;
use tokio::sync::watch;

pub async fn synchronize(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
) -> Result<()> {
	let mut failed = None;
	for connection in &runtime.config.marketplace.connections {
		let result = async {
			let client = runtime.config.marketplace.client_for(connection)?;
			let recalls = client.recalls().await?;
			runtime
				.store
				.pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					crate::apps::registry::repositories::marketplace_recalls::retain(tx, &recalls)
						.await
				})
				.await
		}
		.await;
		if let Err(error) = result {
			failed = Some(error);
		}
	}
	if let Some(error) = failed {
		Err(error)
	} else {
		Ok(())
	}
}
pub async fn run(
	outside: &mut aidash_application::OutsideTx,
	runtime: Federation,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	loop {
		if *stopping.borrow() {
			return Ok(());
		}
		let sync_runtime = runtime.clone();
		let mut sync = Box::pin(crate::database::provider_io::try_isolated_root(
			move |outside| Box::pin(async move { synchronize(outside, &sync_runtime).await }),
		));
		loop {
			match tokio::time::timeout(std::time::Duration::from_millis(200), &mut sync).await {
				Ok(Ok(result)) => {
					if result.is_err() {
						tracing::warn!(
							"Marketplace Recall synchronization unavailable; retained stops remain active"
						);
					}
					break;
				}
				Ok(Err(_)) => return Ok(()),
				Err(_) => {
					if *stopping.borrow() {
						return Ok(());
					}
				}
			}
		}
		if tokio::time::timeout(
			std::time::Duration::from_secs(runtime.config.marketplace.poll_seconds),
			stopping.changed(),
		)
		.await
		.is_ok()
		{
			return Ok(());
		}
	}
}
