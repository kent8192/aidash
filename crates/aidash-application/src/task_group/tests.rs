use super::refusal_note::{self, Note};
use super::*;
use aidash_domain::ForbiddenReason;
use futures_util::FutureExt;
use std::{
	panic::AssertUnwindSafe,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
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

		// Work that takes no token opens the one root of its task itself.
		let plain = OutsideTx::with_owner(OutsideTx::with_root(check, async move |outside| {
			let own_root = || async move {
				OutsideTx::with_root(check, async |child| child.exclusive(async || 1).await).await
			};
			let first = spawn_isolated(outside, own_root()).join().await.value;
			let mut group = TaskGroup::new();
			group.spawn(outside, own_root());
			let grouped = group.join_all_ordered().await.remove(0).value;
			first + grouped
		}))
		.await;
		assert_eq!(plain, 2);
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn every_child_keeps_the_callers_restriction_except_detached_work() {
	#[derive(Debug, PartialEq)]
	struct Limit(&'static str);
	let current = || async { restriction::<Limit>().map(|limit| limit.0) };
	let check: fn(&'static str) = |_| {};
	let supervisor = DrainSupervisor::new(1);

	let seen = restricted(
		Limit("one workspace"),
		OutsideTx::with_owner(OutsideTx::with_root(check, async |outside| {
			let plain = spawn_isolated(outside, current()).join().await.value;
			let root = spawn_isolated_root(outside, move |_| Box::pin(current()));
			let root = root.join().await.value;
			let mut group = TaskGroup::new();
			// A child of a child is held to it too.
			group.spawn_root(outside, move |child| {
				Box::pin(async move { spawn_isolated(child, current()).join().await.value })
			});
			let nested = group.join_all_ordered().await.remove(0).value;
			let own = CleanupOwner::AbortUnder(supervisor.clone());
			let independent = try_spawn_independent(own, None, current()).unwrap();
			let independent = independent.join().await.value;
			let detached = try_spawn_detached(&supervisor, current()).unwrap();
			(
				[plain, root, nested, independent],
				detached.join().await.value,
			)
		})),
	)
	.await;

	assert_eq!(seen, ([Some("one workspace"); 4], None));
	assert_eq!(restriction::<Limit>(), None);
}

#[tokio::test]
async fn collect_all_orders_results_and_merges_refusal_notes_in_call_order() {
	let first_release = Arc::new(Notify::new());
	let first_wait = Arc::clone(&first_release);

	let merged = refusal_note::within(async {
		refusal_note::set(Note::new(
			ForbiddenReason::NotGranted,
			Some("parent.initial"),
		));
		let outputs = OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async move |outside| {
				let mut group = TaskGroup::new();
				group.spawn(outside, async move {
					assert_eq!(refusal_note::take(), None);
					first_wait.notified().await;
					refusal_note::set(Note::new(ForbiddenReason::NotGranted, Some("first")));
					"first"
				});
				group.spawn(outside, async move {
					assert_eq!(refusal_note::take(), None);
					refusal_note::set(Note::new(ForbiddenReason::NotVisible, Some("second")));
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
		Some(Note::new(ForbiddenReason::NotVisible, Some("second")))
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
				refusal_note::set(Note::new(ForbiddenReason::NotGranted, Some("boom.check")));
				Err("boom")
			});
			group.join_fail_fast().await
		},
	))
	.await;

	let TaskGroupError::Failed(failed) = result.unwrap_err() else {
		panic!("expected child error");
	};
	assert_eq!(failed.index, 1);
	let applied = refusal_note::within(async {
		failed.apply_refusal_note();
		refusal_note::take()
	})
	.await;
	assert_eq!(applied, failed.refusal_note);
	assert_eq!(
		failed.refusal_note,
		Some(Note::new(ForbiddenReason::NotGranted, Some("boom.check")))
	);
	assert!(
		cleanup_finished.load(Ordering::SeqCst),
		"fail_fast must wait for sibling cleanup before returning"
	);
	assert_eq!(failed.into_error(), "boom");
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

#[tokio::test]
async fn join_first_unless_draining_returns_none_on_supervisor_cancel_and_propagates_sibling_panic()
{
	let supervisor = DrainSupervisor::new(1);
	let started = Arc::new(Notify::new());
	let sup_child = supervisor.clone();
	let child_started = Arc::clone(&started);

	let task = tokio::spawn(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(
					outside,
					ChildContext::new().abort_under(sup_child),
					async move {
						child_started.notify_one();
						std::future::pending::<()>().await;
					},
				)
				.unwrap();
			group.join_first_unless_draining().await
		},
	)));
	started.notified().await;
	supervisor.abort_and_drain().await;
	let result = tokio::time::timeout(Duration::from_secs(2), task)
		.await
		.expect("join_first_unless_draining must exit on supervisor cancel")
		.expect("supervisor cancel must not panic");
	assert!(result.is_none());

	let supervisor = DrainSupervisor::new(2);
	let ready = Arc::new(Notify::new());
	let release_panic = Arc::new(Notify::new());
	let sup_a = supervisor.clone();
	let sup_b = supervisor.clone();
	let ready_b = Arc::clone(&ready);
	let release_b = Arc::clone(&release_panic);

	let task = tokio::spawn(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(outside, ChildContext::new().abort_under(sup_a), async {
					std::future::pending::<()>().await;
				})
				.unwrap();
			group
				.try_spawn_cancellable(outside, sup_b, None, move |mut cancel| async move {
					ready_b.notify_one();
					cancel.cancelled().await;
					release_b.notified().await;
					panic!("sibling panic during drain");
				})
				.unwrap();
			group.join_first_unless_draining().await
		},
	)));
	ready.notified().await;
	supervisor.request_cancel_all();
	release_panic.notify_one();
	let join_err = tokio::time::timeout(Duration::from_secs(2), task)
		.await
		.expect("group must finish draining sibling panic")
		.expect_err(
			"sibling panic must propagate even when another child was supervisor-cancelled",
		);
	assert!(join_err.is_panic());
}

