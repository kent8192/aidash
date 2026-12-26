//! Live authority and recorded read dependencies on a native transaction.
use super::{
	AuthorizationCatalog, AuthorizationExecution, AuthorizationRunOutput, AuthorizationRunRead,
	AuthorizationRunRegistryRead, AuthorizationRunRemoteRead, AuthorizationThread,
};
use crate::{Error, Result, registry::EntityRef};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use uuid::Uuid;

impl AuthorizationThread {
	pub(crate) async fn tenant_in(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
	) -> Result<Option<String>> {
		let row = crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::AuthorizationThreads,
			vec![crate::database::lock_order::LockKey::Uuid(thread)],
			crate::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_owned(),
			None,
		)
		.await?;
		row.map(|row| row.try_get("tenant")).transpose()
	}

	/// The live Thread's owner and, for a Duty's own Thread, its Duty, from one
	/// statement (#1008). A shared lock covers the authority row only.
	pub(crate) async fn owner_in(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		tenant: &str,
		lock: bool,
		subject: Option<&str>,
	) -> Result<Option<aidash_application::ports::authorization::threads::ThreadOwner>> {
		let mut query = Query::select();
		query
			.column(Alias::new("owner_subject"))
			.expr_as(
				crate::apps::identity::repositories::nodes::conducted_thread(
					Expr::value(thread).into(),
				),
				Alias::new("conducted"),
			)
			.expr_as(
				crate::apps::workspaces::repositories::duties::own_duty(
					Expr::col((Alias::new(Self::table_name()), Alias::new("thread_id"))).into(),
					Expr::col((Alias::new(Self::table_name()), Alias::new("tenant"))).into(),
				),
				Alias::new("duty_id"),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(
				crate::apps::identity::repositories::nodes::live_thread_condition(
					Expr::value(thread).into(),
					Expr::value(tenant).into(),
					subject,
				),
			)
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)));
		let row = if lock {
			use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
			let keys = vec![LockKey::Uuid(thread)];
			let behavior =
				lock_order::late_in(tx, LockResource::AuthorizationThreads, &keys).await?;
			lock_order::query_optional(
				tx,
				LockResource::AuthorizationThreads,
				keys,
				LockMode::Share,
				behavior,
				query,
				None,
			)
			.await?
			.map(crate::database::native::Row::into_inner)
		} else {
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values)).await?
		};
		let Some(row) = row else {
			return Ok(None);
		};
		let owner: String = row.get("owner_subject").map_err(FrameworkError::from)?;
		// A Thread that is no Duty's own selects NULL here.
		let conducted = row.get("conducted").map_err(FrameworkError::from)?;
		let duty_id = QueryRow::from_backend_row(row).get::<Uuid>("duty_id");
		Ok(Some(
			aidash_application::ports::authorization::threads::ThreadOwner {
				owner,
				duty_id,
				conducted,
			},
		))
	}
}

impl AuthorizationCatalog {
	pub(crate) async fn enabled_in(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		node: &str,
		entry: &EntityRef,
		lock: bool,
	) -> Result<Option<bool>> {
		let mut query = Query::select();
		query
			.column(Alias::new("enabled"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("node").eq(Expr::value(node)))
			.and_where(Expr::col("entry_id").eq(Expr::value(&entry.id)))
			.and_where(Expr::col("entry_version").eq(Expr::value(&entry.version)));
		let row = if lock {
			let keys = [crate::database::lock_order::LockKey::Text(format!(
				"{node}:{}@{}",
				entry.id, entry.version
			))];
			// A guard asks after it locked its Run: it does not wait then.
			let behavior = crate::database::lock_order::late_in(
				tx,
				crate::database::lock_order::LockResource::AuthorizationCatalog,
				&keys,
			)
			.await?;
			crate::database::lock_order::query_optional(
				tx,
				crate::database::lock_order::LockResource::AuthorizationCatalog,
				keys.into(),
				crate::database::lock_order::LockMode::Share,
				behavior,
				query,
				None,
			)
			.await?
			.map(crate::database::native::Row::into_inner)
		} else {
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.fetch_optional(&sql, convert_values(values)).await?
		};
		Ok(row
			.map(|row| row.get("enabled"))
			.transpose()
			.map_err(FrameworkError::from)?)
	}
}

impl AuthorizationRunRead {
	/// The historical execution grant is not proof that Home still exists.
	/// Hold the same-Tenant Thread through journaling, at both native writers.
	/// The lock is as strong as an authority check's: the transaction can check
	/// another recipient on this Thread later, and a held lock is never raised.
	pub(crate) async fn lock_source_in(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		thread: Uuid,
	) -> Result<String> {
		let tenant =
			crate::database::scope::parent_tenant(tx, "task_executions", "id", run).await?;
		use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
		let keys = vec![LockKey::Uuid(thread)];
		let behavior = lock_order::late_in(tx, LockResource::AuthorizationThreads, &keys).await?;
		let found = lock_order::query_optional(
			tx,
			LockResource::AuthorizationThreads,
			keys,
			LockMode::Share,
			behavior,
			Query::select()
				.column(Alias::new("thread_id"))
				.from(Alias::new("authorization_threads"))
				.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_owned(),
			None,
		)
		.await?;
		if found.is_none() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		Ok(tenant)
	}
	pub(crate) async fn record_sources(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		thread: Uuid,
		sources: &[(String, Uuid)],
	) -> Result<()> {
		let tenant = Self::lock_source_in(tx, run, thread).await?;
		for chunk in sources.chunks(256) {
			let mut query = Query::insert();
			query
				.into_table(Alias::new(Self::table_name()))
				.columns(
					[
						"run_id",
						"thread_id",
						"resource_kind",
						"resource_id",
						"tenant",
					]
					.map(Alias::new),
				)
				.on_conflict(
					OnConflict::columns(["run_id", "resource_kind", "resource_id"]).do_nothing(),
				);
			for (kind, id) in chunk {
				query.values_panic([
					IntoValue::into_value(run),
					IntoValue::into_value(thread),
					IntoValue::into_value(kind),
					IntoValue::into_value(*id),
					IntoValue::into_value(tenant.as_str()),
				]);
			}
			let (sql, values) = query.build(PostgresQueryBuilder);
			tx.execute(&sql, convert_values(values)).await?;
		}
		Ok(())
	}

