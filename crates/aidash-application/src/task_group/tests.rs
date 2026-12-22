use super::*;
use crate::authorization::refusal_note::{self, Note};
use aidash_domain::tool::RefusalCheck;
use futures_util::FutureExt;
use std::{
	panic::AssertUnwindSafe,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};
use tokio::sync::Notify;

tokio::task_local! {
	static FAKE_EXCEPTION: &'static str;
}

#[tokio::test]
async fn spawn_isolated_uses_a_distinct_root_and_blocks_exception_inheritance() {
	tokio::spawn(async {
		let check: fn(&'static str) = |_| {};
		let parent_task = tokio::task::id();

		let output = FAKE_EXCEPTION
			.scope("legacy-exception", async {
				OutsideTx::with_owner(OutsideTx::with_root(check, async move |outside| {
					spawn_isolated_root(outside, move |child| {
						Box::pin(async move {
							let child_task = tokio::task::id();
							assert_ne!(child_task, parent_task);
							assert!(FAKE_EXCEPTION.try_with(|_| ()).is_err());
							// The child owns a real root, so nested root issuance panics.
							let duplicate = OutsideTx::with_root(check, async |_| {});
							assert!(AssertUnwindSafe(duplicate).catch_unwind().await.is_err());
							child.exclusive(async || child_task).await
						})
					})
					.join()
					.await
				}))
				.await
			})
			.await;

		assert_ne!(output.value, parent_task);
		assert!(!output.visibility_stale);
		assert_eq!(output.refusal_note, None);
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn collect_all_orders_results_and_merges_refusal_notes_in_call_order() {
	let first_release = Arc::new(Notify::new());
	let first_wait = Arc::clone(&first_release);

	let merged = refusal_note::within(async {
		refusal_note::set(Note::new(RefusalCheck::Policy, Some("parent.initial")));
		let outputs = OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let mut group = TaskGroup::new();
				group.spawn(outside, async move {
					assert_eq!(refusal_note::take(), None);
					first_wait.notified().await;
					refusal_note::set(Note::new(RefusalCheck::Policy, Some("first")));
					"first"
				});
				group.spawn(outside, async move {
					assert_eq!(refusal_note::take(), None);
					refusal_note::set(Note::new(RefusalCheck::Catalog, Some("second")));
					first_release.notify_one();
					"second"
				});
				group.join_all_ordered().await
			},
		))
		.await;

		let values: Vec<_> = outputs.iter().map(|out| out.value).collect();
		assert_eq!(values, vec!["first", "second"]);
		// Even though child 1 finished before child 0, call-order merge ends with "second".
		merge_refusal_notes(outputs.into_iter().map(|out| out.refusal_note));
		refusal_note::take()
	})
	.await;

	assert_eq!(
		merged,
		Some(Note::new(RefusalCheck::Catalog, Some("second")))
	);
}

#[tokio::test]
async fn expected_visibility_epoch_reports_staleness_even_when_swallowed_and_refuses_adoption() {
	let outputs = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group = TaskGroup::new();
			// Child 0 matches the expected epoch.
			group.spawn_with_epoch(outside, ExpectedVisibilityEpoch(7), async {
				assert_eq!(current_expected_epoch(), Some(ExpectedVisibilityEpoch(7)));
				check_expected_epoch(7).unwrap();
				"fresh"
			});
			// Child 1 observes epoch 8, swallows the error, and returns Ok.
			group.spawn_with_epoch(outside, ExpectedVisibilityEpoch(7), async {
				let error = check_expected_epoch(8).unwrap_err();
				assert_eq!(
					error,
					StaleVisibilityEpoch {
						expected: 7,
						observed: 8
					}
				);
				assert!(current_epoch_is_stale());
				// Even a later matching check stays stale for the scope.
				assert!(check_expected_epoch(7).is_err());
				"swallowed"
			});
			// Independent child has no expected epoch installed.
			group.spawn(outside, async {
				assert_eq!(current_expected_epoch(), None);
				check_expected_epoch(99).unwrap();
				"independent"
			});
			group.join_all_ordered().await
		},
	))
	.await;

	assert!(!outputs[0].visibility_stale);
	assert!(outputs[1].visibility_stale);
	assert!(!outputs[2].visibility_stale);
	assert_eq!(adopt_fresh_ordered(outputs), Err(StaleAdoption));
}