#[tokio::test]
async fn cross_supervisor_child_chains_parent_disposal_hold_without_affecting_siblings() {
	let drains = Arc::new(RunDrains::new());
	let slot_0 = drains.worker_slot_for(0);
	let slot_1 = drains.worker_slot_for(1);
	let run_id = uuid::Uuid::new_v4();
	let (hold_tx, hold_rx) = tokio::sync::oneshot::channel();
	let (sibling_ready_tx, sibling_ready_rx) = tokio::sync::oneshot::channel();
	let (stop_sibling_tx, mut stop_sibling_rx) = tokio::sync::watch::channel(false);

	let s1 = slot_1.clone();
	let sibling = tokio::spawn(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			run_under_drain_slot(outside, &s1, move |_child| {
				Box::pin(async move {
					let _ = sibling_ready_tx.send(());
					let _ = stop_sibling_rx.changed().await;
				})
			})
			.await
		},
	)));
	sibling_ready_rx.await.unwrap();

	let s0 = slot_0.clone();
	let run_drains_child = drains.clone();
	let slot_0_task = tokio::spawn(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			run_under_drain_slot(outside, &s0, move |slot_outside| {
				Box::pin(async move {
					let admitted = run_drains_child
						.try_claim_run(run_id, 1, uuid::Uuid::new_v4())
						.await
						.unwrap();
					let nested_sup = admitted.supervisor().clone();
					let mut group = TaskGroup::new();
					group
						.try_spawn_with_context(
							slot_outside,
							ChildContext::new().abort_under(admitted.supervisor().clone()),
							async move {
								// Same-supervisor nested bridge (mirroring try_isolated_root
								// inside keepalive) must retain the chained slot_0 ancestor hold.
								let nested = try_spawn_independent_root(
									|_| {},
									CleanupOwner::AbortUnder(nested_sup),
									None,
									move |_child| {
										Box::pin(async move {
											let hold = current_disposal_hold()
												.expect("nested bridge hold must be active");
											let _ = hold_tx.send(hold);
											std::future::pending::<()>().await;
										})
									},
								)
								.unwrap();
								nested.join().await.value
							},
						)
						.unwrap();
					group.join_first_unless_draining().await
				})
			})
			.await
		},
	)));

	let hold = hold_rx.await.unwrap();
	let s0_sup = slot_0.lock().await.clone();
	let r_sup = drains.current_run_supervisor(run_id).await.unwrap();
	// Stale claim revision must be rejected immediately without touching r_sup.
	assert!(
		drains
			.try_claim_run(run_id, 1, uuid::Uuid::new_v4())
			.await
			.is_none()
	);
	assert!(
		drains
			.try_claim_run(run_id, 0, uuid::Uuid::new_v4())
			.await
			.is_none()
	);
	assert!(!r_sup.is_draining());
	let mut replace = Box::pin(RunDrains::drain_and_advance(&slot_0));
	assert!(
		tokio::time::timeout(Duration::from_millis(80), &mut replace)
			.await
			.is_err(),
		"slot 0 replacement must stay fenced while chained run DisposalHold is alive"
	);
	assert!(s0_sup.active_count() >= 1);
	assert!(r_sup.active_count() >= 1);
	assert!(!sibling.is_finished(), "sibling slot 1 must remain live");

	drop(hold);
	tokio::time::timeout(Duration::from_secs(2), replace)
		.await
		.expect("slot 0 replacement must advance once chained DisposalHold drops");
	assert!(slot_0_task.await.unwrap().is_none());
	assert_eq!(s0_sup.active_count(), 0);
	assert_eq!(r_sup.active_count(), 0);

	stop_sibling_tx.send_replace(true);
	assert!(sibling.await.unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_drain_of_the_parent_waits_for_children_without_a_supervisor_of_their_own() {
	struct SlowDrop(Arc<AtomicBool>);
	impl Drop for SlowDrop {
		fn drop(&mut self) {
			std::thread::sleep(Duration::from_millis(100));
			self.0.store(true, Ordering::SeqCst);
		}
	}

	let supervisor = DrainSupervisor::new(1);
	let started = Arc::new(tokio::sync::Barrier::new(3));
	let dropped = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
	let work = |index: usize| {
		let (guard, started) = (SlowDrop(Arc::clone(&dropped[index])), Arc::clone(&started));
		async move {
			let _guard = guard;
			started.wait().await;
			std::future::pending::<()>().await;
		}
	};
	let (single, grouped) = (work(0), work(1));
	let parent = try_spawn_independent_root(
		|_| {},
		CleanupOwner::AbortUnder(supervisor.clone()),
		None,
		move |outside| {
			Box::pin(async move {
				let _single = spawn_isolated(outside, single);
				let mut group = TaskGroup::new();
				group.spawn(outside, grouped);
				group.join_next().await;
			})
		},
	)
	.unwrap();
	started.wait().await;

	drop(parent);
	supervisor.abort_and_drain().await;

	assert!(dropped.iter().all(|flag| flag.load(Ordering::SeqCst)));
}

#[tokio::test(start_paused = true)]
async fn another_run_does_not_make_the_registry_forget_a_claim() {
	let drains = RunDrains::new();
	let run = uuid::Uuid::new_v4();
	let claim = async |run, revision| {
		drains
			.try_claim_run(run, revision, uuid::Uuid::new_v4())
			.await
			.is_some()
	};
	assert!(claim(run, 11).await);
	assert!(claim(uuid::Uuid::new_v4(), 1).await);
	assert!(!claim(run, 10).await, "a delayed older claim stays refused");
	tokio::time::advance(Duration::from_secs(2 * 60 * 60)).await;
	assert!(claim(uuid::Uuid::new_v4(), 1).await);
	assert!(
		!claim(run, 10).await,
		"an older claim stays refused after the idle slot is gone"
	);
	assert!(!claim(run, 11).await, "so does the same claim");
	assert!(claim(run, 12).await, "a newer claim is admitted");
}

#[tokio::test(start_paused = true)]
async fn a_loop_starts_over_on_a_new_owner_only_after_unconfirmed_cleanup() {
	let slot = RunDrains::new().service_slot("loop");
	let passes = Arc::new(AtomicUsize::new(0));
	let seen = passes.clone();
	let ended = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			run_loop_under_drain_slot(outside, &slot, move |child| {
				let seen = seen.clone();
				Box::pin(async move {
					if seen.fetch_add(1, Ordering::SeqCst) == 0 {
						child
							.exclusive_disposing("lost session", async || ((), false))
							.await;
						child.continue_after("the session was lost")?;
					}
					child.continue_after("an ordinary failure")?;
					Err::<(), _>("a failure that ends the loop")
				})
			})
			.await
		},
	))
	.await;
	assert_eq!(ended, Some(Err("a failure that ends the loop")));
	assert_eq!(passes.load(Ordering::SeqCst), 2);
}

