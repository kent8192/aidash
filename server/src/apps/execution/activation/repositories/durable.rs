//! Native obligation mutations retain triggers, publication epochs and lease fences.
use super::Result;
use crate::database::sweep;
use crate::{
	Error,
	apps::execution::{
		activation::models::RunActivations, repositories::store::run_state::RecoveryPosition,
	},
	store::Store,
};
use aidash_application::activation::ClaimAttempt;
use aidash_application::ports::activation::{
	AuditPass, CandidateRef, ReconcilePage, RecoveryCursor, RecoveryOutcome, StreamPosition,
	WakeDeadlines,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{Run, activation::Obligation};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Func, IntoIden, OnConflict, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr,
};
use sha2::{Digest, Sha256};

use uuid::Uuid;

/// Activation bookkeeping reaches the Runs of every Tenant.
const CLAIM: TenancyScope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);

fn a(name: &str) -> Alias {
	Alias::new(name)
}

pub(super) fn obligation(data: serde_json::Value) -> Result<Obligation> {
	let record: RunActivations = serde_json::from_value(data)?;
	Ok(Obligation {
		id: record.id,
		generation: record.generation,
		run_id: record.run_id,
		run_revision: record.run_revision,
		state: record.state,
		publication_epoch: record.publication_epoch,
		reason: record.reason,
	})
}

fn request_statement(id: Uuid, run_id: Uuid, reason: &str) -> reinhardt::query::InsertStatement {
	let select = Query::select()
		.expr(Expr::value(id))
		.column(a("id"))
		.column(a("revision"))
		.expr(Expr::value(reason))
		.column(a("tenant"))
		.from(a("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run_id)))
		.to_owned();
	Query::insert()
		.into_table(a("run_activations"))
		.columns([
			a("id"),
			a("run_id"),
			a("run_revision"),
			a("reason"),
			a("tenant"),
		])
		.from_subquery(select)
		.to_owned()
}

/// Borrow the existing compatibility writer's transaction without opening another one.
pub async fn request_in(
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
) -> Result<Uuid> {
	let id = Uuid::new_v4();
	if crate::database::native::query(
		&request_statement(id, run_id, "handoff").to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?
	.rows_affected()
		!= 1
	{
		return Err(Error::NotFound("activation Run".into()));
	}
	Ok(id)
}

/// Ask for every existing Run of `run_ids` in the caller's transaction, so an
/// Outage change and the wakes it causes commit together.
pub(crate) async fn request_many_in(
	tx: &mut dyn TransactionExecutor,
	run_ids: &[Uuid],
	reason: &str,
) -> Result<u64> {
	if run_ids.is_empty() {
		return Ok(0);
	}
	let select = Query::select()
		.column(a("id"))
		.column(a("revision"))
		.expr(Expr::value(reason))
		.column(a("tenant"))
		.from(a("task_executions"))
		.and_where(Expr::col("id").is_in(run_ids.iter().copied().map(Expr::value)))
		.to_owned();
	let (sql, values) = Query::insert()
		.into_table(a("run_activations"))
		.columns([a("run_id"), a("run_revision"), a("reason"), a("tenant")])
		.from_subquery(select)
		.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected)
}

/// Ask for the Run on the caller's transaction, whichever executor it uses.
pub(crate) async fn request_native(tx: &mut dyn TransactionExecutor, run_id: Uuid) -> Result<Uuid> {
	let id = Uuid::new_v4();
	let (sql, values) = request_statement(id, run_id, "handoff").build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(Error::NotFound("activation Run".into()));
	}
	Ok(id)
}

pub(super) async fn record_claim(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	run: &Run,
	token: Uuid,
	seconds: i32,
	source: &str,
) -> Result<()> {
	let claim_source = aidash_domain::activation::ClaimSource::parse(source)?;
	let mut query = Query::update();
	query
		.table(a("run_activations"))
		.value(
			a("state"),
			aidash_domain::activation::ObligationState::Claimed.as_str(),
		)
		.value(a("lease_token"), token)
		.value_expr(a("claimed_at"), Expr::current_timestamp())
		.value_expr(a("due_at"), crate::database::lease_deadline(seconds))
		.value(a("claim_source"), claim_source.as_str())
		.value(a("worker_pid"), i64::from(std::process::id()))
		.value(
			a("disposition"),
			aidash_domain::activation::Disposition::LeaseCommitted.as_str(),
		)
		.and_where(Expr::col("id").eq(Expr::value(id)));
	// Recovery inserts the current revision; notifications replace the earlier one.
	if claim_source == aidash_domain::activation::ClaimSource::Notification {
		query.value(a("run_revision"), run.revision);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(super) async fn quarantine(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	payload: &[u8],
	reason: &'static str,
	sequence: Option<u64>,
) -> Result<()> {
	let digest = format!("{:x}", Sha256::digest(payload));
	let (sql, values) = Query::insert()
		.into_table(a("activation_quarantine"))
		.columns([a("digest"), a("reason"), a("stream_sequence")])
		.from_subquery(
			Query::select()
				.expr(Expr::value(digest))
				.expr(Expr::value(reason))
				.expr(Expr::value(sequence.and_then(|n| i64::try_from(n).ok())))
				.to_owned(),
		)
		.on_conflict(OnConflict::column(a("digest")).do_nothing().to_owned())
		.build(PostgresQueryBuilder);
	store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			Ok(tx.execute(&sql, convert_values(values)).await?)
		})
		.await?;
	metrics::counter!("aidash_activation_quarantined_total", "reason" => reason).increment(1);
	Ok(())
}

/// Unlocked Phase 1 query for one page of Runs missing any `run_activations` row.
fn reconcile_candidates_query(after: RecoveryCursor) -> reinhardt::query::SelectStatement {
	let existing = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("run_activations"), a("a"))
		.and_where(Expr::col((a("a"), a("run_id"))).equals((a("task_executions"), a("id"))))
		.to_owned();
	let mut query = Query::select();
	query
		.column(a("id"))
		.column(a("revision"))
		.column(a("tenant"))
		.column(a("updated_at"))
		.from(a("task_executions"))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.and_where(Expr::exists(existing).not())
		.order_by(a("updated_at"), Order::Asc)
		.order_by(a("id"), Order::Asc)
		.limit(aidash_application::activation::RECONCILE_BATCH_SIZE);
	if let Some((at, id)) = after {
		query.cond_where(
			Condition::any()
				.add(Expr::col("updated_at").gt(Expr::value(at)))
				.add(
					Condition::all()
						.add(Expr::col("updated_at").eq(Expr::value(at)))
						.add(Expr::col("id").gt(Expr::value(id))),
				),
		);
	}
	query
}

