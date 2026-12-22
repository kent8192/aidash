//! Native journal statements retain row locks, database clock, conditional dispatch and attempt fences.
use crate::database::leased_settlement::{
	self, AttemptFence, AttemptState, CommitOutcome, OutcomeInquirySupport, ReconciliationOutcome,
	ReleaseApplyOutcome, RevocationDecision, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::{Error as NativeError, Result as NativeResult, store::Store};

pub(crate) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

/// Generation-fenced identity for one `semantic_remote_operations` row.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn attempt_fence(tenant: &str, record: &State) -> AttemptFence {
	AttemptFence::new(
		tenant,
		record.id,
		format!("remote-journal:{}:fence:{}", record.id, record.fence),
		u64::try_from(record.fence.max(0)).unwrap_or(0),
	)
}

/// Map durable operation + attempt states into [`AttemptState`] (ADR 0233 §1).
/// Dispatched, uncertain, or unrecorded active attempts fail closed so they
/// can never be released as unexecuted or re-dispatched.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn attempt_state(
	operation_state: &str,
	attempt_state: Option<&str>,
	receipt_present: bool,
) -> AttemptState {
	if receipt_present || operation_state == "READY" {
		return AttemptState::ReceiptCommitted;
	}
	if matches!(operation_state, "INVALIDATED" | "CANCELLED") {
		return AttemptState::AppliedOrObsolete;
	}
	match attempt_state {
		Some("DISPATCHED" | "UNCERTAIN") => AttemptState::DispatchedOutcomeUnknown,
		Some("COMPLETED") => AttemptState::ReceiptCommitted,
		Some("ABORTED") => AttemptState::AppliedOrObsolete,
		Some("RESERVING") => AttemptState::ReservedNeverDispatched,
		Some(_) => AttemptState::DispatchedOutcomeUnknown,
		None if operation_state == "ACTIVE" => AttemptState::DispatchedOutcomeUnknown,
		None => AttemptState::ReservedNeverDispatched,
	}
}

pub(crate) async fn run_settlement<T, Attempt, Fut>(
	stage: &'static str,
	policy: SettlementPolicy,
	attempt: Attempt,
) -> std::result::Result<T, SettlementError>
where
	Attempt: FnMut(SettlementDeadline) -> Fut,
	Fut: std::future::Future<Output = NativeResult<T>>,
{
	leased_settlement::retry_settlement(stage, policy, attempt).await
}

