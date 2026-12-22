//! Native obligation mutations retain triggers, publication epochs and lease fences.
use super::Result;
use crate::database::sweep;
use crate::{Error, apps::execution::activation::models::RunActivations, store::Store};
use aidash_application::ports::activation::{RecoveryOutcome, StreamPosition, WakeDeadlines};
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
	})
}

fn request_statement(id: Uuid, run_id: Uuid) -> reinhardt::query::InsertStatement {
	let select = Query::select()
		.expr(Expr::value(id))
		.column(a("id"))
		.column(a("revision"))
		.expr(Expr::value("handoff"))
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
		&request_statement(id, run_id).to_string(PostgresQueryBuilder),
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

async fn request_native(tx: &mut dyn TransactionExecutor, run_id: Uuid) -> Result<Uuid> {
	let id = Uuid::new_v4();
	let (sql, values) = request_statement(id, run_id).build(PostgresQueryBuilder);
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
	let mut query = Query::update();
	query
		.table(a("run_activations"))
		.value(a("state"), "claimed")
		.value(a("lease_token"), token)
		.value_expr(a("claimed_at"), Expr::current_timestamp())
		.value_expr(a("due_at"), crate::database::lease_deadline(seconds))
		.value(a("claim_source"), source)
		.value(a("worker_pid"), i64::from(std::process::id()))
		.value(a("disposition"), "lease_committed")
		.and_where(Expr::col("id").eq(Expr::value(id)));
	// Recovery inserts the current revision; notifications replace the earlier one.
	if source == "notification" {
		query.value(a("run_revision"), run.revision);
	}
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(super) async fn quarantine(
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
	{
		let mut tx = claim(store).await?;
		let result = tx.execute(&sql, convert_values(values)).await?;
		tx.commit().await?;
		result
	};
	metrics::counter!("aidash_activation_quarantined_total", "reason" => reason).increment(1);
	Ok(())
}

/// Unlocked Phase 1 query for Runs missing any `run_activations` row.
fn reconcile_candidates_query() -> reinhardt::query::SelectStatement {
	let existing = Query::select()
		.expr(Expr::value(1_i64))
		.from_as(a("run_activations"), a("a"))
		.and_where(Expr::col((a("a"), a("run_id"))).equals((a("task_executions"), a("id"))))
		.to_owned();
	Query::select()
		.column(a("id"))
		.column(a("revision"))
		.column(a("tenant"))
		.from(a("task_executions"))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.and_where(Expr::exists(existing).not())
		.order_by(a("updated_at"), Order::Asc)
		.order_by(a("id"), Order::Asc)
		.limit(aidash_application::activation::RECONCILE_BATCH_SIZE)
		.to_owned()
}

pub(super) async fn reconcile(store: &Store) -> Result<u64> {
	// Phase 1: discover missing obligations in a READ ONLY snapshot so idle or
	// future-waiting Runs never hold bulk `KEY SHARE` locks (ADR 0232).
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = sweep::bounded(store.pool.begin_read_only(&scope)).await?;
	let (sql, values) = reconcile_candidates_query().build(PostgresQueryBuilder);
	let rows = ro.fetch_all(&sql, convert_values(values)).await;
	let _ = ro.rollback().await;
	let rows = rows?;
	let mut affected = 0_u64;
	// Phase 2: lock one candidate Run at a time in a short transaction so we
	// never hold a batch of `KEY SHARE` locks against `lock_run` (`NOWAIT`).
	for row in rows {
		let id: Uuid = row.get("id").map_err(FrameworkError::from)?;
		let rev: i64 = row.get("revision").map_err(FrameworkError::from)?;
		let tenant: String = row.get("tenant").map_err(FrameworkError::from)?;
		let mut tx = sweep::bounded(claim(store)).await?;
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
		let locked: Option<Uuid> = crate::database::lock_order::scalar_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::KeyShare,
			Some(crate::database::lock_order::NonBlocking::SkipLocked),
			single,
		)
		.await?;
		let Some(_) = locked else {
			tx.rollback().await?;
			continue;
		};
		let (insert_sql, insert_values) = Query::insert()
			.into_table(a("run_activations"))
			.columns([a("run_id"), a("run_revision"), a("reason"), a("tenant")])
			.values_panic::<_, reinhardt::query::Value>([
				id.into(),
				rev.into(),
				"reconcile".into(),
				tenant.into(),
			])
			.build(PostgresQueryBuilder);
		affected += tx
			.execute(&insert_sql, convert_values(insert_values))
			.await?
			.rows_affected;
		tx.commit().await?;
	}
	Ok(affected)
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
async fn settle_due(store: &Store) -> Result<()> {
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
	let mut tx = claim(store).await?;
	let generations: Vec<i64> = crate::database::lock_order::scalar_all(
		tx.as_mut(),
		crate::database::lock_order::LockResource::RunActivations,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::SkipLocked),
		candidates,
	)
	.await?;
	let settled = if generations.is_empty() {
		0
	} else {
		let (sql, values) = Query::update()
			.table(a("run_activations"))
			.value(a("state"), "settled")
			.value(a("due_at"), None::<chrono::DateTime<chrono::Utc>>)
			.value_expr(a("disposition"), disposition)
			.and_where(Expr::col("generation").is_in(generations))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values))
			.await?
			.rows_affected
	};
	tx.commit().await?;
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
	let deadline = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"GREATEST".into_iden(),
			vec![
				Expr::current_timestamp().into(),
				Expr::cust(
					"(SELECT run_leases.until FROM run_leases WHERE run_leases.run_id = r.id)",
				)
				.into(),
			],
		))
		.from_as(a("task_executions"), a("r"))
		.and_where(Expr::col((a("r"), a("id"))).equals((a("run_activations"), a("run_id"))))
		.and_where(
			Expr::col((a("r"), a("lease_owner"))).equals((a("run_activations"), a("lease_token"))),
		)
		.to_owned();
	{
		let mut tx = claim(store).await?;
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
		tx.commit().await?;
	};
	settle_due(store).await?;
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
	{
		let mut tx = claim(store).await?;
		let generations: Vec<i64> = crate::database::lock_order::scalar_all(
			tx.as_mut(),
			crate::database::lock_order::LockResource::RunActivations,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::SkipLocked),
			candidates,
		)
		.await?;
		let result = if generations.is_empty() {
			Vec::new()
		} else {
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
			tx.fetch_all(&sql, convert_values(values)).await?
		};
		tx.commit().await?;
		result
	}
	.into_iter()
	.map(|row| obligation(QueryRow::from_backend_row(row).data))
	.collect()
}

