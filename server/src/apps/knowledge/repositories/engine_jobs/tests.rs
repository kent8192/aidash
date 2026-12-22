use super::{CHANGED_DURING_CALL, ERROR_DETAIL_BYTES, SettlementOutage, error_detail, settled};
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

/// The Run can move while Closing Extraction's model answers: its publication
/// then fails with a conflict that must be retried, not block the job.
#[rstest]
#[case::moved_source("closing Run changed during the model call", CHANGED_DURING_CALL)]
#[case::queue_full(
	crate::semantic::repositories::candidates::QUEUE_FULL,
	crate::semantic::repositories::candidates::QUEUE_FULL
)]
#[case::duty_authority(super::DUTY_AUTHORITY_UNAVAILABLE, super::DUTY_AUTHORITY_UNAVAILABLE)]
fn a_conflict_after_the_model_call_is_a_change_during_it(#[case] met: &str, #[case] kept: &str) {
	let error = super::changed_during_call(uuid::Uuid::nil(), Error::Conflict(met.into()));
	assert!(matches!(error, Error::Conflict(message) if message == kept));
}

fn pool_timeout() -> Error {
	Error::Database(sqlx::Error::PoolTimedOut)
}

/// Settle as `process` does: write until the outage ends.
async fn settle_while_claimed(
	mut write: impl AsyncFnMut() -> crate::Result<()>,
) -> crate::Result<()> {
	let mut outage = SettlementOutage::new();
	while let Err(error) = write().await {
		outage.wait_out(error).await?;
	}
	Ok(())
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
	use crate::apps::knowledge::repositories::fixture;
	use crate::apps::knowledge::services::native_memory as memory;
	use crate::database::native;
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::registry::{EntityRef, bindings::memory_defaults};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use uuid::Uuid;

	// Arrange: a bank with one Unit and a running Observation job.
	let database = database.await;
	let bounds = fixture::bounds();
	let (store, _, thread) = fixture::setup(&database, bounds).await;
	let actor = fixture::administrator(&store).await;
	let provider = EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	let participant = crate::database::run_owner(crate::database::run_root(async |outside| {
		memory::create_participant(
			outside,
			&store,
			&actor,
			thread,
			memory::CreateParticipant {
				agent: fixture::reference("a"),
			},
		)
		.await
	}))
	.await
	.unwrap();
	let bank = participant.bank;
	let unit_id = Uuid::now_v7();
	let mutation = fixture::with_provenance(
		&store,
		fixture::mutation(
			&bank,
			aidash_domain::memory::Change::Add {
				id: unit_id,
				content: fixture::content("fact"),
			},
		),
	)
	.await;
	let (units_written, bank_id, authority, job_id, claim) =
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let units_written = memory::mutate(outside, &store, &actor, mutation)
				.await
				.unwrap();
			let (bank_id, authority, job_id, claim) =
				Lease::scoped(outside, &store, &actor, thread, async |seed_lease| {
					let bank_id = repository::bank_id(seed_lease, &bank, false)
						.await
						.unwrap()
						.unwrap();
					let authority = seed_lease.saved().unwrap();
					let policy = memory::policy(seed_lease, &bank.tenant, &provider)
						.await
						.unwrap();
					let job_id = Uuid::now_v7();
					let claim = Uuid::now_v7();
					let input = Input::Observation {
						source: units_written[0].evidence(),
						origin_run: None,
					};
					super::enqueue(
						seed_lease, &bank, &provider, &policy, job_id, input, "pending", None,
					)
					.await
					.unwrap();
					native::query(
						&Query::update()
							.table(Alias::new("memory_engine_jobs"))
							.value(Alias::new("state"), "running")
							.value(Alias::new("claim"), claim)
							.value(Alias::new("attempts"), 1_i32)
							.and_where(Expr::col("id").eq(Expr::value(job_id)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **seed_lease.tx())
					.await
					.unwrap();
					Ok((bank_id, authority, job_id, claim))
				})
				.await
				.unwrap();
			(units_written, bank_id, authority, job_id, claim)
		}))
		.await;
	let _ = units_written;

	// Act: a writer holds the Thread write lock (`threads` -> `memory_banks`),
	// while a concurrent Observation reader runs `Claimed::with_read()` followed by
	// `units::load` (`memory_banks SHARE`) and `repository::list` (`threads SHARE`).
	let reader_store = store.clone();
	let reader_bank = bank.clone();
	let reader_provider = provider.clone();
	let reader_authority = authority.clone();
	let (reader_tx, reader_rx) = tokio::sync::oneshot::channel();
	let reader_tx = std::sync::Mutex::new(Some(reader_tx));
	crate::database::run_owner(crate::database::run_root(async |outside| {
		Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |writer| {
			repository::lock_thread(writer, thread, true).await.unwrap();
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
					episode: None,
				};
				crate::database::run_owner(crate::database::run_root(async |reader_outside| {
					claimed
						.with_read(reader_outside, async |lease| {
							let loaded = units::load(lease, unit_id, false).await?;
							assert!(loaded.is_some());
							let listed = repository::list(lease, &reader_bank, 32, 32).await?;
							assert_eq!(listed.len(), 1);
							Ok(())
						})
						.await
				}))
				.await
			});
			let _ = reader_tx.lock().unwrap().take().unwrap().send(reader);

			use crate::apps::knowledge::repositories::contention;
			let writer_pid = contention::pid(writer).await;
			contention::waiter(&store, writer_pid).await;
			repository::bump_bank(writer, bank_id).await.unwrap();
			Ok(())
		})
		.await
		.unwrap();
	}))
	.await;
	let reader = reader_rx.await.unwrap();

	// Assert: both transactions complete cleanly with no deadlock.
	tokio::time::timeout(std::time::Duration::from_secs(5), reader)
		.await
		.expect("reader must complete once writer releases the thread lock")
		.unwrap()
		.unwrap();
}
