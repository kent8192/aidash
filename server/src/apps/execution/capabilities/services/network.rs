//! Compose the outbound worker from shared authority persistence and the external HTTP adapter.
use crate::{Result, store::Store};
use std::sync::Arc;
pub(crate) async fn run(store: Store, stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	crate::database::provider_io::run_service("capabilities.network", move |outside| {
		let (store, stopping) = (store.clone(), stopping.clone());
		Box::pin(async move {
			aidash_runtime::outbound::run(
				outside,
				Arc::new(crate::bootstrap::outbound_repository(&store)),
				Arc::new(crate::bootstrap::outbound_transport()),
				stopping,
			)
			.await
			.map_err(Into::into)
		})
	})
	.await
}
