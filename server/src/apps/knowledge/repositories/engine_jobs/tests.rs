use super::{ERROR_DETAIL_BYTES, error_detail, settle_while_claimed, settled};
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

/// #2079: concurrent `engine_jobs::sweep` workers must run on isolated Tokio
/// tasks so one job's open transaction never triggers ADR 0224 in another.
#[tokio::test]
async fn sweep_dispatch_isolates_concurrent_jobs_from_open_transactions() {
	use std::cell::Cell;
	use std::collections::HashMap;
	use std::sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering::SeqCst},
	};
	use tokio::sync::{Mutex as AsyncMutex, oneshot};
	use uuid::Uuid;

	tokio::task_local! {
		static OPEN_LOCAL: Cell<usize>;
	}
	let first = Uuid::new_v4();
	let second = Uuid::new_v4();
	let extra = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
	let mut ids = vec![first, second];
	ids.extend_from_slice(&extra);

	let open_by_task: Arc<Mutex<HashMap<Option<tokio::task::Id>, usize>>> = Default::default();
	let active = Arc::new(AtomicUsize::new(0));
	let peak = Arc::new(AtomicUsize::new(0));
	let peak_for_jobs = Arc::clone(&peak);
	let (entered_tx, entered_rx) = oneshot::channel();
	let (release_tx, release_rx) = oneshot::channel();
	let entered_tx = Arc::new(AsyncMutex::new(Some(entered_tx)));
	let entered_rx = Arc::new(AsyncMutex::new(Some(entered_rx)));
	let release_tx = Arc::new(AsyncMutex::new(Some(release_tx)));
	let release_rx = Arc::new(AsyncMutex::new(Some(release_rx)));
	let parent_task = tokio::task::try_id();

	let outcomes = OPEN_LOCAL
		.scope(Cell::new(0), async move {
			super::process_ids(ids, move |job| {
				let open_by_task = Arc::clone(&open_by_task);
				let active = Arc::clone(&active);
				let peak = Arc::clone(&peak_for_jobs);
				let entered_tx = Arc::clone(&entered_tx);
				let entered_rx = Arc::clone(&entered_rx);
				let release_tx = Arc::clone(&release_tx);
				let release_rx = Arc::clone(&release_rx);
				async move {
					let task_id = tokio::task::try_id();
					let current = active.fetch_add(1, SeqCst) + 1;
					peak.fetch_max(current, SeqCst);
					if job == first {
						*open_by_task.lock().unwrap().entry(task_id).or_default() += 1;
						let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() + 1));
						let _ = entered_tx.lock().await.take().unwrap().send(());
						let release = release_rx.lock().await.take().unwrap();
						tokio::time::timeout(std::time::Duration::from_secs(2), release)
							.await
							.unwrap()
							.unwrap();
						let _ = OPEN_LOCAL.try_with(|c| c.set(c.get() - 1));
						*open_by_task.lock().unwrap().entry(task_id).or_default() -= 1;
					} else if job == second {
						let entered = entered_rx.lock().await.take().unwrap();
						tokio::time::timeout(std::time::Duration::from_secs(2), entered)
							.await
							.unwrap()
							.unwrap();
						let open_local = OPEN_LOCAL.try_with(Cell::get).unwrap_or(0);
						let open_task = open_by_task
							.lock()
							.unwrap()
							.get(&task_id)
							.copied()
							.unwrap_or(0);
						assert!(
							open_local == 0 && open_task == 0,
							"concurrent job saw open transaction (local={open_local}, by_task={open_task})"
						);
						let _ = release_tx.lock().await.take().unwrap().send(());
					} else {
						tokio::task::yield_now().await;
					}
					assert!(
						task_id.is_some() && task_id != parent_task,
						"expected isolated Tokio task (got {task_id:?}, parent={parent_task:?})"
					);
					active.fetch_sub(1, SeqCst);
					Ok(true)
				}
			})
			.await
		})
		.await;

	assert!(peak.load(SeqCst) <= aidash_application::memory::dreaming::PARALLELISM);
	assert_eq!(outcomes.len(), 5);
	assert!(
		outcomes
			.into_iter()
			.all(|outcome| matches!(outcome, Ok(true)))
	);
}
