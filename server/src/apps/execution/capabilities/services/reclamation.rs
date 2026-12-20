//! Compose retained-object maintenance from the native ownership repository.
use crate::{Result, store::Store};
use std::{future::Future, pin::Pin};

pub(super) type IsolatedLoop = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;

/// Run independent background loops on distinct Tokio tasks through the shared
/// `aidash_application::TaskGroup` fail-fast boundary (ADR 0220, ADR 0224,
/// ADR 0234, #1928). If any loop fails or panics, or if this future is dropped,
/// sibling tasks are aborted and joined before returning.
pub(super) async fn join_isolated(loops: impl IntoIterator<Item = IsolatedLoop>) -> Result<()> {
	use aidash_application::task_group::TaskGroupError;

	match crate::database::provider_io::join_isolated(loops).await {
		Ok(_) => Ok(()),
		Err(TaskGroupError::Failed(failure)) => {
			failure.apply_refusal_note();
			Err(failure.into_error())
		}
		Err(TaskGroupError::Cancelled { detail }) => Err(crate::Error::Internal(format!(
			"isolated maintenance task cancelled: {detail}"
		))),
	}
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
				&crate::bootstrap::runner_transport(&reclamation_store),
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
		use crate::database::native;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};

		struct DropFlag(Arc<AtomicBool>);
		impl Drop for DropFlag {
			fn drop(&mut self) {
				self.0.store(true, Ordering::SeqCst);
			}
		}
		let db = database.await;
		let scope = db.tenant("acme").await;
		let pool = db.pool().await;
		// Reserve a different backend on its own task so the caller running
		// `join_isolated` holds no transaction (ADR 0234).
		let observer_reserved = Arc::new(Notify::new());
		let check_lock = Arc::new(Notify::new());
		let observer_db = db.connection.clone();
		let observer_scope = scope.clone();
		let reserved_tx = Arc::clone(&observer_reserved);
		let check_rx = Arc::clone(&check_lock);
		let observer_task = tokio::spawn(async move {
			let mut observer = observer_db.begin().await.unwrap();
			crate::database::scope::enter(observer.as_mut(), &observer_scope)
				.await
				.unwrap();
			reserved_tx.notify_one();
			check_rx.notified().await;
			let lock = Query::select()
				.column(Alias::new("label"))
				.from(Alias::new("nodes"))
				.and_where(Expr::col("tenant").eq("acme"))
				.and_where(Expr::col("is_default").eq(true))
				.lock_exclusive()
				.to_string(PostgresQueryBuilder);
			let label = tokio::time::timeout(
				std::time::Duration::from_secs(2),
				native::query_scalar::<String>(&lock).scalar_one(observer.as_mut()),
			)
			.await
			.expect("cancelled sibling still holds the node lock")
			.unwrap();
			assert_eq!(label, "Default");
			observer.rollback().await.unwrap();
		});
		observer_reserved.notified().await;

		let dropped = Arc::new(AtomicBool::new(false));
		let started = Arc::new(Notify::new());
		let sibling_dropped = Arc::clone(&dropped);
		let sibling_started = Arc::clone(&started);
		let error = join_isolated([
			Box::pin(async move {
				let _guard = DropFlag(sibling_dropped);
				let mut tx = pool.begin(&scope).await?;
				// UPDATE holds the fixture node's row lock until transaction end.
				let update = Query::update()
					.table(Alias::new("nodes"))
					.value_expr(Alias::new("label"), Expr::value("Uncommitted"))
					.and_where(Expr::col("tenant").eq("acme"))
					.and_where(Expr::col("is_default").eq(true))
					.to_string(PostgresQueryBuilder);
				assert_eq!(
					native::query(&update)
						.execute(&mut *tx)
						.await?
						.rows_affected(),
					1
				);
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

		check_lock.notify_one();
		observer_task.await.unwrap();
	}
}