/// The end of a lease that outlives its step: it is dropped with the last child.
struct LeaseDropped(Arc<AtomicBool>);

impl Drop for LeaseDropped {
	fn drop(&mut self) {
		self.0.store(true, Ordering::SeqCst);
	}
}

#[tokio::test]
async fn a_shared_lease_outlasts_a_transaction_that_still_ends_after_the_join() {
	let dropped = Arc::new(AtomicBool::new(false));
	let uses = LeaseUse::default();
	let owner = Arc::new(LeaseDropped(Arc::clone(&dropped)));
	let lent = LentLease::new(SharedLease::new(uses.clone(), owner), ());
	let (ending_tx, ending_rx) = tokio::sync::oneshot::channel();
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(outside, ChildContext::new().under_lease(&lent), async {
					// What the database adapter does when a cancelled transaction
					// starts its rollback.
					let lease = current_shared_lease().expect("the child works under the lease");
					let _ = ending_tx.send(lease.ending());
					std::future::pending::<()>().await;
				})
				.unwrap();
			let ending = ending_rx.await.unwrap();
			group.abort_and_join().await;
			assert!(
				tokio::time::timeout(Duration::from_millis(20), uses.ended())
					.await
					.is_err(),
				"the step may not end the lease while the rollback is under way"
			);
			// A cancelled step drops its own part; the rollback still keeps it.
			drop(lent);
			assert!(!dropped.load(Ordering::SeqCst));
			drop(ending);
			uses.ended().await;
			assert!(dropped.load(Ordering::SeqCst));
		},
	))
	.await;
	assert!(current_shared_lease().is_none());
}

