//! Periodic archive and expiry. Discovery runs deployment-wide; deletion
//! rechecks the current Tenant setting inside the ordinary deletion transaction.
//!
//! Every closed top-level Thread is archived 30 days after it closed, and
//! deleted once its Tenant's retention period after archiving has passed. A
//! nested Thread is not swept on its own: the Card's archive and deletion
//! propagate to it (decision 6 of #1271).
use crate::{
	Result,
	authorization::{Authorization, access::Access, identity::SubjectIdentity},
	database::native,
	store::Store,
};
use aidash_application::{
	ports::capabilities::thread_lifecycle::ThreadScope,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	TaskStatus,
	threads::idle_failure::{self, Decision, IdleFailure},
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

pub async fn sweep(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	// Closing idle failed Threads must never hold back archiving and deletion.
	if let Err(error) = close_idle_failures(outside, store).await {
		tracing::warn!(%error, "idle failed Threads were not checked");
		outside.continue_after(error)?;
	}
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let due = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let threshold = Utc::now() - Duration::days(30);
			crate::database::lock_order::execute_ordered_update(
				&mut *tx,
				crate::database::lock_order::LockResource::Threads,
				crate::database::lock_order::LockMode::Update,
				|threads| {
					// Direct and conducted Threads follow one rule; a nested Thread waits
					// for its Card so the two never archive on different days.
					threads
						.and_where(Expr::col("card_thread_id").is_null())
						.and_where(Expr::col("closed_at").lte(Expr::value(threshold)))
						.and_where(Expr::col("archived_at").is_null())
						.and_where(Expr::col("deleted_at").is_null());
				},
				|update| {
					update
						.value_expr(
							Alias::new("archived_at"),
							Expr::col("closed_at").add(Expr::cust("INTERVAL '30 days'")),
						)
						.value_expr(Alias::new("revision"), Expr::col("revision").add(1));
				},
			)
			.await?;
			let settings = Query::select()
				.column(Alias::new("archived_thread_retention_days"))
				.from(Alias::new("tenant_execution_settings"))
				.and_where(
					Expr::col("tenant").equals((Alias::new("threads"), Alias::new("tenant"))),
				)
				.to_owned();
			let days = reinhardt::query::SimpleExpr::CustomWithExpr(
				"COALESCE(?, 365) * INTERVAL '1 day'".into(),
				vec![Expr::subquery(settings).into()],
			);
			let sql = Query::select()
				.columns(["tenant", "id"].map(Alias::new))
				.from(Alias::new("threads"))
				.and_where(Expr::col("card_thread_id").is_null())
				.and_where(
					Expr::col("archived_at")
						.add(days)
						.lte(Expr::value(Utc::now())),
				)
				.and_where(Expr::col("deleted_at").is_null())
				.to_string(PostgresQueryBuilder);
			let due: Vec<(String, Uuid)> = native::query_as(&sql)
				.columns(&["tenant", "id"])
				.fetch_all(&mut **tx)
				.await?;
			Ok(due)
		})
		.await?;
	for (tenant, id) in due {
		if let Err(error) = expire(outside, store, &tenant, id).await {
			tracing::warn!(%error,%id,"archived Thread deletion failed");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}
async fn expire(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let settings = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			crate::apps::identity::repositories::execution_settings::get(&mut **tx, tenant).await
		})
		.await?;
	let identity = SubjectIdentity {
		http_session: None,
		tenant: tenant.into(),
		subject: "thread-retention".into(),
		credential_id: Uuid::nil(),
	};
	Access::scoped_with_opened_tx(
		outside,
		&store.pool,
		&scope,
		async |mut tx| {
			let snapshot = match Authorization::load(&mut tx, tenant).await {
				Ok(snapshot) => snapshot,
				Err(error) => return Err(tx.abandon(error).await),
			};
			Ok((
				Access::from_transaction(
					tx,
					&store.pool,
					store.deployment.as_str(),
					None,
					&identity,
					snapshot,
				),
				None,
			))
		},
		async |access, _held| {
			let mut scope =
				crate::apps::execution::repositories::thread_lifecycle::Scope { store, access };
			scope.serialize().await?;
			scope.lock_for_deletion(id).await?;
			let sql = Query::select()
				.column(Alias::new("archived_at"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			let archived: Option<DateTime<Utc>> = native::query_scalar(&sql)
				.scalar_one(&mut **scope.access.tx)
				.await?;
			if archived.is_some_and(|at| {
				at + Duration::days(settings.archived_thread_retention_days.into()) <= Utc::now()
			}) {
				aidash_application::capabilities::thread_lifecycle::erase(&mut scope, id).await?;
			}
			Ok(())
		},
	)
	.await
}

/// Close, as abandoned, every conducted Thread whose Root Task stayed failed
/// for `idle_failure::IDLE_DAYS` with nobody writing in its Card (#1271
/// decision 4). Discovery runs deployment-wide; each Thread is rechecked and
/// closed in its own Tenant transaction, so one failure leaves the rest alone.
async fn close_idle_failures(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	use crate::apps::workspaces::repositories::kanban::{last_write, waits_on_person};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let due = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let threshold = Utc::now() - Duration::days(idle_failure::IDLE_DAYS);
			let thread = || Expr::col((Alias::new("threads"), Alias::new("id")));
			let sql = Query::select()
				.columns(["tenant", "id"].map(Alias::new))
				.from(Alias::new("threads"))
				.and_where(Expr::col("conducted").eq(true))
				.and_where(Expr::col("card_thread_id").is_null())
				.and_where(Expr::col("closed_at").is_null())
				.and_where(Expr::col("archived_at").is_null())
				.and_where(Expr::col("deleted_at").is_null())
				.and_where(Expr::exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("tasks"))
						.and_where(
							Expr::col("thread_id").equals((Alias::new("threads"), Alias::new("id"))),
						)
						.and_where(Expr::col("parent_id").is_null())
						.and_where(Expr::col("status").eq(TaskStatus::Failed.as_str()))
						.to_owned(),
				))
				.and_where(waits_on_person(thread()).not())
				// The 30 days count from the later of the Root's failure and the last
				// write: both must be old, so a recent failure never borrows the age
				// of an older write.
				.and_where(Expr::col("root_failed_at").is_not_null())
				.and_where(Expr::col("root_failed_at").lte(Expr::value(threshold)))
				.and_where(
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"COALESCE(?, created_at)".into(),
						vec![last_write(thread())],
					)
					.lte(Expr::value(threshold)),
				)
				.to_string(PostgresQueryBuilder);
			let due: Vec<(String, Uuid)> = native::query_as(&sql)
				.columns(&["tenant", "id"])
				.fetch_all(&mut **tx)
				.await?;
			Ok(due)
		})
		.await?;
	for (tenant, id) in due {
		if let Err(error) = close_idle_failure(outside, store, &tenant, id).await {
			tracing::warn!(%error, %id, "idle failed Thread was not closed");
			outside.continue_after(error)?;
		}
	}
	Ok(())
}

