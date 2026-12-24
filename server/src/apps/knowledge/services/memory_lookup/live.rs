//! A restricted source stays readable only while its reader can still open the
//! Threads it was learned from (ADR 0242). Nothing announces every policy change
//! that takes a Thread away, so each read asks the current policy.
use super::db;
use crate::{
	Result, apps::identity::services::execution::conductor::participants::reads_thread,
	authorization::access::Access,
};
use aidash_domain::memory::documents::ProvenanceRef;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The answers of one read. Each Thread is asked about once.
#[derive(Default)]
pub(crate) struct LiveSources {
	checked: BTreeSet<Uuid>,
	threads: BTreeMap<Uuid, bool>,
	lost: BTreeSet<Uuid>,
}
impl LiveSources {
	/// Threads are locked before sources, so check everything a loop will need
	/// before its first [`Self::authority`].
	pub(crate) async fn check(
		&mut self,
		access: &mut Access,
		refs: impl IntoIterator<Item = ProvenanceRef>,
	) -> Result<()> {
		self.check_ids(access, refs.into_iter().map(|r| r.source_id))
			.await
	}

	/// Check live thread-read authority for the given `memory_sources` IDs.
	pub(crate) async fn check_ids(
		&mut self,
		access: &mut Access,
		ids: impl IntoIterator<Item = Uuid>,
	) -> Result<()> {
		let new: BTreeSet<Uuid> = ids
			.into_iter()
			.filter(|id| self.checked.insert(*id))
			.collect();
		let tenant = access.identity.tenant.clone();
		for (source, restriction) in db::restricted_threads(&mut access.tx, &tenant, new).await? {
			match restriction {
				db::Restriction::Unrecoverable => {
					self.lost.insert(source);
				}
				db::Restriction::Threads(threads) => {
					for thread in threads {
						let readable = match self.threads.get(&thread) {
							Some(readable) => *readable,
							None => {
								let subject = access.identity.subject.clone();
								let readable = reads_thread(access, thread, subject).await?;
								self.threads.insert(thread, readable);
								readable
							}
						};
						if !readable {
							self.lost.insert(source);
							break;
						}
					}
				}
			}
		}
		Ok(())
	}

	/// The sources that the reader has lost, of those checked so far.
	pub(crate) fn lost(&self) -> &BTreeSet<Uuid> {
		&self.lost
	}

	/// The authority over these sources, held until the caller's transaction ends.
	pub(crate) async fn authority(
		&mut self,
		access: &mut Access,
		refs: &[ProvenanceRef],
	) -> Result<db::Authority> {
		self.check(access, refs.iter().copied()).await?;
		let tenant = access.identity.tenant.clone();
		let mut authority = db::Authority::load(&mut access.tx, &tenant, refs, true).await?;
		authority.lose(&self.lost);
		Ok(authority)
	}
}