/// Adds the missing obligation of one Run, unless the Run is busy or has one by now.
async fn reconcile_run(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	id: Uuid,
	revision: i64,
	tenant: String,
) -> Result<u64> {
	let existing = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("run_activations"), a("a"))
		.and_where(Expr::col((a("a"), a("run_id"))).equals((a("task_executions"), a("id"))))
		.to_owned();
	let single = Query::select()
		.column(a("id"))
		.from(a("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.and_where(Expr::exists(existing).not())
		.to_owned();
	let (sql, values) = Query::insert()
		.into_table(a("run_activations"))
		.columns([a("run_id"), a("run_revision"), a("reason"), a("tenant")])
		.values_panic::<_, reinhardt::query::Value>([
			id.into(),
			revision.into(),
			"reconcile".into(),
			tenant.into(),
		])
		.build(PostgresQueryBuilder);
	sweep::bounded(store.pool.scoped_with(outside, &CLAIM, async |tx| {
		let locked: Option<Uuid> = crate::database::lock_order::scalar_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::KeyShare,
			Some(crate::database::lock_order::NonBlocking::SkipLocked),
			single,
		)
		.await?;
		if locked.is_none() {
			return Ok(0);
		}
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected)
	}))
	.await
}

/// Repairs one page of Runs that have no obligation. The page's end, not the
/// number of inserted rows, says whether more Runs are left: a busy Run is
/// skipped and stays with ordinary recovery.
pub(super) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	after: RecoveryCursor,
) -> Result<ReconcilePage> {
	// Phase 1: discover missing obligations in a READ ONLY snapshot so idle or
	// future-waiting Runs never hold bulk `KEY SHARE` locks (ADR 0257).
	let (sql, values) = reconcile_candidates_query(after).build(PostgresQueryBuilder);
	let rows = sweep::bounded(store.pool.read_only_with(outside, &CLAIM, async |ro| {
		ro.fetch_all(&sql, convert_values(values)).await
	}))
	.await?;
	let full = rows.len() as u64 == aidash_application::activation::RECONCILE_BATCH_SIZE;
	let mut page = ReconcilePage {
		inserted: 0,
		next: None,
	};
	// Phase 2: lock one candidate Run at a time in a short transaction so we
	// never hold a batch of `KEY SHARE` locks against `lock_run` (`NOWAIT`).
	for row in rows {
		let id: Uuid = row.get("id").map_err(FrameworkError::from)?;
		let revision: i64 = row.get("revision").map_err(FrameworkError::from)?;
		let tenant: String = row.get("tenant").map_err(FrameworkError::from)?;
		let updated_at: chrono::DateTime<chrono::Utc> =
			row.get("updated_at").map_err(FrameworkError::from)?;
		let inserted = reconcile_run(outside, store, id, revision, tenant).await;
		sweep::record("activation_reconcile", id, &inserted);
		match inserted {
			Ok(inserted) => page.inserted += inserted,
			Err(error) if sweep::busy(&error) => {}
			Err(error) => return Err(error),
		}
		page.next = full.then_some((updated_at, id));
	}
	Ok(page)
}