#[tokio::test]
async fn fail_fast_aborts_siblings_and_waits_for_cleanup_before_returning_error() {
	let sibling_started = Arc::new(Notify::new());
	let cleanup_finished = Arc::new(AtomicBool::new(false));
	let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));

	struct CleanupGuard {
		finished: Arc<AtomicBool>,
		events: Arc<Mutex<Vec<&'static str>>>,
	}
	impl Drop for CleanupGuard {
		fn drop(&mut self) {
			std::thread::sleep(Duration::from_millis(40));
			self.events.lock().unwrap().push("sibling_dropped");
			self.finished.store(true, Ordering::SeqCst);
		}
	}

	let result = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group: TaskGroup<Result<(), &'static str>> = TaskGroup::new();
			let started = Arc::clone(&sibling_started);
			let finished = Arc::clone(&cleanup_finished);
			let events_child = Arc::clone(&events);
			group.spawn_with_epoch(outside, ExpectedVisibilityEpoch(1), async move {
				let _guard = CleanupGuard {
					finished,
					events: events_child,
				};
				started.notify_one();
				std::future::pending::<Result<(), &'static str>>().await
			});
			let wait_started = Arc::clone(&sibling_started);
			group.spawn(outside, async move {
				wait_started.notified().await;
				refusal_note::set(Note::new(RefusalCheck::Policy, Some("boom.check")));
				Err("boom")
			});
			group.join_fail_fast().await
		},
	))
	.await;

	let TaskGroupError::Failed(failed) = result.unwrap_err() else {
		panic!("expected child error");
	};
	assert_eq!(failed.error, "boom");
	assert_eq!(
		failed.refusal_note,
		Some(Note::new(RefusalCheck::Policy, Some("boom.check")))
	);
	assert!(
		cleanup_finished.load(Ordering::SeqCst),
		"fail_fast must wait for sibling cleanup before returning"
	);
	assert_eq!(*events.lock().unwrap(), vec!["sibling_dropped"]);
}