/// Records the row's live message. The row stays out of publication until it is
/// claimed, deferred, or its message is gone from the stream (#1203).
pub(super) async fn published(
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
	{
		let mut tx = claim(store).await?;
		let result = tx.execute(&sql, convert_values(values)).await?;
		tx.commit().await?;
		result
	};
	Ok(())
}

/// Activation bookkeeping reaches the Runs of every Tenant.
async fn claim(store: &Store) -> Result<Box<dyn TransactionExecutor>> {
	store
		.pool
		.begin(&TenancyScope::Deployment(
			DeploymentScopeReason::ActivationClaim,
		))
		.await?
		.into_executor()
		.await
}

/// Phase 1 `READ ONLY` discovery pass (ADR 0232): opens a read-only snapshot,
/// discovers due `(run_id, revision)` refs (or earliest future wake instant), and
/// closes the read-only transaction before returning.
pub(super) async fn discover_batch(
	store: &Store,
	seconds: i32,
	cursor: &mut aidash_application::ports::activation::RecoveryCursor,
) -> Result<aidash_application::ports::activation::DiscoveryBatch> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = sweep::bounded(store.pool.begin_read_only(&scope)).await?;
	let holds_recoveries = store.recovery_cursors.outage.holds_recoveries(seconds);
	let result = {
		let mut discovery = super::scheduling::Discovery {
			tx: &mut ro,
			capabilities: aidash_domain::run_state::PersistedCapability::supported(),
			holds_recoveries,
		};
		aidash_application::activation::discover(&mut discovery, store.deployment.as_str(), *cursor)
			.await
	};
	let _ = ro.rollback().await;
	let batch = result?;
	if batch.false_positives > 0 {
		metrics::counter!("aidash_activation_discovery_false_positives_total")
			.increment(batch.false_positives);
	}
	*cursor = batch.next_cursor;
	Ok(batch)
}

pub(super) async fn recover_outcome(store: &Store, seconds: i32) -> Result<RecoveryOutcome> {
	let _pass = sweep::Pass::start("activation_recovery");
	// Never reserve a DB connection while queuing for the shared cursor.
	let mut cursor = store.recovery_cursors.execution.lock().await;
	let batch = discover_batch(store, seconds, &mut cursor).await;
	let subject = cursor.as_ref().map(|(_, id)| *id).unwrap_or_default();
	let batch = match batch {
		Ok(batch) => batch,
		Err(error) => {
			let busy = sweep::busy(&error);
			if busy {
				sweep::observe("activation_recovery", subject, true);
				return Ok(RecoveryOutcome::Idle {
					now: chrono::Utc::now(),
					deadlines: WakeDeadlines::default(),
					unclaimable_due: true,
				});
			}
			return Err(error);
		}
	};
	drop(cursor);
	let had_candidates = !batch.candidates.is_empty();
	let holds_recoveries = store.recovery_cursors.outage.holds_recoveries(seconds);
	for candidate in batch.candidates {
		let mut tx = sweep::bounded(claim(store)).await?;
		let token = Uuid::new_v4();
		let attempt = aidash_application::activation::claim_discovered(
			&mut crate::bootstrap::activation_scheduling_scope(tx.as_mut(), holds_recoveries),
			candidate,
			token,
			seconds,
			store.deployment.as_str(),
		)
		.await;
		let outcome: Result<Option<(Run, Uuid)>> = match attempt {
			Ok(aidash_application::activation::ClaimAttempt::Claimed(run)) => {
				let id = request_native(tx.as_mut(), run.id).await?;
				record_claim(tx.as_mut(), id, &run, token, seconds, "recovery").await?;
				Ok(Some((*run, id)))
			}
			Ok(aidash_application::activation::ClaimAttempt::Repaired) => {
				tx.commit().await?;
				continue;
			}
			Ok(aidash_application::activation::ClaimAttempt::Skipped) => {
				tx.rollback().await?;
				continue;
			}
			Err(error) => Err(error.into()),
		};
		sweep::record("activation_recovery", candidate.id, &outcome);
		if outcome.as_ref().is_err_and(sweep::busy) {
			tx.rollback().await?;
			continue;
		}
		let Some((run, id)) = outcome? else {
			tx.rollback().await?;
			continue;
		};
		tx.commit().await?;
		metrics::counter!("aidash_activation_claims_total", "source" => "recovery").increment(1);
		tracing::info!(run_id=%run.id, activation_id=%id, worker_pid=std::process::id(), "recovery lease committed");
		return Ok(RecoveryOutcome::Claimed(Box::new(run), token));
	}
	Ok(RecoveryOutcome::Idle {
		now: batch.now,
		deadlines: batch.deadlines,
		unclaimable_due: had_candidates,
	})
}