/// Due rows that are neither claimed nor held by another publisher.
fn due_rows(state: Option<&str>) -> reinhardt::query::SelectStatement {
	let mut query = Query::select();
	query
		.column(a("generation"))
		.from(a("run_activations"))
		.and_where(Expr::col("state").ne(Expr::value("settled")))
		.and_where(Expr::col("due_at").lte(Expr::current_timestamp()))
		.cond_where(
			Condition::any()
				.add(Expr::col("publish_until").is_null())
				.add(Expr::col("publish_until").lte(Expr::current_timestamp())),
		);
	if let Some(state) = state {
		query.and_where(Expr::col("state").eq(Expr::value(state)));
	} else {
		query.and_where(Expr::col("state").is_in(["pending", "deferred"]));
	}
	query.to_owned()
}

/// Rows settled per publication tick. It bounds how many obligation locks one
/// settlement transaction holds while workers lock obligations to claim them; at a
/// 250 ms tick it still settles 1,024 rows a second.
const SETTLE_BATCH: u64 = 256;

/// The Run of the outer `run_activations` row, as `r`.
fn row_run() -> reinhardt::query::SelectStatement {
	Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("task_executions"), a("r"))
		.and_where(Expr::col((a("r"), a("id"))).equals((a("run_activations"), a("run_id"))))
		.to_owned()
}

/// Settles due rows the way `claim()` would settle their message, without
/// publishing one: the Run is gone, has ended, or a later row carries a newer
/// transition. `task_executions` is read, never locked, so the Run-then-obligation
/// lock order of `claim()` cannot deadlock with this statement (#1203).
async fn settle_due(outside: &mut aidash_application::OutsideTx, store: &Store) -> Result<()> {
	let terminal = {
		let mut query = row_run();
		query.and_where(Expr::col((a("r"), a("phase"))).is_in([
			"COMPLETED",
			"FAILED",
			"CANCELLED",
		]));
		query
	};
	let later = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("run_activations"), a("n"))
		.and_where(Expr::col((a("n"), a("run_id"))).equals((a("run_activations"), a("run_id"))))
		.and_where(
			Expr::col((a("n"), a("generation")))
				.gt(Expr::col((a("run_activations"), a("generation")))),
		)
		.and_where(Expr::col((a("n"), a("run_revision"))).gte(Expr::col((a("r"), a("revision")))))
		.to_owned();
	let superseded = {
		let mut query = row_run();
		query
			.and_where(
				Expr::col((a("r"), a("revision")))
					.gt(Expr::col((a("run_activations"), a("run_revision")))),
			)
			.and_where(Expr::exists(later));
		query
	};
	let disposition = Expr::case()
		.when(Expr::exists(row_run()).not(), Expr::value("run_removed"))
		.when(Expr::exists(terminal.clone()), Expr::value("terminal"))
		.else_result(Expr::value("newer_transition"));
	// Only rows that need settling are locked, a batch per publication tick, so the
	// pass never holds a backlog-sized lock set against workers' obligation locks.
	let mut candidates = due_rows(None);
	candidates
		.cond_where(
			Condition::any()
				.add(Expr::exists(row_run()).not())
				.add(Expr::exists(terminal.clone()))
				.add(Expr::exists(superseded)),
		)
		.order_by(a("generation"), Order::Asc)
		.limit(SETTLE_BATCH);
	let settled = store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			let generations: Vec<i64> = crate::database::lock_order::scalar_all(
				tx.as_mut(),
				crate::database::lock_order::LockResource::RunActivations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				candidates,
			)
			.await?;
			if generations.is_empty() {
				return Ok(0);
			}
			let (sql, values) = Query::update()
				.table(a("run_activations"))
				.value(a("state"), "settled")
				.value(a("due_at"), None::<chrono::DateTime<chrono::Utc>>)
				.value_expr(a("disposition"), disposition)
				.and_where(Expr::col("generation").is_in(generations))
				.build(PostgresQueryBuilder);
			Ok(tx
				.execute(&sql, convert_values(values))
				.await?
				.rows_affected)
		})
		.await?;
	if settled > 0 {
		metrics::counter!("aidash_activation_settled_before_publish_total").increment(settled);
	}
	Ok(())
}

