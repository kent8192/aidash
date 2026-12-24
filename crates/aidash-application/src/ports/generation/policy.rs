//! A policy scope owns one transaction through its authorization and history.
use crate::Result;
use crate::tenancy::TenancyScope;
use aidash_domain::{
	generation::policy::{Policy, Spec},
	identity::Principal,
	registry::EntityRef,
};
use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait PolicySession: Send {
	async fn bindings(
		&mut self,
		entry: &aidash_domain::registry::Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot>;
	async fn decide(&mut self, id: &str, action: &str) -> Result<bool>;
	/// Whether the caller holds `secret.use` on the Tenant Secret `name` (ADR 0051).
	async fn may_use_secret(&mut self, name: &str) -> Result<bool>;
	async fn bundle(&mut self, tenant: &str) -> Result<Value>;
	async fn previous(&mut self, tenant: &str, id: &str, revision: i64) -> Result<Option<Value>>;
	async fn approved(&mut self, tenant: &str, reference: &EntityRef) -> Result<Option<Value>>;
	async fn compare_and_set(
		&mut self,
		tenant: &str,
		id: &str,
		expected: i64,
		spec: &Spec,
	) -> Result<Option<i64>>;
	async fn history(
		&mut self,
		tenant: &str,
		id: &str,
		revision: i64,
		spec: &Spec,
		actor: &str,
	) -> Result<()>;
	async fn load(&mut self, tenant: &str, id: &str, exclusive: bool) -> Result<Policy>;
}
/// Work that borrows one [`PolicySession`] and leaves the transaction with its scope.
pub type PolicySessionWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn PolicySession,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait GenerationPolicies: Send + Sync {
	fn principal(&self) -> &Principal;
	async fn ids(&self, outside: &mut crate::OutsideTx, tenant: &str) -> Result<Vec<String>>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		scope: &'o TenancyScope,
		exclusive: bool,
		work: PolicySessionWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn GenerationPolicies,
	outside: &'o mut crate::OutsideTx,
	scope: &'o TenancyScope,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn PolicySession,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	repository
		.with_scope(
			outside,
			scope,
			exclusive,
			Box::new(move |session, within| {
				Box::pin(async move {
					let value = work(session, within).await?;
					*slot_for_work.lock().expect("generation policy slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("generation policy slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}