/// A locked Thread's creation time, Root failure time, last write and whether
/// it waits on a person.
type IdleThread = (
	DateTime<Utc>,
	Option<DateTime<Utc>>,
	Option<DateTime<Utc>>,
	bool,
);

async fn close_idle_failure(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	id: Uuid,
) -> Result<()> {
	use crate::apps::workspaces::repositories::kanban::{last_write, waits_on_person};
	let scope = TenancyScope::tenant(tenant)?;
	store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			// Lock the Thread as a reopening does, so a message written meanwhile
			// either lands first and keeps the Thread open, or waits for the close.
			// The lock takes its own statement: under READ COMMITTED a statement's
			// subqueries read the snapshot from before it waited for the lock, so
			// reading the last write in the locking statement would miss a message
			// committed during the wait.
			let locked: Option<Uuid> = crate::database::lock_order::scalar_optional(
				&mut *tx,
				crate::database::lock_order::LockResource::Threads,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				None,
				Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("closed_at").is_null())
					.and_where(Expr::col("deleted_at").is_null())
					.to_owned(),
			)
			.await?;
			if locked.is_none() {
				return Ok(());
			}
			let sql = Query::select()
				.columns(["created_at", "root_failed_at"].map(Alias::new))
				.expr_as(last_write(Expr::value(id)), Alias::new("last_write"))
				.expr_as(waits_on_person(Expr::value(id)), Alias::new("waiting"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			let Some((created_at, failed_at, last, waiting)): Option<IdleThread> =
				native::query_as(&sql)
					.columns(&["created_at", "root_failed_at", "last_write", "waiting"])
					.fetch_optional(&mut **tx)
					.await?
			else {
				return Ok(());
			};
			let sql = Query::select()
				.columns(["id", "status", "revision"].map(Alias::new))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("thread_id").eq(Expr::value(id)))
				.and_where(Expr::col("parent_id").is_null())
				.to_string(PostgresQueryBuilder);
			let Some((root, status, _)): Option<(Uuid, TaskStatus, i64)> = native::query_as(&sql)
				.columns(&["id", "status", "revision"])
				.fetch_optional(&mut **tx)
				.await?
			else {
				return Ok(());
			};
			let state = IdleFailure {
				root: status,
				root_failed_at: failed_at,
				last_write: last.unwrap_or(created_at),
				waiting_for_person: waiting,
			};
			if state.decide(Utc::now()) != Decision::Close {
				return Ok(());
			}
			// Abandoning a Task needs its children settled first, so abandon the
			// descendants deepest first. A descendant someone is still working on
			// refuses, and the whole Thread stays open until the next sweep.
			let mut levels = vec![vec![root]];
			loop {
				let parents = levels.last().unwrap().clone();
				let sql = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("parent_id").is_in(parents.into_iter().map(Expr::value)))
					.and_where(Expr::col("status").is_not_in([
						TaskStatus::Completed.as_str(),
						TaskStatus::Abandoned.as_str(),
					]))
					.order_by(Alias::new("id"), Order::Asc)
					.to_string(PostgresQueryBuilder);
				let children: Vec<Uuid> = native::query_scalar(&sql).scalar_all(&mut **tx).await?;
				if children.is_empty() {
					break;
				}
				levels.push(children);
			}
			// Each revision is read just before its abandon, since abandoning a child
			// may move its parent's revision.
			for &task in levels.iter().skip(1).rev().flatten() {
				let revision = task_revision(tx, task).await?;
				store
					.abandon_task_in(tx, task, revision, idle_failure::REASON, "thread-retention")
					.await?;
			}
			// Abandoning the Root Task closes the conducted Thread (trigger
			// close_conducted_thread), which starts its 30 days to archive.
			let revision = task_revision(tx, root).await?;
			store
				.abandon_task_in(tx, root, revision, idle_failure::REASON, "thread-retention")
				.await?;
			Ok(())
		})
		.await
}

async fn task_revision(tx: &mut native::Transaction, task: Uuid) -> Result<i64> {
	let sql = Query::select()
		.column(Alias::new("revision"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("id").eq(Expr::value(task)))
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&sql).scalar_one(&mut **tx).await
}
