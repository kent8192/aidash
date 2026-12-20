//! Exclusive transaction and external I/O boundaries (ADR 0234).
use std::{
	cell::Cell,
	future::Future,
	marker::PhantomData,
	pin::Pin,
	task::{Context, Poll},
};

/// A task root lends this capability for one operation at a time.
///
/// A transaction consumes the borrow until disposal. Its callback cannot
/// dispatch, open another transaction, or spawn a child on the same token.
///
/// ```compile_fail,E0500
/// use aidash_application::OutsideTx;
/// async fn dispatch(_: &mut OutsideTx) {}
/// async fn bad(token: &mut OutsideTx) {
///     token.exclusive(async || dispatch(token).await).await;
/// }
/// ```
/// ```compile_fail,E0500
/// use aidash_application::OutsideTx;
/// async fn bad(token: &mut OutsideTx) {
///     token.exclusive(async || token.exclusive(async || {}).await).await;
/// }
/// ```
/// ```compile_fail,E0499
/// use aidash_application::OutsideTx;
/// async fn dispatch(_: &mut OutsideTx) {}
/// async fn bad(token: &mut OutsideTx) {
///     let first = dispatch(token);
///     let second = dispatch(token);
///     first.await;
///     second.await;
/// }
/// ```
/// ```compile_fail
/// use aidash_application::OutsideTx;
/// let token = OutsideTx { marker: std::marker::PhantomData };
/// ```
/// ```compile_fail,E0277
/// fn needs_clone<T: Clone>() {}
/// needs_clone::<aidash_application::OutsideTx>();
/// ```
/// ```compile_fail,E0277
/// fn needs_default<T: Default>() {}
/// needs_default::<aidash_application::OutsideTx>();
/// ```
/// ```compile_fail,E0277
/// fn needs_send<T: Send>() {}
/// needs_send::<&aidash_application::OutsideTx>();
/// ```
/// ```compile_fail
/// use aidash_application::OutsideTx;
/// async fn escape() -> &'static mut OutsideTx {
///     OutsideTx::with_root(|_| {}, async |token| token).await
/// }
/// ```
pub struct OutsideTx {
	marker: PhantomData<Cell<()>>,
	owner: tracking::Owner,
	check: fn(&'static str),
	poisoned: Option<&'static str>,
}

struct PoisonOnDrop<'a> {
	owner: tracking::Owner,
	poisoned: &'a mut Option<&'static str>,
	operation: &'static str,
	armed: bool,
}

impl<'a> PoisonOnDrop<'a> {
	fn new(
		owner: tracking::Owner,
		poisoned: &'a mut Option<&'static str>,
		operation: &'static str,
	) -> Self {
		Self {
			owner,
			poisoned,
			operation,
			armed: true,
		}
	}

	fn disarm(&mut self) {
		self.armed = false;
	}
}

impl Drop for PoisonOnDrop<'_> {
	fn drop(&mut self) {
		if self.armed {
			*self.poisoned = Some(self.operation);
			tracking::poison(self.owner, self.operation);
		}
	}
}

struct ExclusivePoll<F> {
	owner: tracking::Owner,
	future: Pin<Box<F>>,
}

impl<F: Future> Future for ExclusivePoll<F> {
	type Output = F::Output;

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		self.future.as_mut().poll(cx)
	}
}

