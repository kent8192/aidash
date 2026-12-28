//! Compose retained-object maintenance from the native ownership repository.
use crate::{Result, store::Store};
use std::{future::Future, pin::Pin};

pub(crate) type IsolatedLoop = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;

/// Run independent background loops on distinct Tokio tasks through the shared
/// `aidash_application::TaskGroup` fail-fast boundary (ADR 0220, ADR 0224,
/// ADR 0234, #1928). If any loop fails or panics, or if this future is dropped,
/// sibling tasks are aborted and joined before returning.
#[cfg(test)]
pub(super) async fn join_isolated(loops: impl IntoIterator<Item = IsolatedLoop>) -> Result<()> {
	crate::database::provider_io::with_local_drain(async move |supervisor| {
		join_isolated_under(&supervisor, loops).await
	})
	.await
}

/// Like [`join_isolated`], registering the coordinator and every loop with a
/// caller-owned surviving [`aidash_application::task_group::DrainSupervisor`].
pub(crate) async fn join_isolated_under(
	supervisor: &aidash_application::task_group::DrainSupervisor,
	loops: impl IntoIterator<Item = IsolatedLoop>,
) -> Result<()> {
	use aidash_application::{
		TaskGroup,
		task_group::{ChildContext, TaskGroupError},
	};

	let loops: Vec<_> = loops.into_iter().collect();
	let loop_supervisor = supervisor.clone();
	let result = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async move |outside| {
			let mut group = TaskGroup::new();
			for work in loops {
				if let Err(error) = group.try_spawn_with_context(
					outside,
					ChildContext::new().abort_under(loop_supervisor.clone()),
					crate::database::disposal::run_owner(work),
				) {
					return Err(TaskGroupError::Cancelled {
						detail: error.to_string(),
					});
				}
			}
			group.join_fail_fast().await
		},
	))
	.await;
	match result {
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
	crate::database::provider_io::with_local_drain(async move |supervisor| {
		run_under(store, stopping, supervisor).await
	})
	.await
}

