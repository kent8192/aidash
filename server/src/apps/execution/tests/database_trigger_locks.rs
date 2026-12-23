//! The Task hierarchy key 70721021 after #1847 (execution 0315): an UPDATE
//! that changes an edge, or a new Task with both a parent and dependencies,
//! takes it, keyed by the Task's Thread.
use crate::native_database::{DatabaseFixture, database};
use aidash_server::{database::native, domain::NewTask, store::Store};
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use rstest::rstest;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

fn task() -> NewTask {
	NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Hierarchy lock test".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	}
}

async fn store(database: &DatabaseFixture) -> (Store, aidash_application::tenancy::TenancyScope) {
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://trigger-locks").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	(store, scope)
}

/// Hierarchy keys this transaction holds.
async fn hierarchy_keys(tx: &mut native::Transaction) -> i64 {
	native::query_scalar::<i64>(
		"SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND classid = 70721021 \
		 AND pid = pg_backend_pid()",
	)
	.scalar_one(&mut **tx)
	.await
	.unwrap()
}

/// Inserts a copy of `source` under a new id with `parent` and
/// `dependencies`, without committing.
async fn insert_copy(
	tx: &mut native::Transaction,
	source: Uuid,
	parent: Option<Uuid>,
	dependencies: &[Uuid],
) -> Uuid {
	let id = Uuid::new_v4();
	let list = dependencies
		.iter()
		.map(|id| format!("'{id}'"))
		.collect::<Vec<_>>()
		.join(",");
	let parent = parent.map_or("NULL".to_owned(), |parent| format!("'{parent}'"));
	let source_query = reinhardt::query::Query::select()
		.expr(reinhardt::query::Expr::cust(format!(
			"(jsonb_populate_record(t, jsonb_build_object(\
			 'id', '{id}'::uuid, 'parent_id', {parent}::uuid, \
			 'dependencies', ARRAY[{list}]::uuid[], 'idempotency_key', NULL))).*"
		)))
		.from_as(
			reinhardt::query::Alias::new("tasks"),
			reinhardt::query::Alias::new("t"),
		)
		.and_where(
			reinhardt::query::Expr::col((
				reinhardt::query::Alias::new("t"),
				reinhardt::query::Alias::new("id"),
			))
			.eq(reinhardt::query::Expr::value(source)),
		)
		.to_owned();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut **tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(id),
		None,
		|insert| {
			insert.from_subquery(source_query);
		},
	)
	.await
	.unwrap();
	id
}

