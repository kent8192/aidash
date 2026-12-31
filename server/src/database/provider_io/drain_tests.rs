//! Work that a caller hands to a task of its own belongs to the caller's drain.
use super::*;
use aidash_application::task_group::drain::scope_drain_supervisor;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

#[tokio::test]
async fn isolated_work_counts_for_the_callers_drain_and_is_refused_once_it_began() {
	let supervisor = DrainSupervisor::new(1);
	let active =
		|supervisor: DrainSupervisor| try_isolated_task(async move { supervisor.active_count() });

	let admitted = scope_drain_supervisor(supervisor.clone(), active(supervisor.clone())).await;
	supervisor.abort_and_drain().await;
	let refused = scope_drain_supervisor(supervisor.clone(), active(supervisor.clone())).await;

	assert_eq!(admitted, Ok(1), "a drain would have waited for the work");
	assert_eq!(refused, Err(DrainError::Draining { generation: 1 }));
}

#[tokio::test]
async fn a_service_does_not_start_while_its_process_drains() {
	let supervisor = DrainSupervisor::new(1);
	supervisor.abort_and_drain().await;
	let started = Arc::new(AtomicBool::new(false));
	let seen = started.clone();

	let ended = scope_drain_supervisor(
		supervisor,
		run_service("worker", move |_outside| {
			seen.store(true, Ordering::SeqCst);
			Box::pin(async { Ok::<_, aidash_application::Error>(()) })
		}),
	)
	.await;

	assert!(
		matches!(&ended, Err(aidash_application::Error::Unavailable(message)) if message == "worker draining"),
		"{ended:?}"
	);
	assert!(!started.load(Ordering::SeqCst));
}
