//! A callback that borrows a transaction cannot start a second owner,
//! including through a captured Store or an erased Reinhardt connection.
//! Scope permissions to the future being polled so joined futures do not
//! grant one another access. Child callbacks always enter Borrowed again.
use super::*;
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};

#[derive(Clone, Copy)]
enum Use {
	Borrowed,
	Lease,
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
		Ok(Use::Lease | Use::Beside) => Ok(true),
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

pub(crate) async fn borrowed<F: Future>(work: F) -> F::Output {
	USE.scope(Use::Borrowed, work).await
}

impl Pool {
	#[track_caller]
	pub(crate) fn begin_under_lease<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		USE.scope(
			Use::Lease,
			self.open_unlent(scope, false, std::panic::Location::caller()),
		)
	}

	/// A short read in its own transaction that takes no token, for a port that
	/// answers a caller whose transaction may still be open. It keeps to the
	/// bounds of [`beside`].
	pub async fn scoped_beside<T>(
		&self,
		site: &'static str,
		scope: &DatabaseScope,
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
		scope: &DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		beside(site, self.run_atomic(scope, work)).await
	}
}

#[cfg(test)]
mod tests;
