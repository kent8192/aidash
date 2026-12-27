//! PostgreSQL integration tests for the shared writer and its physical owner.
use super::{
	activation, append, append_for_run, append_for_tenant, append_run, readable, record,
	try_sequence,
};
use crate::Result;
use crate::apps::execution::models::Event;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::native;
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::Order;
use reinhardt::query::{Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder};
use rstest::rstest;
use serde_json::json;
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

async fn write(tx: &mut dyn TransactionExecutor, name: &str) -> Result<Uuid> {
	record(tx, None, "test.publication", json!({"name":name}), None).await
}

async fn visible(tx: &mut dyn TransactionExecutor) -> Vec<Uuid> {
	let sql = readable(tx)
		.await
		.unwrap()
		.column("id")
		.and_where(Expr::col("kind").eq("test.publication"))
		.order_by("sequence", Order::Asc)
		.order_by("ordinal", Order::Asc)
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&sql).scalar_all(tx).await.unwrap()
}

async fn page(pool: &native::Pool, scope: &TenancyScope, after: i64) -> Vec<Event> {
	pool.atomic(scope, async |tx| Event::after(tx, after, None, 100).await)
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn publication_follows_commit_order_across_owners_and_erased_savepoints(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	// Two independent owners live in one Tokio task. The first creates and
	// rolls back its entire buffer before lending the executor.
	let mut first = pool.begin(&scope).await.unwrap();
	first.savepoint("outer").await.unwrap();
	write(&mut *first, "rolled back creation").await.unwrap();
	first.rollback_to_savepoint("outer").await.unwrap();
	assert!(visible(&mut *first).await.is_empty());
	let a = write(&mut *first, "first").await.unwrap();
	let mut borrowed = first.lend();
	borrowed.savepoint("same").await.unwrap();
	write(&mut *borrowed, "rolled back parent").await.unwrap();
	borrowed.savepoint("same").await.unwrap();
	write(&mut *borrowed, "released child").await.unwrap();
	borrowed.release_savepoint("same").await.unwrap();
	borrowed.rollback_to_savepoint("same").await.unwrap();
	assert_eq!(visible(&mut *borrowed).await, [a]);
	first.restore(borrowed);

	let mut erased = first.into_executor().await.unwrap();
	erased.rollback_to_savepoint("same").await.unwrap();
	let b = write(erased.as_mut(), "second").await.unwrap();
	erased.release_savepoint("same").await.unwrap();
	assert_eq!(visible(erased.as_mut()).await, [a, b]);
	let mut second = pool.begin(&scope).await.unwrap();
	assert!(visible(&mut *second).await.is_empty());
	let c = write(&mut *second, "overtaking").await.unwrap();
	assert_eq!(visible(&mut *second).await, [c]);
	second.commit().await.unwrap();
	let prefix = page(&pool, &scope, 0).await;
	assert_eq!(prefix.iter().map(|e| e.id).collect::<Vec<_>>(), [c]);
	assert_eq!(visible(erased.as_mut()).await, [c, a, b]);

	erased.commit().await.unwrap();
	let suffix = page(&pool, &scope, prefix[0].sequence).await;
	assert_eq!(suffix.iter().map(|e| e.id).collect::<Vec<_>>(), [a, b]);
	assert!(suffix[0].sequence > prefix[0].sequence);
	assert!(suffix[1].sequence > suffix[0].sequence);
	assert_eq!(page(&pool, &scope, 0).await.len(), 3);
}

#[rstest]
#[case::legacy(false)]
#[case::staged(true)]
#[tokio::test]
async fn publication_respects_nested_orm_savepoints_and_outer_rollback(
	#[future] database: DatabaseFixture,
	#[case] staged: bool,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	let pool = if staged {
		pool
	} else {
		pool.with_legacy_events()
	};
	let ids = pool
		.atomic_write(&scope, async |tx| {
			let a = write(tx, "outer").await?;
			let aborted: Result<()> = tx
				.atomic(async |inner| {
					write(inner, "aborted").await?;
					Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::PolicyDenied,
					))
				})
				.await;
			assert!(matches!(&aborted, Err(error) if error.is_forbidden()));
			assert_eq!(visible(tx).await, [a]);
			let b = tx
				.atomic(async |inner| write(inner, "released").await)
				.await?;
			assert_eq!(visible(tx).await, [a, b]);
			Ok([a, b])
		})
		.await
		.unwrap();
	let mut rolled_back = pool.begin_serializable(&scope).await.unwrap();
	write(&mut *rolled_back, "explicit rollback").await.unwrap();
	rolled_back.rollback().await.unwrap();
	let mut dropped = pool.begin(&scope).await.unwrap();
	write(&mut *dropped, "implicit rollback").await.unwrap();
	drop(dropped);
	let c = pool
		.scoped(&scope, async |tx| write(&mut **tx, "next").await)
		.await
		.unwrap();
	let rows = page(&pool, &scope, 0).await;
	assert_eq!(
		rows.iter().map(|e| e.id).collect::<Vec<_>>(),
		[ids[0], ids[1], c]
	);
}

