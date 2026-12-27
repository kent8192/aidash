//! Selective writes on the caller's native transaction.
use super::{Task, Thread};
use crate::apps::execution::repositories::settlement::terminal;
use crate::apps::workspaces::serializers::entities::{
	Message as MessageContract, Task as TaskContract, Thread as ThreadContract,
};
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

impl Thread {
	/// Locks a live Thread for new work: an Area admission, a Run started in
	/// it, a semantic index change. `FOR NO KEY UPDATE` serializes these with
	/// each other and with [`Self::lock_for_deletion`], but not with the
	/// foreign key's `KEY SHARE`, so events and messages written in the
	/// Thread meanwhile do not wait for an admission (#1008).
	pub async fn lock_existing(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		Self::lock_live_as(
			tx,
			id,
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
		)
		.await
		.map(|_| ())
	}

	/// The Tenant that owns the Thread, read without a lock.
	pub(crate) async fn tenant_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<Option<String>> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.map(|thread| thread.tenant))
	}

	/// [`Self::lock_existing`] for work that only needs the Thread to stay. A
	/// transaction that created a Task in it holds the row already, in a weaker
	/// mode that others share. That mode keeps a deletion out as well, and
	/// raising it would break the lock order (ADR 0256).
	pub(crate) async fn hold_existing(
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
	) -> Result<()> {
		use crate::database::lock_order::{LockKey, LockMode, LockResource, is_held};
		let held = is_held(
			tx,
			LockResource::Threads,
			&LockKey::Uuid(id),
			LockMode::KeyShare,
		);
		if !held {
			return Self::lock_existing(&mut **tx, id).await;
		}
		Self::lock_live_as(&mut **tx, id, LockMode::KeyShare, true)
			.await
			.map(|_| ())
	}

	/// Locks `Threads` (`NoKeyUpdate`) before `AuthorizationThreads` is locked
	/// by an authority check for a write action (ADR 0256). Missing rows are
	/// ignored so unauthorized callers learn nothing. A caller that already
	/// holds a later lock is refused instead of waiting.
	pub(crate) async fn lock_for_authorization(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<()> {
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
		let behavior = crate::database::lock_order::late_in(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			&keys,
		)
		.await?;
		let _ = crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::Threads,
			keys,
			crate::database::lock_order::LockMode::NoKeyUpdate,
			behavior,
			query,
			None,
		)
		.await?;
		Ok(())
	}

	/// Deletion's lock. `FOR UPDATE` also waits for every writer holding
	/// [`Self::lock_live`], and makes every later one wait for the deletion
	/// to commit and then find the Thread deleted (#1008).
	pub async fn lock_for_deletion(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		Self::lock_live_as(tx, id, crate::database::lock_order::LockMode::Update, false)
			.await
			.map(|_| ())
	}

	/// A writer's check that the Thread is live, before a Task, a message or a
	/// title commits into it. The condition is on the locked row itself, so a
	/// writer that waited for a deletion sees its `deleted_at` and is refused
	/// instead of committing into the deleted Thread (#1008). `KEY SHARE`
	/// leaves concurrent writers and admissions alone.
	pub async fn lock_live(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		Self::lock_for_task(tx, id).await.map(|_| ())
	}

	pub(crate) async fn lock_for_task(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<bool> {
		Self::lock_live_as(
			tx,
			id,
			crate::database::lock_order::LockMode::KeyShare,
			true,
		)
		.await
	}

	/// A caller that already holds a later lock, such as the Thread's owner, is
	/// refused instead of waiting (ADR 0256).
	async fn lock_live_as(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		lock: crate::database::lock_order::LockMode,
		writable: bool,
	) -> Result<bool> {
		let mut query = Query::select();
		query
			.column(Alias::new("conducted"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("deleted_at").is_null());
		if writable {
			query.and_where(Expr::col("closed_at").is_null());
		}
		let row = crate::database::lock_order::late::query_optional(
			tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			lock,
			query,
		)
		.await?
		.ok_or_else(|| Error::NotFound("thread".into()))?;
		row.try_get("conducted")
	}

	/// The use case validates the title before attempting this CAS.
	pub(crate) async fn replace_title(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		revision: i64,
		title: String,
	) -> Result<ThreadContract> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("title"), Expr::value(title))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(reinhardt::query::Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("revision").eq(Expr::value(revision)))
			.and_where(Expr::col("closed_at").is_null())
			// Rechecked on the row a concurrent deletion wrote (#1008).
			.and_where(Expr::col("deleted_at").is_null())
			.returning_all()
			.build(PostgresQueryBuilder);
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or_else(|| Error::Conflict("thread revision changed".into()))?;
		Ok(serde_json::from_value(
			QueryRow::from_backend_row(row).data,
		)?)
	}
}

impl Task {
	pub(crate) async fn lock(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Self> {
		crate::database::lock_order::queries::query_optional_model::<Self>(
			tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await?
		.ok_or_else(|| Error::Conflict("task unavailable".into()))
	}

	/// Whether a child still has to be resolved before `id` may end.
	pub(crate) async fn unfinished_children(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<bool> {
		let children = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("parent_id").eq(Expr::value(id)))
			.and_where(Expr::col("status").is_not_in(["COMPLETED", "ABANDONED"]))
			.and_where(super::child_flags::script_made().not())
			.to_owned();
		let (sql, values) = Query::select()
			.expr_as(Expr::exists(children), Alias::new("pending"))
			.build(PostgresQueryBuilder);
		let row = tx.fetch_one(&sql, convert_values(values)).await?;
		Ok(row.get("pending").map_err(FrameworkError::from)?)
	}

	/// The caller holds the task lock and has checked its expected revision.
	pub(crate) async fn complete(
		tx: &mut dyn TransactionExecutor,
		task: &TaskContract,
		text: &str,
		key: &str,
		producer: Option<Uuid>,
	) -> Result<(TaskContract, MessageContract)> {
		if task.goal.is_some() {
			return Err(Error::Conflict("Completion requires a Goal verdict".into()));
		}
		let sender = task
			.owner
			.as_deref()
			.ok_or_else(|| Error::Conflict("task has no owner".into()))?;
		let completion =
			aidash_domain::deliverable::Completion::new(task.id, key, text.to_owned(), None);
		let audience =
			crate::store::Store::resolve_task_audience(tx, task.id, task.thread_id).await?;
		let message = super::Message::publish_completion(
			tx,
			task,
			sender,
			key,
			producer.map_or(super::Publisher::System, super::Publisher::SystemRelay),
			&completion,
			&Default::default(),
			audience,
		)
		.await?;
		// Do not rewrite topology columns: graph writers take a separate lock.
		let mut update = Query::update();
		update
			.value_expr(Alias::new("completion_key"), Expr::value(key))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(reinhardt::query::Expr::value(1_i64)),
			)
			.and_where(Expr::col("id").eq(Expr::value(task.id)));
		let attempt = terminal::attempt_in(&mut *tx, task, None).await?;
		let ending = terminal::Ending {
			evidence: aidash_domain::settlement::AttemptEvidence {
				completion: Some(&completion),
				..Default::default()
			},
			message: Some(message.id),
			..Default::default()
		};
		let ended = terminal::end_task_in(
			tx,
			task,
			attempt,
			aidash_domain::TaskStatus::Completed,
			&ending,
			&mut update,
		)
		.await?
		.ok_or_else(|| Error::Conflict("task unavailable".into()))?;
		Ok((ended, message))
	}
}
