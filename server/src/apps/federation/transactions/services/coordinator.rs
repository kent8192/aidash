use super::{Manifest, Status, Vote};
use crate::{Result, federation::Federation};
use uuid::Uuid;

pub async fn status(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	id: Uuid,
) -> Result<Status> {
	crate::bootstrap::transaction_coordinator(f)
		.status(outside, id)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub async fn votes(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	id: Uuid,
) -> Result<Vec<Vote>> {
	crate::bootstrap::transaction_coordinator(f)
		.votes(outside, id)
		.await
		.map(|votes| votes.into_iter().map(Into::into).collect())
		.map_err(Into::into)
}
pub async fn submit(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	manifest: &Manifest,
) -> Result<Status> {
	submit_bound(outside, f, manifest, None).await
}
pub(super) async fn submit_bound(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	manifest: &Manifest,
	origin: Option<&super::authority::Origin>,
) -> Result<Status> {
	let origin = origin.map(Into::into);
	aidash_application::transactions::admission::submit(
		outside,
		&crate::bootstrap::transaction_admission_repository(f),
		manifest,
		origin.as_ref(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}
/// Admit inside the caller's transaction. A subject's submission passes the
/// seed its preflights were sealed with.
pub(crate) async fn submit_in(
	f: &Federation,
	manifest: &Manifest,
	seed: Option<&str>,
	origin: Option<&super::authority::Origin>,
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
) -> Result<Status> {
	let origin = origin.map(Into::into);
	aidash_application::transactions::admission::submit_in(
		&mut crate::bootstrap::transaction_admission_scope(f, tx),
		seed,
		manifest,
		origin.as_ref(),
	)
	.await
	.map(Into::into)
	.map_err(Into::into)
}

pub async fn abort(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	id: Uuid,
) -> Result<Status> {
	crate::bootstrap::transaction_coordinator(f)
		.abort(outside, id)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
/// Make one durable protocol transition using the same application workflow as recovery.
pub async fn advance(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	id: Uuid,
) -> Result<Status> {
	crate::bootstrap::transaction_coordinator(f)
		.advance(outside, id)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub async fn recover_once(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<()> {
	crate::bootstrap::transaction_coordinator(f)
		.recover_once(outside)
		.await
		.map_err(Into::into)
}
pub async fn run(f: Federation) -> Result<()> {
	let (active, aborted) = crate::bootstrap::transaction_recovery_coordinators(&f).await?;
	crate::database::provider_io::run_service("transaction coordinator", move |outside| {
		let (active, aborted) = (active.clone(), aborted.clone());
		Box::pin(async move {
			aidash_runtime::transactions::run_coordinator(outside, active, aborted)
				.await
				.map_err(Into::into)
		})
	})
	.await
}
