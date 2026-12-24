//! Transactions that a test opens without a token, to arrange or inspect rows.
//! Debug builds only. The `fixture-openers` check of `scripts/static_checks.py`
//! refuses this module in production code (ADR 0234).
use super::native::{InScope, Opening, Pool, ReadOnlyTx, Transaction};
use crate::{
	Result,
	apps::identity::services::{access::Access, core::SubjectIdentity, policy::PolicyBundle},
	store::Store,
};
use aidash_application::tenancy::TenancyScope;
use reinhardt::db::orm::AtomicTransaction;
use std::{future::Future, panic::Location};

pub trait PoolFixture {
	#[track_caller]
	fn begin<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a;
	#[track_caller]
	fn begin_serializable<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a;
	#[track_caller]
	fn begin_read_only<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<ReadOnlyTx>> + Send + 'a;
	#[track_caller]
	fn scoped<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	fn atomic<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	fn atomic_write<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a;
	/// Runs each statement in a transaction of its own.
	fn in_scope<'a>(&'a self, scope: &'a TenancyScope) -> InScope<'a>;
}

impl PoolFixture for Pool {
	#[track_caller]
	fn begin<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a {
		self.open_unlent(scope, false, Location::caller())
	}
	#[track_caller]
	fn begin_serializable<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + Send + 'a {
		self.open_unlent(scope, true, Location::caller())
	}
	#[track_caller]
	fn begin_read_only<'a>(
		&'a self,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<ReadOnlyTx>> + Send + 'a {
		self.open_read_only_unlent(scope, Location::caller())
	}
	#[track_caller]
	fn scoped<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		let run = self.scoped_disposing(scope, Location::caller(), work);
		async move { run.await.0 }
	}
	fn atomic<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		self.run_atomic(scope, work)
	}
	fn atomic_write<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		self.run_atomic_write(scope, work)
	}
	fn in_scope<'a>(&'a self, scope: &'a TenancyScope) -> InScope<'a> {
		InScope::without_token(self, scope)
	}
}

pub trait AccessFixture: Sized {
	fn begin<'a>(
		store: &'a Store,
		identity: &'a SubjectIdentity,
	) -> impl Future<Output = Result<Self>> + Send + 'a;
	fn begin_subject<'a>(
		store: &'a Store,
		tenant: &'a str,
		subject: &'a str,
		exclusive: bool,
	) -> impl Future<Output = Result<Self>> + Send + 'a;
	fn begin_change<'a>(
		store: &'a Store,
		identity: &'a SubjectIdentity,
		actions: &'a [&'a str],
		read: &'a PolicyBundle,
	) -> impl Future<Output = Result<Self>> + Send + 'a;
}

impl AccessFixture for Access {
	async fn begin(store: &Store, identity: &SubjectIdentity) -> Result<Self> {
		Self::open(&Opening::fixture(), store, identity).await
	}
	async fn begin_subject(
		store: &Store,
		tenant: &str,
		subject: &str,
		exclusive: bool,
	) -> Result<Self> {
		Self::open_subject(&Opening::fixture(), store, tenant, subject, exclusive).await
	}
	async fn begin_change(
		store: &Store,
		identity: &SubjectIdentity,
		actions: &[&str],
		read: &PolicyBundle,
	) -> Result<Self> {
		Self::open_change(&Opening::fixture(), store, identity, actions, read).await
	}
}
