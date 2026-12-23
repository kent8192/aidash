//! A prepared grant never permits disclosure after current source authority has expired.
use crate::{Error, Result, ports::authorization::source::snapshot::SnapshotScope};
use aidash_domain::ForbiddenReason;
use aidash_domain::ThreadSnapshot;
use uuid::Uuid;
/// The caller retains the current description lease through completion and audit.
pub async fn read<S: SnapshotScope + ?Sized>(
	scope: &mut S,
	grant: Uuid,
	thread: Uuid,
) -> Result<ThreadSnapshot> {
	scope.select_read_grant(grant);
	let snapshot = scope.thread_snapshot(thread).await?;
	if !scope.snapshot_grant_live(grant).await? {
		return Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked,
		));
	}
	Ok(snapshot)
}
#[cfg(test)]
mod tests;
