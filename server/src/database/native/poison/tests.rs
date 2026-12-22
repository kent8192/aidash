use super::Remembering;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::native;
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::db::backends::TransactionExecutor;
use rstest::rstest;

const DEADLOCK: &str = "DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '40P01'; END $$";

/// A deadlock the caller swallowed must not turn into a terminal `25P02` on the
/// next statement: the later error is the deadlock, which a step retries.
#[rstest]
#[tokio::test]
async fn a_swallowed_deadlock_resurfaces_instead_of_aborted_transaction(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();

	// Act: the first error is dropped, as the harness dropped a run-start failure.
	let first = native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();
	let later = native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();

	// Assert
	assert!(first.is_transient_database(), "{first:?}");
	assert!(later.has_database_code("40P01"), "{later:?}");
	assert!(later.is_transient_database(), "{later:?}");
	tx.rollback().await.unwrap();
}

/// #1823, ADR 0224: an executor moved out with `into_executor` is the same
/// open transaction, so it counts toward its task until it ends.
#[rstest]
#[case::commit(true)]
#[case::rollback(false)]
#[tokio::test]
async fn an_erased_transaction_counts_until_it_ends(
	#[case] commit: bool,
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let before = crate::database::provider_io::open();
	let tx = pool.begin(&TEST_FIXTURE).await.unwrap();

	// Act
	let erased = tx.into_executor().await.unwrap();

	// Assert
	assert_eq!(crate::database::provider_io::open(), before + 1);
	if commit {
		erased.commit().await.unwrap();
	} else {
		erased.rollback().await.unwrap();
	}
	assert_eq!(crate::database::provider_io::open(), before);
}

/// What the server answers an aborted transaction stays terminal: `25P02` is not
/// transient (#1450), so a bare one must not be retried.
#[rstest]
#[tokio::test]
async fn aborted_transaction_without_a_remembered_error_is_not_transient(
	#[future] database: DatabaseFixture,
) {
	// Arrange: abort the transaction on the raw executor, behind the guard.
	let database = database.await;
	let pool = database.pool().await;
	use reinhardt::db::backends::{DatabaseBackend, PostgresBackend};
	let mut raw = PostgresBackend::new(pool.driver.clone())
		.begin()
		.await
		.unwrap();
	raw.execute("SELEC 1", vec![]).await.unwrap_err();
	let mut guarded = Remembering::new(raw);

	// Act
	let later = guarded.execute("SELECT 1", vec![]).await.unwrap_err();

	// Assert
	let later = crate::Error::Framework(later);
	assert!(later.has_database_code("25P02"), "{later:?}");
	assert!(!later.is_transient_database(), "{later:?}");
}

