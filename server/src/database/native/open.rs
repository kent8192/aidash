//! A transaction that keeps its task's token until it ends (ADR 0234).
use super::{Pool, Result, Transaction, is_unconfirmed_disposal, with_disposal_fence};
use aidash_application::{OutsideTx, tenancy::TenancyScope};
use std::{
	future::Future,
	ops::{Deref, DerefMut},
	panic::Location,
};

const OPEN: &str = "an open transaction";

/// Leave to open a transaction, which [`with_disposal_fence`] gives to the
/// work it runs while the task's token is lent to it. [`Pool::open`] and what is
/// built on it ask for one, so that a function which opens a transaction for its
/// caller shows it in its signature and cannot be called without the token.
///
/// It has no lifetime, because a future that carries one is not `Send`
/// (rust-lang/rust#100013). Never return or store it.
pub(crate) struct Opening(());

impl Opening {
	pub(super) fn lent() -> Self {
		Self(())
	}

	/// Leave without a token, for [`fixture`](crate::database::fixture) alone.
	#[cfg(debug_assertions)]
	pub(in crate::database) fn fixture() -> Self {
		Self(())
	}
}

/// Work in an open transaction, with the loan of the token that opened it.
/// While it lives, its task can neither open another transaction nor call out.
///
/// Dropping it rolls back, as dropping the transaction alone does. The next
/// operation on the token waits until that rollback is confirmed, so an early
/// return leaves a token that a loop can go on with. Cancelling a commit or a
/// rollback leaves a token that refuses the next operation: the outcome is
/// unknown.
///
/// ```compile_fail,E0499
/// # async fn nested(
/// #     pool: &aidash_server::database::native::Pool,
/// #     outside: &mut aidash_application::OutsideTx,
/// #     scope: &aidash_application::tenancy::TenancyScope,
/// # ) -> aidash_server::Result<()> {
/// let first = pool.begin_with(outside, scope).await?;
/// let second = pool.begin_with(outside, scope).await?;
/// first.commit().await?;
/// second.commit().await
/// # }
/// ```
pub struct Open<'o, T> {
	outside: &'o mut OutsideTx,
	work: T,
}

impl<T> Deref for Open<'_, T> {
	type Target = T;
	fn deref(&self) -> &T {
		&self.work
	}
}

impl<T> DerefMut for Open<'_, T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.work
	}
}

impl<'o, T> Open<'o, T> {
	/// Open the transaction in `open` on the token.
	pub(crate) async fn with(
		outside: &'o mut OutsideTx,
		open: impl AsyncFnOnce(Opening) -> Result<T>,
	) -> Result<Self> {
		outside.may_leave(OPEN);
		let work =
			with_disposal_fence(outside, OPEN, async |opening| ended(open(opening).await)).await?;
		outside.may_leave(OPEN);
		Ok(Self { outside, work })
	}

	/// Like [`Self::with`], for an opener that also works on the token before it
	/// opens the transaction it returns.
	pub(crate) async fn lending(
		outside: &'o mut OutsideTx,
		open: impl AsyncFnOnce(&mut OutsideTx) -> Result<T>,
	) -> Result<Self> {
		let work = open(&mut *outside).await?;
		outside.may_leave(OPEN);
		Ok(Self { outside, work })
	}

	/// Like [`Self::lending`], for an opener that may find nothing to open.
	pub(crate) async fn lending_some(
		outside: &'o mut OutsideTx,
		open: impl AsyncFnOnce(&mut OutsideTx) -> Result<Option<T>>,
	) -> Result<Option<Self>> {
		let Open { outside, work } = Open::lending(outside, open).await?;
		Ok(work.map(|work| Self { outside, work }))
	}

	/// The open transaction alone, for an opener that returns it to
	/// [`Self::lending`].
	pub(crate) fn detach(self) -> T {
		self.work
	}

	/// End the transaction in `end`, which says whether its connection was
	/// confirmed closed, and go on with the token.
	pub(crate) async fn end<R>(
		self,
		end: impl AsyncFnOnce(T) -> (R, bool),
	) -> (R, &'o mut OutsideTx) {
		let Self { outside, work } = self;
		let ended = outside.close(OPEN, async || end(work).await).await;
		(ended, outside)
	}
}

/// `result` with whether it leaves the connections it used confirmed closed.
pub(crate) fn ended<T>(result: Result<T>) -> (Result<T>, bool) {
	let disposed = result
		.as_ref()
		.err()
		.is_none_or(|error| !is_unconfirmed_disposal(error));
	(result, disposed)
}

impl<'o, T, U> Open<'o, (T, U)> {
	/// The open transaction and what its opener read besides.
	pub(crate) fn split(self) -> (Open<'o, T>, U) {
		let Self {
			outside,
			work: (work, beside),
		} = self;
		(Open { outside, work }, beside)
	}
}

impl Open<'_, Transaction> {
	pub async fn commit(self) -> Result<()> {
		self.end(async |tx| ended(tx.commit().await)).await.0
	}

	pub async fn rollback(self) -> Result<()> {
		self.end(async |tx| ended(tx.rollback().await)).await.0
	}

	/// Like [`Transaction::abandon`].
	pub(crate) async fn abandon(self, cause: crate::Error) -> crate::Error {
		self.end(async |tx| {
			let error = tx.abandon(cause).await;
			let disposed = !is_unconfirmed_disposal(&error);
			(error, disposed)
		})
		.await
		.0
	}
}

impl Pool {
	/// Open a transaction in `scope` that keeps `outside` until it ends.
	#[track_caller]
	pub fn begin_with<'a, 'o: 'a>(
		&'a self,
		outside: &'o mut OutsideTx,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Open<'o, Transaction>>> + use<'a, 'o> {
		let site = Location::caller();
		Open::with(outside, async move |_opening| {
			self.open_unlent(scope, false, site).await
		})
	}

	/// Like [`Self::begin_with`], at the serializable isolation level.
	#[track_caller]
	pub fn begin_serializable_with<'a, 'o: 'a>(
		&'a self,
		outside: &'o mut OutsideTx,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Open<'o, Transaction>>> + use<'a, 'o> {
		let site = Location::caller();
		Open::with(outside, async move |_opening| {
			self.open_unlent(scope, true, site).await
		})
	}
}
