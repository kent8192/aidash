use super::{CHANGED_DURING_CALL, ERROR_DETAIL_BYTES, error_detail, settle_while_claimed, settled};
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::{Error, semantic::remote::Failure};
use rstest::rstest;

#[rstest]
#[case::outage(Err(Error::RemoteSemantic(Failure::Unavailable)), false, ("pending", Some("engine_unavailable"), true))]
#[case::final_outage(Err(Error::RemoteSemantic(Failure::Unavailable)), true, ("failed", Some("engine_unavailable"), true))]
#[case::live_model_attempt(Err(Error::RemoteSemantic(Failure::Pending)), true, ("pending", Some("model_call_pending"), false))]
#[case::spent_ledger(Err(Error::RemoteSemantic(Failure::RetriesExhausted)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
#[case::durable_budget(Err(Error::RemoteSemantic(Failure::DurableMemoryBudget)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
#[case::queue_full(Err(Error::Conflict(crate::semantic::repositories::candidates::QUEUE_FULL.into())), true, ("pending", Some("candidate_queue_full"), false))]
#[case::complete(Ok(()), false, ("complete", None, true))]
#[case::budget_at_hard_limit(Err(Error::BudgetExhausted { stop: true, message: "Budget".into() }), true, ("pending", Some("budget_exhausted"), false))]
// ADR 0224: a source that moved during the provider call is retried, not
// blocked; the next attempt replays the recorded answer. On the last
// attempt it blocks, as a change found before the call does.
#[case::changed_during_call(Err(Error::Conflict(CHANGED_DURING_CALL.into())), false, ("pending", Some("sources_changed_during_call"), true))]
#[case::still_changing_on_the_last_attempt(Err(Error::Conflict(CHANGED_DURING_CALL.into())), true, ("blocked", Some("authority_or_source_changed"), true))]
#[case::other_conflict(Err(Error::Conflict("question source changed".into())), false, ("blocked", Some("authority_or_source_changed"), true))]
fn a_live_model_attempt_waits_without_consuming_a_job_attempt(
	#[case] outcome: crate::Result<()>,
	#[case] last: bool,
	#[case] expected: (&str, Option<&str>, bool),
) {
	// Act
	let actual = settled(&outcome, last);
	// Assert
	assert_eq!(actual, expected);
}

fn pool_timeout() -> Error {
	Error::Database(sqlx::Error::PoolTimedOut)
}

/// #728: an outage that ends before the claim expires leaves the claim's attempt to be restored.
#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_waits_out_an_outage_instead_of_leaving_the_claim_attempt_spent() {
	// Arrange
	let writes = std::cell::Cell::new(0);
	let writes = &writes;
	// Act
	let result = settle_while_claimed(|| async move {
		writes.set(writes.get() + 1);
		if writes.get() < 4 {
			Err(pool_timeout())
		} else {
			Ok(())
		}
	})
	.await;
	// Assert
	result.unwrap();
	assert_eq!(writes.get(), 4);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_does_not_repeat_a_failure_that_is_not_the_database() {
	// Arrange
	let writes = std::cell::Cell::new(0);
	let writes = &writes;
	// Act
	let result = settle_while_claimed(|| async move {
		writes.set(writes.get() + 1);
		Err(Error::Conflict("engine claim was replaced".into()))
	})
	.await;
	// Assert
	assert!(matches!(result, Err(Error::Conflict(_))));
	assert_eq!(writes.get(), 1);
}

/// An outage past expiry does not stop settlement when the database recovers.
#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_succeeds_after_the_claim_expires() {
	// Arrange
	let started = tokio::time::Instant::now();
	let expires = started + std::time::Duration::from_secs(30);
	// Act
	let result = settle_while_claimed(|| async {
		if tokio::time::Instant::now() < expires {
			Err(pool_timeout())
		} else {
			Ok(())
		}
	})
	.await;
	// Assert
	result.unwrap();
	let waited = started.elapsed();
	assert!(waited >= std::time::Duration::from_secs(30), "{waited:?}");
	assert!(waited < std::time::Duration::from_secs(36), "{waited:?}");
}

/// #1163: a failed job keeps the reason its fixed `last_error` code hides.
#[rstest]
#[case::short("derived memory must be unverified".to_owned())]
#[case::multibyte_over_the_cap("記".repeat(ERROR_DETAIL_BYTES))]
fn the_error_detail_keeps_the_reason_within_its_byte_cap(#[case] message: String) {
	// Arrange
	let error = Error::Invalid(message.clone());

	// Act
	let detail = error_detail(&error);

	// Assert
	assert!(detail.len() <= ERROR_DETAIL_BYTES, "{} bytes", detail.len());
	let full = error.to_string();
	assert!(full.starts_with(&detail));
	if full.len() <= ERROR_DETAIL_BYTES {
		assert_eq!(detail, full);
	} else {
		// Cut on a character boundary, as close to the cap as UTF-8 allows.
		assert!(detail.len() > ERROR_DETAIL_BYTES - '記'.len_utf8());
	}
}