#[tokio::test]
async fn child_context_wrapper_does_not_multiply_large_future_size() {
	let payload = [42u8; 64 * 1024];
	let (_, cancel_signal) = CancelSignal::pair();
	let child = ChildStart::Future(Box::pin(async move { payload[0] }));
	let wrapped = drain::with_active_context(
		Some(DrainSupervisor::new(1)),
		None,
		run_child_body(Inherited::default(), child, cancel_signal),
	);
	let size = std::mem::size_of_val(&wrapped);
	assert!(
		size <= 4096,
		"expected erased child context future <= 4096 bytes, got {size}"
	);
	let output = wrapped.await;
	assert_eq!(output.value, 42);

	let spawned = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let payload = [7u8; 64 * 1024];
			let handle = spawn_isolated(outside, async move { payload[payload.len() - 1] });
			handle.join().await.value
		},
	))
	.await;
	assert_eq!(spawned, 7);
}

/// A child that takes the lease again must not become its owner: its drain
/// barrier would stay closed, and the lease would keep itself alive.
#[tokio::test]
async fn a_lease_taken_again_by_a_child_belongs_to_the_step() {
	let supervisor = DrainSupervisor::new(1);
	let step = TransactionOwner::current();
	let owner = Arc::new(());
	let lent = LentLease::new(SharedLease::new(LeaseUse::default(), owner.clone()), ());
	// What the database adapter keeps for as long as a transaction is open.
	let transaction = || (current_shared_lease(), current_disposal_hold());
	let (own, taken) = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(
					outside,
					ChildContext::new()
						.abort_under(supervisor.clone())
						.under_lease(&lent),
					async move {
						let own = transaction();
						(
							own.0.is_some() && own.1.is_some(),
							step.open(async move { transaction() }).await,
						)
					},
				)
				.unwrap();
			group.join_all_ordered().await.remove(0).value
		},
	))
	.await;
	assert!(own, "the child's own transactions stay under the lease");
	assert!(taken.0.is_none(), "the lease must not hold itself");
	assert!(taken.1.is_none(), "the child must be drained without it");
	drop(lent);
	assert!(Arc::try_unwrap(owner).is_ok());
}

/// A Run's stdio session keeps the authority of the step that used it last
/// (ADR 0073). Named there, the ended step must still drain.
#[tokio::test]
async fn an_owner_that_outlives_its_task_does_not_hold_the_drain() {
	let supervisor = DrainSupervisor::new(1);
	let lease = Arc::new(());
	let lent = LentLease::new(SharedLease::new(LeaseUse::default(), lease.clone()), ());
	let in_task = || current_shared_lease().is_some() && has_disposal_hold();
	let owner = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_with_context(
					outside,
					ChildContext::new()
						.abort_under(supervisor.clone())
						.under_lease(&lent),
					async move {
						let owner = TransactionOwner::current();
						assert!(!owner.has_ended());
						assert!(owner.open(async move { in_task() }).await);
						owner
					},
				)
				.unwrap();
			group.join_all_ordered().await.remove(0).value
		},
	))
	.await;
	tokio::time::timeout(Duration::from_secs(5), supervisor.abort_and_drain())
		.await
		.expect("the kept owner must not hold the drain barrier");
	drop(lent);
	assert!(
		Arc::try_unwrap(lease).is_ok(),
		"the kept owner must not keep the lease"
	);
	assert!(owner.has_ended());
	assert!(
		!owner.open(async move { in_task() }).await,
		"later work belongs to the task that opens it"
	);
}