async fn blocked_by_insert(inserting: &mut native::Transaction, updater: i32) {
	let blockers = SimpleExpr::FunctionCall(
		"pg_blocking_pids".into_iden(),
		vec![Expr::value(updater).into()],
	);
	let query = Query::select()
		.expr(
			SimpleExpr::FunctionCall("pg_backend_pid".into_iden(), vec![])
				.eq(SimpleExpr::FunctionCall("ANY".into_iden(), vec![blockers])),
		)
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Duration::from_secs(10), async {
		loop {
			if native::query_scalar::<bool>(&query)
				.scalar_one(&mut **inserting)
				.await
				.unwrap()
			{
				return;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("a writer waits for the hierarchy key");
}

#[rstest]
#[tokio::test]
async fn a_new_task_and_a_save_that_keeps_its_edges_take_no_hierarchy_key(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let (store, scope) = store(&database).await;
	let thread = store
		.create_thread(&scope, "alice", "Hierarchy")
		.await
		.unwrap();
	let first = store
		.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
		.await
		.unwrap();
	let mut tx = database.begin_in(&scope).await;
	// Act: a new Task, then a save that rewrites every edge column unchanged.
	insert_copy(&mut tx, first.id, None, &[first.id]).await;
	let inserted = hierarchy_keys(&mut tx).await;
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(first.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("parent_id"),
					reinhardt::query::Expr::col("parent_id"),
				)
				.value_expr(
					reinhardt::query::Alias::new("dependencies"),
					reinhardt::query::Expr::col("dependencies"),
				)
				.value_expr(
					reinhardt::query::Alias::new("thread_id"),
					reinhardt::query::Expr::col("thread_id"),
				)
				.value_expr(
					reinhardt::query::Alias::new("title"),
					reinhardt::query::Expr::col("title"),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(first.id)),
				);
		},
	)
	.await
	.unwrap();
	let unchanged = hierarchy_keys(&mut tx).await;
	let second = store
		.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(first.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("dependencies"),
					reinhardt::query::Expr::cust(format!("ARRAY['{}']::uuid[]", second.id)),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(first.id)),
				);
		},
	)
	.await
	.unwrap();
	let changed = hierarchy_keys(&mut tx).await;
	// Assert
	assert_eq!(inserted, 0, "a parentless INSERT takes no hierarchy key");
	assert_eq!(unchanged, 0, "an unchanged edge takes no hierarchy key");
	assert_eq!(changed, 1, "a changed edge takes its Thread's key");
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn hierarchy_keys_of_two_threads_do_not_wait_for_each_other(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let (store, scope) = store(&database).await;
	let mut changed = Vec::new();
	for title in ["One", "Two"] {
		let thread = store.create_thread(&scope, "alice", title).await.unwrap();
		let a = store
			.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
			.await
			.unwrap();
		let b = store
			.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
			.await
			.unwrap();
		changed.push((a.id, b.id));
	}
	// Act: each transaction changes an edge in its own Thread.
	let mut first = database.begin_in(&scope).await;
	let mut second = database.begin_in(&scope).await;
	native::query("SET LOCAL lock_timeout = '2s'")
		.execute(&mut *second)
		.await
		.unwrap();
	for (tx, (a, b)) in [(&mut first, changed[0]), (&mut second, changed[1])] {
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut **tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(a)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("dependencies"),
						reinhardt::query::Expr::cust(format!("ARRAY['{b}']::uuid[]")),
					)
					.and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(a)),
					);
			},
		)
		.await
		.unwrap();
	}
	// Assert: the second did not wait for the first's key.
	second.commit().await.unwrap();
	first.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn an_edge_to_an_uncommitted_task_is_refused(#[future] database: DatabaseFixture) {
	// Arrange: X committed; an uncommitted N depends on X.
	let database = database.await;
	let (store, scope) = store(&database).await;
	let thread = store.create_thread(&scope, "alice", "Cycle").await.unwrap();
	let x = store
		.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
		.await
		.unwrap();
	let mut inserting = database.begin_in(&scope).await;
	let n = insert_copy(&mut inserting, x.id, None, &[x.id]).await;
	// Act: X starts to depend on N while N is uncommitted.
	let mut updating = database.begin_in(&scope).await;
	let edge = tokio::time::timeout(
		Duration::from_secs(5),
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *updating,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(x.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("dependencies"),
						reinhardt::query::Expr::cust(format!("ARRAY['{n}']::uuid[]")),
					)
					.and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(x.id)),
					);
			},
		)
		.await,
	)
	.await
	.expect("an edge to an uncommitted row does not wait");
	// Assert: the foreign key does not see N, so no cycle can form.
	let error = edge.expect_err("the edge must be refused");
	assert!(error.to_string().contains("foreign key"), "{error}");
	updating.rollback().await.unwrap();
	inserting.commit().await.unwrap();
}

/// T1 adds P -> N -> D in one INSERT while T2 adds D -> P. Neither sees the
/// other's uncommitted edge, so the INSERT takes the Thread's key and T2's
/// cycle check runs after T1 commits.
#[rstest]
#[tokio::test]
async fn a_new_task_with_a_parent_and_dependencies_serializes_with_a_closing_edge(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let (store, scope) = store(&database).await;
	let thread = store.create_thread(&scope, "alice", "Cycle").await.unwrap();
	let parent = store
		.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
		.await
		.unwrap();
	let dependency = store
		.create_task(&scope, thread.id, &task(), "deployment_administrator", None)
		.await
		.unwrap();
	let mut inserting = database.begin_in(&scope).await;
	insert_copy(
		&mut inserting,
		dependency.id,
		Some(parent.id),
		&[dependency.id],
	)
	.await;
	let keys = hierarchy_keys(&mut inserting).await;
	// Act: the closing edge D -> P, while the INSERT is open.
	let mut updating = database.begin_in(&scope).await;
	let updater = native::query_scalar::<i32>(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_backend_pid".into_iden(),
				vec![],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *updating)
	.await
	.unwrap();
	let edge = async {
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *updating,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				dependency.id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("dependencies"),
						reinhardt::query::Expr::cust(format!("ARRAY['{}']::uuid[]", parent.id)),
					)
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(dependency.id)),
					);
			},
		)
		.await
		.map_err(|error| error.to_string())?;
		updating.commit().await.map_err(|error| error.to_string())
	};
	let insert = async {
		blocked_by_insert(&mut inserting, updater).await;
		inserting.commit().await.unwrap();
	};
	let (edge, ()) = tokio::time::timeout(Duration::from_secs(20), async {
		tokio::join!(edge, insert)
	})
	.await
	.expect("both writers finish");
	// Assert
	assert_eq!(keys, 1, "the INSERT takes its Thread's key");
	let error = edge.expect_err("the cycle must be refused");
	assert!(error.to_string().contains("cycle"), "{error}");
}