	pub(crate) async fn for_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Vec<(Uuid, String, Uuid)>> {
		let mut reads = Query::select();
		reads
			.columns(["thread_id", "resource_kind", "resource_id"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.union_all(
				Query::select()
					.column(Alias::new("thread_id"))
					.expr_as(
						Expr::value("drive_file").cast_as("text"),
						Alias::new("resource_kind"),
					)
					.expr_as(Expr::col("entry_id"), Alias::new("resource_id"))
					.from(Alias::new("drive_run_reads"))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_owned(),
			);
		// Order the combined rows outside the UNION. Reinhardt renders ORDER BY
		// before set operators on the same SelectStatement.
		let (sql, values) = Query::select()
			.columns(["thread_id", "resource_kind", "resource_id"].map(Alias::new))
			.from_subquery(reads, Alias::new("reads"))
			.order_by(Alias::new("resource_kind"), Order::Asc)
			.order_by(Alias::new("resource_id"), Order::Asc)
			.build(PostgresQueryBuilder);
		tx.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| {
				Ok((
					row.get("thread_id").map_err(FrameworkError::from)?,
					row.get("resource_kind").map_err(FrameworkError::from)?,
					row.get("resource_id").map_err(FrameworkError::from)?,
				))
			})
			.collect()
	}
}

impl AuthorizationRunOutput {
	/// Test fixture only: production outputs are written by `run_inputs::publish` (ADR 0221).
	#[cfg(test)]
	pub(crate) async fn record(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<()> {
		let valid = AuthorizationExecution::objects()
			.filter(AuthorizationExecution::field_run_id().eq(run))
			.filter(AuthorizationExecution::field_thread_id().eq(thread))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?;
		if valid.is_empty() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		AuthorizationRunRead::record_sources(tx, run, thread, &[(kind.into(), id)]).await?;
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(
				[
					"run_id",
					"thread_id",
					"resource_kind",
					"resource_id",
					"tenant",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				IntoValue::into_value(run).into(),
				IntoValue::into_value(thread).into(),
				IntoValue::into_value(kind).into(),
				IntoValue::into_value(id).into(),
				crate::database::scope::tenant_of("task_executions", "id", run),
			])
			.expect("one value per column")
			.on_conflict(
				OnConflict::columns(["run_id", "resource_kind", "resource_id"]).do_nothing(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn producers(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Result<Vec<Uuid>> {
		let (sql, values) = Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("resource_kind").eq(Expr::value(kind)))
			.and_where(Expr::col("resource_id").eq(Expr::value(id)))
			.order_by(Alias::new("run_id"), Order::Asc)
			.build(PostgresQueryBuilder);
		Ok(tx
			.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| row.get("run_id"))
			.collect::<std::result::Result<_, _>>()
			.map_err(FrameworkError::from)?)
	}
}

impl AuthorizationExecution {
	pub(crate) async fn source_run_for_task(
		tx: &mut dyn TransactionExecutor,
		task: Uuid,
	) -> Result<Option<Uuid>> {
		Ok(Self::objects()
			.filter(Self::field_task_id().eq(task))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.map(|row| row.run_id()))
	}
}

impl AuthorizationRunRegistryRead {
	pub(crate) async fn for_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		include_run_only: bool,
	) -> Result<Vec<EntityRef>> {
		let mut reads = Self::objects().filter(Self::field_run_id().eq(run));
		if !include_run_only {
			reads = reads.filter(Self::field_run_only().eq(false));
		}
		Ok(reads
			.order_by(&["entry_id", "entry_version"])
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(|row| EntityRef {
				id: row.entry_id,
				version: row.entry_version,
			})
			.collect())
	}
}

impl AuthorizationRunRemoteRead {
	pub(crate) async fn for_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		include_run_only: bool,
	) -> Result<Vec<(String, String, String, String, Value, bool)>> {
		let (sql, values) = Query::select()
			.columns(
				[
					"node_id",
					"entry_id",
					"entry_version",
					"digest",
					"metadata",
					"same_tenant",
				]
				.map(Alias::new),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(
				Expr::col("run_only")
					.eq(false)
					.or(Expr::value(include_run_only)),
			)
			.order_by(Alias::new("node_id"), Order::Asc)
			.order_by(Alias::new("entry_id"), Order::Asc)
			.order_by(Alias::new("entry_version"), Order::Asc)
			.order_by(Alias::new("digest"), Order::Asc)
			.build(PostgresQueryBuilder);
		tx.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| {
				let node = row.get("node_id").map_err(FrameworkError::from)?;
				let id = row.get("entry_id").map_err(FrameworkError::from)?;
				let version = row.get("entry_version").map_err(FrameworkError::from)?;
				let hash = row.get("digest").map_err(FrameworkError::from)?;
				let same_tenant = row.get("same_tenant").map_err(FrameworkError::from)?;
				Ok((
					node,
					id,
					version,
					hash,
					QueryRow::from_backend_row(row).data["metadata"].clone(),
					same_tenant,
				))
			})
			.collect()
	}
}

use reinhardt::query::IntoValue;