/// Rolling back to a savepoint, or any later success, ends the abort: the
/// transaction forgets the old error and reports the next one as itself.
#[rstest]
#[tokio::test]
async fn a_savepoint_rollback_forgets_the_remembered_error(#[future] database: DatabaseFixture) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.savepoint("step").await.unwrap();
	native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();

	// Act
	tx.rollback_to_savepoint("step").await.unwrap();
	native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.expect("the transaction is usable again");
	native::query("SELEC 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();
	let later = native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();

	// Assert: the syntax error is reported, not the earlier deadlock.
	assert!(later.has_database_code("42601"), "{later:?}");
	assert!(!later.is_transient_database(), "{later:?}");
	tx.rollback().await.unwrap();
}

/// PostgreSQL turns `COMMIT` of an aborted transaction into a silent rollback; a
/// swallowed error must instead fail the commit with its own (retryable) cause.
#[rstest]
#[tokio::test]
async fn committing_an_aborted_transaction_fails_with_the_remembered_error(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();

	// Act
	let committed = tx.commit().await.unwrap_err();

	// Assert
	assert!(committed.has_database_code("40P01"), "{committed:?}");
	assert!(committed.is_transient_database(), "{committed:?}");
}

#[rstest]
#[case::atomic(false)]
#[case::atomic_write(true)]
#[tokio::test]
async fn orm_commit_reports_the_first_swallowed_database_error(
	#[future] database: DatabaseFixture,
	#[case] write: bool,
) {
	let db = database.await;
	let pool = db.pool().await;
	let work = async |tx: &mut reinhardt::db::orm::AtomicTransaction| -> crate::Result<()> {
		let first = native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();
		assert!(first.has_database_code("40P01"));
		Ok(())
	};
	let result = if write {
		pool.atomic_write(&TEST_FIXTURE, work).await
	} else {
		pool.atomic(&TEST_FIXTURE, work).await
	};
	let error = result.expect_err("an aborted transaction cannot acknowledge a commit");
	assert!(error.has_database_code("40P01"), "{error:?}");
}

#[rstest]
#[tokio::test]
async fn erased_savepoint_rollback_invalidates_authority_locks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let mut owner = pool.begin(&TEST_FIXTURE).await.unwrap();
	let epoch = owner.lock_epoch();
	owner.savepoint("before_lock").await.unwrap();
	owner.distribution().take();
	let borrowed: &mut dyn TransactionExecutor = owner.as_mut();
	borrowed.rollback_to_savepoint("before_lock").await.unwrap();
	assert_ne!(epoch, owner.lock_epoch());
	assert!(!owner.distribution().held());
	owner.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn cancelled_statement_cannot_commit_a_prefix(#[future] database: DatabaseFixture) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let db = database.await;
	db.tenant("locked").await;
	let pool = db.pool().await;
	let lock = Query::select()
		.column("name")
		.from("tenants")
		.and_where(Expr::col("name").eq("locked"))
		.to_owned();
	let mut blocker = pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::database::lock_order::query_all(
		&mut *blocker,
		crate::database::lock_order::LockResource::Tenants,
		vec![crate::database::lock_order::LockKey::Text("locked".into())],
		crate::database::lock_order::LockMode::Update,
		None,
		lock.clone(),
		None,
		None,
	)
	.await
	.unwrap();
	let mut owner = pool.begin(&TEST_FIXTURE).await.unwrap();
	let write = Query::update()
		.table(Alias::new("nodes"))
		.value("label", "uncommitted")
		.and_where(Expr::col("tenant").eq("locked"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		native::query(&write)
			.execute(&mut *owner)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	{
		let mut waiting = Box::pin(crate::database::lock_order::query_all(
			&mut *owner,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text("locked".into())],
			crate::database::lock_order::LockMode::Update,
			None,
			lock,
			None,
			None,
		));
		assert!(futures_util::poll!(&mut waiting).is_pending());
	}
	blocker.rollback().await.unwrap();
	let result = owner.commit().await;
	let check = Query::select()
		.column("label")
		.from("nodes")
		.and_where(Expr::col("tenant").eq("locked"))
		.to_string(PostgresQueryBuilder);
	let label: String = native::query_scalar(&check)
		.scalar_one(pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(label, "Default");
	assert!(result.is_err(), "cancellation cannot acknowledge a commit");
}

#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // Exercise a bypass through a raw Reinhardt handle.
async fn borrowed_work_rejects_another_pool_before_checkout(#[future] database: DatabaseFixture) {
	let db = database.await;
	let pool = db.pool().await;
	let other = db.pool().await;
	pool.scoped(&TEST_FIXTURE, async |tx| {
		let error = other
			.begin_serializable(&TEST_FIXTURE)
			.await
			.err()
			.expect("nested checkout");
		assert!(error.has_database_code("nested_transaction"), "{error:?}");
		tx.savepoint("still_usable").await?;
		tx.release_savepoint("still_usable").await?;
		Ok(())
	})
	.await
	.unwrap();
	pool.atomic(&TEST_FIXTURE, async |_tx| {
		let error = other
			.connection()
			.begin()
			.await
			.err()
			.expect("raw checkout");
		assert_eq!(
			error.database_error().unwrap().code(),
			Some("nested_transaction")
		);
		Ok(())
	})
	.await
	.unwrap();
	other
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.commit()
		.await
		.unwrap();
}

fn memory_unit(deployment: &str) -> aidash_domain::memory::Unit {
	use aidash_domain::memory::{Bank, Content, Kind, Learning, Unit, Verification};
	use uuid::Uuid;
	Unit {
		id: Uuid::now_v7(),
		bank: Bank {
			home: aidash_domain::nodes::NodeAddress::derived(deployment, "acme").to_string(),
			tenant: "acme".into(),
			thread: Uuid::now_v7(),
			participant: None,
		},
		revision: 1,
		content: Content {
			mental_model: None,
			text: "first".into(),
			kind: Kind::World,
			learning: Learning::Fact,
			verification: Verification::Recorded,
			occurred: None,
			entities: vec![],
			evidence: vec![],
			links: vec![],
		},
		learned_at: chrono::Utc::now(),
		updated_at: chrono::Utc::now(),
		deleted: false,
		stale: false,
		deletion_marks: vec![],
	}
}

#[rstest]
#[tokio::test]
async fn only_the_committed_memory_revision_reaches_the_recovery_ledger(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::recovery::FileRecovery;
	use std::sync::Arc;

	let db = database.await;
	let dir = tempfile::tempdir().unwrap();
	let deployment = "aidash://owner";
	let recovery =
		Arc::new(FileRecovery::new(dir.path().to_owned(), deployment.to_owned()).unwrap());
	recovery.initialize(&[]).await.unwrap();
	let pool = db.pool().await.with_memory_recovery(Some(recovery.clone()));
	let unit = memory_unit(deployment);
	let mut second = unit.clone();
	second.revision = 2;
	second.content.text = "second".into();

	let mut failed = pool.begin(&TEST_FIXTURE).await.unwrap();
	failed.observe_memory(&second).unwrap();
	native::query(DEADLOCK)
		.execute(&mut *failed)
		.await
		.unwrap_err();
	assert!(
		failed
			.commit()
			.await
			.unwrap_err()
			.has_database_code("40P01")
	);
	assert!(recovery.load().unwrap().units.is_empty());

	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.observe_memory(&unit).unwrap();
	tx.savepoint("shadow").await.unwrap();
	let mut lent = tx.lend();
	lent.observe_memory(&second).unwrap();
	lent.savepoint("shadow").await.unwrap();
	lent.as_mut().rollback_to_savepoint("shadow").await.unwrap();
	lent.require_memory_current(&second).unwrap();
	lent.release_savepoint("shadow").await.unwrap();
	tx.restore(lent);
	tx.as_mut().rollback_to_savepoint("shadow").await.unwrap();
	tx.require_memory_current(&unit).unwrap();
	let erased = tx.into_executor().await.unwrap();
	assert!(recovery.load().unwrap().units.is_empty());
	erased.commit().await.unwrap();
	let ledger = recovery.load().unwrap();
	assert!(ledger.matches(&unit).unwrap());
	assert!(!ledger.matches(&second).unwrap());

	let mut rolled_back = pool.begin(&TEST_FIXTURE).await.unwrap();
	rolled_back.observe_memory(&second).unwrap();
	rolled_back
		.into_executor()
		.await
		.unwrap()
		.rollback()
		.await
		.unwrap();
	assert!(recovery.load().unwrap().matches(&unit).unwrap());
}

#[rstest]
#[case::native(false)]
#[case::orm(true)]
#[tokio::test]
async fn losing_the_backend_rolls_back_the_owner(
	#[future] database: DatabaseFixture,
	#[case] orm: bool,
) {
	use reinhardt::query::{
		Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	};
	let db = database.await;
	let scope = db.tenant("disconnect").await;
	let pool = db.pool().await;
	let mut killer = pool.begin(&scope).await.unwrap();
	let write = Query::update()
		.table("nodes")
		.value("label", "lost")
		.and_where(Expr::col("tenant").eq("disconnect"))
		.to_string(PostgresQueryBuilder);
	let pid = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_backend_pid".into_iden(),
			vec![],
		))
		.to_string(PostgresQueryBuilder);
	let mut interrupt = async |tx: &mut dyn TransactionExecutor| -> crate::Result<()> {
		assert_eq!(
			native::query(&write)
				.execute(&mut *tx)
				.await?
				.rows_affected(),
			1
		);
		let victim: i32 = native::query_scalar(&pid).scalar_one(&mut *tx).await?;
		// Wait for this backend's exit before trying to commit its mutation.
		let terminate = Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_terminate_backend".into_iden(),
				vec![Expr::value(victim).into(), Expr::value(5000_i64).into()],
			))
			.to_string(PostgresQueryBuilder);
		let exited: bool = native::query_scalar(&terminate)
			.scalar_one(&mut *killer)
			.await?;
		assert!(exited);
		Ok(())
	};
	let result = if orm {
		pool.atomic(&scope, async |tx| interrupt(tx).await).await
	} else {
		pool.scoped(&scope, async |tx| interrupt(&mut **tx).await)
			.await
	};
	assert!(result.is_err(), "backend loss cannot acknowledge a commit");
	killer.rollback().await.unwrap();
	let read = Query::select()
		.column("label")
		.from("nodes")
		.and_where(Expr::col("tenant").eq("disconnect"))
		.to_string(PostgresQueryBuilder);
	let label: String = native::query_scalar(&read)
		.scalar_one(pool.in_scope(&scope))
		.await
		.unwrap();
	assert_eq!(label, "Default");
}

