//! PostgreSQL adapters share worker pools, Visibility Epochs and authorized execution.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{Error, Result, database::visibility::VisibilityEpoch, harness::Harness};
use aidash_application::ports::activation::*;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{
	Run,
	activation::{Obligation, QuarantineReason},
	run_state::RawRun,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::{
	backends::TransactionExecutor,
	orm::{QueryRow, execution::convert_values},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

pub(crate) mod durable;
pub(crate) mod scheduling;

pub(crate) struct Repository {
	pub harness: Harness,
}

pub(super) fn error(error: Error) -> aidash_application::Error {
	error.into()
}

impl Repository {
	/// Every worker slot keeps scanning and every publisher keeps publishing
	/// while the database is gone, so these paths see an outage even in a
	/// process that runs no step (#786).
	fn noted(&self, error: Error) -> aidash_application::Error {
		self.harness
			.federation
			.store
			.recovery_cursors
			.outage
			.note(&error, self.lease_seconds());
		self::error(error)
	}
}

#[async_trait]
impl ActivationRepository for Repository {
	async fn admit_step(&self) -> aidash_application::Result<StepPermit> {
		Ok(Box::new(
			self.harness.federation.store.step_admission.admit().await,
		))
	}
	fn publication_pool_size(&self) -> usize {
		self.harness.federation.store.pool.usage().max as usize
	}
	fn node_id(&self) -> &str {
		self.harness.federation.store.deployment.as_str()
	}
	fn lease_seconds(&self) -> i32 {
		self.harness.federation.config.lease_seconds
	}
	async fn visibility(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Box<dyn VisibilityScope>> {
		Ok(Box::new(Visibility {
			harness: self.harness.clone(),
			visibility: VisibilityEpoch::begin_for(outside, &self.harness.federation.store, "step")
				.await
				.map_err(|e| self.noted(e))?,
		}))
	}
	async fn claim_envelope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		envelope: &aidash_domain::activation::Envelope,
	) -> aidash_application::Result<aidash_application::activation::Handoff> {
		let store = &self.harness.federation.store;
		let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
		let holds_recoveries = store
			.recovery_cursors
			.outage
			.holds_recoveries(self.lease_seconds());
		let node_id = self.node_id();
		let lease_seconds = self.lease_seconds();
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let mut claim_scope =
					crate::bootstrap::activation_scheduling_scope(tx.as_mut(), holds_recoveries);
				aidash_application::activation::claim_with_scope(
					&mut claim_scope,
					node_id,
					lease_seconds,
					envelope,
				)
				.await
				.map_err(Error::from)
			})
			.await
			.map_err(|e| match e {
				// The database error carries this wait back out of the transaction.
				Error::SweepBusy(_) => aidash_application::Error::ActivationObligationBusy,
				e => self.noted(e),
			})
	}
	async fn recover(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<Option<(Run, Uuid)>> {
		match self.recover_outcome(outside).await? {
			RecoveryOutcome::Claimed(run, token) => Ok(Some((*run, token))),
			RecoveryOutcome::Idle { .. } => Ok(None),
		}
	}
	async fn recover_outcome(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<RecoveryOutcome> {
		durable::recover_outcome(
			outside,
			&self.harness.federation.store,
			self.lease_seconds(),
		)
		.await
		.map_err(|e| self.noted(e))
	}
	async fn audit_waiting(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<AuditPass> {
		durable::audit_waiting(
			outside,
			&self.harness.federation.store,
			self.lease_seconds(),
		)
		.await
		.map_err(|e| self.noted(e))
	}
	async fn reconcile(
		&self,
		outside: &mut aidash_application::OutsideTx,
		after: RecoveryCursor,
	) -> aidash_application::Result<ReconcilePage> {
		let visibility =
			VisibilityEpoch::begin_for(outside, &self.harness.federation.store, "activation")
				.await
				.map_err(|e| self.noted(e))?;
		let page = durable::reconcile(outside, &self.harness.federation.store, after)
			.await
			.map_err(|e| self.noted(e))?;
		drop(visibility);
		Ok(page)
	}
	async fn publish_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		token: Uuid,
		position: Option<StreamPosition>,
	) -> aidash_application::Result<Vec<Obligation>> {
		durable::publish_batch(outside, &self.harness.federation.store, token, position)
			.await
			.map_err(|e| self.noted(e))
	}
	async fn published(
		&self,
		outside: &mut aidash_application::OutsideTx,
		row: &Obligation,
		token: Uuid,
		sequence: u64,
		stream: Option<DateTime<Utc>>,
	) -> aidash_application::Result<()> {
		crate::database::sweep::attempt(
			"activation_publish_ack",
			row.id,
			durable::published(
				outside,
				&self.harness.federation.store,
				row,
				token,
				sequence,
				stream,
			),
		)
		.await
		.map_err(|e| {
			if crate::database::sweep::busy(&e) {
				aidash_application::Error::ActivationObligationBusy
			} else {
				error(e)
			}
		})
	}
	async fn quarantine(
		&self,
		outside: &mut aidash_application::OutsideTx,
		payload: &[u8],
		reason: QuarantineReason,
		sequence: Option<u64>,
	) -> aidash_application::Result<()> {
		durable::quarantine(
			outside,
			&self.harness.federation.store,
			payload,
			reason.as_str(),
			sequence,
		)
		.await
		.map_err(error)
	}
	async fn observe(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> aidash_application::Result<()> {
		durable::observe(outside, &self.harness.federation.store)
			.await
			.map_err(error)
	}
}

struct Visibility {
	harness: Harness,
	visibility: VisibilityEpoch,
}
#[async_trait]
impl VisibilityScope for Visibility {
	async fn advance(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
		run: Run,
		token: Uuid,
	) -> aidash_application::Result<()> {
		let Self {
			harness,
			visibility,
		} = *self;
		harness
			.advance_leased(outside, run, token, visibility)
			.await
			.map(|_| ())
			.map_err(error)
	}
}

/// A notification names an exact row. Only absence can settle it as gone or
/// invalid. On a miss, distinguish a skipped row with an unlocked snapshot
/// read, so the broker can redeliver without a failed SQL statement.
async fn notification_row(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	id: Uuid,
) -> Result<Option<crate::database::native::Row>> {
	let target = || {
		Query::select()
			.from(Alias::new(resource.name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned()
	};
	let locked = lock_order::query_optional(
		tx,
		resource,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		target().column(ColumnRef::Asterisk).to_owned(),
		None,
	)
	.await?;
	if locked.is_none() {
		let (sql, values) = target().column("id").build(PostgresQueryBuilder);
		if tx
			.fetch_optional(&sql, convert_values(values))
			.await?
			.is_some()
		{
			return Err(Error::SweepBusy(resource.name()));
		}
	}
	Ok(locked)
}

#[async_trait]
impl ClaimScope for scheduling::Scope<&mut dyn TransactionExecutor> {
	async fn read_run(&mut self, id: Uuid) -> aidash_application::Result<RawRun> {
		let (sql, values) = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		scheduling::raw(
			self.tx
				.fetch_one(&sql, convert_values(values))
				.await
				.map_err(Error::from)?,
		)
		.map_err(error)
	}
	async fn lock_run(&mut self, id: Uuid) -> aidash_application::Result<Option<RawRun>> {
		notification_row(self.tx, LockResource::TaskExecutions, id)
			.await
			.map_err(|e| {
				if crate::database::sweep::busy(&e) {
					aidash_application::Error::RunLockContended
				} else {
					error(e)
				}
			})?
			.map(|row| scheduling::raw(row.into_inner()))
			.transpose()
			.map_err(error)
	}
	async fn lock_obligation(
		&mut self,
		id: Uuid,
	) -> aidash_application::Result<Option<Obligation>> {
		let result = notification_row(self.tx, LockResource::RunActivations, id).await;
		crate::database::sweep::record("activation_obligation", id, &result);
		if result.as_ref().is_err_and(crate::database::sweep::busy) {
			return Err(aidash_application::Error::ActivationObligationBusy);
		}
		result?
			.map(|row| durable::obligation(QueryRow::from_backend_row(row.into_inner()).data))
			.transpose()
			.map_err(error)
	}
	async fn newer_transition(
		&mut self,
		row: &Obligation,
		run: &RawRun,
	) -> aidash_application::Result<bool> {
		let newer = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("run_activations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("generation").gt(Expr::value(row.generation)))
			.and_where(Expr::col("run_revision").gte(Expr::value(run.revision)))
			.to_owned();
		let (sql, values) = Query::select()
			.expr_as(Expr::exists(newer), Alias::new("newer"))
			.build(PostgresQueryBuilder);
		self.tx
			.fetch_one(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
			.get("newer")
			.map_err(FrameworkError::from)
			.map_err(Error::from)
			.map_err(error)
	}
	async fn settle(&mut self, id: Uuid, reason: &str) -> aidash_application::Result<()> {
		// orm-query-exception: atomic obligation settlement update in ClaimScope transaction
		let (sql, values) = Query::update()
			.table(Alias::new("run_activations"))
			.value(
				Alias::new("state"),
				aidash_domain::activation::ObligationState::Settled.as_str(),
			)
			.value(Alias::new("due_at"), None::<DateTime<Utc>>)
			.value(Alias::new("disposition"), reason)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		self.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		Ok(())
	}
	async fn record_claim(
		&mut self,
		id: Uuid,
		run: &Run,
		token: Uuid,
		seconds: i32,
	) -> aidash_application::Result<()> {
		durable::record_claim(&mut *self.tx, id, run, token, seconds, "notification")
			.await
			.map_err(error)
	}
	async fn defer(
		&mut self,
		id: Uuid,
		due: Option<DateTime<Utc>>,
	) -> aidash_application::Result<()> {
		self.defer_with_reason(
			id,
			due,
			aidash_domain::activation::DeferReason::SchedulingWait,
		)
		.await
	}
	async fn defer_with_reason(
		&mut self,
		id: Uuid,
		due: Option<DateTime<Utc>>,
		reason: aidash_domain::activation::DeferReason,
	) -> aidash_application::Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("run_activations"))
			.value(
				Alias::new("state"),
				aidash_domain::activation::ObligationState::Deferred.as_str(),
			)
			.value(Alias::new("due_at"), due)
			.value(Alias::new("disposition"), reason.disposition().as_str())
			.value_expr(
				Alias::new("publication_epoch"),
				Expr::col("publication_epoch").add(Expr::value(1_i64)),
			)
			.value(Alias::new("published_at"), None::<DateTime<Utc>>)
			.value(Alias::new("published_seq"), None::<i64>)
			.value(Alias::new("published_stream"), None::<DateTime<Utc>>)
			.value(Alias::new("publish_until"), None::<DateTime<Utc>>)
			.value(Alias::new("publish_token"), None::<Uuid>)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		self.tx
			.execute(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		Ok(())
	}
}