pub(super) async fn run_under(
	store: Store,
	stopping: tokio::sync::watch::Receiver<bool>,
	supervisor: aidash_application::task_group::DrainSupervisor,
) -> Result<()> {
	let reclamation_store = store.clone();
	let reclamation_stopping = stopping.clone();
	let drives_store = store.clone();
	let drives_stopping = stopping.clone();
	let uploads_store = store.clone();
	let uploads_stopping = stopping.clone();
	let releases_store = store.clone();
	let releases_stopping = stopping.clone();
	let journals_store = store.clone();
	let journals_stopping = stopping.clone();
	join_isolated_under(
		&supervisor,
		[
			Box::pin(crate::database::provider_io::run_service(
				"capabilities.reclamation",
				move |outside| {
					let (store, stopping) =
						(reclamation_store.clone(), reclamation_stopping.clone());
					Box::pin(async move {
						aidash_runtime::reclamation::run(
							outside,
							&crate::bootstrap::reclamation_repository(&store),
							&crate::bootstrap::runner_transport(&store),
							stopping,
						)
						.await
						.map_err(crate::Error::from)
					})
				},
			)) as IsolatedLoop,
			Box::pin(crate::database::provider_io::run_service(
				"Drive maintenance",
				move |outside| {
					let (store, stopping) = (drives_store.clone(), drives_stopping.clone());
					Box::pin(async move {
						crate::apps::drives::maintenance::run(outside, store, stopping).await
					})
				},
			)),
			Box::pin(crate::database::provider_io::run_service(
				"upload maintenance",
				move |outside| {
					let (store, stopping) = (uploads_store.clone(), uploads_stopping.clone());
					Box::pin(async move {
						crate::apps::uploads::maintenance::run(outside, store, stopping).await
					})
				},
			)),
			// Apart from the upload sweeps, which must not wait for its deletes.
			Box::pin(crate::database::provider_io::run_service(
				"blob transfer release",
				move |outside| {
					let (store, stopping) = (releases_store.clone(), releases_stopping.clone());
					Box::pin(async move {
						crate::apps::uploads::maintenance::release(outside, store, stopping).await
					})
				},
			)),
			Box::pin(journals_store.run_journal_maintenance(journals_stopping)),
			Box::pin(crate::database::provider_io::run_service(
				"Reference Document extraction",
				move |outside| {
					let (store, stopping) = (store.clone(), stopping.clone());
					Box::pin(async move {
						crate::apps::registry::services::reference_documents::run(
							outside, store, stopping,
						)
						.await
					})
				},
			)),
		],
	)
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::PoolFixture as _;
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
		let _serial = crate::database::disposal::test_lock().await;
		let baseline = crate::database::disposal::in_flight_count();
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
			crate::database::scope::enter(observer.as_mut(), &observer_scope, None)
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
		assert_eq!(crate::database::disposal::in_flight_count(), baseline);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn join_isolated_supports_nested_groups_without_duplicate_root(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = crate::database::disposal::test_lock().await;
		let pool = db.pool().await;
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let nested_ran = Arc::new(AtomicBool::new(false));
		let nested_flag = Arc::clone(&nested_ran);
		let outer_pool = pool.clone();

		join_isolated_under(
			&supervisor,
			[
				Box::pin(async move {
					// Simulate operations::run invoking reclamation::run -> join_isolated
					// from inside an already-rooted child loop.
					join_isolated([Box::pin(async move {
						let tx = outer_pool.connection().begin().await?;
						nested_flag.store(true, Ordering::SeqCst);
						tx.rollback().await?;
						Ok(())
					}) as IsolatedLoop])
					.await
				}) as IsolatedLoop,
				Box::pin(async move {
					let tx = pool.connection().begin().await?;
					tx.rollback().await?;
					Ok(())
				}),
			],
		)
		.await
		.expect("nested join_isolated must not panic with duplicate OutsideTx root");
		assert!(nested_ran.load(Ordering::SeqCst));
		let drained = supervisor.abort_and_drain().await;
		assert_eq!(drained.generation(), 1);
		assert_eq!(supervisor.active_count(), 0);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn join_isolated_under_fences_recovery_until_cancelled_child_drops_lock(
		#[future] database: DatabaseFixture,
	) {
		use crate::database::native;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
			QueryStatementBuilder,
		};

		let db = database.await;
		let _serial = crate::database::disposal::test_lock().await;
		let scope = db.tenant("acme").await;
		let proxy = native::tests::DelayProxy::start(&db.url).await;
		let proxied_pool = native::Pool::from(
			crate::database::runtime::connect(&proxy.url, 4)
				.await
				.unwrap()
				.into_postgres()
				.unwrap(),
		);
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let started = Arc::new(Notify::new());
		let child_started = Arc::clone(&started);
		let dropped = Arc::new(AtomicBool::new(false));
		let child_dropped = Arc::clone(&dropped);
		let baseline = crate::database::disposal::in_flight_count();

		struct DropFlag(Arc<AtomicBool>);
		impl Drop for DropFlag {
			fn drop(&mut self) {
				self.0.store(true, Ordering::SeqCst);
			}
		}

		let mut parent = Box::pin(join_isolated_under(
			&supervisor,
			[Box::pin(async move {
				let _flag = DropFlag(child_dropped);
				let mut tx = proxied_pool.begin(&scope).await?;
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
				child_started.notify_one();
				std::future::pending::<Result<()>>().await
			}) as IsolatedLoop],
		));

		assert!(futures_util::poll!(&mut parent).is_pending());
		started.notified().await;

		// Pause physical rollback bytes on the wire before cancelling the parent.
		let pause = proxy.pause().await;
		drop(parent);

		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while crate::database::disposal::in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled child transaction must register its physical disposal hold");
		assert!(dropped.load(Ordering::SeqCst));

		let observer_scope = db.tenant("acme").await;
		let nowait_lock = Query::select()
			.column(Alias::new("label"))
			.from(Alias::new("nodes"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("is_default").eq(true))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let mut observer = db.begin_in(&observer_scope).await;
		let locked = native::query_scalar::<String>(&nowait_lock)
			.scalar_one(&mut *observer)
			.await
			.expect_err("row lock must remain held while rollback is paused on the wire");
		observer.rollback().await.unwrap();
		assert!(
			locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {locked:?}"
		);

		// Drain and next generation MUST remain fenced while physical rollback is unconfirmed.
		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"supervisor drain must not complete while physical rollback is paused"
		);
		assert_eq!(supervisor.active_count(), 1);
		let mut observer = db.begin_in(&observer_scope).await;
		let still_locked = native::query_scalar::<String>(&nowait_lock)
			.scalar_one(&mut *observer)
			.await
			.expect_err("row lock must still be held before proxy release");
		observer.rollback().await.unwrap();
		assert!(
			still_locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {still_locked:?}"
		);

		// Unblocking physical rollback releases the hold, completes drain, and frees the lock immediately.
		drop(pause);
		let drained = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
			.await
			.expect("supervisor drain must finish once physical rollback completes");
		let next = supervisor.next_generation(drained).unwrap();
		assert_eq!(next.generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(crate::database::disposal::in_flight_count(), baseline);

		// Use a fresh transaction so Remembering does not replay the prior 55P03.
		let mut observer = db.begin_in(&observer_scope).await;
		let label = tokio::time::timeout(
			std::time::Duration::from_secs(1),
			native::query_scalar::<String>(&nowait_lock).scalar_one(&mut *observer),
		)
		.await
		.expect("NOWAIT observer must succeed immediately once drain finishes")
		.unwrap();
		assert_eq!(label, "Default");
		observer.rollback().await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn join_isolated_drains_physical_rollback_before_propagating_panic(
		#[future] database: DatabaseFixture,
	) {
		use crate::database::native;
		use futures_util::FutureExt as _;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
			QueryStatementBuilder,
		};
		use std::panic::AssertUnwindSafe;

		let db = database.await;
		let _serial = crate::database::disposal::test_lock().await;
		let scope = db.tenant("acme").await;
		let observer_scope = db.tenant("acme").await;
		let proxy = native::tests::DelayProxy::start(&db.url).await;
		let proxied_pool = native::Pool::from(
			crate::database::runtime::connect(&proxy.url, 4)
				.await
				.unwrap()
				.into_postgres()
				.unwrap(),
		);
		let baseline = crate::database::disposal::in_flight_count();
		let started = Arc::new(Notify::new());
		let sibling_started = Arc::clone(&started);
		let (trigger_panic_tx, trigger_panic_rx) = tokio::sync::oneshot::channel::<()>();

		let mut handle = tokio::spawn(
			AssertUnwindSafe(join_isolated([
				Box::pin(async move {
					let mut tx = proxied_pool.begin(&scope).await?;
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
					let _ = trigger_panic_rx.await;
					panic!("reclamation sibling boom");
				}),
			]))
			.catch_unwind(),
		);

		started.notified().await;
		let pause = proxy.pause().await;
		trigger_panic_tx.send(()).unwrap();

		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while crate::database::disposal::in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("aborted sibling transaction must register its physical disposal hold");

		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(250), &mut handle)
				.await
				.is_err(),
			"caller must not observe child panic while physical rollback is paused"
		);
		assert_eq!(crate::database::disposal::in_flight_count(), baseline + 1);

		let nowait_lock = Query::select()
			.column(Alias::new("label"))
			.from(Alias::new("nodes"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("is_default").eq(true))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let mut observer = db.begin_in(&observer_scope).await;
		let locked = native::query_scalar::<String>(&nowait_lock)
			.scalar_one(&mut *observer)
			.await
			.expect_err("row lock must remain held while rollback is paused on the wire");
		observer.rollback().await.unwrap();
		assert!(
			locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {locked:?}"
		);

		drop(pause);
		let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
			.await
			.expect("caller must receive panic promptly once physical rollback completes")
			.unwrap();
		let payload = outcome.expect_err("original sibling panic must propagate after drain");
		let message = payload
			.downcast_ref::<&str>()
			.copied()
			.or_else(|| payload.downcast_ref::<String>().map(String::as_str))
			.expect("string panic payload");
		assert_eq!(message, "reclamation sibling boom");
		assert_eq!(crate::database::disposal::in_flight_count(), baseline);

		let mut observer = db.begin_in(&observer_scope).await;
		let label = tokio::time::timeout(
			std::time::Duration::from_secs(1),
			native::query_scalar::<String>(&nowait_lock).scalar_one(&mut *observer),
		)
		.await
		.expect("NOWAIT lock must succeed immediately after panic drain")
		.unwrap();
		assert_eq!(label, "Default");
		observer.rollback().await.unwrap();
	}
}