#[tokio::test]
async fn panic_waits_for_sibling_cleanup_before_resume_unwind() {
	let sibling_started = Arc::new(Notify::new());
	let cleaned = Arc::new(AtomicBool::new(false));

	struct Guard(Arc<AtomicBool>);
	impl Drop for Guard {
		fn drop(&mut self) {
			std::thread::sleep(Duration::from_millis(40));
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let outcome = AssertUnwindSafe(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::new();
			let started = Arc::clone(&sibling_started);
			let cleaned_child = Arc::clone(&cleaned);
			group.spawn(outside, async move {
				let _guard = Guard(cleaned_child);
				started.notify_one();
				std::future::pending::<()>().await;
			});
			let wait_started = Arc::clone(&sibling_started);
			group.spawn(outside, async move {
				wait_started.notified().await;
				panic!("child exploded");
			});
			group.join_all_ordered().await
		},
	)))
	.catch_unwind()
	.await;

	let payload = outcome.unwrap_err();
	let message = payload.downcast_ref::<&str>().copied().unwrap_or("");
	assert_eq!(message, "child exploded");
	assert!(
		cleaned.load(Ordering::SeqCst),
		"sibling cleanup must finish before panic unwinds to parent"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_parent_keeps_drain_barrier_until_delayed_async_cleanup_finishes() {
	let supervisor = DrainSupervisor::new(1);
	let child_started = Arc::new(Notify::new());
	let allow_rollback = Arc::new(Notify::new());
	let rollback_done = Arc::new(AtomicBool::new(false));
	let recovery_done = Arc::new(AtomicBool::new(false));

	let sup_parent = supervisor.clone();
	let started = Arc::clone(&child_started);
	let rollback_gate = Arc::clone(&allow_rollback);
	let rollback_flag = Arc::clone(&rollback_done);
	let mut parent = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group: TaskGroup<()> = TaskGroup::new();
			group
				.try_spawn_cancellable(
					outside,
					sup_parent,
					Some(ExpectedVisibilityEpoch(3)),
					move |mut cancel| async move {
						started.notify_one();
						cancel.cancelled().await;
						// Simulate a deliberately delayed async rollback after parent cancel.
						rollback_gate.notified().await;
						rollback_flag.store(true, Ordering::SeqCst);
					},
				)
				.unwrap();
			group.join_all_ordered().await;
		},
	)));

	assert!(futures_util::poll!(&mut parent).is_pending());
	child_started.notified().await;
	assert_eq!(supervisor.active_count(), 1);

	// Drop the parent future directly while the child is still running.
	drop(parent);

	let sup_observer = supervisor.clone();
	let recovery_flag = Arc::clone(&recovery_done);
	let drain_handle = tokio::spawn(async move {
		let drained = sup_observer.abort_and_drain().await;
		let next = sup_observer.next_generation(drained).unwrap();
		assert_eq!(next.generation(), 2);
		recovery_flag.store(true, Ordering::SeqCst);
		drained
	});

	// Wait briefly until the supervisor seals generation 1; admission must stop.
	while !supervisor.is_draining() {
		tokio::task::yield_now().await;
	}
	let late = supervisor.register(CancelPolicy::AbortTask);
	assert!(matches!(late, Err(DrainError::Draining { generation: 1 })));

	// Drain and recovery MUST remain blocked until the delayed async rollback finishes.
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(!rollback_done.load(Ordering::SeqCst));
	assert!(
		!recovery_done.load(Ordering::SeqCst),
		"recovery advanced before delayed child cleanup finished"
	);

	allow_rollback.notify_one();
	let drained = tokio::time::timeout(Duration::from_secs(2), drain_handle)
		.await
		.expect("drain must complete after delayed rollback finishes")
		.unwrap();
	assert_eq!(drained.generation(), 1);
	assert!(rollback_done.load(Ordering::SeqCst));
	assert!(recovery_done.load(Ordering::SeqCst));
	assert_eq!(supervisor.active_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_parent_with_abort_under_waits_for_delayed_drop_before_releasing_barrier() {
	let supervisor = DrainSupervisor::new(5);
	let child_started = Arc::new(Notify::new());
	let drop_started = Arc::new(Notify::new());
	let drop_finished = Arc::new(AtomicBool::new(false));
	let release_drop = Arc::new(AtomicBool::new(false));

	struct BlockingDrop {
		drop_started: Arc<Notify>,
		release: Arc<AtomicBool>,
		finished: Arc<AtomicBool>,
	}
	impl Drop for BlockingDrop {
		fn drop(&mut self) {
			self.drop_started.notify_one();
			while !self.release.load(Ordering::SeqCst) {
				std::thread::sleep(Duration::from_millis(5));
			}
			self.finished.store(true, Ordering::SeqCst);
		}
	}

	let sup_child = supervisor.clone();
	let started = Arc::clone(&child_started);
	let ds = Arc::clone(&drop_started);
	let rd = Arc::clone(&release_drop);
	let df = Arc::clone(&drop_finished);
	let mut parent_future = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group: TaskGroup<()> = TaskGroup::new();
			group
				.try_spawn_with_context(
					outside,
					ChildContext::new().abort_under(sup_child),
					async move {
						let _guard = BlockingDrop {
							drop_started: ds,
							release: rd,
							finished: df,
						};
						started.notify_one();
						std::future::pending::<()>().await;
					},
				)
				.unwrap();
			group.join_all_ordered().await;
		},
	)));

	assert!(futures_util::poll!(&mut parent_future).is_pending());
	child_started.notified().await;
	// Dropping the parent aborts the child immediately.
	drop(parent_future);

	drop_started.notified().await;
	let mut drain_future = Box::pin(supervisor.drain());
	assert!(futures_util::poll!(&mut drain_future).is_pending());
	assert!(!drop_finished.load(Ordering::SeqCst));

	release_drop.store(true, Ordering::SeqCst);
	let drained = tokio::time::timeout(Duration::from_secs(2), drain_future)
		.await
		.expect("drain releases once delayed drop finishes");
	assert_eq!(drained.generation(), 5);
	assert!(drop_finished.load(Ordering::SeqCst));

	let other_supervisor = DrainSupervisor::new(9);
	let wrong_fence = other_supervisor.next_generation(drained);
	assert_eq!(
		wrong_fence.unwrap_err(),
		DrainError::SupervisorMismatch {
			expected: other_supervisor.supervisor_id(),
			actual: supervisor.supervisor_id(),
		}
	);
}