impl OutsideTx {
	/// Only task execution roots may issue a loan. Supply the backend's
	/// strict open-transaction check, including at root issuance.
	pub async fn with_root<T>(
		check: fn(&'static str),
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> T,
	) -> T {
		let root = tracking::Root::enter();
		let mut token = Self {
			marker: PhantomData,
			owner: root.0,
			check,
			poisoned: None,
		};
		token.assert_current_task("OutsideTx root");
		work(&mut token).await
	}

	/// Check at dispatch or transaction entry, including after deferred setup.
	#[track_caller]
	pub fn assert_current_task(&self, operation: &'static str) {
		if let Some(prior) = self.poisoned {
			panic!("OutsideTx cannot run {operation} after unconfirmed disposal of {prior}");
		}
		assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
		(self.check)(operation);
	}

	/// Hold the loan through the entire operation, including cleanup.
	/// Dropping or unwinding before completion poisons this task.
	pub async fn exclusive<T>(&mut self, work: impl AsyncFnOnce() -> T) -> T {
		self.exclusive_disposing("exclusive operation", async || (work().await, true))
			.await
	}

	/// Hold the loan for a named operation and keep this task poisoned if the
	/// future is dropped, unwinds, or fails to confirm disposal (`false`).
	pub async fn exclusive_disposing<T>(
		&mut self,
		operation: &'static str,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		self.assert_current_task(operation);
		let owner = self.owner;
		let mut guard = PoisonOnDrop::new(owner, &mut self.poisoned, operation);
		let (output, disposed) = ExclusivePoll {
			owner,
			future: Box::pin(work()),
		}
		.await;
		if disposed {
			guard.disarm();
		}
		output
	}

	/// Forward the backend's open-transaction check to an isolated child root.
	pub(crate) fn root_check(&self) -> fn(&'static str) {
		self.check
	}
}

mod tracking {
	use std::{
		collections::{HashMap, HashSet},
		sync::{LazyLock, Mutex},
	};
	#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
	pub(super) enum Owner {
		Task(tokio::task::Id),
		Thread(std::thread::ThreadId),
	}
	pub(super) fn current() -> Owner {
		tokio::task::try_id()
			.map(Owner::Task)
			.unwrap_or_else(|| Owner::Thread(std::thread::current().id()))
	}

	// Task locals alone miss sibling futures polled by the same task. Keep
	// unconfirmed-disposal fences past Root::drop so a later root on the same
	// task cannot clear an in-flight rollback fence.
	#[derive(Default)]
	struct State {
		active: HashSet<Owner>,
		poisoned: HashMap<Owner, &'static str>,
	}

	static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

	pub(super) fn poison(owner: Owner, operation: &'static str) {
		STATE
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.poisoned
			.entry(owner)
			.or_insert(operation);
	}