#[rstest]
#[case::partial(false)]
#[case::drained(true)]
#[tokio::test]
async fn an_orm_stream_must_finish_before_commit(
	#[future] database: DatabaseFixture,
	#[case] drain: bool,
) {
	use futures_util::StreamExt;
	use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let db = database.await;
	let pool = db.pool().await;
	let result = pool
		.atomic_write(&TEST_FIXTURE, async |tx| {
			let built = Query::select()
				.expr(Expr::value(1_i32))
				.build(PostgresQueryBuilder);
			let mut rows = TransactionExecutor::fetch_stream_generated(tx, built, 1, None)?;
			rows.next().await.expect("first row")?;
			if drain {
				assert!(rows.next().await.is_none());
			}
			Ok(())
		})
		.await;
	assert_eq!(result.is_ok(), drain, "{result:?}");
}

#[rstest]
#[tokio::test]
async fn a_cell_checkout_never_queues_behind_its_parent_or_grants_a_second_loan(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let mut owners = Vec::new();
	for _ in 0..pool.usage().max {
		owners.push(pool.begin(&TEST_FIXTURE).await.unwrap());
	}
	{
		let mut attempt = Box::pin(pool.begin_in_cell(&TEST_FIXTURE));
		let std::task::Poll::Ready(Err(error)) = futures_util::poll!(&mut attempt) else {
			panic!("an independent checkout must report saturation immediately");
		};
		assert!(error.has_database_code(crate::database::fair_share::POOL_BUSY_CODE));
	}
	owners.pop().unwrap().rollback().await.unwrap();
	crate::database::native::in_other_cell(pool.atomic(&TEST_FIXTURE, async |_tx| {
		let error = pool
			.begin(&TEST_FIXTURE)
			.await
			.err()
			.expect("nested checkout");
		assert!(error.has_database_code("nested_transaction"), "{error:?}");
		Ok(())
	}))
	.await
	.unwrap();
	for owner in owners {
		owner.rollback().await.unwrap();
	}
}