/// Deterministically ordered batch of due `claimed` obligations to refresh.
fn claimed_refresh_query() -> reinhardt::query::SelectStatement {
	let mut claimed = due_rows(Some("claimed"));
	claimed
		.order_by(a("due_at"), Order::Asc)
		.order_by(a("generation"), Order::Asc)
		.limit(64);
	claimed
}

pub(super) async fn publish_batch(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	token: Uuid,
	position: Option<StreamPosition>,
) -> Result<Vec<Obligation>> {
	let no_time = || Expr::value(None::<chrono::DateTime<chrono::Utc>>);
	// Correlated owner checks preserve heartbeat postponement and supersession.
	let owner = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("task_executions"), a("r"))
		.and_where(Expr::col((a("r"), a("id"))).equals((a("run_activations"), a("run_id"))))
		.and_where(
			Expr::col((a("r"), a("lease_owner"))).equals((a("run_activations"), a("lease_token"))),
		)
		.to_owned();
	let mut live = owner.clone();
	live.and_where(crate::apps::execution::models::RunLease::live("r"));
	let state = Expr::case()
		.when(
			Expr::exists(owner),
			Expr::case()
				.when(Expr::exists(live), Expr::value("claimed"))
				.else_result(Expr::value("pending")),
		)
		.else_result(Expr::value("settled"));
	let lease_until = Query::select()
		.column((a("run_leases"), a("until")))
		.from(a("run_leases"))
		.and_where(Expr::col((a("run_leases"), a("run_id"))).equals((a("r"), a("id"))))
		.to_owned();
	let deadline = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"GREATEST".into_iden(),
			vec![
				Expr::current_timestamp().into(),
				Expr::subquery(lease_until).into(),
			],
		))
		.from_as(a("task_executions"), a("r"))
		.and_where(Expr::col((a("r"), a("id"))).equals((a("run_activations"), a("run_id"))))
		.and_where(
			Expr::col((a("r"), a("lease_owner"))).equals((a("run_activations"), a("lease_token"))),
		)
		.to_owned();
	store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			let generations: Vec<i64> = crate::database::lock_order::scalar_all(
				tx.as_mut(),
				crate::database::lock_order::LockResource::RunActivations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				claimed_refresh_query(),
			)
			.await?;
			if !generations.is_empty() {
				let (sql, values) = Query::update()
					.table(a("run_activations"))
					.value_expr(a("state"), state)
					.value_expr(a("due_at"), SimpleExpr::SubQuery(None, Box::new(deadline)))
					.value_expr(
						a("publication_epoch"),
						Expr::col("publication_epoch").add(Expr::value(1_i64)),
					)
					.value_expr(a("published_at"), no_time())
					.value(a("published_seq"), None::<i64>)
					.value_expr(a("published_stream"), no_time())
					.and_where(Expr::col("generation").is_in(generations))
					.build(PostgresQueryBuilder);
				tx.execute(&sql, convert_values(values)).await?;
			}
			Ok(())
		})
		.await?;
	settle_due(outside, store).await?;
	// A due row gets a message only while it has none in the stream: it was never
	// published in its current epoch, or the stream no longer holds its message.
	let mut needs_message = Condition::any().add(
		Condition::all()
			.add(Expr::col("due_at").lte(Expr::current_timestamp()))
			.add(Expr::col("published_at").is_null()),
	);
	if let Some(position) = position {
		let first = i64::try_from(position.first_sequence).unwrap_or(i64::MAX);
		let created = crate::database::postgres_timestamp(position.created);
		// A message is gone when it went to an older stream than the one this
		// publisher sees, or to the same stream below its first sequence. A message
		// recorded against a newer stream than this publisher's possibly stale view
		// is left alone, so publishers with different views never replace each
		// other's messages back and forth. This assumes a recreated stream reports a
		// later creation time; if broker clock skew breaks that, the row is left to
		// database recovery rather than republished.
		needs_message = needs_message.add(
			Condition::all()
				.add(Expr::col("state").eq(Expr::value("pending")))
				.add(Expr::col("published_at").is_not_null())
				.add(
					Condition::any()
						.add(Expr::col("published_seq").is_null())
						.add(Expr::col("published_stream").is_null())
						.add(Expr::col("published_stream").lt(Expr::value(created)))
						.add(
							Condition::all()
								.add(Expr::col("published_stream").eq(Expr::value(created)))
								.add(Expr::col("published_seq").lt(Expr::value(first))),
						),
				),
		);
	}
	let candidates = Query::select()
		.column(a("generation"))
		.from(a("run_activations"))
		.and_where(Expr::col("state").is_in(["pending", "deferred"]))
		.cond_where(
			Condition::any()
				.add(Expr::col("publish_until").is_null())
				.add(Expr::col("publish_until").lte(Expr::current_timestamp())),
		)
		.cond_where(needs_message)
		.order_by(a("due_at"), Order::Asc)
		.order_by(a("generation"), Order::Asc)
		.limit(64)
		.to_owned();
	store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			let generations: Vec<i64> = crate::database::lock_order::scalar_all(
				tx.as_mut(),
				crate::database::lock_order::LockResource::RunActivations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				Some(crate::database::lock_order::NonBlocking::SkipLocked),
				candidates,
			)
			.await?;
			if generations.is_empty() {
				return Ok(Vec::new());
			}
			let (sql, values) = Query::update()
				.table(a("run_activations"))
				.value(a("state"), "pending")
				// A new epoch gives a replacement message a new `Nats-Msg-Id`; an unconfirmed
				// publish keeps its epoch so that a retry is deduplicated.
				.value_expr(
					a("publication_epoch"),
					Expr::col("publication_epoch").add(
						Expr::case()
							.when(Expr::col("published_at").is_null(), Expr::value(0_i64))
							.else_result(Expr::value(1_i64)),
					),
				)
				.value_expr(a("published_at"), no_time())
				.value(a("published_seq"), None::<i64>)
				.value_expr(a("published_stream"), no_time())
				.value(a("publish_token"), token)
				.value_expr(a("publish_until"), crate::database::lease_deadline(5))
				.and_where(Expr::col("generation").is_in(generations))
				.returning_all()
				.build(PostgresQueryBuilder);
			Ok(tx.fetch_all(&sql, convert_values(values)).await?)
		})
		.await?
		.into_iter()
		.map(|row| obligation(QueryRow::from_backend_row(row).data))
		.collect()
}