#[tokio::test]
async fn a_detached_root_is_independent_of_the_callers_epoch_and_stops_at_the_drain_fence() {
	let supervisor = DrainSupervisor::new(3);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let parent = spawn_isolated_with_epoch(outside, ExpectedVisibilityEpoch(9), async {
				assert_eq!(current_expected_epoch(), Some(ExpectedVisibilityEpoch(9)));
				let _ = check_expected_epoch(10);
				"outdated"
			})
			.join()
			.await;
			assert_eq!(parent.into_fresh(), Err(StaleAdoption));

			let (detached, stale) = scope_expected_epoch(ExpectedVisibilityEpoch(4), async {
				try_spawn_detached_root(
					|_| {},
					&supervisor,
					|root| {
						Box::pin(async {
							let observed = current_expected_epoch();
							root.exclusive(async || observed).await
						})
					},
				)
				.unwrap()
				.join()
				.await
			})
			.await;
			assert!(!stale);
			assert_eq!(detached.into_fresh(), Ok(None));
			supervisor.drain().await;
			assert!(matches!(
				try_spawn_detached_root(|_| {}, &supervisor, |_| Box::pin(async {})),
				Err(DrainError::Draining { generation: 3 })
			));
		},
	))
	.await;
}

#[tokio::test]
async fn first_result_waits_for_cooperative_cleanup_and_releases_the_supervisor() {
	let supervisor = DrainSupervisor::new(8);
	let cleaned = Arc::new(AtomicBool::new(false));
	let ready = Arc::new(Notify::new());
	let winner = OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::default();
			let done = cleaned.clone();
			let started = ready.clone();
			group
				.try_spawn_cancellable(
					outside,
					supervisor.clone(),
					None,
					move |mut cancel| async move {
						started.notify_one();
						cancel.cancelled().await;
						done.store(true, Ordering::SeqCst);
						"late"
					},
				)
				.unwrap();
			group.spawn(outside, async move {
				ready.notified().await;
				"winner"
			});
			group.join_first().await
		},
	))
	.await;
	assert_eq!(winner.into_fresh(), Ok("winner"));
	assert!(cleaned.load(Ordering::SeqCst));

	let finished = cleaned.clone();
	cleaned.store(false, Ordering::SeqCst);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let handle = try_spawn_isolated_cancellable(
				outside,
				supervisor.clone(),
				Some(ExpectedVisibilityEpoch(5)),
				move |mut cancel| async move {
					cancel.cancelled().await;
					check_expected_epoch(5).unwrap();
					finished.store(true, Ordering::SeqCst);
				},
			)
			.unwrap();
			handle.abort_and_join().await;
		},
	))
	.await;
	assert!(cleaned.load(Ordering::SeqCst));
	assert_eq!(
		supervisor.drain().await.supervisor_id(),
		supervisor.supervisor_id()
	);
}

#[tokio::test]
async fn fail_fast_preserves_indexes_on_success_and_reports_supervisor_cancellation() {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut successes = TaskGroup::default();
			assert!(successes.is_empty());
			let (send, wait) = tokio::sync::oneshot::channel();
			successes.spawn(outside, async move {
				wait.await.unwrap();
				Ok::<_, ()>("first")
			});
			successes
				.try_spawn_with_context(
					outside,
					ChildContext::new().with_expected_epoch(ExpectedVisibilityEpoch(2)),
					async move {
						send.send(()).unwrap();
						assert!(check_expected_epoch(3).is_err());
						Ok("second")
					},
				)
				.unwrap();
			let mut outputs = successes.join_fail_fast().await.unwrap().into_iter();
			assert_eq!(outputs.next().unwrap().into_fresh(), Ok("first"));
			assert_eq!(outputs.next().unwrap().into_fresh(), Err(StaleAdoption));

			let supervisor = DrainSupervisor::new(42);
			let mut cancelled = TaskGroup::<Result<(), ()>>::new();
			cancelled
				.try_spawn_with_context(
					outside,
					ChildContext::new().abort_under(supervisor.clone()),
					std::future::pending(),
				)
				.unwrap();
			supervisor.abort_and_drain().await;
			assert!(matches!(
				cancelled.join_fail_fast().await,
				Err(TaskGroupError::Cancelled { .. })
			));
		},
	))
	.await;
}

#[tokio::test]
async fn indexed_join_propagates_the_original_panic_and_drains_blocked_siblings() {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let mut group = TaskGroup::<()>::new();
			let (hold, released) = tokio::sync::oneshot::channel::<()>();
			group.spawn(outside, async move {
				let _hold = hold;
				std::future::pending().await
			});
			group.spawn(outside, async { panic!("indexed failure") });
			let panic = AssertUnwindSafe(group.join_next_indexed())
				.catch_unwind()
				.await
				.unwrap_err();
			assert_eq!(panic.downcast_ref::<&str>(), Some(&"indexed failure"));
			assert!(released.await.is_err());
			assert!(group.join_next().await.is_none());
		},
	))
	.await;
}
