//! Compose retained-object maintenance from the native ownership repository.
use crate::{Result, store::Store};
use std::{future::Future, pin::Pin};

pub(super) type IsolatedLoop = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;

/// Run independent background loops on distinct Tokio tasks so their database
/// transactions and provider calls never share one task identity (ADR 0220,
/// ADR 0224, #1928). If any loop fails or panics, or if this future is dropped,
/// sibling tasks are aborted.
pub(super) async fn join_isolated(loops: impl IntoIterator<Item = IsolatedLoop>) -> Result<()> {
	let mut tasks = tokio::task::JoinSet::new();
	for work in loops {
		tasks.spawn(work);
	}
	while let Some(outcome) = tasks.join_next().await {
		match outcome {
			Ok(Ok(())) => {}
			Ok(Err(error)) => {
				tasks.abort_all();
				while tasks.join_next().await.is_some() {}
				return Err(error);
			}
			Err(join_error) if join_error.is_panic() => {
				tasks.abort_all();
				while tasks.join_next().await.is_some() {}
				std::panic::resume_unwind(join_error.into_panic());
			}
			Err(join_error) => {
				tasks.abort_all();
				while tasks.join_next().await.is_some() {}
				return Err(crate::Error::Internal(format!(
					"isolated maintenance task cancelled: {join_error}"
				)));
			}
		}
	}
	Ok(())
}

pub async fn run(store: Store, stopping: tokio::sync::watch::Receiver<bool>) -> Result<()> {
	let reclamation_store = store.clone();
	let reclamation_stopping = stopping.clone();
	let drives_store = store.clone();
	let drives_stopping = stopping.clone();
	let uploads_store = store.clone();
	let uploads_stopping = stopping.clone();
	join_isolated([
		Box::pin(async move {
			aidash_runtime::reclamation::run(
				&crate::bootstrap::reclamation_repository(&reclamation_store),
				reclamation_stopping,
			)
			.await
			.map_err(crate::Error::from)
		}) as IsolatedLoop,
		Box::pin(crate::apps::drives::maintenance::run(
			drives_store,
			drives_stopping,
		)),
		Box::pin(crate::apps::uploads::maintenance::run(
			uploads_store,
			uploads_stopping,
		)),
		Box::pin(crate::apps::registry::services::reference_documents::run(
			store, stopping,
		)),
	])
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use std::collections::HashSet;
	use std::sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	};
	use tokio::sync::{Barrier, Notify};

	#[rstest::rstest]
	#[tokio::test]
	async fn join_isolated_runs_each_loop_on_a_distinct_tokio_task(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		tokio::spawn(async move {
			let overlap = Arc::new(Barrier::new(4));
			let caller = tokio::task::id();
			let seen = Arc::new(Mutex::new(Vec::new()));
			let loops = (0..4).map(|_| {
				let seen = Arc::clone(&seen);
				let overlap = Arc::clone(&overlap);
				let connection = db.connection.clone();
				Box::pin(async move {
					let transaction = connection.begin().await.unwrap();
					overlap.wait().await;
					seen.lock().unwrap().push(tokio::task::id());
					transaction.rollback().await.unwrap();
					Ok(())
				}) as IsolatedLoop
			});
			tokio::time::timeout(std::time::Duration::from_secs(10), join_isolated(loops))
				.await
				.expect("four maintenance transactions must overlap")
				.unwrap();
			let ids = seen.lock().unwrap();
			assert_eq!(ids.len(), 4);
			let unique: HashSet<_> = ids.iter().copied().collect();
			assert_eq!(unique.len(), 4);
			assert!(!unique.contains(&caller));
		})
		.await
		.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn join_isolated_aborts_siblings_when_one_loop_fails(
		#[future] database: DatabaseFixture,
	) {
		struct DropFlag(Arc<AtomicBool>);
		impl Drop for DropFlag {
			fn drop(&mut self) {
				self.0.store(true, Ordering::SeqCst);
			}
		}
		let db = database.await;
		let dropped = Arc::new(AtomicBool::new(false));
		let started = Arc::new(Notify::new());
		let sibling_dropped = Arc::clone(&dropped);
		let sibling_started = Arc::clone(&started);
		let error = join_isolated([
			Box::pin(async move {
				let _guard = DropFlag(sibling_dropped);
				let _transaction = db.connection.begin().await.unwrap();
				sibling_started.notify_one();
				std::future::pending::<Result<()>>().await
			}) as IsolatedLoop,
			Box::pin(async move {
				started.notified().await;
				Err(crate::Error::Internal("boom".into()))
			}),
		])
		.await
		.unwrap_err();
		assert!(matches!(error, crate::Error::Internal(message) if message == "boom"));
		assert!(dropped.load(Ordering::SeqCst));
	}
}