/// Records the row's live message. The row stays out of publication until it is
/// claimed, deferred, or its message is gone from the stream (#1203).
pub(super) async fn published(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	row: &Obligation,
	token: Uuid,
	sequence: u64,
	stream: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(a("run_activations"))
		.value_expr(a("published_at"), Expr::current_timestamp())
		.value(
			a("published_seq"),
			i64::try_from(sequence).unwrap_or(i64::MAX),
		)
		.value(
			a("published_stream"),
			stream.map(crate::database::postgres_timestamp),
		)
		.value_expr(
			a("publish_until"),
			Expr::value(None::<chrono::DateTime<chrono::Utc>>),
		)
		.and_where(Expr::col("id").eq(Expr::value(row.id)))
		.and_where(Expr::col("state").eq(Expr::value("pending")))
		.and_where(Expr::col("publication_epoch").eq(Expr::value(row.publication_epoch)))
		.and_where(Expr::col("publish_token").eq(Expr::value(token)))
		.build(PostgresQueryBuilder);
	store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			Ok(tx.execute(&sql, convert_values(values)).await?)
		})
		.await?;
	Ok(())
}

/// Phase 1 `READ ONLY` discovery pass (ADR 0257): opens a read-only snapshot,
/// discovers due `(run_id, revision)` refs (or earliest future wake instant), and
/// closes the read-only transaction before returning.
pub(super) async fn discover_batch(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	seconds: i32,
	position: &mut RecoveryPosition,
) -> Result<aidash_application::ports::activation::DiscoveryBatch> {
	let holds_recoveries = store.recovery_cursors.outage.holds_recoveries(seconds);
	let after = *position;
	let batch = sweep::bounded(store.pool.read_only_with(outside, &CLAIM, async |ro| {
		let mut discovery = super::scheduling::Discovery {
			tx: ro,
			capabilities: aidash_domain::run_state::PersistedCapability::supported(),
			holds_recoveries,
		};
		Ok(aidash_application::activation::discover(
			&mut discovery,
			store.deployment.as_str(),
			after.cursor,
			after.round,
		)
		.await?)
	}))
	.await?;
	if batch.false_positives > 0 {
		metrics::counter!("aidash_activation_discovery_false_positives_total")
			.increment(batch.false_positives);
	}
	*position = RecoveryPosition {
		cursor: batch.next_cursor,
		// Only an exhausted scan ends the round. A claim can rewind this
		// cursor to the front while there are still untried candidates.
		round: batch.next_cursor.map(|_| batch.round),
	};
	Ok(batch)
}

