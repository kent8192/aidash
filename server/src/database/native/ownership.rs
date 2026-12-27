//! A callback that borrows a transaction cannot start a second owner,
//! including through a captured Store or an erased Reinhardt connection.
//! Scope permissions to the future being polled so joined futures do not
//! grant one another access. Child callbacks always enter Borrowed again.
use super::*;
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};

#[derive(Clone, Copy)]
enum Use {
	Borrowed,
	Audit,
	Lease,
	Cell,
	Beside,
}

tokio::task_local! {
	static USE: Use;
}

pub(in crate::database) fn independent() -> reinhardt::db::backends::error::Result<bool> {
	match USE.try_with(|mode| *mode) {
		Err(_) => Ok(false),
		Ok(Use::Borrowed) => Err(DatabaseError::new(
			DatabaseErrorKind::Transaction,
			"Borrow the current transaction instead of opening another one",
		)
		.with_code("nested_transaction")
		.into()),
		Ok(Use::Audit | Use::Lease | Use::Cell | Use::Beside) => Ok(true),
	}
}

/// How long a transaction opened [`beside`] waits for a connection.
pub(in crate::database) const BESIDE_ADMISSION: std::time::Duration =
	std::time::Duration::from_secs(2);
/// How long a statement of a transaction opened [`beside`] waits for a lock.
pub(in crate::database) const BESIDE_LOCK_LIMIT: std::time::Duration =
	std::time::Duration::from_millis(500);

/// Whether the running future works [`beside`] a transaction it keeps open.
pub(in crate::database) fn is_beside() -> bool {
	matches!(USE.try_with(|mode| *mode), Ok(Use::Beside))
}

/// Run `work` beside a transaction the caller keeps open, such as a Tool's
/// Task Pod placement next to the Tool's authority (ADR 0220). Each
/// transaction `work` opens owns itself and commits on its own. It waits at
/// most [`BESIDE_ADMISSION`] for a connection and [`BESIDE_LOCK_LIMIT`] for
/// each lock, so it never waits on a resource that is released only when
/// the caller's transaction ends. A refusal surfaces as a transient database
/// error, and the caller ends its transaction before it tries again.
///
/// The held-transaction reports do not count this work, since its waits are
/// bounded. `aidash_beside_seconds`, labelled by `site`, records how long it
/// ran instead, so time spent beside held rows stays visible (#1847).
/// Boxed and not an `async fn`, so that callers do not carry its state.
pub(crate) fn beside<F: Future>(site: &'static str, work: F) -> impl Future<Output = F::Output> {
	let work = USE.scope(Use::Beside, Box::pin(work));
	async move {
		let started = std::time::Instant::now();
		let output = work.await;
		metrics::histogram!("aidash_beside_seconds", "site" => site)
			.record(started.elapsed().as_secs_f64());
		output
	}
}

/// Whether the transaction being opened is an independent audit.
#[cfg(any(debug_assertions, test))]
pub(in crate::database) fn auditing() -> bool {
	USE.try_with(|mode| matches!(mode, Use::Audit))
		.unwrap_or(false)
}

pub(crate) async fn borrowed<F: Future>(work: F) -> F::Output {
	USE.scope(Use::Borrowed, work).await
}

pub(crate) async fn in_other_cell<F: Future>(work: F) -> F::Output {
	USE.scope(Use::Cell, work).await
}

/// Open short transactions on the pool of another Cell than the one the caller
/// has open, and end them before it goes on (ADR 0234).
pub(crate) async fn opening_in_other_cell<T>(work: impl AsyncFnOnce(Opening) -> T) -> T {
	in_other_cell(work(Opening::lent())).await
}

/// Open short transactions under a lease the caller holds, and end them before
/// it goes on (ADR 0234).
pub(crate) async fn opening_under_lease<T>(work: impl AsyncFnOnce(Opening) -> T) -> T {
	USE.scope(Use::Lease, work(Opening::lent())).await
}

impl Pool {
	#[track_caller]
	pub(crate) fn begin_audit<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		let site = std::panic::Location::caller();
		async move {
			let mut audit = USE
				.scope(Use::Audit, self.open_unlent(scope, false, site))
				.await?;
			// An audit cursor, a unique key or a reference can be held by the
			// caller. Fail before disclosure or dispatch if evidence cannot commit.
			crate::database::authority_change::limit_locks(
				&mut *audit,
				std::time::Duration::from_secs(1),
			)
			.await?;
			Ok(audit)
		}
	}

	#[track_caller]
	pub(crate) fn begin_under_lease<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		USE.scope(
			Use::Lease,
			self.open_unlent(scope, false, std::panic::Location::caller()),
		)
	}

	#[track_caller]
	pub(crate) fn begin_in_cell<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		in_other_cell(self.open_unlent(scope, false, std::panic::Location::caller()))
	}

	/// A short read in its own transaction that takes no token, for a port that
	/// answers a caller whose transaction may still be open. It keeps to the
	/// bounds of [`beside`].
	pub async fn scoped_beside<T>(
		&self,
		site: &'static str,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T>,
	) -> Result<T> {
		beside(
			site,
			self.scoped_disposing(scope, std::panic::Location::caller(), work),
		)
		.await
		.0
	}

	/// [`Self::scoped_beside`] for a record in a Reinhardt ORM transaction.
	pub(crate) async fn atomic_beside<T>(
		&self,
		site: &'static str,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		beside(site, self.run_atomic(scope, work)).await
	}

	pub(crate) async fn serializable_in_cell(&self, scope: &TenancyScope) -> Result<Transaction> {
		in_other_cell(self.open_unlent(scope, true, std::panic::Location::caller())).await
	}
}

#[cfg(test)]
mod tests;
