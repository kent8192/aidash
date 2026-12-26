//! Human requests and their answers on caller-owned native transactions.
use aidash_domain::human_requests::HumanRequestState;
mod handover;
#[cfg(test)]
mod tests;

use super::HumanRequest;
use crate::apps::execution::serializers::human_requests::HumanRequest as Contract;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use uuid::Uuid;

impl HumanRequest {
	pub(crate) async fn recipient(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<Option<String>> {
		crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("participant_recipient"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(tx)
		.await
	}

	/// Serialize admission and answers with Run termination.
	pub(crate) async fn require_active_run(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<()> {
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"));
		let keys = vec![LockKey::Uuid(run)];
		let behavior = lock_order::late_in(tx, LockResource::TaskExecutions, &keys).await?;
		if lock_order::query_optional(
			tx,
			LockResource::TaskExecutions,
			keys,
			LockMode::NoKeyUpdate,
			behavior,
			query,
			None,
		)
		.await?
		.is_none()
		{
			return Err(Error::Conflict("run has ended".into()));
		}
		Ok(())
	}

	/// Close only unanswered requests in the transaction that ends the Run.
	pub(crate) async fn close_for_run(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
		// orm-query-exception: filtered bulk update executes on `TransactionExecutor`
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value(Alias::new("response"), HumanRequestState::close_response())
			.value(Alias::new("answered_by"), "system")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("response").is_null())
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn read_in(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		lock: bool,
	) -> Result<Option<Contract>> {
		if lock {
			let mut query = Query::select();
			query
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			let row = lock_order::late::query_optional(
				tx,
				LockResource::HumanRequests,
				vec![LockKey::Uuid(id)],
				LockMode::Update,
				query,
			)
			.await?;
			let record: Option<Self> = row
				.map(|row| {
					serde_json::from_value(QueryRow::from_backend_row(row.into_inner()).data)
				})
				.transpose()?;
			return Ok(record.map(Into::into));
		}
		let records = Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_executor(tx)
			.await;
		Ok(records.map_err(FrameworkError::from)?.pop().map(Into::into))
	}

	pub(crate) async fn admit(
		tx: &mut dyn TransactionExecutor,
		thread: Uuid,
		run: Uuid,
		kind: &str,
		prompt: &str,
		key: &str,
		recipient: Option<&str>,
	) -> Result<(Contract, bool)> {
		let request = Contract {
			id: Uuid::new_v4(),
			thread_id: thread,
			run_id: run,
			kind: kind.into(),
			prompt: prompt.into(),
			response: None,
			created_at: chrono::Utc::now(),
			answered_by: None,
			answer_by: None,
		};
		Self::admit_record(tx, &request, key, recipient).await
	}

	/// Mirror a Home-owned request only under its real execution Run.
	pub(crate) async fn admit_home(
		tx: &mut dyn TransactionExecutor,
		request: &Contract,
		key: &str,
	) -> Result<(Contract, bool)> {
		Self::admit_record(tx, request, key, None).await
	}

	async fn admit_record(
		tx: &mut dyn TransactionExecutor,
		request: &Contract,
		key: &str,
		recipient: Option<&str>,
	) -> Result<(Contract, bool)> {
		let thread = request.thread_id;
		let run = request.run_id;
		Self::require_active_run(tx, run).await?;
		let kind = request.kind.as_str();
		let prompt = request.prompt.as_str();
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(
				[
					"id",
					"thread_id",
					"run_id",
					"kind",
					"prompt",
					"request_key",
					"created_at",
					"participant_recipient",
					"tenant",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				IntoValue::into_value(request.id).into(),
				IntoValue::into_value(thread).into(),
				IntoValue::into_value(run).into(),
				IntoValue::into_value(kind).into(),
				IntoValue::into_value(prompt).into(),
				IntoValue::into_value(key).into(),
				IntoValue::into_value(request.created_at).into(),
				IntoValue::into_value(recipient).into(),
				crate::database::scope::tenant_of("task_executions", "id", run),
			])
			.expect("one value per column")
			.on_conflict(OnConflict::columns(["request_key"]).do_nothing())
			.returning_all()
			.build(PostgresQueryBuilder);
		if let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? {
			return Ok((
				serde_json::from_value(QueryRow::from_backend_row(row).data)?,
				true,
			));
		}
		let request = Self::objects()
			.filter(Self::field_request_key().eq(key))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or_else(|| Error::NotFound("human request".into()))?;
		Ok((request.into(), false))
	}

	/// Serialize the person and the deadline using the same Run-then-request
	/// lock order as termination. Called under the Tenant's own RLS scope.
	pub(crate) async fn lock_setting(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		run_id: Uuid,
	) -> Result<Contract> {
		Self::require_active_run(tx, run_id).await?;
		let request = Self::read_in(tx, id, true)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if request.kind != aidash_domain::setting_requests::KIND || request.run_id != run_id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if HumanRequestState::read(request.response.as_ref(), request.answered_by.as_deref())
			!= HumanRequestState::Pending
		{
			return Err(Error::Conflict("Setting Request already answered.".into()));
		}
		let run = super::Run::read_in(tx, run_id, Some(request.thread_id))
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if let crate::domain::RunState::Waiting(wait) = &run.state
			&& wait.request_id() == Some(id)
			&& wait.deadline().is_some_and(|end| end <= chrono::Utc::now())
		{
			return Err(Error::Conflict("The Answer Deadline has passed.".into()));
		}
		Ok(request)
	}

	pub(crate) async fn record_answer(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		response: Value,
		actor: &str,
		local_thread: Option<Uuid>,
	) -> Result<Contract> {
		let request = Self::answer_locked(tx, id, response, actor).await?;
		super::event_records::append_run(
			tx,
			request.run_id,
			local_thread,
			"human.answered",
			serde_json::json!(request),
		)
		.await?;
		Ok(request)
	}
	async fn answer_locked(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		response: Value,
		actor: &str,
	) -> Result<Contract> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("response"), Expr::value(response))
			.value_expr(Alias::new("answered_by"), Expr::value(actor))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("response").is_null())
			.returning_all()
			.build(PostgresQueryBuilder);
		let row = tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.ok_or_else(|| Error::Conflict("human request already answered".into()))?;
		Ok(serde_json::from_value(
			QueryRow::from_backend_row(row).data,
		)?)
	}

	/// Transfer pending or unconsumed in-flight information questions from
	/// `from_run` to `to_run` inside an authorized atomic local handoff before
	/// ending `from_run` (ADR 0213).
	pub(crate) async fn transfer_questions(
		tx: &mut dyn TransactionExecutor,
		from_run: Uuid,
		to_run: Uuid,
	) -> Result<()> {
		handover::transfer_questions(tx, from_run, to_run).await
	}
}

use reinhardt::query::IntoValue;
