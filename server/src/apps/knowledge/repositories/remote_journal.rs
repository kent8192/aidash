//! Native journal statements retain row locks, database clock, conditional dispatch and attempt fences.
use crate::{Error as NativeError, Result as NativeResult, store::Store};
use aidash_application::{
	Error, Result,
	ports::semantic::remote_journal::{JournalRepository, JournalScope},
};
use aidash_domain::semantic::{
	Failure,
	remote::{
		Operation, Receipt, SourceRead,
		journal::{Attempt, Record as State},
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;
fn a(name: &str) -> Alias {
	Alias::new(name)
}
fn sql(q: reinhardt::query::SelectStatement) -> String {
	q.to_string(PostgresQueryBuilder)
}
#[derive(Debug)]
pub(crate) struct Record {
	pub id: Uuid,
	pub home_node: String,
	pub grant_id: Uuid,
	pub admission_id: Uuid,
	pub digest: String,
	pub binding: Value,
	pub state: String,
	pub cycle: i32,
	pub failures: i32,
	pub attempt_id: Option<Uuid>,
	pub fence: i64,
	pub lease_until: Option<DateTime<Utc>>,
	pub next_attempt: Option<DateTime<Utc>>,
	pub error: Option<String>,
	pub receipt: Option<Value>,
}
crate::native_record!(Record {
	id,
	home_node,
	grant_id,
	admission_id,
	digest,
	binding,
	state,
	cycle,
	failures,
	attempt_id,
	fence,
	lease_until,
	next_attempt,
	error,
	receipt
});

impl From<Record> for State {
	fn from(row: Record) -> Self {
		Self {
			id: row.id,
			home_node: row.home_node,
			grant_id: row.grant_id,
			admission_id: row.admission_id,
			digest: row.digest,
			binding: row.binding,
			state: row.state,
			cycle: row.cycle,
			failures: row.failures,
			attempt_id: row.attempt_id,
			fence: row.fence,
			lease_until: row.lease_until,
			next_attempt: row.next_attempt,
			error: row.error,
			receipt: row.receipt,
		}
	}
}
impl From<State> for Record {
	fn from(row: State) -> Self {
		Self {
			id: row.id,
			home_node: row.home_node,
			grant_id: row.grant_id,
			admission_id: row.admission_id,
			digest: row.digest,
			binding: row.binding,
			state: row.state,
			cycle: row.cycle,
			failures: row.failures,
			attempt_id: row.attempt_id,
			fence: row.fence,
			lease_until: row.lease_until,
			next_attempt: row.next_attempt,
			error: row.error,
			receipt: row.receipt,
		}
	}
}
pub(crate) struct Repository<'a> {
	pub(crate) store: &'a Store,
	/// The Tenant of the Run whose remote semantic operations this journals.
	pub(crate) scope: aidash_application::tenancy::TenancyScope,
}
pub(crate) enum Transaction<'a> {
	Owned(crate::database::native::Transaction),
	Borrowed(&'a mut crate::database::native::Transaction),
}
pub(crate) struct Scope<'a> {
	pub(crate) store: &'a Store,
	pub(crate) transaction: Transaction<'a>,
}
impl Scope<'_> {
	fn connection(&mut self) -> &mut crate::database::native::Transaction {
		match &mut self.transaction {
			Transaction::Owned(tx) => tx,
			Transaction::Borrowed(tx) => tx,
		}
	}
}
#[async_trait]
impl JournalRepository for Repository<'_> {
	async fn begin(&self) -> Result<Box<dyn JournalScope + '_>> {
		let tx = self.store.pool.begin(&self.scope).await?;
		Ok(Box::new(Scope {
			store: self.store,
			transaction: Transaction::Owned(tx),
		}))
	}
	async fn bound(&self, id: Uuid) -> Result<State> {
		let result: NativeResult<Record> = async {
			let store = self.store;
			let record: Record = crate::database::native::query_as(&sql(Query::select()
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(Expr::cust("$1")),
				)
				.to_owned()))
			.bind(id)
			.fetch_optional(store.pool.in_scope(&self.scope))
			.await?
			.ok_or(NativeError::Forbidden)?;
			Ok(record)
		}
		.await;
		result.map(Into::into).map_err(Into::into)
	}
	async fn expire_cached(&self, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			let store = self.store;
			{
				let query_bind_1 = id;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value(a("state"), "PENDING")
						.value_expr(a("receipt"), Expr::cust("NULL"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND state='READY')".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(store.pool.in_scope(&self.scope))
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
}
#[async_trait]
impl JournalScope for Scope<'_> {
	async fn insert_binding(
		&mut self,
		operation: &Operation,
		digest: &str,
		value: &Value,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			crate::database::native::query(&format!(
				"{} ON CONFLICT DO NOTHING",
				Query::insert()
					.into_table(a("semantic_remote_operations"))
					.columns(
						[
							"id",
							"home_node",
							"grant_id",
							"admission_id",
							"digest",
							"binding",
							"tenant",
						]
						.map(a),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::cust("$1"))
							.expr(Expr::cust("$2"))
							.expr(Expr::cust("$3"))
							.expr(Expr::cust("$4"))
							.expr(Expr::cust("$5"))
							.expr(Expr::cust("$6"))
							.expr(crate::database::scope::tenant())
							.to_owned()
					)
					.to_owned()
					.to_string(PostgresQueryBuilder)
			))
			.bind(operation.id)
			.bind(&operation.home_node)
			.bind(operation.grant_id)
			.bind(operation.admission_id)
			.bind(digest)
			.bind(value)
			.execute(&mut *tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn shared(&mut self, id: Uuid) -> Result<State> {
		let result: NativeResult<State> = async {
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("id")).eq(Expr::value(id)));
			let record: Record = crate::database::lock_order::queries::query_one_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query,
			)
			.await?;
			Ok(record.into())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn locked(&mut self, id: Uuid) -> Result<State> {
		let result: NativeResult<State> = async {
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("id")).eq(Expr::value(id)));
			let record: Record = crate::database::lock_order::queries::query_one_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?;
			Ok(record.into())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn clock(&mut self) -> Result<DateTime<Utc>> {
		let result: NativeResult<DateTime<Utc>> = async {
			let tx = self.connection();
			let now: DateTime<Utc> = crate::database::native::query_scalar(&sql(Query::select()
				.expr(Expr::cust("CLOCK_TIMESTAMP()"))
				.to_owned()))
			.scalar_one(&mut *tx)
			.await?;
			Ok(now)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn expire_attempt(&mut self, previous: Uuid) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = previous;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_attempts"))
						.value_expr(
							a("state"),
							Expr::cust(
								"CASE WHEN state = 'RESERVING' THEN 'ABORTED' ELSE 'UNCERTAIN' END",
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND state IN ('RESERVING','DISPATCHED'))".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn wait_expired(
		&mut self,
		id: Uuid,
		failures: i32,
		delay: Option<i64>,
		state: &str,
		error: &str,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = id;
				let query_bind_2 = state;
				let query_bind_3 = delay.map(|s| s as f64);
				let query_bind_4 = error;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value_expr(
							a("state"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value(a("failures"), failures)
						.value_expr(
							a("fence"),
							Expr::col(a("fence")).add(reinhardt::query::Expr::value(1)),
						)
						.value_expr(a("lease_until"), Expr::cust("NULL"))
						.value_expr(
							a("next_attempt"),
							SimpleExpr::CustomWithExpr(
								"(CLOCK_TIMESTAMP() + MAKE_INTERVAL(secs => ?))".to_owned(),
								vec![Expr::value(query_bind_3.to_owned()).into()],
							),
						)
						.value_expr(
							a("error"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_4.to_owned()).into()],
							),
						)
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn activate(&mut self, id: Uuid, attempt: &Attempt, record: &State) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = id;
				let query_bind_2 = attempt.id;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value(a("state"), "ACTIVE")
						.value(a("fence"), attempt.fence)
						.value_expr(
							a("attempt_id"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value_expr(a("next_attempt"), Expr::cust("NULL"))
						.value_expr(
							a("lease_until"),
							Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '120 seconds'"),
						)
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			{
				let query_bind_1 = attempt.id;
				let query_bind_2 = id;
				crate::database::native::query(
					&Query::insert()
						.into_table(a("semantic_remote_attempts"))
						.columns(["id", "operation_id", "fence", "cycle", "state", "tenant"].map(a))
						.from_subquery(
							reinhardt::query::Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_2.to_owned()).into()],
								))
								.expr(Expr::value(attempt.fence))
								.expr(Expr::value(record.cycle))
								.expr(Expr::value("RESERVING"))
								.expr(crate::database::scope::tenant())
								.to_owned(),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn current(&mut self, attempt: &Attempt) -> Result<State> {
		let result: NativeResult<Record> = async {
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("id")).eq(Expr::value(attempt.operation_id)))
				.and_where(Expr::col(a("attempt_id")).eq(Expr::value(attempt.id)))
				.and_where(Expr::col(a("fence")).eq(Expr::value(attempt.fence)))
				.and_where(Expr::col(a("state")).eq("ACTIVE"))
				.and_where(Expr::col(a("lease_until")).gt(Expr::cust("CLOCK_TIMESTAMP()")));
			crate::database::lock_order::queries::query_optional_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(
					attempt.operation_id,
				)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?
			.ok_or(NativeError::RemoteSemantic(Failure::Pending))
		}
		.await;
		result.map(Into::into).map_err(Into::into)
	}
	async fn dispatched(&mut self, attempt: &Attempt, reservations: &Value) -> Result<u64> {
		let result: NativeResult<u64> = async {
			let tx = self.connection();
			let changed = {
				let query_bind_1 = attempt.id;
				let query_bind_2 = reservations;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_attempts"))
						.value(a("state"), "DISPATCHED")
						.value_expr(
							a("reservations"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value_expr(a("dispatched_at"), Expr::cust("CLOCK_TIMESTAMP()"))
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND state='RESERVING')".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			}
			.rows_affected();
			Ok(changed)
		}
		.await;
		result.map_err(Into::into)
	}
	async fn record_source(&mut self, receipt: &Receipt, source: &SourceRead) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			crate::database::native::query(&format!(
				"{} ON CONFLICT DO NOTHING",
				Query::insert()
					.into_table(a("semantic_remote_reads"))
					.columns(
						[
							"grant_id",
							"admission_id",
							"entry_id",
							"revision",
							"content_digest",
							"tenant",
						]
						.map(a),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::cust("$1"))
							.expr(Expr::cust("$2"))
							.expr(Expr::cust("$3"))
							.expr(Expr::cust("$4"))
							.expr(Expr::cust("$5"))
							.expr(crate::database::scope::tenant())
							.to_owned()
					)
					.to_owned()
					.to_string(PostgresQueryBuilder)
			))
			.bind(receipt.grant_id)
			.bind(receipt.admission_id)
			.bind(source.entry_id)
			.bind(source.revision)
			.bind(&source.content_digest)
			.execute(&mut *tx)
			.await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn record_native(&mut self, receipt: &Receipt) -> Result<()> {
		let Some(context) = &receipt.memory else {
			return Ok(());
		};
		let binding = receipt.binding.native().ok_or(Error::Forbidden)?;
		let tx = self.connection();
		let capacity = super::remote_memory_reads::capacity(
			&mut super::access::Lease::BorrowedWithoutSubject(&mut *tx),
			binding,
		)
		.await?;
		super::remote_memory_reads::record(tx, receipt.grant_id, binding, context, capacity)
			.await
			.map_err(Into::into)
	}
	async fn complete_operation(&mut self, receipt: &Receipt, corpus_digest: &str) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = receipt.operation_id;
				let query_bind_2 = serde_json::to_value(receipt)?;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value(a("state"), "READY")
						.value(a("corpus_digest"), corpus_digest)
						.value_expr(
							a("receipt"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value_expr(a("lease_until"), Expr::cust("NULL"))
						.value_expr(a("error"), Expr::cust("NULL"))
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn complete_attempt(&mut self, attempt: &Attempt) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = attempt.id;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_attempts"))
						.value(a("state"), "COMPLETED")
						.value_expr(a("completed_at"), Expr::cust("CLOCK_TIMESTAMP()"))
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn fail_operation(
		&mut self,
		record: &State,
		failures: i32,
		delay: Option<i64>,
		state: &str,
		error: &str,
	) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = record.id;
				let query_bind_2 = error;
				let query_bind_3 = delay.map(|s| s as f64);
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value(a("state"), state)
						.value(a("failures"), failures)
						.value_expr(
							a("error"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.value_expr(a("lease_until"), Expr::cust("NULL"))
						.value_expr(
							a("next_attempt"),
							SimpleExpr::CustomWithExpr(
								"(CLOCK_TIMESTAMP() + MAKE_INTERVAL(secs => ?))".to_owned(),
								vec![Expr::value(query_bind_3.to_owned()).into()],
							),
						)
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn fail_attempt(&mut self, attempt: &Attempt, error: &str) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = attempt.id;
				let query_bind_2 = error;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_attempts"))
						.value_expr(
							a("state"),
							Expr::cust(
								"CASE WHEN state='RESERVING' THEN 'ABORTED' ELSE 'UNCERTAIN' END",
							),
						)
						.value_expr(
							a("error"),
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(id=? AND state IN ('RESERVING','DISPATCHED'))".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn resume_records(&mut self, grant: Uuid, admission: Uuid) -> Result<Vec<State>> {
		let result: NativeResult<Vec<State>> = async {
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("grant_id")).eq(Expr::value(grant)))
				.and_where(Expr::col(a("admission_id")).eq(Expr::value(admission)))
				.order_by(a("id"), reinhardt::query::Order::Asc);
			let records: Vec<Record> = crate::database::lock_order::queries::query_all_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
				Some("id"),
			)
			.await?;
			Ok(records.into_iter().map(Into::into).collect())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn resume_record(&mut self, record: &State) -> Result<()> {
		let result: NativeResult<()> = async {
			let tx = self.connection();
			{
				let query_bind_1 = record.id;
				crate::database::native::query(
					&Query::update()
						.table(a("semantic_remote_operations"))
						.value_expr(
							a("cycle"),
							Expr::col(a("cycle")).add(reinhardt::query::Expr::value(1)),
						)
						.value(a("state"), "PENDING")
						.value(a("failures"), 0)
						.value_expr(a("next_attempt"), Expr::cust("NULL"))
						.value_expr(a("lease_until"), Expr::cust("NULL"))
						.value_expr(a("error"), Expr::cust("NULL"))
						.and_where(reinhardt::query::SimpleExpr::from(Expr::col(a("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?
			};
			Ok(())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()> {
		let store = self.store;
		match &mut self.transaction {
			Transaction::Owned(tx) => store.event(tx, Some(thread), kind, data).await,
			Transaction::Borrowed(tx) => store.event(tx, Some(thread), kind, data).await,
		}
		.map(|_| ())
		.map_err(Into::into)
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		match self.transaction {
			Transaction::Owned(tx) => tx.commit().await.map_err(Into::into),
			Transaction::Borrowed(_) => {
				Err(Error::Internal("journal commit scope invariant".into()))
			}
		}
	}
}
