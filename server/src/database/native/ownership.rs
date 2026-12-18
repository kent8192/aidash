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
		Ok(Use::Audit | Use::Lease | Use::Cell) => Ok(true),
	}
}

pub(crate) async fn borrowed<F: Future>(work: F) -> F::Output {
	USE.scope(Use::Borrowed, work).await
}

pub(crate) async fn in_other_cell<F: Future>(work: F) -> F::Output {
	USE.scope(Use::Cell, work).await
}

impl Pool {
	#[track_caller]
	pub(crate) fn begin_audit<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		let site = std::panic::Location::caller();
		async move {
			let mut audit = USE.scope(Use::Audit, self.open(scope, false, site)).await?;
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
			self.open(scope, false, std::panic::Location::caller()),
		)
	}

	#[track_caller]
	pub(crate) fn begin_in_cell<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		in_other_cell(self.open(scope, false, std::panic::Location::caller()))
	}

	pub(crate) async fn serializable_in_cell(&self, scope: &TenancyScope) -> Result<Transaction> {
		in_other_cell(self.begin_serializable(scope)).await
	}

	pub(crate) async fn atomic_in_cell<T>(
		&self,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		in_other_cell(self.atomic(scope, work)).await
	}
}