/// Reconcile release of a remote journal attempt under ADR 0233 §1.
/// Any `DISPATCHED` or `UNCERTAIN` attempt escalates to Intervention without
/// calling `atomic_revoke` or `apply_release`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn reconcile_attempt_release<RevokeFn, RevokeFut, ReleaseFn, ReleaseFut>(
	fence: AttemptFence,
	revocation_key: String,
	state: AttemptState,
	policy: SettlementPolicy,
	mut atomic_revoke: RevokeFn,
	apply_release: ReleaseFn,
) -> NativeResult<ReconciliationOutcome>
where
	RevokeFn: FnMut(SettlementDeadline) -> RevokeFut,
	RevokeFut: std::future::Future<Output = NativeResult<RevocationDecision>>,
	ReleaseFn: FnMut(leased_settlement::PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: std::future::Future<Output = NativeResult<ReleaseApplyOutcome>>,
{
	let revoke_retry_exhausted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let exhausted_flag = revoke_retry_exhausted.clone();
	let result = leased_settlement::reconcile_unpaid_release(
		"remote_journal_release",
		fence.clone(),
		revocation_key.clone(),
		state,
		OutcomeInquirySupport::Unsupported,
		policy,
		|_fence| async move {
			match leased_settlement::retry_settlement("remote_journal_revoke", policy, |deadline| {
				atomic_revoke(deadline)
			})
			.await
			{
				Ok(decision) => Ok(decision),
				Err(SettlementError::RetryExhausted { error, .. }) => {
					exhausted_flag.store(true, std::sync::atomic::Ordering::Release);
					Err(error)
				}
				Err(other) => Err(other.into_error()),
			}
		},
		apply_release,
	)
	.await;
	match result {
		Ok(outcome) => Ok(outcome),
		Err(error) if revoke_retry_exhausted.load(std::sync::atomic::Ordering::Acquire) => {
			tracing::debug!(
				stage = "remote_journal_revoke",
				subject = %fence.subject_id(),
				generation = fence.generation(),
				%revocation_key,
				%error,
				"deferring fenced remote journal revocation to next sweep"
			);
			Ok(ReconciliationOutcome::DeferredForNextSweep {
				fence,
				revocation_key,
			})
		}
		Err(error) => Err(error),
	}
}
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
	/// Optional shared wall-clock deadline across retries and row locks.
	pub(crate) deadline: Option<SettlementDeadline>,
}
impl Repository<'_> {
	pub(crate) fn with_deadline(mut self, deadline: SettlementDeadline) -> Self {
		self.deadline = Some(deadline);
		self
	}
}
pub(crate) enum Transaction<'a> {
	Owned(crate::database::native::Transaction),
	Borrowed(&'a mut crate::database::native::Transaction),
}
pub(crate) struct Scope<'a> {
	pub(crate) store: &'a Store,
	pub(crate) transaction: Transaction<'a>,
	pub(crate) deadline: Option<SettlementDeadline>,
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
		let deadline = self
			.deadline
			.unwrap_or_else(|| SettlementDeadline::from_policy(SETTLE_POLICY));
		if deadline.remaining_lock_timeout().is_none() {
			return Err(NativeError::SweepBusy("remote_journal_begin").into());
		}
		let tx = self.store.pool.begin(&self.scope).await?;
		Ok(Box::new(Scope {
			store: self.store,
			transaction: Transaction::Owned(tx),
			deadline: Some(deadline),
		}))
	}
	async fn bound(&self, id: Uuid) -> Result<State> {
		let result: NativeResult<Record> = run_settlement(
			"remote_journal_bound",
			SETTLE_POLICY,
			|deadline| async move {
				if deadline.remaining_lock_timeout().is_none() {
					return Err(NativeError::SweepBusy("remote_journal_bound"));
				}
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
			},
		)
		.await
		.map_err(SettlementError::into_error);
		result.map(Into::into).map_err(Into::into)
	}
	async fn expire_cached(&self, id: Uuid) -> Result<()> {
		let result: NativeResult<()> = run_settlement(
			"remote_journal_expire_cached",
			SETTLE_POLICY,
			|deadline| async move {
				if deadline.remaining_lock_timeout().is_none() {
					return Err(NativeError::SweepBusy("remote_journal_expire_cached"));
				}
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
			},
		)
		.await
		.map_err(SettlementError::into_error);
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
			let deadline = self.deadline;
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("id")).eq(Expr::value(id)));
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("remote_journal_shared", tx.as_mut())
						.await?,
				),
				None => None,
			};
			let held = crate::database::lock_order::queries::query_one_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Share,
				None,
				query,
			)
			.await;
			let record: Record = match guard {
				Some(guard) => guard.settle(tx.as_mut(), held).await?,
				None => held?,
			};
			Ok(record.into())
		}
		.await;
		result.map_err(Into::into)
	}
	async fn locked(&mut self, id: Uuid) -> Result<State> {
		let result: NativeResult<State> = async {
			let deadline = self.deadline;
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("id")).eq(Expr::value(id)));
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("remote_journal_locked", tx.as_mut())
						.await?,
				),
				None => None,
			};
			let held = crate::database::lock_order::queries::query_one_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await;
			let record: Record = match guard {
				Some(guard) => guard.settle(tx.as_mut(), held).await?,
				None => held?,
			};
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
			let deadline = self.deadline;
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
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("remote_journal_current", tx.as_mut())
						.await?,
				),
				None => None,
			};
			let held = crate::database::lock_order::queries::query_optional_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::Uuid(
					attempt.operation_id,
				)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await;
			match guard {
				Some(guard) => guard.settle(tx.as_mut(), held).await?,
				None => held?,
			}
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
		let deadline = self.deadline;
		let tx = self.connection();
		let capacity = super::remote_memory_reads::capacity(
			&mut super::access::Lease::BorrowedWithoutSubject(&mut *tx),
			binding,
		)
		.await?;
		super::remote_memory_reads::record_with_deadline(
			tx,
			receipt.grant_id,
			binding,
			context,
			capacity,
			deadline.as_ref(),
		)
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
			let deadline = self.deadline;
			let tx = self.connection();
			let mut query = Query::select();
			query
				.column(Asterisk)
				.from(a("semantic_remote_operations"))
				.and_where(Expr::col(a("grant_id")).eq(Expr::value(grant)))
				.and_where(Expr::col(a("admission_id")).eq(Expr::value(admission)))
				.order_by(a("id"), reinhardt::query::Order::Asc);
			let guard = match deadline {
				Some(deadline) => Some(
					deadline
						.begin_lock("remote_journal_resume", tx.as_mut())
						.await?,
				),
				None => None,
			};
			let held = crate::database::lock_order::queries::query_all_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::SemanticRemoteOperations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
				Some("id"),
			)
			.await;
			let records: Vec<Record> = match guard {
				Some(guard) => guard.settle(tx.as_mut(), held).await?,
				None => held?,
			};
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
			Transaction::Owned(tx) => {
				if let Err(error) = tx.commit().await {
					let outcome = leased_settlement::classify_commit_outcome(&error);
					if matches!(
						outcome,
						CommitOutcome::UnknownLostReply | CommitOutcome::RollbackUnconfirmed
					) {
						tracing::warn!(
							commit_outcome = ?outcome,
							%error,
							"remote journal commit outcome ambiguous; refusing blind retry"
						);
					}
					return Err(error.into());
				}
				Ok(())
			}
			Transaction::Borrowed(_) => {
				Err(Error::Internal("journal commit scope invariant".into()))
			}
		}
	}
}

#[cfg(test)]
mod tests;