/// #1932: `Claimed::read` locks the Thread for share before loading a Unit's
/// `memory_banks` row, so concurrent Observation reads (`units::load` followed
/// by `repository::list`) cannot deadlock with a memory writer (`threads` ->
/// `bump_bank`).
#[rstest]
#[tokio::test]
async fn claimed_read_locks_thread_before_bank_avoiding_writer_deadlock(
	#[future] database: DatabaseFixture,
) {
	use super::{Claimed, Input, repository, units};
	use crate::apps::knowledge::repositories::access::Lease;
	use crate::apps::knowledge::services::native_memory as memory;
	use crate::database::native;
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::memory::{Bounds, Evidence};
	use aidash_domain::registry::{EntityRef, bindings::memory_defaults};
	use chrono::Utc;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use uuid::Uuid;

	// Arrange: a bank with one Unit and a running Observation job.
	let database = database.await;
	let bounds = Bounds::default();
	let (store, _, thread) =
		crate::apps::knowledge::repositories::fixture::setup(&database, bounds).await;
	let actor = crate::apps::knowledge::repositories::fixture::administrator(&store).await;
	let provider = EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: crate::apps::knowledge::repositories::fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let unit_id = Uuid::now_v7();
	let mutation = crate::apps::knowledge::repositories::fixture::with_provenance(
		&store,
		crate::apps::knowledge::repositories::fixture::mutation(
			&bank,
			aidash_domain::memory::Change::Add {
				id: unit_id,
				content: crate::apps::knowledge::repositories::fixture::content("fact"),
			},
		),
	)
	.await;
	let units_written = memory::mutate(&store, &actor, mutation).await.unwrap();
	let source = units_written[0].evidence();
	let bank_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("participant_id").eq(Expr::value(bank.participant.unwrap())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let job_id = Uuid::now_v7();
	let claim = Uuid::now_v7();
	let now = Utc::now();
	let mut seed_lease = Lease::for_actor(&store, &actor, thread).await.unwrap();
	let authority = seed_lease.saved().unwrap();
	let input = Input::Observation {
		source: Evidence::Unit {
			bank: bank.clone(),
			id: unit_id,
			revision: match source {
				Evidence::Unit { revision, .. } => revision,
				_ => 1,
			},
		},
	};
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_engine_jobs"))
			.columns(
				[
					"id",
					"bank_id",
					"provider_id",
					"provider_version",
					"kind",
					"input",
					"authority",
					"state",
					"attempts",
					"claim",
					"next_attempt",
					"created_at",
					"updated_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(job_id))
					.expr(Expr::value(bank_id))
					.expr(Expr::value(&provider.id))
					.expr(Expr::value(&provider.version))
					.expr(Expr::value(input.kind()))
					.expr(Expr::value(serde_json::to_value(&input).unwrap()))
					.expr(Expr::value(authority.clone()))
					.expr(Expr::value("running"))
					.expr(Expr::value(1_i32))
					.expr(Expr::value(claim))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **seed_lease.tx())
	.await
	.unwrap();
	seed_lease.finish(Ok::<(), Error>(())).await.unwrap();

	// Act: a writer holds the Thread write lock (`threads` -> `memory_banks`),
	// while a concurrent Observation reader runs `Claimed::read()` followed by
	// `units::load` (`memory_banks SHARE`) and `repository::list` (`threads SHARE`).
	let mut writer = Lease::within(&store, &TEST_FIXTURE).await.unwrap();
	repository::lock_thread(&mut writer, thread, true)
		.await
		.unwrap();

	let reader_store = store.clone();
	let reader_bank = bank.clone();
	let reader_provider = provider.clone();
	let reader_authority = authority.clone();
	let reader = tokio::spawn(async move {
		let claimed = Claimed {
			store: &reader_store,
			bank: &reader_bank,
			provider: &reader_provider,
			id: job_id,
			claim,
			authority: &reader_authority,
			run: None,
			duty: None,
		};
		let mut lease = claimed.read().await?;
		let loaded = units::load(&mut lease, unit_id, false).await?;
		assert!(loaded.is_some());
		let listed = repository::list(&mut lease, &reader_bank, 32, 32).await?;
		assert_eq!(listed.len(), 1);
		lease.finish(Ok::<(), Error>(())).await
	});

	// Give the reader time to reach its first lock; without #1932 it acquires
	// `memory_banks FOR SHARE` and then blocks on `threads FOR SHARE`, causing
	// the writer's `bump_bank` below to trigger a 40P01 deadlock.
	tokio::time::sleep(std::time::Duration::from_millis(150)).await;
	repository::bump_bank(&mut writer, bank_id).await.unwrap();
	writer.finish(Ok::<(), Error>(())).await.unwrap();

	// Assert: both transactions complete cleanly with no deadlock.
	tokio::time::timeout(std::time::Duration::from_secs(5), reader)
		.await
		.expect("reader must complete once writer releases the thread lock")
		.unwrap()
		.unwrap();
}
