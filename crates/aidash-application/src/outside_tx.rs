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
	#[cfg(any(debug_assertions, test))]
	owner: tracking::Owner,
	#[cfg(any(debug_assertions, test))]
	check: fn(&'static str),
}

impl OutsideTx {
	/// Only task execution roots may issue a loan. Supply the backend's
	/// strict open-transaction check, including at root issuance.
	pub async fn with_root<T>(
		check: fn(&'static str),
		work: impl for<'a> AsyncFnOnce(&'a mut Self) -> T,
	) -> T {
		#[cfg(any(debug_assertions, test))]
		let root = tracking::Root::enter();
		#[cfg(not(any(debug_assertions, test)))]
		let _ = check;
		let mut token = Self {
			marker: PhantomData,
			#[cfg(any(debug_assertions, test))]
			owner: root.0,
			#[cfg(any(debug_assertions, test))]
			check,
		};
		token.assert_current_task("OutsideTx root");
		work(&mut token).await
	}

	/// Check at dispatch or transaction entry, including after deferred setup.
	#[track_caller]
	pub fn assert_current_task(&self, operation: &'static str) {
		#[cfg(any(debug_assertions, test))]
		{
			assert_eq!(self.owner, tracking::current(), "OutsideTx crossed tasks");
			(self.check)(operation);
		}
		#[cfg(not(any(debug_assertions, test)))]
		let _ = operation;
	}

	/// Hold the loan through the entire operation, including cleanup.
	pub async fn exclusive<T>(&mut self, work: impl AsyncFnOnce() -> T) -> T {
		self.assert_current_task("exclusive operation");
		work().await
	}
}

#[cfg(any(debug_assertions, test))]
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
			let inserted = ACTIVE.lock().unwrap().insert(owner);
			assert!(inserted, "duplicate OutsideTx root");
			Self(owner)
		}
	}
	impl Drop for Root {
		fn drop(&mut self) {
			ACTIVE.lock().unwrap().remove(&self.0);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;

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
}