#[rstest]
#[tokio::test]
async fn a_busy_recovery_ledger_returns_the_database_owner_before_release(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::recovery::FileRecovery;
	use aidash_application::ports::memory::MemoryRecovery;
	use reinhardt::query::{
		Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	};
	use std::{fs::OpenOptions, sync::Arc, time::Duration};

	let db = database.await;
	let dir = tempfile::tempdir().unwrap();
	let home = "aidash://ledger";
	let recovery = Arc::new(FileRecovery::new(dir.path().to_owned(), home.into()).unwrap());
	recovery.initialize(&[]).await.unwrap();
	let pool = db.pool().await.with_memory_recovery(Some(recovery.clone()));
	let unit = memory_unit(home);
	let marker = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_try_advisory_xact_lock".into_iden(),
			vec![Expr::value(2718281828_i64).into()],
		))
		.to_string(PostgresQueryBuilder);
	let mut owner = pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut observer = pool.begin(&TEST_FIXTURE).await.unwrap();
	owner.observe_memory(&unit).unwrap();
	assert!(
		native::query_scalar::<bool>(&marker)
			.scalar_one(&mut *owner)
			.await
			.unwrap()
	);
	assert!(
		!native::query_scalar::<bool>(&marker)
			.scalar_one(&mut *observer)
			.await
			.unwrap()
	);

	// A concurrent recovery process acquires the file after admission. Hold
	// it until both the serving check and SQL rollback have answered.
	let guard = OpenOptions::new()
		.read(true)
		.write(true)
		.open(dir.path().join("ledger.lock"))
		.unwrap();
	guard.try_lock().unwrap();
	let reader = recovery.clone();
	let read = tokio::task::spawn_blocking(move || reader.require_serving());
	let outcome = tokio::time::timeout(Duration::from_secs(3), async {
		let result = owner.commit().await;
		let available = native::query_scalar::<bool>(&marker)
			.scalar_one(&mut *observer)
			.await
			.unwrap();
		(result, available, read.await.unwrap())
	})
	.await;
	drop(guard);
	let (result, available, read) =
		outcome.expect("waiting for the ledger kept a transaction or a serving check blocked");
	assert!(
		matches!(result, Err(crate::Error::MemoryClosed)),
		"{result:?}"
	);
	assert!(
		available,
		"the business lock still belongs to the failed writer"
	);
	assert!(
		matches!(read, Err(aidash_application::Error::MemoryClosed)),
		"{read:?}"
	);
	observer.rollback().await.unwrap();
	assert!(recovery.load().unwrap().units.is_empty());
	let mut retry = pool.begin(&TEST_FIXTURE).await.unwrap();
	retry.observe_memory(&unit).unwrap();
	retry.commit().await.unwrap();
	let reopened = FileRecovery::new(dir.path().to_owned(), home.into()).unwrap();
	reopened.require_current(&unit).unwrap();
}

