use super::*;
use rstest::rstest;
use std::sync::atomic::{AtomicU32, Ordering};

#[rstest]
#[tokio::test(start_paused = true)]
async fn waits_out_temporary_failures_until_the_attempt_succeeds() {
	// Arrange
	let attempts = AtomicU32::new(0);

	// Act
	let value = transient("probe", || async {
		match attempts.fetch_add(1, Ordering::Relaxed) {
			0 | 1 => Err(Error::SweepBusy("probe row")),
			_ => Ok(7),
		}
	})
	.await;

	// Assert
	assert_eq!(value.unwrap(), 7);
	assert_eq!(attempts.load(Ordering::Relaxed), 3);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn returns_an_error_that_waiting_cannot_fix_at_once() {
	// Arrange
	let attempts = AtomicU32::new(0);

	// Act
	let result: Result<()> = transient("probe", || async {
		attempts.fetch_add(1, Ordering::Relaxed);
		Err(Error::Invalid("not temporary".into()))
	})
	.await;

	// Assert
	assert!(matches!(result, Err(Error::Invalid(_))));
	assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn spreads_its_waits_below_a_doubling_ceiling() {
	// Arrange
	let attempts = AtomicU32::new(0);
	let started = tokio::time::Instant::now();

	// Act: eight refusals wait at most 50 + 100 + ... + 2000 + 2000 ms.
	transient("probe", || async {
		if attempts.fetch_add(1, Ordering::Relaxed) < 8 {
			Err(Error::SweepBusy("probe row"))
		} else {
			Ok(())
		}
	})
	.await
	.unwrap();

	// Assert
	assert!(
		started.elapsed() <= Duration::from_millis(50 + 100 + 200 + 400 + 800 + 1600 + 2000 + 2000)
	);
}

#[rstest]
fn draws_each_wait_within_its_ceiling() {
	for _ in 0..1000 {
		assert!(jitter(Duration::from_millis(80)) <= Duration::from_millis(80));
	}
}