#[tokio::test]
async fn drain_proof_binds_supervisor_seals_idle_and_advances_once() {
	// (a) Proof from supervisor A is rejected by supervisor B at the same generation number.
	let sup_a = DrainSupervisor::new(1);
	let sup_b = DrainSupervisor::new(1);
	let proof_a = sup_a.drain().await;
	assert_eq!(
		sup_b.next_generation(proof_a).unwrap_err(),
		DrainError::SupervisorMismatch {
			expected: sup_b.supervisor_id(),
			actual: sup_a.supervisor_id(),
		}
	);
	// (b) Idle drain() seals admission immediately so subsequent admission is refused.
	assert!(sup_a.is_draining());
	assert!(matches!(
		sup_a.register(CancelPolicy::AbortTask),
		Err(DrainError::Draining { generation: 1 })
	));
	assert_eq!(sup_b.drain().await.supervisor_id(), sup_b.supervisor_id());

	// (c) Concurrent next_generation calls from one generation succeed exactly once.
	let mut handles = Vec::new();
	for _ in 0..8 {
		let cloned = sup_a.clone();
		handles.push(tokio::spawn(async move { cloned.next_generation(proof_a) }));
	}
	let mut succeeded = 0;
	let mut already_advanced = 0;
	for handle in handles {
		match handle.await.unwrap() {
			Ok(next) => {
				assert_eq!(next.generation(), 2);
				assert_ne!(next.supervisor_id(), sup_a.supervisor_id());
				succeeded += 1;
			}
			Err(DrainError::AlreadyAdvanced { generation: 1 }) => already_advanced += 1,
			Err(other) => panic!("unexpected error: {other:?}"),
		}
	}
	assert_eq!(succeeded, 1);
	assert_eq!(already_advanced, 7);
}

#[tokio::test]
async fn abort_before_first_poll_holds_drain_barrier_until_captured_guard_drops() {
	let supervisor = DrainSupervisor::new(3);
	let polled = Arc::new(AtomicBool::new(false));
	let drop_finished = Arc::new(AtomicBool::new(false));
	let drain_finished_while_dropping = Arc::new(AtomicBool::new(false));

	struct Guard {
		supervisor: DrainSupervisor,
		finished: Arc<AtomicBool>,
		drain_saw_zero_early: Arc<AtomicBool>,
	}
	impl Drop for Guard {
		fn drop(&mut self) {
			std::thread::sleep(Duration::from_millis(60));
			if self.supervisor.active_count() == 0 {
				self.drain_saw_zero_early.store(true, Ordering::SeqCst);
			}
			self.finished.store(true, Ordering::SeqCst);
		}
	}

	let sup_child = supervisor.clone();
	let sup_guard = supervisor.clone();
	let polled_child = Arc::clone(&polled);
	let finished_guard = Arc::clone(&drop_finished);
	let waiter_finished_ref = Arc::clone(&drop_finished);
	let early_flag = Arc::clone(&drain_finished_while_dropping);

	// Register first while this current_thread task has not yielded, so the waiter
	// is guaranteed to observe active_count == 1 and the child stays unpolled.
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let captured = Guard {
				supervisor: sup_guard,
				finished: finished_guard,
				drain_saw_zero_early: early_flag,
			};
			let handle = try_spawn_isolated_with_context(
				outside,
				ChildContext::new().abort_under(sup_child),
				async move {
					let _captured = captured;
					polled_child.store(true, Ordering::SeqCst);
				},
			)
			.unwrap();
			assert_eq!(supervisor.active_count(), 1);

			let sup_waiter = supervisor.clone();
			let (drain_started_tx, drain_started_rx) = std::sync::mpsc::channel();
			let (drained_tx, drained_rx) = tokio::sync::oneshot::channel();
			let waiter = std::thread::spawn(move || {
				let rt = tokio::runtime::Builder::new_current_thread()
					.enable_all()
					.build()
					.unwrap();
				rt.block_on(async move {
					drain_started_tx.send(()).unwrap();
					let drained = sup_waiter.drain().await;
					assert!(
						waiter_finished_ref.load(Ordering::SeqCst),
						"drain returned before unpolled child's captured guard finished dropping"
					);
					let _ = drained_tx.send(drained);
				})
			});
			drain_started_rx.recv().unwrap();

			// Drop immediately without yielding: the spawned task is aborted before its first poll.
			drop(handle);
			let drained = tokio::time::timeout(Duration::from_secs(5), drained_rx)
				.await
				.expect("supervisor drain must finish after unpolled child drops")
				.unwrap();
			waiter.join().unwrap();
			assert_eq!(drained.generation(), 3);
			assert_eq!(drained.supervisor_id(), supervisor.supervisor_id());
		},
	))
	.await;

	assert!(
		!polled.load(Ordering::SeqCst),
		"child should not have been polled"
	);
	assert!(drop_finished.load(Ordering::SeqCst));
	assert!(!drain_finished_while_dropping.load(Ordering::SeqCst));
}