	pub(super) struct Root(pub(super) Owner);
	impl Root {
		pub(super) fn enter() -> Self {
			let owner = current();
			let mut state = STATE
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			if let Some(prior) = state.poisoned.get(&owner).copied() {
				panic!("OutsideTx cannot issue root after unconfirmed disposal of {prior}");
			}
			let inserted = state.active.insert(owner);
			assert!(inserted, "duplicate OutsideTx root");
			Self(owner)
		}
	}
	impl Drop for Root {
		fn drop(&mut self) {
			STATE
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.active
				.remove(&self.0);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_util::FutureExt;
	use std::{
		panic::AssertUnwindSafe,
		sync::{
			Arc,
			atomic::{AtomicBool, AtomicUsize, Ordering},
		},
	};

	#[tokio::test]
	async fn a_cancelled_or_panicking_root_releases_issuance() {
		let pending = OutsideTx::with_root(|_| {}, async |_| std::future::pending::<()>().await);
		let mut first = Box::pin(pending);
		assert!(futures_util::poll!(&mut first).is_pending());
		let sibling = OutsideTx::with_root(|_| {}, async |_| {});
		assert!(AssertUnwindSafe(sibling).catch_unwind().await.is_err());
		drop(first);

		let nested = OutsideTx::with_root(
			|_| {},
			async |_| {
				OutsideTx::with_root(|_| {}, async |_| {}).await;
			},
		);
		assert!(AssertUnwindSafe(nested).catch_unwind().await.is_err());
		OutsideTx::with_root(|_| {}, async |_| {}).await;
	}

	#[tokio::test]
	async fn a_suspended_loan_cannot_resume_dispatch_on_another_task() {
		let (send, receive) = tokio::sync::oneshot::channel();
		let mut root = Box::pin(OutsideTx::with_root(
			|_| {},
			async move |token| {
				receive.await.unwrap();
				token.exclusive(async || {}).await;
			},
		));
		assert!(futures_util::poll!(&mut root).is_pending());
		send.send(()).unwrap();
		let error = tokio::spawn(root).await.unwrap_err().into_panic();
		let message = error.downcast::<String>().unwrap();
		assert!(message.contains("OutsideTx crossed tasks"));
		OutsideTx::with_root(|_| {}, async |_| {}).await;
	}

	#[tokio::test]
	async fn a_suspended_exclusive_operation_rechecks_task_ownership_without_rechecking_open_tx() {
		static CHECK_CALLS: AtomicUsize = AtomicUsize::new(0);
		fn count_check(_: &'static str) {
			CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
		}

		// Resuming on the same task rechecks ownership without rerunning `check`.
		tokio::spawn(async {
			CHECK_CALLS.store(0, Ordering::SeqCst);
			let (send, receive) = tokio::sync::oneshot::channel();
			let mut root = Box::pin(OutsideTx::with_root(count_check, async move |token| {
				token
					.exclusive(async move || {
						receive.await.unwrap();
					})
					.await;
			}));
			assert!(futures_util::poll!(&mut root).is_pending());
			// Once at root entry, once at exclusive entry.
			assert_eq!(CHECK_CALLS.load(Ordering::SeqCst), 2);
			send.send(()).unwrap();
			root.await;
			assert_eq!(CHECK_CALLS.load(Ordering::SeqCst), 2);
		})
		.await
		.unwrap();

		// Moving a suspended exclusive operation onto another task panics on resume
		// before running the rest of the closure.
		let resumed_on_other = Arc::new(AtomicBool::new(false));
		let resumed_flag = resumed_on_other.clone();
		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (send, receive) = tokio::sync::oneshot::channel();
		let mut root = Box::pin(OutsideTx::with_root(
			|_| {},
			async move |token| {
				token
					.exclusive(async move || {
						entered_tx.send(()).unwrap();
						receive.await.unwrap();
						resumed_flag.store(true, Ordering::SeqCst);
					})
					.await;
			},
		));
		tokio::select! {
			() = &mut root => panic!("root completed before suspension"),
			result = entered_rx => result.unwrap(),
		}
		send.send(()).unwrap();
		let error = tokio::spawn(root).await.unwrap_err().into_panic();
		let message = error.downcast::<String>().unwrap();
		assert!(message.contains("OutsideTx crossed tasks"), "{message}");
		assert!(!resumed_on_other.load(Ordering::SeqCst));
	}

	#[tokio::test]
	async fn cancelled_unconfirmed_or_panicking_exclusive_poisons_the_task_across_roots() {
		tokio::spawn(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					let mut op = Box::pin(token.exclusive_disposing("test scope", async || {
						std::future::pending::<()>().await;
						((), true)
					}));
					assert!(futures_util::poll!(&mut op).is_pending());
					drop(op);

					let ran = Arc::new(AtomicBool::new(false));
					let ran_flag = ran.clone();
					let error = AssertUnwindSafe(token.exclusive(async move || {
						ran_flag.store(true, Ordering::SeqCst);
					}))
					.catch_unwind()
					.await
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of test scope"));
					assert!(!ran.load(Ordering::SeqCst));
				},
			)
			.await;

			let ran = Arc::new(AtomicBool::new(false));
			let ran_flag = ran.clone();
			let error = AssertUnwindSafe(OutsideTx::with_root(
				|_| {},
				async move |_| {
					ran_flag.store(true, Ordering::SeqCst);
				},
			))
			.catch_unwind()
			.await
			.unwrap_err();
			let message = error.downcast::<String>().unwrap();
			assert!(message.contains("unconfirmed disposal of test scope"));
			assert!(!ran.load(Ordering::SeqCst));
		})
		.await
		.unwrap();

		tokio::spawn(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					token
						.exclusive_disposing("unconfirmed scope", async || ((), false))
						.await;
					let error = std::panic::catch_unwind(AssertUnwindSafe(|| {
						token.assert_current_task("after unconfirmed");
					}))
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of unconfirmed scope"));
				},
			)
			.await;
		})
		.await
		.unwrap();

		tokio::spawn(async {
			OutsideTx::with_root(
				|_| {},
				async |token| {
					let panicked = AssertUnwindSafe(token.exclusive(async || {
						panic!("boom");
					}))
					.catch_unwind()
					.await;
					assert!(panicked.is_err());
					let error = std::panic::catch_unwind(AssertUnwindSafe(|| {
						token.assert_current_task("after panic");
					}))
					.unwrap_err();
					let message = error.downcast::<String>().unwrap();
					assert!(message.contains("unconfirmed disposal of exclusive operation"));
				},
			)
			.await;
		})
		.await
		.unwrap();
	}
}