/// What one candidate's claim transaction did.
enum Tried {
	Claimed(Box<Run>, Option<Uuid>),
	/// Repaired, busy, changed or no longer due.
	UsedUp,
}

/// Tries one candidate in its own short transaction. Every statement of the
/// attempt, including the claim record and the commit, belongs to the candidate,
/// so a busy row anywhere in it ends this attempt and not the pass.
async fn try_candidate(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	candidate: CandidateRef,
	token: Uuid,
	seconds: i32,
	record: bool,
) -> Result<Tried> {
	let holds_recoveries = store.recovery_cursors.outage.holds_recoveries(seconds);
	let mut skipped = false;
	let tried = sweep::bounded(store.pool.scoped_with(outside, &CLAIM, async |tx| {
		let attempt = aidash_application::activation::claim_discovered(
			&mut crate::bootstrap::activation_scheduling_scope(tx.as_mut(), holds_recoveries),
			candidate,
			token,
			seconds,
			store.deployment.as_str(),
		)
		.await?;
		let run = match attempt {
			ClaimAttempt::Claimed(run) => run,
			ClaimAttempt::Repaired => return Ok(Tried::UsedUp),
			// Ends the transaction with a rollback; the caller sees `UsedUp`.
			ClaimAttempt::Skipped => {
				skipped = true;
				return Err(Error::Conflict("the candidate is not claimable".into()));
			}
		};
		let activation = if record {
			let id = request_native(tx.as_mut(), run.id).await?;
			record_claim(tx.as_mut(), id, &run, token, seconds, "recovery").await?;
			Some(id)
		} else {
			None
		};
		Ok(Tried::Claimed(run, activation))
	}))
	.await;
	if skipped && outside.is_usable() {
		return Ok(Tried::UsedUp);
	}
	tried
}

