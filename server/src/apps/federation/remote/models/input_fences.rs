//! Home-node input reservations share the authoritative task row lock.
use super::RemoteRunMessageFence;
use crate::apps::federation::remote::services::input_fences::terminal;
use crate::apps::workspaces::models::{Message, Task};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::query::FieldAssignment;
use reinhardt::db::orm::{AtomicTransaction, Model};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

pub(crate) enum TerminalInputs<'a> {
	Keys(&'a [String]),
	Through(i64),
}

async fn locked_task(tx: &mut AtomicTransaction, id: Uuid) -> Result<Task> {
	let query = Query::select()
		.expr(Expr::asterisk())
		.from(Alias::new(Task::table_name()))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	crate::database::lock_order::queries::query_optional_model(
		tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		query,
	)
	.await?
	.ok_or_else(|| Error::NotFound("task".into()))
}

async fn database_time(tx: &mut AtomicTransaction) -> Result<DateTime<Utc>> {
	let (sql, values) = Query::select()
		.expr_as(Expr::current_timestamp(), Alias::new("now"))
		.build(PostgresQueryBuilder);
	let row = TransactionExecutor::fetch_one(tx, &sql, convert_values(values)).await?;
	Ok(row.get("now").map_err(FrameworkError::from)?)
}

impl RemoteRunMessageFence {
	async fn by_key(tx: &mut AtomicTransaction, task: Uuid, key: &str) -> Result<Option<Self>> {
		Ok(Self::objects()
			.filter(Self::field_task_id().eq(task))
			.filter(Self::field_idempotency_key().eq(key))
			.all_with_db(tx)
			.await?
			.pop())
	}

	pub(crate) async fn reserve(
		outside: &mut aidash_application::OutsideTx,
		tx: &mut AtomicTransaction,
		task_id: Uuid,
		run: Uuid,
		peer: &str,
		key: &str,
		content: &str,
	) -> Result<()> {
		let task = locked_task(tx, task_id).await?;
		let terminal = terminal(&task.status);
		let now = database_time(tx).await?;
		let delivered = Message::objects()
			.filter(Message::field_thread_id().eq(task.thread_id))
			.filter(Message::field_idempotency_key().eq(Some(format!("{peer}:{task_id}:{key}"))))
			.filter(Message::field_sender().eq(format!("human@{peer}")))
			.filter(Message::field_content().eq(content))
			.exists_with_db(tx)
			.await?;
		if let Some(previous) = Self::by_key(tx, task_id, key).await? {
			if previous.run_id != run || previous.content != content {
				return Err(Error::Conflict("run message idempotency key reused".into()));
			}
			if terminal {
				if previous.expires_at.is_none() || previous.consumed {
					return Ok(());
				}
				if !delivered {
					return Err(Error::Conflict("home task is terminal".into()));
				}
				Self::objects()
					.filter(Self::field_task_id().eq(previous.task_id))
					.filter(Self::field_idempotency_key().eq(&previous.idempotency_key))
					.update_fields_with_conn(
						tx,
						[(Self::field_expires_at(), None::<DateTime<Utc>>)],
					)
					.await?;
			} else if previous.expires_at.is_some_and(|deadline| deadline <= now) {
				Self::objects()
					.filter(Self::field_task_id().eq(previous.task_id))
					.filter(Self::field_idempotency_key().eq(&previous.idempotency_key))
					.update_fields_with_conn(
						tx,
						[(Self::field_expires_at(), Some(now + Duration::seconds(60)))],
					)
					.await?;
			}
		} else {
			if terminal && !delivered {
				return Err(Error::Conflict("home task is terminal".into()));
			}
			let tenant = crate::database::scope::parent_tenant(tx, "tasks", "id", task_id).await?;
			let record = Self::build()
				.tenant(outside, tenant)
				.task_id(task_id)
				.run_id(run)
				.idempotency_key(key.to_owned())
				.content(content.to_owned())
				.input_seq(None)
				.expires_at((!terminal).then_some(now + Duration::seconds(60)))
				.consumed(false)
				.finish();
			Self::objects().create_with_conn(tx, &record).await?;
		}
		Ok(())
	}

	pub(crate) async fn commit(
		tx: &mut AtomicTransaction,
		task_id: Uuid,
		run: Uuid,
		key: &str,
		content: &str,
		input_seq: Option<i64>,
	) -> Result<()> {
		if input_seq.is_some_and(|seq| seq <= 0) {
			return Err(Error::Invalid("invalid admitted input sequence".into()));
		}
		let task = locked_task(tx, task_id).await?;
		let now = database_time(tx).await?;
		let record = Self::by_key(tx, task_id, key)
			.await?
			.filter(|record| record.run_id == run)
			.ok_or_else(|| Error::Conflict("remote run message was not reserved at home".into()))?;
		if record.content != content {
			return Err(Error::Conflict(
				"remote run message reservation changed".into(),
			));
		}
		if input_seq
			.zip(record.input_seq)
			.is_some_and(|(next, previous)| next != previous)
		{
			return Err(Error::Conflict("run message input sequence changed".into()));
		}
		let committed = record.expires_at.is_none();
		if committed && (input_seq.is_none() || input_seq == record.input_seq) {
			return Ok(());
		}
		// An acknowledgement identifies an input already persisted by the delegated
		// executor. Its exact reservation remains recoverable after lease expiry.
		if !committed
			&& input_seq.is_none()
			&& (record.expires_at.is_some_and(|deadline| deadline <= now) || terminal(&task.status))
		{
			return Err(Error::Conflict(
				"remote run message reservation expired before admission was committed".into(),
			));
		}
		Self::objects()
			.filter(Self::field_task_id().eq(record.task_id))
			.filter(Self::field_idempotency_key().eq(&record.idempotency_key))
			.update_fields_with_conn::<_, _, FieldAssignment>(
				tx,
				vec![
					(Self::field_expires_at(), None::<DateTime<Utc>>).into(),
					(Self::field_input_seq(), record.input_seq.or(input_seq)).into(),
				],
			)
			.await?;
		Ok(())
	}

	pub(crate) async fn release(
		tx: &mut AtomicTransaction,
		task_id: Uuid,
		run: Uuid,
		peer: &str,
		keys: &[String],
	) -> Result<()> {
		let task = locked_task(tx, task_id).await?;
		for key in keys {
			let delivered = Message::objects()
				.filter(Message::field_thread_id().eq(task.thread_id))
				.filter(
					Message::field_idempotency_key().eq(Some(format!("{peer}:{task_id}:{key}"))),
				)
				.exists_with_db(tx)
				.await?;
			if !delivered
				&& let Some(record) = Self::by_key(tx, task_id, key).await?
				&& record.run_id == run
				&& !record.consumed
				&& (record.expires_at.is_some() || record.input_seq.is_none())
			{
				Self::objects()
					.filter(Self::field_task_id().eq(record.task_id))
					.filter(Self::field_idempotency_key().eq(&record.idempotency_key))
					.delete_with_conn(tx)
					.await?;
			}
		}
		Ok(())
	}
}