#[tokio::test]
async fn non_cancellable_apis_drain_pending_children_without_force_abort() {
	let sup1 = DrainSupervisor::new(1);
	let sup2 = DrainSupervisor::new(1);
	let sup3 = DrainSupervisor::new(1);

	let s1 = sup1.clone();
	let s2 = sup2.clone();
	let s3 = sup3.clone();
	let started1 = Arc::new(Notify::new());
	let started2 = Arc::new(Notify::new());
	let started3 = Arc::new(Notify::new());
	let st1 = Arc::clone(&started1);
	let st2 = Arc::clone(&started2);
	let st3 = Arc::clone(&started3);

	let mut parent = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let _h1 = try_spawn_isolated_with_context(
				outside,
				ChildContext::new().abort_under(s1),
				async move {
					st1.notify_one();
					std::future::pending::<()>().await;
				},
			)
			.unwrap();
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(outside, ChildContext::new().abort_under(s2), async move {
					st2.notify_one();
					std::future::pending::<()>().await;
				})
				.unwrap();
			let _h3 = try_spawn_independent_root(
				|_| {},
				CleanupOwner::AbortUnder(s3),
				None,
				move |_child| {
					Box::pin(async move {
						st3.notify_one();
						std::future::pending::<()>().await;
					})
				},
			)
			.unwrap();
			std::future::pending::<()>().await;
		},
	)));

	assert!(futures_util::poll!(&mut parent).is_pending());
	started1.notified().await;
	started2.notified().await;
	started3.notified().await;

	// Normal abort_and_drain (NOT force_abort_and_drain) must finish promptly for all three.
	for sup in [&sup1, &sup2, &sup3] {
		let drained = tokio::time::timeout(Duration::from_secs(2), sup.abort_and_drain())
			.await
			.expect("non-cancellable child must abort and drain without force_abort");
		assert_eq!(drained.supervisor_id(), sup.supervisor_id());
		assert_eq!(sup.active_count(), 0);
	}
	drop(parent);
}

#[tokio::test]
async fn force_abort_and_drain_terminates_stuck_await_cleanup_child() {
	let supervisor = DrainSupervisor::new(10);
	let started = Arc::new(Notify::new());
	let dropped = Arc::new(AtomicBool::new(false));
	struct FlagOnDrop(Arc<AtomicBool>);
	impl Drop for FlagOnDrop {
		fn drop(&mut self) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let sup = supervisor.clone();
	let child_started = Arc::clone(&started);
	let child_dropped = Arc::clone(&dropped);
	let mut parent = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group: TaskGroup<()> = TaskGroup::new();
			group
				.try_spawn_cancellable(outside, sup, None, move |_cancel| async move {
					let _flag = FlagOnDrop(child_dropped);
					child_started.notify_one();
					std::future::pending::<()>().await;
				})
				.unwrap();
			group.join_all_ordered().await;
		},
	)));

	assert!(futures_util::poll!(&mut parent).is_pending());
	started.notified().await;
	drop(parent);
	let drained = tokio::time::timeout(Duration::from_secs(2), supervisor.force_abort_and_drain())
		.await
		.expect("force abort must terminate a stuck cooperative child");
	assert_eq!(drained.generation(), 10);
	assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn disposal_hold_keeps_drain_barrier_held_after_child_drops() {
	assert!(!has_disposal_hold());
	assert!(current_disposal_hold().is_none());

	let supervisor = DrainSupervisor::new(4);
	let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
	let sup_child = supervisor.clone();

	let mut parent = Box::pin(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let handle = try_spawn_isolated_with_context(
				outside,
				ChildContext::new().abort_under(sup_child),
				async move {
					assert!(has_disposal_hold());
					let hold = current_disposal_hold().expect("active child must expose hold");
					hold_tx.send(hold).unwrap();
					std::future::pending::<()>().await;
				},
			)
			.unwrap();
			let _ = handle.join().await;
		},
	)));

	assert!(futures_util::poll!(&mut parent).is_pending());
	let hold = hold_rx.await.unwrap();
	// Drop the parent and child completely while the external DisposalHold stays alive.
	drop(parent);

	let mut drain = Box::pin(supervisor.abort_and_drain());
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut drain)
			.await
			.is_err(),
		"drain must stay blocked while an external DisposalHold is alive"
	);
	assert_eq!(supervisor.active_count(), 1);

	drop(hold);
	let drained = tokio::time::timeout(Duration::from_secs(2), drain)
		.await
		.expect("drain must complete once the final DisposalHold drops");
	assert_eq!(drained.generation(), 4);
	assert_eq!(supervisor.active_count(), 0);
	let next = supervisor.next_generation(drained).unwrap();
	assert_eq!(next.generation(), 5);
}

