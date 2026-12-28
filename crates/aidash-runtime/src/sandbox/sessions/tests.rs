use super::*;
use rstest::rstest;
use std::{
	sync::atomic::{AtomicBool, AtomicUsize, Ordering},
	time::Duration,
};
struct Guard(Arc<AtomicUsize>);
impl Drop for Guard {
	fn drop(&mut self) {
		self.0.fetch_add(1, Ordering::SeqCst);
	}
}
fn id() -> SessionId {
	SessionId::from_u128(9)
}
#[rstest]
#[tokio::test]
async fn closure_rejects_new_admission_and_drains_an_already_running_job() {
	// Arrange an owned job that remains active until its external wait is released.
	let sessions = Sessions::default();
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let dropped = Arc::new(AtomicUsize::new(0));
	let guard = Guard(dropped.clone());
	let started = entered.clone();
	let waiting = release.clone();
	sessions
		.permit()
		.unwrap()
		.spawn(id(), async move {
			let _guard = guard;
			started.notify_one();
			waiting.notified().await;
			Ok(())
		})
		.unwrap();
	entered.notified().await;
	let (stop, receiver) = watch::channel(false);
	let run = sessions.clone().run(receiver);
	tokio::pin!(run);
	assert!(futures_util::poll!(&mut run).is_pending());
	// Act by closing admission before the stop notification reaches the driver.
	sessions.close();
	assert!(matches!(sessions.permit(), Err(Error::Conflict(_))));
	stop.send_replace(true);
	assert!(futures_util::poll!(&mut run).is_pending());
	assert_eq!(dropped.load(Ordering::SeqCst), 0);
	// Assert the accepted job can finish normally and the group cannot reopen admission.
	release.notify_one();
	run.await.unwrap();
	assert_eq!(dropped.load(Ordering::SeqCst), 1);
	assert!(sessions.permit().is_err());
	assert!(sessions.drained());
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn a_pending_admission_remains_in_the_drain_set_until_launch_or_rollback(
	#[case] launch: bool,
) {
	let sessions = Sessions::default();
	let permit = sessions.permit().unwrap();
	let (_stop, receiver) = watch::channel(true);
	let run = sessions.clone().run(receiver);
	tokio::pin!(run);
	assert!(futures_util::poll!(&mut run).is_pending());
	assert!(sessions.permit().is_err());
	let completed = Arc::new(AtomicBool::new(false));
	if launch {
		let completed = completed.clone();
		permit
			.spawn(id(), async move {
				completed.store(true, Ordering::SeqCst);
				Ok(())
			})
			.unwrap();
	} else {
		drop(permit);
	}
	run.await.unwrap();
	assert_eq!(completed.load(Ordering::SeqCst), launch);
	assert!(sessions.drained());
}