async fn label(tx: &mut dyn TransactionExecutor) -> Option<String> {
	native::query_scalar(
		&Query::select()
			.column("label")
			.from("tenants")
			.and_where(Expr::col("name").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn publication_busy_on_71003201_rolls_back_business_writes_and_retries(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	let legacy = pool.clone().with_legacy_events();
	let mut holder = legacy.begin(&scope).await.unwrap();
	let before = label(&mut *holder).await;
	let earlier = write(&mut *holder, "legacy").await.unwrap();
	// The immediate writer itself must own the same key as the deferred one.
	let mut observer = pool.begin(&scope).await.unwrap();
	assert!(!try_sequence(&mut *observer).await.unwrap());
	observer.rollback().await.unwrap();
	for _ in 0..2 {
		let mut tx = pool.begin(&scope).await.unwrap();
		crate::apps::identity::repositories::tenants::relabel(&mut *tx, "acme", "new label")
			.await
			.unwrap();
		let id = timeout(Duration::from_secs(3), write(&mut *tx, "staged"))
			.await
			.expect("staging must not acquire the sequence lock")
			.unwrap();
		assert_eq!(visible(&mut *tx).await, [id]);
		let error = timeout(Duration::from_secs(3), tx.commit())
			.await
			.expect("commit must yield while the legacy holder is still open")
			.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		assert!(super::yielded(&error));
		let response = error.http_response();
		let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
		assert_eq!(response.status.as_u16(), 503);
		assert_eq!(body["code"], "event_publication_busy");
		assert!(
			!response
				.headers
				.contains_key("x-aidash-transaction-pending")
		);
		assert_eq!(label(&mut *holder).await, before);
		assert!(page(&pool, &scope, 0).await.is_empty());
	}
	holder.commit().await.unwrap();
	let later = pool
		.atomic(&scope, async |tx| {
			crate::apps::identity::repositories::tenants::relabel(tx, "acme", "new label").await?;
			write(tx, "staged").await
		})
		.await
		.unwrap();
	let mut check = pool.begin(&scope).await.unwrap();
	assert_eq!(label(&mut *check).await.as_deref(), Some("new label"));
	assert_eq!(visible(&mut *check).await, [earlier, later]);
	check.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn publication_prelocks_the_tenant_fk_without_excluding_non_key_updates(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	let mut blocker = pool.begin(&scope).await.unwrap();
	let _: String = crate::database::lock_order::scalar_one(
		&mut *blocker,
		crate::database::lock_order::LockResource::Tenants,
		vec![crate::database::lock_order::LockKey::Text("acme".into())],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("name")
			.from("tenants")
			.and_where(Expr::col("name").eq("acme"))
			.to_owned(),
	)
	.await
	.unwrap();
	let mut tx = pool.begin(&scope).await.unwrap();
	tx.savepoint("fk").await.unwrap();
	let error = timeout(Duration::from_secs(3), write(&mut *tx, "blocked"))
		.await
		.expect("foreign key must fail during staging")
		.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	assert!(super::yielded(&error));
	let response = error.http_response();
	assert_eq!(response.status.as_u16(), 503);
	assert_eq!(response.headers.get("retry-after").unwrap(), "1");
	assert!(
		!response
			.headers
			.contains_key("x-aidash-transaction-pending")
	);
	tx.rollback_to_savepoint("fk").await.unwrap();
	blocker.rollback().await.unwrap();

	let mut compatible = pool.begin(&scope).await.unwrap();
	let _: String = crate::database::lock_order::scalar_one(
		&mut *compatible,
		crate::database::lock_order::LockResource::Tenants,
		vec![crate::database::lock_order::LockKey::Text("acme".into())],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("name")
			.from("tenants")
			.and_where(Expr::col("name").eq("acme"))
			.to_owned(),
	)
	.await
	.unwrap();
	let id = write(&mut *tx, "compatible").await.unwrap();
	assert!(
		try_sequence(&mut *compatible).await.unwrap(),
		"staging took the sequence lock"
	);
	compatible.rollback().await.unwrap();
	tx.commit().await.unwrap();
	let rows = page(&pool, &scope, 0).await;
	assert_eq!(rows.iter().map(|e| e.id).collect::<Vec<_>>(), [id]);
}

#[rstest]
#[tokio::test]
async fn publication_rejects_a_short_insert_and_releases_the_sequence_lock(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	// Inject a silent row loss after acquisition. Only the real INSERT into
	// events has this trigger. The candidate must compare its affected count.
	for ddl in [
		"CREATE FUNCTION suppress_event() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END; $$",
		"CREATE TRIGGER suppress_event BEFORE INSERT ON public.events FOR EACH ROW WHEN (NEW.kind = 'test.suppress') EXECUTE FUNCTION suppress_event()",
	] {
		db.owner_connection.execute(ddl, vec![]).await.unwrap();
	}
	let pool = db.pool().await;
	let mut tx = pool.begin(&scope).await.unwrap();
	let before = label(&mut *tx).await;
	crate::apps::identity::repositories::tenants::relabel(&mut *tx, "acme", "changed")
		.await
		.unwrap();
	write(&mut *tx, "would leak").await.unwrap();
	append(&mut *tx, None, "test.suppress", json!({}))
		.await
		.unwrap();
	let error = tx.commit().await.unwrap_err();
	assert!(
		error.to_string().contains("incomplete event publication"),
		"{error:?}"
	);
	let mut check = pool.begin(&scope).await.unwrap();
	assert!(try_sequence(&mut *check).await.unwrap());
	assert_eq!(label(&mut *check).await, before);
	assert!(visible(&mut *check).await.is_empty());
	check.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn publication_checks_thread_and_node_keys_before_acquisition_and_preserves_placement(
	#[future] database: DatabaseFixture,
) {
	use crate::store::Store;
	use aidash_domain::nodes::DeploymentId;
	let db = database.await;
	// Fixture DDL turns a recursive placement lookup inside the critical
	// section into a deterministic failure. Also reject an INSERT that
	// bypasses either the publication phase or its transaction lock.
	for ddl in [
		"ALTER FUNCTION public.aidash_thread_key(text, uuid) RENAME TO original_thread_key",
		r#"CREATE FUNCTION public.aidash_thread_key(owner_tenant text, leaf uuid)
			RETURNS public.aidash_execution_key LANGUAGE plpgsql STABLE STRICT AS $$
			BEGIN
				IF EXISTS (SELECT 1 FROM pg_locks WHERE pid = pg_backend_pid()
					AND locktype = 'advisory' AND classid = 0 AND objid = 71003201 AND objsubid = 1 AND granted) THEN
					RAISE EXCEPTION 'lineage lookup under the event key';
				END IF;
				RETURN public.original_thread_key(owner_tenant, leaf);
			END; $$"#,
		r#"CREATE FUNCTION verify_event_boundary() RETURNS trigger LANGUAGE plpgsql AS $$
			BEGIN
				IF current_setting('aidash.event_publication', true) IS DISTINCT FROM 'publishing'
					OR NOT EXISTS (SELECT 1 FROM pg_locks WHERE pid = pg_backend_pid()
						AND locktype = 'advisory' AND classid = 0 AND objid = 71003201 AND objsubid = 1 AND granted)
					OR NOT EXISTS (SELECT 1 FROM pg_temp.aidash_pending_events p
						WHERE p.id = NEW.id AND p.card_id IS NOT DISTINCT FROM NEW.card_id) THEN
					RAISE EXCEPTION 'event bypassed staged publication';
				END IF;
				RETURN NEW;
			END; $$"#,
		"CREATE TRIGGER verify_event_boundary AFTER INSERT ON public.events FOR EACH ROW EXECUTE FUNCTION verify_event_boundary()",
	] {
		db.owner_connection.execute(ddl, vec![]).await.unwrap();
	}
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://event-keys").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Event key probes")
		.await
		.unwrap();
	let run = crate::tenant_roots::egress_run(&store, "acme").await;
	let mut tx = store.pool.begin(&scope).await.unwrap();
	for (table, key) in [
		("threads", Expr::col("id").eq(Expr::value(thread.id))),
		("node_names", Expr::col("name").eq(thread.node.as_str())),
	] {
		let mut blocker = db.begin_fixture().await;
		let (resource, lock_key) = if table == "threads" {
			(
				crate::database::lock_order::LockResource::Threads,
				crate::database::lock_order::LockKey::Uuid(thread.id),
			)
		} else {
			(
				crate::database::lock_order::LockResource::NodeNames,
				crate::database::lock_order::LockKey::Text(thread.node.to_string()),
			)
		};
		let tenant: String = crate::database::lock_order::scalar_one(
			&mut *blocker,
			resource,
			vec![lock_key],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column("tenant")
				.from(table)
				.and_where(key)
				.to_owned(),
		)
		.await
		.unwrap();
		assert_eq!(tenant, "acme");
		tx.savepoint("key").await.unwrap();
		let error = timeout(
			Duration::from_secs(3),
			store.event(&mut tx, Some(thread.id), "thread.updated", json!({})),
		)
		.await
		.expect("staging must not wait on a parent")
		.unwrap_err();
		assert!(error.has_database_code("55P03"), "{table}: {error:?}");
		assert!(super::yielded(&error));
		tx.rollback_to_savepoint("key").await.unwrap();
		tx.release_savepoint("key").await.unwrap();
		blocker.rollback().await.unwrap();
	}

	let id = store
		.event(&mut tx, Some(thread.id), "thread.updated", json!({}))
		.await
		.unwrap();
	append_run(&mut *tx, run, None, "test.remote", json!({"run_id":run}))
		.await
		.unwrap();
	activation(
		&mut *tx,
		run,
		None,
		"test.remote_claim",
		json!({"run_id":run}),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let local = test_root(async |outside| store.committed_event(outside, &scope, id).await)
		.await
		.unwrap();
	assert_eq!(local.thread_id, Some(thread.id));
	assert_eq!(local.node.as_ref(), Some(&thread.node));
	let rows = test_root(async |outside| {
		store
			.events(outside, &scope, local.sequence, None, 10)
			.await
	})
	.await
	.unwrap();
	assert_eq!(rows.len(), 2);
	assert_eq!(rows[0].node.as_ref(), Some(&thread.node));
	assert_eq!(rows[0].kind, "test.remote");
	assert_eq!(rows[1].kind, "test.remote_claim");
	assert_eq!(rows[1].node, None);
	assert!(rows.iter().all(|row| row.thread_id.is_none()));
	let mut check = store.pool.begin(&scope).await.unwrap();
	let card: Uuid = native::query_scalar(
		&Query::select()
			.column("card_id")
			.from("events")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *check)
	.await
	.unwrap();
	assert_eq!(card, thread.id);
	check.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn publication_uses_one_reusable_session_for_worker_and_egress_writes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let store = crate::store::Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://publication-roles").unwrap(),
	)
	.await
	.unwrap();
	let run = crate::tenant_roots::egress_run(&store, "acme").await;
	for login in ["aidash_worker", "aidash_egress"] {
		let url = crate::apps::execution::test_database::with_login(&db.url, login);
		let pool = native::Pool::from(
			crate::database::runtime::connect(&url, 1)
				.await
				.unwrap()
				.into_postgres()
				.unwrap(),
		);
		for attempt in 0..2 {
			timeout(
				Duration::from_secs(5),
				pool.atomic(&scope, async |tx| {
					append_for_run(
						tx,
						run,
						"execution.budget_exhausted",
						json!({"source":login,"attempt":attempt}),
					)
					.await
				}),
			)
			.await
			.expect("publication must not borrow another connection")
			.unwrap();
		}
		pool.close().await;
	}
	let rows = test_root(async |outside| store.events(outside, &scope, 0, None, 10).await)
		.await
		.unwrap();
	assert_eq!(
		rows.iter().map(|row| row.data.clone()).collect::<Vec<_>>(),
		[
			json!({"source":"aidash_worker","attempt":0}),
			json!({"source":"aidash_worker","attempt":1}),
			json!({"source":"aidash_egress","attempt":0}),
			json!({"source":"aidash_egress","attempt":1}),
		]
	);
}

#[rstest]
#[tokio::test]
async fn publication_cannot_stage_another_tenants_event_in_tenant_scope(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let a = db.tenant("alpha").await;
	let b = db.tenant("beta").await;
	let pool = db.pool().await;
	let mut tx = pool.begin(&a).await.unwrap();
	write(&mut *tx, "also aborted").await.unwrap();
	let denied = append_for_tenant(&mut *tx, "beta", "marketplace.published", json!({}))
		.await
		.unwrap_err();
	assert!(denied.has_database_code("42501"), "{denied:?}");
	let error = tx.commit().await.unwrap_err();
	assert!(error.has_database_code("42501"), "{error:?}");
	for scope in [&a, &b] {
		assert!(page(&pool, scope, 0).await.is_empty());
	}
}

// Exercise the previous binary against the same schema and physical sessions.
// Only an explicitly marked fixture may write immediately. A raw executor
// without a publication owner must fail even in a test build.
pub(super) async fn legacy_owner(tx: &mut dyn TransactionExecutor) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(Expr::cust(
				"current_setting('aidash.event_publication', true) IS NOT DISTINCT FROM 'legacy-test'",
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

// D1 activation already used try-lock. Its immediate INSERT can then
// take the transaction advisory again without waiting on another writer.
pub(super) async fn legacy_claim(tx: &mut dyn TransactionExecutor) -> Result<()> {
	if legacy_owner(tx).await? && !try_sequence(tx).await? {
		return Err(super::busy().into());
	}
	Ok(())
}

pub(super) async fn immediate(
	tx: &mut dyn TransactionExecutor,
	fields: Vec<reinhardt::query::SimpleExpr>,
	completion_task: Option<Uuid>,
) -> Result<()> {
	use reinhardt::db::orm::execution::convert_values;
	crate::database::lock_order::advisory_xact(
		&mut *tx,
		crate::database::lock_order::LockResource::AdvisoryEventPublicationSequence,
		crate::database::lock_order::LockKey::All,
		vec![Expr::value(super::publication::SEQUENCE_LOCK).into()],
	)
	.await?;
	let mut insert = Query::insert();
	insert
		.into_table("events")
		.columns(["id", "node", "thread_id", "kind", "data", "tenant"])
		.values_expr(fields)
		.unwrap();
	if let Some(task) = completion_task {
		let (sql, args) = insert.returning_col("sequence").build(PostgresQueryBuilder);
		let sequence: i64 = tx
			.fetch_one(&sql, convert_values(args))
			.await?
			.get("sequence")
			.unwrap();
		let (sql, args) = Query::update()
			.table("execution_task_layers")
			.value("completion_sequence", sequence)
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(
				reinhardt::query::Condition::any()
					.add(Expr::col("result_version_id").is_not_null())
					.add(Expr::col("fold_pending").eq(true)),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(args)).await?;
	} else {
		let (sql, args) = insert.build(PostgresQueryBuilder);
		assert_eq!(
			tx.execute(&sql, convert_values(args)).await?.rows_affected,
			1
		);
	}
	Ok(())
}

#[rstest]
#[tokio::test]
async fn publication_rejects_unowned_executors_and_cached_identity_ranges(
	#[future] database: DatabaseFixture,
) {
	use reinhardt::db::backends::{DatabaseBackend, PostgresBackend};
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	let mut unowned = PostgresBackend::new(db.connection.clone().into_postgres().unwrap())
		.begin()
		.await
		.unwrap();
	crate::database::scope::enter(unowned.as_mut(), &scope, None)
		.await
		.unwrap();
	let cause = write(unowned.as_mut(), "no owner").await.unwrap_err();
	assert!(
		cause.to_string().contains("no publication owner"),
		"{cause:?}"
	);
	unowned.commit().await.unwrap();
	assert!(page(&pool, &scope, 0).await.is_empty());

	// Fixture-only DDL reproduces a database where nextval can go backwards
	// across sessions even with a correctly serialized commit section.
	db.owner_connection
		.execute("ALTER SEQUENCE public.events_sequence_seq CACHE 8", vec![])
		.await
		.unwrap();
	let mut tx = pool.begin_serializable(&scope).await.unwrap();
	write(&mut *tx, "misconfigured").await.unwrap();
	let cause = tx.commit().await.unwrap_err();
	assert!(cause.to_string().contains("CACHE 1"), "{cause:?}");
	assert!(page(&pool, &scope, 0).await.is_empty());
}

#[rstest]
#[tokio::test]
async fn publication_commit_rejection_preserves_the_original_database_reason(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let pool = db.pool().await;
	// A deferred constraint fails on COMMIT itself, after publication. Its
	// SQLSTATE must not be converted to an unconfirmed outcome or a busy key.
	for ddl in [
		"CREATE FUNCTION reject_receipt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'rejected receipt' USING ERRCODE='23514'; END; $$",
		"CREATE CONSTRAINT TRIGGER reject_receipt AFTER INSERT ON public.events DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_receipt()",
	] {
		db.owner_connection.execute(ddl, vec![]).await.unwrap();
	}
	let error = pool
		.atomic(&scope, async |tx| write(tx, "rolled back").await)
		.await
		.unwrap_err();
	assert!(error.has_database_code("23514"), "{error:?}");
	assert!(!super::yielded(&error));
	assert!(page(&pool, &scope, 0).await.is_empty());
	let mut next = pool.begin(&scope).await.unwrap();
	assert!(try_sequence(&mut *next).await.unwrap());
	next.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn publication_holds_the_key_through_deferred_commit_and_never_leaks_a_cursor(
	#[future] database: DatabaseFixture,
) {
	use crate::store::Store;
	use aidash_domain::nodes::DeploymentId;
	let db = database.await;
	let scope = db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://publication-barrier").unwrap(),
	)
	.await
	.unwrap();
	let run = crate::tenant_roots::egress_run(&store, "acme").await;
	let legacy = db.pool().await.with_legacy_events();
	// Fixture DDL delays only the first writer, after its real INSERT has
	// allocated a public identity. No manual publication hook or fake clock.
	for ddl in [
		concat!(
			"CREATE FUNCTION block_event_commit() RETURNS trigger LANGUAGE plpgsql AS $$\n\
			\tBEGIN\n\
			\t\tIF NEW.sequence IS NULL THEN RAISE EXCEPTION 'missing cursor'; END IF;\n\
			\t\tPERFORM pg_advisory",
			"_xact_lock(4142001);\n\
			\t\tRETURN NEW;\n\
			\tEND; $$"
		),
		"CREATE CONSTRAINT TRIGGER block_event_commit AFTER INSERT ON public.events DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.kind = 'test.delayed') EXECUTE FUNCTION block_event_commit()",
	] {
		db.owner_connection.execute(ddl, vec![]).await.unwrap();
	}
	let mut gate = db.begin_fixture().await;
	crate::database::lock_order::advisory_xact(
		&mut *gate,
		crate::database::lock_order::LockResource::AdvisoryEventPublicationSequence,
		crate::database::lock_order::LockKey::Int(4_142_001),
		vec![Expr::value(4_142_001_i64).into()],
	)
	.await
	.unwrap();
	let mut first = store.pool.begin(&scope).await.unwrap();
	let pid = native::query_scalar::<i32>(
		&Query::select()
			.expr(Expr::cust("pg_backend_pid()"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *first)
	.await
	.unwrap();
	let id = store
		.event(&mut first, None, "test.delayed", json!({}))
		.await
		.unwrap();
	let observe = async {
		let waiting = Query::select()
			.column("pid")
			.from("pg_locks")
			.and_where(Expr::col("pid").eq(pid))
			.and_where(Expr::col("locktype").eq("advisory"))
			.and_where(Expr::col("objsubid").eq(1))
			.and_where(Expr::col("classid").cast_as("int8").eq(0))
			.and_where(Expr::col("objid").cast_as("int8").eq(4142001))
			.and_where(Expr::col("granted").eq(false))
			.to_string(PostgresQueryBuilder);
		while native::query_scalar::<i32>(&waiting)
			.scalar_optional(&mut *gate)
			.await
			.unwrap()
			.is_none()
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		assert!(!try_sequence(&mut *gate).await.unwrap());
		let mut claim = legacy.begin(&scope).await.unwrap();
		let refused = timeout(
			Duration::from_secs(2),
			activation(&mut *claim, run, None, "test.claim", json!({"run_id":run})),
		)
		.await
		.expect("D1 activation must share the nonblocking key")
		.unwrap_err();
		assert!(refused.has_database_code("55P03"), "{refused:?}");
		claim.rollback().await.unwrap();
		// This task holds two transactions, so the emit has a task of its own.
		let (emitter, tenant) = (store.clone(), scope.clone());
		let busy = timeout(
			Duration::from_secs(2),
			tokio::spawn(test_root(async move |outside| {
				emitter
					.emit(outside, &tenant, None, "test.next", json!({"key":"next"}))
					.await
			})),
		)
		.await
		.expect("standalone retry budget must be finite")
		.unwrap()
		.unwrap_err();
		assert!(super::yielded(&busy), "{busy:?}");
		assert!(page(&store.pool, &scope, 0).await.is_empty());
		gate.rollback().await.unwrap();
	};
	timeout(Duration::from_secs(8), async {
		let (result, ()) = tokio::join!(first.commit(), observe);
		result.unwrap();
	})
	.await
	.expect("did not observe the PostgreSQL commit barrier");
	let next = test_root(async |outside| {
		store
			.emit(outside, &scope, None, "test.next", json!({"key":"next"}))
			.await
	})
	.await
	.unwrap();
	let rows = page(&store.pool, &scope, 0).await;
	assert_eq!(
		rows.iter().map(|row| row.id).collect::<Vec<_>>(),
		[id, next.id]
	);
	assert!(rows[0].sequence < next.sequence);
	let resumed = page(&store.pool, &scope, rows[0].sequence).await;
	assert_eq!(
		resumed.iter().map(|row| row.id).collect::<Vec<_>>(),
		[next.id]
	);
	let mut claim = legacy.begin(&scope).await.unwrap();
	activation(&mut *claim, run, None, "test.claim", json!({"run_id":run}))
		.await
		.unwrap();
	claim.commit().await.unwrap();
	let claims = page(&store.pool, &scope, next.sequence).await;
	assert_eq!(claims.len(), 1);
	assert_eq!(claims[0].kind, "test.claim");
	assert_eq!(claims[0].node, None);
	assert_eq!(claims[0].thread_id, None);
}