/// A child under another supervisor keeps its parent's owner waiting too, and
/// work that stays on its caller's task lends its owner to isolated children.
#[tokio::test]
async fn nested_child_keeps_every_enclosing_owner_waiting() {
	let outer = DrainSupervisor::new(1);
	let inner = DrainSupervisor::new(1);
	let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
	let child_owner = inner.clone();
	let mut step = Box::pin(under_drain_supervisor(outer.clone(), async move {
		let owner = current_drain_supervisor().expect("the step's owner is visible");
		assert!(!has_disposal_hold(), "the step itself is not a child");
		let parent = try_spawn_independent_root(
			|_| {},
			CleanupOwner::AbortUnder(owner),
			None,
			move |_| {
				Box::pin(async move {
					try_spawn_independent_root(
						|_| {},
						CleanupOwner::AbortUnder(child_owner),
						None,
						move |_| {
							Box::pin(async move {
								let _ = hold_tx.send(current_disposal_hold().unwrap());
								std::future::pending::<()>().await;
							})
						},
					)
					.unwrap()
					.join()
					.await
					.value
				})
			},
		)
		.unwrap();
		parent.join().await.value
	}));
	assert!(futures_util::poll!(&mut step).is_pending());
	let hold = hold_rx.await.unwrap();
	drop(step);

	let mut drain = Box::pin(outer.abort_and_drain());
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut drain)
			.await
			.is_err(),
		"the step's owner waits for the grandchild's cleanup"
	);
	drop(hold);
	tokio::time::timeout(Duration::from_secs(2), drain)
		.await
		.expect("the step's owner drains once the grandchild cleaned up");
	assert_eq!(outer.active_count(), 0);
	assert_eq!(inner.active_count(), 0);
}

/// Work that stays on its caller's task may register a child with a supervisor
/// of its own. Dropping that work leaves nobody to drain that supervisor, so
/// the work's owner waits for the child's cleanup itself.
#[tokio::test]
async fn a_child_under_its_own_supervisor_keeps_the_steps_owner_waiting() {
	let outer = DrainSupervisor::new(1);
	let own = DrainSupervisor::new(1);
	let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
	let child_owner = own.clone();
	let mut step = Box::pin(under_drain_supervisor(outer.clone(), async move {
		try_spawn_independent_root(
			|_| {},
			CleanupOwner::AbortUnder(child_owner),
			None,
			move |_| {
				Box::pin(async move {
					let _ = hold_tx.send(current_disposal_hold().unwrap());
					std::future::pending::<()>().await;
				})
			},
		)
		.unwrap()
		.join()
		.await
		.value
	}));
	assert!(futures_util::poll!(&mut step).is_pending());
	let hold = hold_rx.await.unwrap();
	assert_eq!(outer.active_count(), 1);
	drop(step);

	let mut drain = Box::pin(outer.abort_and_drain());
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut drain)
			.await
			.is_err(),
		"the step's owner waits for the rollback the child started"
	);
	drop(hold);
	tokio::time::timeout(Duration::from_secs(2), drain)
		.await
		.expect("the step's owner drains once the child cleaned up");
	assert_eq!(own.active_count(), 0);
}
