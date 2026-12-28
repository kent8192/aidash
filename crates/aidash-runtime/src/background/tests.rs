use super::*;
use aidash_application::Error;
use rstest::rstest;
use std::{
	collections::VecDeque,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
};

fn pool_timeout() -> Error {
	Error::Unavailable("Database error: Pool timed out".into())
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_failed_pass_waits_longer_each_time_up_to_the_cap() {
	// Arrange
	let mut passes = Passes::new("test.backoff", Duration::from_millis(300));
	// Act and assert
	let mut delays = Vec::new();
	for _ in 0..6 {
		passes.run(async { Err::<(), _>(pool_timeout()) }).await;
		delays.push(passes.delay());
	}
	assert!(delays[0] >= Duration::from_millis(600), "{delays:?}");
	assert!(delays[1] >= Duration::from_millis(1200), "{delays:?}");
	assert!(delays[2] >= Duration::from_millis(2400), "{delays:?}");
	assert!(delays.iter().all(|delay| *delay <= MAX_DELAY), "{delays:?}");
	assert!(delays[5] >= Duration::from_millis(4900) || delays[5] == MAX_DELAY);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn pause_ends_as_soon_as_the_loop_is_asked_to_stop() {
	// Arrange: the loop is in its longest wait.
	let mut passes = Passes::new("test.stop", Duration::from_millis(300));
	for _ in 0..6 {
		passes.run(async { Err::<(), _>(pool_timeout()) }).await;
	}
	let (stop, mut stopping) = watch::channel(false);
	let started = Instant::now();
	// Act
	stop.send_replace(true);
	passes.pause(&mut stopping).await;
	// Assert
	assert_eq!(started.elapsed(), Duration::ZERO);
}
