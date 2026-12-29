//! Keep the real process signal in its own test binary.
#![cfg(unix)]

use aidash_runtime::Supervisor;
use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

#[tokio::test]
async fn sigterm_closes_admission_before_draining_the_slot() {
	let closed = Arc::new(AtomicBool::new(false));
	let observed = closed.clone();
	let mut supervisor = Supervisor::new(Duration::from_secs(2));
	let mut stop = supervisor.stop_receiver();
	let (checkpoint, saved) = tokio::sync::oneshot::channel();
	supervisor.spawn_worker("slot", async move {
		// On this single-threaded runtime the supervisor installs the signal
		// handlers before yielding for this worker's first poll.
		// SAFETY: raise delivers SIGTERM to this test process only.
		assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
		stop.wait_for(|stopping| *stopping).await.unwrap();
		assert!(observed.load(Ordering::Acquire));
		tokio::task::yield_now().await;
		checkpoint.send(()).unwrap();
		Ok(())
	});
	tokio::time::timeout(
		Duration::from_secs(5),
		supervisor.run_until_signal(|| {
			closed.store(true, Ordering::Release);
		}),
	)
	.await
	.unwrap()
	.unwrap();
	saved.await.unwrap();
}
