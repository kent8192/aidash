//! Exclusive transaction and external I/O boundaries (ADR 0234).
use std::{cell::Cell, marker::PhantomData};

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
	poisoned: &'a mut Option<&'static str>,
	operation: &'static str,
	armed: bool,
}

impl<'a> PoisonOnDrop<'a> {
	fn new(poisoned: &'a mut Option<&'static str>, operation: &'static str) -> Self {
		Self {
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
		}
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
	/// Dropping or unwinding before completion poisons this root.
	pub async fn exclusive<T>(&mut self, work: impl AsyncFnOnce() -> T) -> T {
		self.exclusive_disposing("exclusive operation", async || (work().await, true))
			.await
	}

	/// Hold the loan for a named operation and keep this root poisoned if the
	/// future is dropped, unwinds, or fails to confirm disposal (`false`).
	pub async fn exclusive_disposing<T>(
		&mut self,
		operation: &'static str,
		work: impl AsyncFnOnce() -> (T, bool),
	) -> T {
		self.assert_current_task(operation);
		let mut guard = PoisonOnDrop::new(&mut self.poisoned, operation);
		let (output, disposed) = work().await;
		if disposed {
			guard.disarm();
		}
		output
	}
}

mod tracking {
	use std::{
		collections::HashSet,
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

	// Task locals alone miss sibling futures polled by the same task.
	static ACTIVE: LazyLock<Mutex<HashSet<Owner>>> = LazyLock::new(Default::default);
	pub(super) struct Root(pub(super) Owner);
	impl Root {
		pub(super) fn enter() -> Self {
			let owner = current();
			let inserted = ACTIVE
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.insert(owner);
			assert!(inserted, "duplicate OutsideTx root");
			Self(owner)
		}
	}
	impl Drop for Root {
		fn drop(&mut self) {
			ACTIVE
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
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
			atomic::{AtomicBool, Ordering},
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
	async fn cancelled_unconfirmed_or_panicking_exclusive_poisons_the_root() {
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
	}
}