#[rstest]
#[tokio::test]
async fn restore_and_restart_fence_writers_admitted_before_a_new_floor(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::recovery::FileRecovery;
	use aidash_application::ports::memory::MemoryRecovery;
	use std::sync::Arc;
	let db = database.await;
	let dir = tempfile::tempdir().unwrap();
	let home = "aidash://ledger";
	let open = || FileRecovery::new(dir.path().to_owned(), home.into()).unwrap();
	let recovery = Arc::new(open());
	let old = memory_unit(home);
	recovery
		.initialize(std::slice::from_ref(&old))
		.await
		.unwrap();
	let pool = db.pool().await.with_memory_recovery(Some(recovery.clone()));
	let mut during = pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut late = pool.begin(&TEST_FIXTURE).await.unwrap();
	during.observe_memory(&old).unwrap();
	late.observe_memory(&old).unwrap();

	let mut restored = old.clone();
	restored.revision += 1;
	restored.content.text = "restored".into();
	let epoch = recovery.epoch().unwrap();
	let manager = open();
	manager.gate(true, epoch).unwrap();
	assert!(matches!(
		during.commit().await,
		Err(crate::Error::MemoryClosed)
	));
	assert!(
		manager
			.advance_restore(uuid::Uuid::new_v4(), &restored)
			.await
			.is_err()
	);
	assert!(manager.load().unwrap().matches(&old).unwrap());
	manager.advance_restore(epoch, &restored).await.unwrap();
	drop(manager);

	// A fresh process must see the closed gate and the full new revision.
	let restarted = open();
	assert!(matches!(
		restarted.require_serving(),
		Err(aidash_application::Error::MemoryClosed)
	));
	restarted.gate(false, epoch).unwrap();
	assert!(matches!(
		late.commit().await,
		Err(crate::Error::Conflict(_))
	));
	restarted.require_current(&restored).unwrap();
	assert!(restarted.require_current(&old).is_err());
	assert_eq!(restarted.load().unwrap().epoch, epoch);
}

// Lose the reply at the transport boundary only. The real PostgreSQL
// transaction performs both the publication and the selected terminal action.
mod lost_reply {
	use super::*;
	use crate::apps::execution::models::event_records;
	use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
	use reinhardt::db::backends::{QueryResult, QueryValue, Row, error::Result};
	use serde_json::json;

