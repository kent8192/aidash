use super::*;
use rstest::rstest;
use std::sync::atomic::{AtomicU32, Ordering};

/// Drives [`Waits`] as its callers do.
async fn until<T>(
	what: &'static str,
	retryable: impl Fn(&Error) -> bool,
	mut attempt: impl AsyncFnMut() -> Result<T>,
) -> Result<T> {
	let mut waits = Waits::begin(what);
	loop {
		match attempt().await {
			Ok(value) => return Ok(value),
			Err(error) if retryable(&error) => waits.refused(&error).await,
			Err(error) => return Err(error),
		}
	}
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn waits_out_temporary_failures_until_the_attempt_succeeds() {
	// Arrange
	let attempts = AtomicU32::new(0);

	// Act
	let value = until("probe", transient_error, || async {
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
	let result: Result<()> = until("probe", transient_error, || async {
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
	until("probe", transient_error, || async {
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

#[rstest]
#[tokio::test(start_paused = true)]
async fn transient_bounded_recovers_and_stops_at_max_attempts_or_non_transient() {
	let policy = Bounded {
		max_attempts: 4,
		first: Duration::from_millis(25),
		cap: Duration::from_millis(100),
		budget: Duration::from_millis(200),
	};

	let attempts = AtomicU32::new(0);
	let value = transient_bounded("recover", policy, |_| async {
		match attempts.fetch_add(1, Ordering::Relaxed) {
			0 | 1 => Err(Error::SweepBusy("busy row")),
			_ => Ok(11),
		}
	})
	.await
	.unwrap();
	assert_eq!(value, 11);
	assert_eq!(attempts.load(Ordering::Relaxed), 3);

	let attempts = AtomicU32::new(0);
	let started = tokio::time::Instant::now();
	let err = transient_bounded::<(), _, _>("exhaust", policy, |_| async {
		attempts.fetch_add(1, Ordering::Relaxed);
		Err(Error::SweepBusy("busy row"))
	})
	.await
	.unwrap_err();
	assert!(matches!(err, Error::SweepBusy("busy row")));
	assert_eq!(attempts.load(Ordering::Relaxed), 4);
	// Equal jitter across 25, 50, and 100 ms waits at least 87 ms and at most 175 ms.
	assert!(started.elapsed() >= Duration::from_millis(87));
	assert!(started.elapsed() <= Duration::from_millis(175));

	let attempts = AtomicU32::new(0);
	let err = transient_bounded::<(), _, _>("fatal", policy, |_| async {
		attempts.fetch_add(1, Ordering::Relaxed);
		Err(Error::Invalid("not temporary".into()))
	})
	.await
	.unwrap_err();
	assert!(matches!(err, Error::Invalid(_)));
	assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn transient_bounded_stops_once_budget_is_spent() {
	let policy = Bounded {
		max_attempts: 4,
		first: Duration::from_millis(25),
		cap: Duration::from_millis(100),
		budget: Duration::from_millis(200),
	};
	let attempts = &AtomicU32::new(0);
	let err = transient_bounded::<(), _, _>("budget", policy, |deadline| async move {
		assert_eq!(
			deadline - tokio::time::Instant::now(),
			Duration::from_millis(200)
		);
		attempts.fetch_add(1, Ordering::Relaxed);
		tokio::time::sleep(Duration::from_millis(199)).await;
		Err(Error::SweepBusy("busy row"))
	})
	.await
	.unwrap_err();
	assert!(matches!(err, Error::SweepBusy("busy row")));
	assert_eq!(attempts.load(Ordering::Relaxed), 1);
}
