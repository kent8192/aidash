//! Compose retained-object maintenance from the native ownership repository.
use crate::{Result, store::Store};
pub async fn run(store: Store, stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	tokio::try_join!(
		journals(&store, stopping.clone()),
		async {
			aidash_runtime::reclamation::run(
				&crate::bootstrap::reclamation_repository(&store),
				stopping.clone(),
			)
			.await
			.map_err(crate::Error::from)
		},
		crate::apps::drives::maintenance::run(store.clone(), stopping.clone()),
		crate::apps::uploads::maintenance::run(store.clone(), stopping.clone()),
		crate::apps::registry::services::reference_documents::run(store.clone(), stopping.clone()),
	)?;
	Ok(())
}

async fn journals(store: &Store, mut stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	while !*stopping.borrow() {
		if let Err(error) = store.sweep_context_journals().await {
			tracing::error!(%error,"Context Journal discovery failed");
		}
		tokio::select! {
		_=tokio::time::sleep(std::time::Duration::from_secs(10))=>{},
		_=stopping.changed()=>break,
		}
	}
	Ok(())
}