/// Claims the first free candidate of a page. `used` counts the candidates it
/// tried, a claimed one included.
#[allow(clippy::too_many_arguments)]
async fn claim_first(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	candidates: &[CandidateRef],
	stage: &'static str,
	token: Uuid,
	seconds: i32,
	record: bool,
	used: &mut usize,
) -> Result<Option<(Box<Run>, Option<Uuid>)>> {
	for (index, candidate) in candidates.iter().enumerate() {
		let tried = try_candidate(outside, store, *candidate, token, seconds, record).await;
		sweep::record(stage, candidate.id, &tried);
		*used = index + 1;
		match tried {
			Ok(Tried::Claimed(run, activation)) => return Ok(Some((run, activation))),
			Ok(Tried::UsedUp) => {}
			Err(error) if sweep::busy(&error) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(None)
}

/// Where the next pass resumes: behind the last candidate this pass used up.
/// Candidates behind a claim were not tried, so the cursor stays before them.
/// `next` is behind the whole page, once no candidate of it is left.
fn resume_after<C>(
	candidates: &[CandidateRef],
	used: usize,
	start: Option<C>,
	next: Option<C>,
	position: impl Fn(&CandidateRef) -> C,
) -> Option<C> {
	if used >= candidates.len() {
		return next;
	}
	candidates[..used].last().map(position).or(start)
}

/// What one recovery pass found.
pub(crate) enum RecoveryPass {
	Claimed(Box<Run>, Option<Uuid>),
	Idle {
		now: chrono::DateTime<chrono::Utc>,
		deadlines: WakeDeadlines,
		unclaimable_due: bool,
	},
}

/// One recovery pass (ADR 0257): discovers a page without locks, then tries its
/// candidates one short transaction at a time. When every candidate of a page was
/// busy or had changed, it looks ahead as far as discovery does on a page with
/// nothing due. `record` also writes the claim's activation obligation.
pub(crate) async fn recovery_pass(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	token: Uuid,
	seconds: i32,
	record: bool,
) -> Result<RecoveryPass> {
	let mut unclaimable_due = false;
	let mut lookahead = 0;
	loop {
		// Never hold the shared cursor while a transaction is open or awaited. Two
		// slots that read the same position try the same page in the same order.
		let start = *store.recovery_cursors.execution.lock().await;
		let mut next = start;
		let batch = discover_batch(outside, store, seconds, &mut next).await?;
		let mut used = 0;
		let claimed = claim_first(
			outside,
			store,
			&batch.candidates,
			"activation_recovery",
			token,
			seconds,
			record,
			&mut used,
		)
		.await;
		// The fair order ranks Runs that may still be claimed, so a cursor on the
		// Run claimed here would lose its rank and send the next pass to the front.
		if matches!(claimed, Ok(Some(_))) && used < batch.candidates.len() {
			used -= 1;
		}
		*store.recovery_cursors.execution.lock().await = RecoveryPosition {
			cursor: resume_after(
				&batch.candidates,
				used,
				// A new round began at the front, so the old position does
				// not belong to it.
				start.cursor.filter(|_| start.round == next.round),
				next.cursor,
				|candidate| (candidate.updated_at, candidate.id),
			),
			round: next.round,
		};
		if let Some((run, activation)) = claimed? {
			return Ok(RecoveryPass::Claimed(run, activation));
		}
		unclaimable_due |= !batch.candidates.is_empty();
		// A resumed pass may have skipped Runs that changed during its round,
		// even when it started at the front. Give them the same bounded retry.
		let untried = batch.more || start.cursor.is_some() || start.round.is_some();
		if batch.candidates.is_empty()
			|| !untried
			|| lookahead >= aidash_application::activation::DISCOVERY_LOOKAHEAD_PAGES
		{
			return Ok(RecoveryPass::Idle {
				now: batch.now,
				deadlines: batch.deadlines,
				unclaimable_due,
			});
		}
		lookahead += 1;
	}
}

pub(super) async fn recover_outcome(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	seconds: i32,
) -> Result<RecoveryOutcome> {
	let _pass = sweep::Pass::start("activation_recovery");
	let token = Uuid::new_v4();
	match recovery_pass(outside, store, token, seconds, true).await {
		Ok(RecoveryPass::Claimed(run, activation)) => {
			metrics::counter!("aidash_activation_claims_total", "source" => "recovery")
				.increment(1);
			tracing::info!(run_id=%run.id, activation_id=?activation, worker_pid=std::process::id(), "recovery lease committed");
			Ok(RecoveryOutcome::Claimed(run, token))
		}
		Ok(RecoveryPass::Idle {
			now,
			deadlines,
			unclaimable_due,
		}) => Ok(RecoveryOutcome::Idle {
			now,
			deadlines,
			unclaimable_due,
		}),
		// Discovery itself was refused, so no candidate is known to be free.
		Err(error) if sweep::busy(&error) => {
			let subject = store
				.recovery_cursors
				.execution
				.lock()
				.await
				.cursor
				.map(|(_, id)| id)
				.unwrap_or_default();
			sweep::observe("activation_recovery", subject, true);
			Ok(RecoveryOutcome::Idle {
				now: chrono::Utc::now(),
				deadlines: WakeDeadlines::default(),
				unclaimable_due: true,
			})
		}
		Err(error) => Err(error),
	}
}

/// One page of the independent-cursor safety-net `WAITING` audit (ADR 0257 §2.4).
/// Phase 1 reads one unlocked PK-ordered page in a `READ ONLY` transaction; Phase 2
/// claims any overlooked due Run through the normal single-candidate boundary. The
/// walk is complete only when the cursor has passed the last `WAITING` Run.
pub(super) async fn audit_waiting(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	seconds: i32,
) -> Result<AuditPass> {
	let _pass = sweep::Pass::start("activation_waiting_audit");
	let start = *store.recovery_cursors.waiting_audit.lock().await;
	let result = sweep::bounded(store.pool.read_only_with(outside, &CLAIM, async |ro| {
		let mut discovery = super::scheduling::Discovery {
			tx: ro,
			capabilities: aidash_domain::run_state::PersistedCapability::supported(),
			holds_recoveries: store.recovery_cursors.outage.holds_recoveries(seconds),
		};
		Ok(aidash_application::activation::audit_waiting(
			&mut discovery,
			store.deployment.as_str(),
			start,
		)
		.await?)
	}))
	.await;
	let batch = match result {
		Ok(batch) => batch,
		Err(error) if sweep::busy(&error) => {
			sweep::observe("activation_waiting_audit", start.unwrap_or_default(), true);
			return Ok(AuditPass {
				claimed: None,
				complete: false,
			});
		}
		Err(error) => return Err(error),
	};
	metrics::counter!("aidash_activation_audit_scanned_total").increment(batch.scanned);
	let token = Uuid::new_v4();
	let mut used = 0;
	let claimed = claim_first(
		outside,
		store,
		&batch.candidates,
		"activation_waiting_audit",
		token,
		seconds,
		true,
		&mut used,
	)
	.await;
	// Candidates behind a claim come up again in the next pass, which counts them.
	let tried = &batch.candidates[..used];
	metrics::counter!("aidash_activation_audit_due_total").increment(tried.len() as u64);
	let missed = tried
		.iter()
		.filter(|candidate| batch.missed.contains(&candidate.id))
		.count();
	if missed > 0 {
		metrics::counter!("aidash_activation_audit_missed_due_total").increment(missed as u64);
	}
	// This order is the primary key's, so the cursor may rest on the claimed Run.
	let position = resume_after(&batch.candidates, used, start, batch.next_cursor, |c| c.id);
	*store.recovery_cursors.waiting_audit.lock().await = position;
	let complete = position.is_none() && used >= batch.candidates.len();
	let Some((run, activation)) = claimed? else {
		return Ok(AuditPass {
			claimed: None,
			complete,
		});
	};
	metrics::counter!("aidash_activation_claims_total", "source" => "recovery").increment(1);
	tracing::warn!(
		run_id=%run.id,
		activation_id=?activation,
		worker_pid=std::process::id(),
		"safety-net WAITING audit recovered a due Run"
	);
	Ok(AuditPass {
		claimed: Some((*run, token)),
		complete,
	})
}

pub(super) async fn observe(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let (sql, values) = Query::select()
		.expr_as(
			Func::count(Expr::col(reinhardt::query::ColumnRef::Asterisk).into()),
			a("pending"),
		)
		.expr_as(
			Func::coalesce(vec![
				SimpleExpr::FunctionCall(
					"date_part".into_iden(),
					vec![
						Expr::value("epoch").into(),
						Expr::current_timestamp().sub(Func::min(Expr::col("due_at").into())),
					],
				),
				Expr::value(0_f64).into(),
			]),
			a("age"),
		)
		.from(a("run_activations"))
		.and_where(Expr::col("state").ne(Expr::value("settled")))
		.and_where(Expr::col("due_at").lte(Expr::current_timestamp()))
		.build(PostgresQueryBuilder);
	let row = store
		.pool
		.scoped_with(outside, &CLAIM, async |tx| {
			Ok(tx.fetch_one(&sql, convert_values(values)).await?)
		})
		.await?;
	let pending: i64 = row.get("pending").map_err(FrameworkError::from)?;
	let age: f64 = row.get("age").map_err(FrameworkError::from)?;
	metrics::gauge!("aidash_activation_due_obligations").set(pending as f64);
	metrics::gauge!("aidash_activation_oldest_due_seconds").set(age.max(0.));
	Ok(())
}

#[cfg(test)]
#[path = "durable/tests.rs"]
mod tests;
