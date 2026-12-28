use super::*;
use rstest::rstest;

fn out_of_descriptors() -> io::Result<()> {
	Err(io::Error::from_raw_os_error(libc::EMFILE))
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_failed_accept_waits_before_the_next_try() {
	// Arrange
	let (_stop, mut stopping) = watch::channel(false);
	let mut failures = AcceptFailures::new("test.wait");
	let started = Instant::now();
	// Act
	let accepted = failures.settle(out_of_descriptors(), &mut stopping).await;
	// Assert
	assert_eq!(accepted, None);
	assert_eq!(started.elapsed(), RETRY_AFTER);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_minute_without_a_failure_ends_it() {
	// Arrange
	let (_stop, mut stopping) = watch::channel(false);
	let mut failures = AcceptFailures::new("test.recovery");
	failures.settle(out_of_descriptors(), &mut stopping).await;
	// Act and assert: still failing just short of the minute.
	tokio::time::advance(RECOVERED_AFTER - RETRY_AFTER - RETRY_AFTER).await;
	failures.settle(Ok(7), &mut stopping).await;
	assert!(failures.failing.is_some());
	tokio::time::advance(RETRY_AFTER + RETRY_AFTER).await;
	failures.settle(Ok(7), &mut stopping).await;
	assert!(failures.failing.is_none());
}

#[rstest]
#[case::aborted(io::ErrorKind::ConnectionAborted)]
#[case::reset(io::ErrorKind::ConnectionReset)]
#[case::refused(io::ErrorKind::ConnectionRefused)]
#[case::interrupted(io::ErrorKind::Interrupted)]
#[tokio::test(start_paused = true)]
async fn a_connection_error_accepts_again_at_once_without_a_failure(#[case] kind: io::ErrorKind) {
	// Arrange: a client reset its connection before it was accepted.
	let (_stop, mut stopping) = watch::channel(false);
	let mut failures = AcceptFailures::new("test.connection");
	let started = Instant::now();
	// Act
	let accepted = failures
		.settle(Err::<(), _>(io::Error::from(kind)), &mut stopping)
		.await;
	// Assert
	assert_eq!(accepted, None);
	assert_eq!(started.elapsed(), Duration::ZERO);
	assert!(failures.failing.is_none());
}