	struct LostReply {
		inner: Box<dyn TransactionExecutor>,
		commit_reached_server: bool,
	}

	#[async_trait::async_trait]
	impl TransactionExecutor for LostReply {
		async fn execute(&mut self, sql: &str, args: Vec<QueryValue>) -> Result<QueryResult> {
			self.inner.execute(sql, args).await
		}
		async fn fetch_one(&mut self, sql: &str, args: Vec<QueryValue>) -> Result<Row> {
			self.inner.fetch_one(sql, args).await
		}
		async fn fetch_all(&mut self, sql: &str, args: Vec<QueryValue>) -> Result<Vec<Row>> {
			self.inner.fetch_all(sql, args).await
		}
		async fn fetch_optional(
			&mut self,
			sql: &str,
			args: Vec<QueryValue>,
		) -> Result<Option<Row>> {
			self.inner.fetch_optional(sql, args).await
		}
		async fn commit(self: Box<Self>) -> Result<()> {
			if self.commit_reached_server {
				self.inner.commit().await?;
			} else {
				self.inner.rollback().await?;
			}
			Err(DatabaseError::new(DatabaseErrorKind::Connection, "lost commit reply").into())
		}
		async fn rollback(self: Box<Self>) -> Result<()> {
			self.inner.rollback().await?;
			Err(DatabaseError::new(DatabaseErrorKind::Timeout, "lost rollback reply").into())
		}
		async fn savepoint(&mut self, name: &str) -> Result<()> {
			self.inner.savepoint(name).await
		}
		async fn release_savepoint(&mut self, name: &str) -> Result<()> {
			self.inner.release_savepoint(name).await
		}
		async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
			self.inner.rollback_to_savepoint(name).await
		}
	}

	#[rstest]
	#[case::applied(true, false, true)]
	#[case::absent(false, false, true)]
	#[case::cleanup(false, true, true)]
	#[case::without_events(true, false, false)]
	#[tokio::test]
	async fn publication_lost_reply_cannot_authorize_a_second_write(
		#[future] database: DatabaseFixture,
		#[case] commit_reached_server: bool,
		#[case] busy: bool,
		#[case] publishes: bool,
	) {
		let db = database.await;
		let scope = db.tenant("reconcile").await;
		let store = crate::store::Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://lost-publication").unwrap(),
		)
		.await
		.unwrap();
		let mut holder = db.begin_fixture().await;
		if busy {
			event_records::hold_sequence(&mut *holder).await;
		}
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let id = if publishes {
			store
				.event(&mut tx, None, "test.receipt", json!({"key":"original"}))
				.await
				.unwrap()
		} else {
			uuid::Uuid::nil()
		};
		let mut owner = tx.into_owner().unwrap();
		owner.inner = Box::new(LostReply {
			inner: owner.inner,
			commit_reached_server,
		});
		let error = owner.finish().await.unwrap_err();
		holder.rollback().await.unwrap();
		assert!(!event_records::yielded(&error));
		// The application uses TemporaryDatabase to authorize retry. Keep
		// the reconciliation requirement across both adapter conversions.
		assert!(!error.is_transient_database(), "{error:?}");
		let port = aidash_application::Error::from(error);
		assert!(
			matches!(&port, aidash_application::Error::Port(_)),
			"{port:?}"
		);
		let error = crate::Error::from(port);
		if busy {
			assert!(
				error.has_database_code("event_rollback_unconfirmed"),
				"{error:?}"
			);
		} else {
			assert!(error.has_database_code("08007"), "{error:?}");
			let response = error.http_response();
			let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
			assert_eq!(body["code"], "commit_outcome_unknown");
			assert!(!response.headers.contains_key("retry-after"));
		}
		let rows = store.events(&scope, 0, None, 10).await.unwrap();
		if commit_reached_server && publishes {
			let event = store.committed_event(&scope, id).await.unwrap();
			assert_eq!(event.data, json!({"key":"original"}));
			assert_eq!(rows.len(), 1);
			assert_eq!(rows[0].id, id);
			assert_eq!(rows[0].sequence, event.sequence);
		} else {
			assert!(rows.is_empty());
		}
	}
}
