//! Origin-owned provider usage delegates current authority and atomic accounting.
#[path = "remote/dispatch.rs"]
pub(crate) mod dispatch;
#[path = "remote/protocol.rs"]
pub(crate) mod protocol;
use crate::{
	Result,
	authorization::access::Access,
	database::{
		leased_settlement::{SettlementError, SettlementPolicy, retry_settlement},
		retry::Bounded,
	},
	store::Store,
};
pub use aidash_domain::generation::remote::Ancestor;
pub(crate) use aidash_domain::generation::remote::{Finalization, Purpose, Reserved, Usage};
use std::time::Duration;

pub(crate) async fn lineage(access: &mut Access, node: &str) -> Result<Vec<Ancestor>> {
	aidash_application::generation::reservation::lineage(
		&mut crate::bootstrap::generation_usage_authority_scope(access),
		node,
	)
	.await
	.map_err(Into::into)
}
/// How long a reservation waits out other attempts on the same budget. The
/// budget covers every step: connection, INSERT, locks and COMMIT.
const RESERVATION_POLICY: SettlementPolicy = SettlementPolicy {
	retry: Bounded {
		max_attempts: 8,
		first: Duration::from_millis(25),
		cap: Duration::from_millis(250),
		budget: Duration::from_secs(5),
	},
	lock_reserve: Duration::from_millis(250),
	max_lock_timeout: Duration::from_secs(2),
};

/// Reserve in a transaction of its own. That transaction holds the attempt before
/// the budgets, so a budget another attempt is charging refuses it instead of
/// making it wait. This is the owner that starts it over: a caller that saw the
/// refusal would abort an attempt that nothing forbids. A repeat is safe, because
/// the attempt and its digest identify a reservation that was saved already.
pub(crate) async fn reserve(
	access: &mut Access,
	store: &Store,
	usage: &Usage,
) -> Result<Vec<Reserved>> {
	let tenancy = access.tenancy()?;
	let repository = &crate::bootstrap::generation_reservation_repository(store, tenancy);
	// Attempts run one after another; the mutex only lends `access` to each.
	let access = &tokio::sync::Mutex::new(access);
	retry_settlement(
		"generation_reservation",
		RESERVATION_POLICY,
		|_| async move {
			let mut access = access.lock().await;
			aidash_application::generation::reservation::reserve(
				&mut crate::bootstrap::generation_usage_authority_scope(&mut access),
				repository,
				usage,
			)
			.await
			.map_err(Into::into)
		},
	)
	.await
	.map_err(SettlementError::into_error)
}
/// Called only by the bound dispatcher's authenticated finalization path.
pub(crate) async fn finalize(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	usage: &Usage,
	result: &Finalization,
) -> Result<()> {
	aidash_application::generation::settlement::finalize(
		&crate::bootstrap::generation_settlement_repository(
			store,
			store
				.remote_tenancy(outside, usage.admission_id, usage.grant_id)
				.await?,
		),
		usage,
		result,
	)
	.await
	.map_err(Into::into)
}
