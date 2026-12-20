use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::{dispatch_provider, provider_io::open, run_root};
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query as Statement,
	QueryStatementBuilder,
};

fn lock_label() -> String {
	Statement::select()
		.column("label")
		.from("nodes")
		.and_where(Expr::col("tenant").eq("boundary"))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder)
}

async fn write(tx: &mut Transaction, label: &str) -> Result<()> {
	let sql = Statement::update()
		.table(Alias::new("nodes"))
		.value("label", label.to_owned())
		.and_where(Expr::col("tenant").eq("boundary"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(query(&sql).execute(&mut **tx).await?.rows_affected(), 1);
	Ok(())
}

#[rstest]
#[tokio::test]
async fn locks_end_before_provider_dispatch(#[future] database: DatabaseFixture) {
	let db = database.await;
	db.tenant("boundary").await;
	let pool = db.pool().await;
	let observer = db.pool().await;
	let lock = lock_label();
	// The fixture provider uses its own connection and must acquire the
	// very same lock before it can reply to the request.
	let (request, input) = tokio::sync::oneshot::channel::<String>();
	let provider = tokio::spawn(async move {
		let input = input.await.unwrap();
		let observed: String = query_scalar(&lock_label())
			.scalar_one(observer.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
		assert_eq!(observed, input);
		format!("{input} confirmed")
	});
	let task = run_root(async move |outside| {
		let label: String = pool
			.scoped_with(outside, &TEST_FIXTURE, async |tx| {
				assert_eq!(open(), 1);
				query_scalar(&lock).scalar_one(&mut **tx).await
			})
			.await?;
		let reply = dispatch_provider(outside, async move || {
			assert_eq!(open(), 0);
			request.send(label).unwrap();
			provider.await.unwrap()
		})
		.await;
		pool.scoped_with(outside, &TEST_FIXTURE, async |tx| {
			assert_eq!(open(), 1);
			write(tx, &reply).await
		})
		.await?;
		let stored: String = query_scalar(&lock)
			.scalar_one(pool.in_scope_with(outside, &TEST_FIXTURE))
			.await?;
		assert_eq!(open(), 0);
		Ok::<_, Error>(stored)
	});
	assert_eq!(
		tokio::spawn(task).await.unwrap().unwrap(),
		"Default confirmed"
	);
}

#[rstest]
#[tokio::test]
async fn failed_and_cancelled_scopes_dispose_the_owner(#[future] database: DatabaseFixture) {
	let db = database.await;
	db.tenant("boundary").await;
	let pool = db.pool().await;
	let observer = db.pool().await;
	run_root(async |outside| {
		for cancel in [false, true] {
			if cancel {
				let (ready, written) = tokio::sync::oneshot::channel();
				let mut operation =
					Box::pin(pool.scoped_with(outside, &TEST_FIXTURE, async move |tx| {
						write(tx, "discard").await?;
						assert_eq!(open(), 1);
						ready.send(()).unwrap();
						std::future::pending::<()>().await;
						Ok(())
					}));
				tokio::select! {
					result = &mut operation => panic!("unexpected completion {result:?}"),
					result = written => result.unwrap(),
				}
				drop(operation);
			} else {
				let result: Result<()> = pool
					.scoped_with(outside, &TEST_FIXTURE, async |tx| {
						write(tx, "discard").await?;
						Err(Error::Conflict("abort".into()))
					})
					.await;
				assert!(matches!(result, Err(Error::Conflict(reason)) if reason == "abort"));
			}
			assert_eq!(open(), 0);
			// SQLx queues rollback on drop. Wait for physical release with
			// a bounded blocking row lock before checking the committed value.
			let sql = Statement::select()
				.column("label")
				.from("nodes")
				.and_where(Expr::col("tenant").eq("boundary"))
				.lock(LockType::Update)
				.to_string(PostgresQueryBuilder);
			let label: String = tokio::time::timeout(
				std::time::Duration::from_secs(5),
				query_scalar(&sql).scalar_one(observer.in_scope(&TEST_FIXTURE)),
			)
			.await
			.unwrap()
			.unwrap();
			assert_eq!(label, "Default");
		}
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn orm_and_direct_owners_share_the_same_guard(#[future] database: DatabaseFixture) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	let db = database.await;
	let pool = db.pool().await;
	run_root(async |outside| {
		pool.atomic_with(outside, &TEST_FIXTURE, async |_| {
			assert_eq!(open(), 1);
			Ok(())
		})
		.await
		.unwrap();
		assert_eq!(open(), 0);
		pool.atomic_write_with(outside, &TEST_FIXTURE, async |_| {
			assert_eq!(open(), 1);
			Ok(())
		})
		.await
		.unwrap();
		assert_eq!(open(), 0);
		let owner = pool.connection().begin().await.unwrap();
		assert_eq!(open(), 1);
		let dispatch = dispatch_provider(outside, async || ());
		assert!(AssertUnwindSafe(dispatch).catch_unwind().await.is_err());
		owner.rollback().await.unwrap();
		assert_eq!(open(), 0);
	})
	.await;
	let owner = pool.begin_serializable(&TEST_FIXTURE).await.unwrap();
	assert_eq!(open(), 1);
	assert!(
		AssertUnwindSafe(run_root(async |_| ()))
			.catch_unwind()
			.await
			.is_err()
	);
	owner.rollback().await.unwrap();
	assert_eq!(open(), 0);
}

#[rstest]
#[tokio::test]
async fn a_live_root_rejects_duplicates_and_cross_task_checkout(
	#[future] database: DatabaseFixture,
) {
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;
	let db = database.await;
	let pool = db.pool().await;
	let (started, committed) = tokio::sync::oneshot::channel();
	let (resume, suspended) = tokio::sync::oneshot::channel();
	let mut root = Box::pin(run_root(async move |outside| {
		let duplicate = run_root(async |_| ());
		assert!(AssertUnwindSafe(duplicate).catch_unwind().await.is_err());
		pool.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
			.await
			.unwrap();
		started.send(()).unwrap();
		suspended.await.unwrap();
		pool.scoped_with(outside, &TEST_FIXTURE, async |_| Ok(()))
			.await
			.unwrap();
	}));
	// Poll through the first commit here, then move the suspended future.
	tokio::select! {
		() = &mut root => panic!("root returned before resumption"),
		result = committed => result.unwrap(),
	}
	resume.send(()).unwrap();
	let panic = tokio::spawn(root).await.unwrap_err().into_panic();
	assert!(
		panic
			.downcast::<String>()
			.unwrap()
			.contains("OutsideTx crossed tasks")
	);
	assert_eq!(open(), 0);
}
