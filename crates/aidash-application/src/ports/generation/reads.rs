//! Read leases preserve one caller authority through paginated disclosure.
use super::visibility::GenerationVisibility;
use crate::Result;
use aidash_domain::{
	generation::requests::{History, Request, Usage},
	identity::Principal,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait GenerationPages: Send {
	async fn page(
		&mut self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		offset: usize,
	) -> Result<Vec<Request>>;
}
#[async_trait]
pub trait GenerationReadScope: GenerationVisibility {
	async fn job(&mut self, tenant: &str, id: Uuid) -> Result<Option<Request>>;
	async fn history(&mut self, tenant: &str, id: Uuid) -> Result<Vec<History>>;
	async fn usage(&mut self, tenant: &str, id: Uuid) -> Result<Usage>;
	async fn specification(&mut self, tenant: &str, id: Uuid) -> Result<Value>;
}
/// Work that borrows one [`GenerationReadScope`] and leaves the transaction with its scope.
pub type GenerationReadScopeWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn GenerationReadScope,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait GenerationReads: Send + Sync {
	fn principal(&self) -> &Principal;
	async fn pages(&self) -> Result<Box<dyn GenerationPages>>;
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		work: GenerationReadScopeWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}

pub async fn in_scope<'o, T: Send + 'static>(
	repository: &'o dyn GenerationReads,
	outside: &'o mut crate::OutsideTx,
	work: impl for<'s> FnOnce(
		&'s mut dyn GenerationReadScope,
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
			Box::new(move |scope, within| {
				Box::pin(async move {
					let value = work(scope, within).await?;
					*slot_for_work.lock().expect("generation read slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	Ok(slot
		.lock()
		.expect("generation read slot")
		.take()
		.expect("with_scope returned Ok without running closure"))
}