/// Independent-cursor 60-second safety-net full `WAITING` audit scan (ADR 0232 §2.4).
/// Phase 1 reads one unlocked PK-ordered page in a `READ ONLY` transaction; Phase 2
/// claims any overlooked due Run through the normal single-candidate boundary.
pub(super) async fn audit_waiting(store: &Store, seconds: i32) -> Result<Option<(Run, Uuid)>> {
	let _pass = sweep::Pass::start("activation_waiting_audit");
	let mut cursor = store.recovery_cursors.waiting_audit.lock().await;
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = sweep::bounded(store.pool.begin_read_only(&scope)).await?;
	let holds_recoveries = store.recovery_cursors.outage.holds_recoveries(seconds);
	let result = {
		let mut discovery = super::scheduling::Discovery {
			tx: &mut ro,
			capabilities: aidash_domain::run_state::PersistedCapability::supported(),
			holds_recoveries,
		};
		aidash_application::activation::audit_waiting(
			&mut discovery,
			store.deployment.as_str(),
			*cursor,
		)
		.await
	};
	let _ = ro.rollback().await;
	let subject = cursor.unwrap_or_default();
	let batch = match result.map_err(Error::from) {
		Ok(batch) => batch,
		Err(error) => {
			if sweep::busy(&error) {
				sweep::observe("activation_waiting_audit", subject, true);
				return Ok(None);
			}
			return Err(error);
		}
	};
	*cursor = batch.next_cursor;
	drop(cursor);
	metrics::counter!("aidash_activation_audit_scanned_total").increment(batch.scanned);
	if batch.missed_due > 0 {
		metrics::counter!("aidash_activation_audit_missed_due_total").increment(batch.missed_due);
	}
	for candidate in batch.candidates {
		let mut tx = sweep::bounded(claim(store)).await?;
		let token = Uuid::new_v4();
		let attempt = aidash_application::activation::claim_discovered(
			&mut crate::bootstrap::activation_scheduling_scope(tx.as_mut(), holds_recoveries),
			candidate,
			token,
			seconds,
			store.deployment.as_str(),
		)
		.await;
		let outcome: Result<Option<(Run, Uuid)>> = match attempt {
			Ok(aidash_application::activation::ClaimAttempt::Claimed(run)) => {
				let id = request_native(tx.as_mut(), run.id).await?;
				record_claim(tx.as_mut(), id, &run, token, seconds, "recovery").await?;
				Ok(Some((*run, id)))
			}
			Ok(aidash_application::activation::ClaimAttempt::Repaired) => {
				tx.commit().await?;
				continue;
			}
			Ok(aidash_application::activation::ClaimAttempt::Skipped) => {
				tx.rollback().await?;
				continue;
			}
			Err(error) => Err(error.into()),
		};
		sweep::record("activation_waiting_audit", candidate.id, &outcome);
		if outcome.as_ref().is_err_and(sweep::busy) {
			tx.rollback().await?;
			continue;
		}
		let Some((run, id)) = outcome? else {
			tx.rollback().await?;
			continue;
		};
		tx.commit().await?;
		metrics::counter!("aidash_activation_claims_total", "source" => "recovery").increment(1);
		tracing::warn!(
			run_id=%run.id,
			activation_id=%id,
			worker_pid=std::process::id(),
			"safety-net WAITING audit recovered missed due Run"
		);
		return Ok(Some((run, token)));
	}
	Ok(None)
}

pub(super) async fn observe(store: &Store) -> Result<()> {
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
	let row = {
		let mut tx = claim(store).await?;
		let result = tx.fetch_one(&sql, convert_values(values)).await?;
		tx.commit().await?;
		result
	};
	let pending: i64 = row.get("pending").map_err(FrameworkError::from)?;
	let age: f64 = row.get("age").map_err(FrameworkError::from)?;
	metrics::gauge!("aidash_activation_due_obligations").set(pending as f64);
	metrics::gauge!("aidash_activation_oldest_due_seconds").set(age.max(0.));
	Ok(())
}

#[cfg(test)]
#[path = "durable/tests.rs"]
mod tests;
