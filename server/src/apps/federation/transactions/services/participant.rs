//! Participant adapters share the application workflow and native persistence scope.
use super::{LocalStatus, Share};
use crate::{Result, federation::Federation};
use aidash_application::federation::inbound::Admitted;

fn participant(
	f: &Federation,
	admitted: Option<&Admitted>,
) -> aidash_application::transactions::participation::Participant {
	match admitted {
		Some(admitted) => crate::bootstrap::transaction_participant_as(f, admitted),
		None => crate::bootstrap::transaction_participant(f),
	}
}

pub async fn reserve(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: Option<&Admitted>,
	caller: &str,
	manifest: &Share,
) -> Result<LocalStatus> {
	crate::apps::federation::transactions::repositories::participation::require_live_participant(
		outside, f, manifest,
	)
	.await?;
	participant(f, admitted)
		.reserve(outside, caller, manifest)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub async fn prepare(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: Option<&Admitted>,
	caller: &str,
	manifest: &Share,
) -> Result<LocalStatus> {
	crate::apps::federation::transactions::repositories::participation::require_live_participant(
		outside, f, manifest,
	)
	.await?;
	participant(f, admitted)
		.prepare(outside, caller, manifest)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub async fn finish(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	admitted: Option<&Admitted>,
	caller: &str,
	manifest: &Share,
) -> Result<LocalStatus> {
	participant(f, admitted)
		.finish(outside, caller, manifest)
		.await
		.map(Into::into)
		.map_err(Into::into)
}
pub async fn recover_once(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
) -> Result<usize> {
	crate::bootstrap::transaction_participant(f)
		.recover_once(outside)
		.await
		.map_err(Into::into)
}

pub async fn run(outside: &mut aidash_application::OutsideTx, f: Federation) -> Result<()> {
	aidash_runtime::transactions::run_participant(
		outside,
		crate::bootstrap::transaction_participant(&f),
	)
	.await
	.map_err(Into::into)
}
