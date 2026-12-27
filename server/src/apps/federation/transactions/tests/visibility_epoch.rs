//! Visibility Epochs and Step Admission (ADR 0153).
use crate::endpoint::{EndpointFixture, endpoint};
use aidash_application::{
	task_group::{ExpectedVisibilityEpoch, scope_expected_epoch},
	tenancy::TenancyScope,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{Error, database::visibility::VisibilityEpoch};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;

const GATE_KEY: i64 = 71_153_001;

/// Units are found through their Tokio task, and a test's own future has none
/// (`tokio::task::try_id` is `None` under `block_on`), so each test runs in one.
async fn in_task(work: impl Future<Output = ()> + Send + 'static) {
	tokio::spawn(work).await.unwrap();
}

fn advance_epoch() -> String {
	Query::update()
		.table(Alias::new("atomic_gate"))
		.value_expr(
			Alias::new("commit_epoch"),
			Expr::col("commit_epoch").add(Expr::value(1_i64)),
		)
		.and_where(Expr::col("singleton").eq(true))
		.to_string(PostgresQueryBuilder)
}

async fn try_exclusive_gate(tx: &mut dyn reinhardt::db::backends::TransactionExecutor) -> bool {
	aidash_server::database::lock_order::try_advisory_xact(
		tx,
		aidash_server::database::lock_order::LockResource::AdvisoryVisibility,
		aidash_server::database::lock_order::LockKey::Int(GATE_KEY),
		vec![Expr::value(GATE_KEY).into()],
	)
	.await
	.unwrap()
}

async fn commit_atomic_transaction(app: &EndpointFixture) {
	app.database
		.connection
		.execute(&advance_epoch(), vec![])
		.await
		.unwrap();
}

#[rstest]
#[tokio::test]
async fn a_commit_refuses_the_unit_until_its_holder_resumes(#[future] endpoint: EndpointFixture) {
	// Arrange
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let mut unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		store
			.pool
			.begin(&TenancyScope::NoTenant)
			.await
			.unwrap()
			.commit()
			.await
			.unwrap();
		// Act
		commit_atomic_transaction(&app).await;
		let refused = store.pool.begin(&TenancyScope::NoTenant).await.err();
		// A caller that swallowed the first refusal is refused again.
		let still = store.pool.begin(&TenancyScope::NoTenant).await.err();
		let resumed =
			aidash_server::database::test_root(async |outside| unit.resume(outside, store).await)
				.await;
		let next = store.pool.begin(&TenancyScope::NoTenant).await;
		// Assert
		assert!(
			matches!(refused, Some(Error::StaleInference)),
			"{refused:?}"
		);
		assert!(matches!(still, Some(Error::StaleInference)), "{still:?}");
		assert!(matches!(resumed, Err(Error::StaleInference)), "{resumed:?}");
		next.expect("the unit goes on from the fresh epoch once acknowledged")
			.commit()
			.await
			.unwrap();
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn a_read_only_snapshot_under_a_unit_is_checked_without_the_gate_lock(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let _unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		let snapshot = store
			.pool
			.begin_read_only(&TenancyScope::NoTenant)
			.await
			.unwrap();
		// The open snapshot does not keep a commit out.
		let mut commit = store
			.control_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		assert!(try_exclusive_gate(commit.as_mut()).await);
		commit.rollback().await.unwrap();
		snapshot.rollback().await.unwrap();

		commit_atomic_transaction(&app).await;
		let refused = store.pool.begin_read_only(&TenancyScope::NoTenant).await;

		assert!(matches!(refused, Err(Error::StaleInference)));
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn a_suspended_unit_is_not_checked_and_resume_reports_the_commit(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: a step during a model call records progress while suspended.
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let mut unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		unit.suspend().await.unwrap();
		commit_atomic_transaction(&app).await;
		// Act
		let progress = store.pool.begin(&TenancyScope::NoTenant).await;
		let resumed =
			aidash_server::database::test_root(async |outside| unit.resume(outside, store).await)
				.await;
		// Assert
		progress
			.expect("a suspended unit does not check")
			.commit()
			.await
			.unwrap();
		assert!(matches!(resumed, Err(Error::StaleInference)), "{resumed:?}");
	})
	.await;
}

#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // An autocommit statement on purpose.
async fn an_autocommit_statement_under_a_unit_is_checked(#[future] endpoint: EndpointFixture) {
	// Arrange
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		let expected = ExpectedVisibilityEpoch(unit.commit_epoch());
		let child_store = store.clone();
		commit_atomic_transaction(&app).await;
		// Act
		let refused = store
			.pool
			.connection()
			.fetch_one("SELECT 1 AS one", vec![])
			.await;
		// A child task has no unit of its own, only the epoch its parent expects.
		let (child, stale) = tokio::spawn(scope_expected_epoch(expected, async move {
			child_store
				.pool
				.connection()
				.fetch_one("SELECT 1 AS one", vec![])
				.await
				.err()
		}))
		.await
		.unwrap();
		// Assert
		let error = Error::from(refused.expect_err("the statement ran unchecked"));
		assert!(matches!(error, Error::StaleInference), "{error:?}");
		let error = Error::from(child.expect("the child's statement ran unchecked"));
		assert!(matches!(error, Error::StaleInference), "{error:?}");
		assert!(stale, "the parent must learn that its child was refused");
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn an_idle_unit_holds_nothing_a_commit_waits_for(#[future] endpoint: EndpointFixture) {
	// Arrange: a unit between transactions, as a step is during a model call.
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let _unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		let mut writer = store
			.control_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		// Act
		let taken = try_exclusive_gate(writer.as_mut()).await;
		let refused = store.pool.begin(&TenancyScope::NoTenant).await;
		writer.rollback().await.unwrap();
		let admitted = store.pool.begin(&TenancyScope::NoTenant).await;
		// Assert
		assert!(taken, "an idle unit kept the commit out");
		let refused = refused.err();
		assert!(
			refused
				.as_ref()
				.is_some_and(|error| error.has_database_code("55P03")),
			"{refused:?}"
		);
		admitted.unwrap().commit().await.unwrap();
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn a_transaction_in_flight_keeps_the_commit_out_until_it_ends(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let _unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		let in_flight = store.pool.begin(&TenancyScope::NoTenant).await.unwrap();
		let mut writer = store
			.control_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		// Act
		let while_open = try_exclusive_gate(writer.as_mut()).await;
		in_flight.commit().await.unwrap();
		let after = try_exclusive_gate(writer.as_mut()).await;
		writer.rollback().await.unwrap();
		// Assert
		assert!(!while_open);
		assert!(after);
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn cancelled_work_releases_the_gate_and_cannot_resume_a_stale_epoch(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	in_task(async move {
		let store = &app.runtime.store;
		let mut unit =
			test_root(async |outside| VisibilityEpoch::begin_for(outside, store, "test").await)
				.await
				.unwrap();
		let (ready, entered) = tokio::sync::oneshot::channel();
		let mut job = Box::pin(async {
			let _admission = store.step_admission.admit().await;
			let _transaction = store.pool.begin(&TenancyScope::NoTenant).await.unwrap();
			ready.send(()).unwrap();
			std::future::pending::<()>().await;
		});
		tokio::select! {
			() = &mut job => panic!("the step ended before cancellation"),
			r = entered => r.unwrap(),
		}
		let mut writer = store
			.control_pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		assert!(!try_exclusive_gate(writer.as_mut()).await);
		drop(job);
		// Rollback on drop may run asynchronously. A probe must never block
		// the cancelled connection's cleanup or assume a fixed cleanup delay.
		tokio::time::timeout(std::time::Duration::from_secs(10), async {
			while !try_exclusive_gate(writer.as_mut()).await {
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("the cancelled step still holds the visibility gate");
		writer.execute(&advance_epoch(), vec![]).await.unwrap();
		writer.commit().await.unwrap();
		assert!(matches!(
			store.pool.begin(&TenancyScope::NoTenant).await,
			Err(Error::StaleInference)
		));
		assert!(matches!(
			aidash_server::database::test_root(async |outside| unit.resume(outside, store).await)
				.await,
			Err(Error::StaleInference)
		));
		store
			.pool
			.begin(&TenancyScope::NoTenant)
			.await
			.unwrap()
			.commit()
			.await
			.unwrap();
	})
	.await;
}

#[rstest]
#[tokio::test]
async fn steps_admitted_against_the_work_pool_never_time_out(#[future] endpoint: EndpointFixture) {
	// Arrange: many more slots than the pool can serve, each step holding an
	// outer and an inner transaction at once, as the authority lease and a
	// tool call do.
	let app = endpoint.await;
	in_task(async move {
		let store = app.runtime.store.clone();
		let admission =
			std::sync::Arc::new(aidash_server::database::admission::StepAdmission::new(
				store.pool.usage().max as usize,
				1,
			));
		// Act
		let steps = (0..64).map(|_| {
			let store = store.clone();
			let admission = admission.clone();
			tokio::spawn(async move {
				let _admitted = admission.admit().await;
				let outer = store.pool.begin(&TenancyScope::NoTenant).await?;
				let inner = store.pool.begin(&TenancyScope::NoTenant).await?;
				tokio::time::sleep(std::time::Duration::from_millis(20)).await;
				inner.commit().await?;
				outer.commit().await?;
				Ok::<_, Error>(())
			})
		});
		let results = tokio::time::timeout(
			std::time::Duration::from_secs(60),
			futures_util::future::join_all(steps),
		)
		.await
		.expect("admitted steps finished");
		// Assert: no acquire timed out, under any name.
		for result in results {
			result.unwrap().unwrap();
		}
	})
	.await;
}
