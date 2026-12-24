//! Memory work opens a fresh transaction for each phase, so that no database
//! transaction spans a provider call (ADR 0234).
use super::access::Lease;
use crate::{Error, Result};

/// What one phase does under its lease.
pub(crate) type PhaseWork<'o> = Box<
	dyn for<'l, 'a> FnOnce(
			&'l mut Lease<'a>,
			aidash_application::outside_tx::Within<'a, 'o>,
		) -> futures_util::future::BoxFuture<'l, Result<()>>
		+ Send
		+ 'o,
>;

/// Opens a fresh short-lived [`Lease`] for each Memory Read or Write phase so
/// no database transaction spans a provider call (ADR 0234).
pub(crate) trait PhaseLease: Send + Sync {
	fn with_lease<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		writes: bool,
		work: PhaseWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}

pub(crate) async fn with_phase<'o, T: Send + 'static>(
	open: &'o dyn PhaseLease,
	outside: &'o mut aidash_application::OutsideTx,
	writes: bool,
	work: impl for<'l, 'a> FnOnce(
		&'l mut Lease<'a>,
		aidash_application::outside_tx::Within<'a, 'o>,
	) -> futures_util::future::BoxFuture<'l, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	open.with_lease(
		outside,
		writes,
		Box::new(move |lease, within| {
			Box::pin(async move {
				let value = work(lease, within).await?;
				*slot_for_work.lock().expect("phase lease slot") = Some(value);
				Ok(())
			})
		}),
	)
	.await?;
	slot.lock()
		.expect("phase lease slot")
		.take()
		.ok_or_else(|| Error::Internal("phase lease lost its value".into()))
}
