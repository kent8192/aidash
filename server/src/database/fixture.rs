//! Transactions that a test opens without a token, to arrange or inspect rows.
//! Debug builds only. The `fixture-openers` check of `scripts/static_checks.py`
//! refuses this module in production code (ADR 0234).
use super::{
	native::{InScope, Pool, ReadOnlyTx, Transaction},
	scope::DatabaseScope,
};
use crate::Result;
use reinhardt::db::orm::AtomicTransaction;
use std::{future::Future, panic::Location};

pub trait PoolFixture {
	#[track_caller]
	fn begin<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a;
	#[track_caller]
	fn begin_serializable<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a;
	#[track_caller]
	fn begin_read_only<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<ReadOnlyTx>> + Send + 'a;
	#[track_caller]
	fn scoped<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	fn atomic<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	fn atomic_write<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	/// Runs each statement in a transaction of its own.
	fn in_scope<'a>(&'a self, scope: &'a DatabaseScope) -> InScope<'a>;
}

impl PoolFixture for Pool {
	#[track_caller]
	fn begin<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a {
		self.open_unlent(scope, false, Location::caller())
	}
	#[track_caller]
	fn begin_serializable<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a {
		self.open_unlent(scope, true, Location::caller())
	}
	#[track_caller]
	fn begin_read_only<'a>(
		&'a self,
		scope: &'a DatabaseScope,
	) -> impl Future<Output = Result<ReadOnlyTx>> + Send + 'a {
		self.open_read_only_unlent(scope, Location::caller())
	}
	#[track_caller]
	fn scoped<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		let run = self.scoped_disposing(scope, Location::caller(), work);
		async move { run.await.0 }
	}
	fn atomic<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		self.run_atomic(scope, work)
	}
	fn atomic_write<'a, T: 'a>(
		&'a self,
		scope: &'a DatabaseScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		self.run_atomic_write(scope, work)
	}
	fn in_scope<'a>(&'a self, scope: &'a DatabaseScope) -> InScope<'a> {
		InScope::without_token(self, scope)
	}
}
