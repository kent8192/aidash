//! A restricted source stays readable only while its reader can still open the
//! Thread it was learned from (ADR 0242). Nothing announces every policy change
//! that takes the Thread away, so each read asks the current policy.
use super::db;
use crate::{Result, authorization::access::Access};
use aidash_domain::memory::documents::ProvenanceRef;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The answers of one read. Each Thread is asked about once.
#[derive(Default)]
pub(super) struct LiveSources {
	checked: BTreeSet<Uuid>,
	threads: BTreeMap<Uuid, bool>,
	lost: BTreeSet<Uuid>,
}
impl LiveSources {
	/// Threads are locked before sources, so check everything a loop will need
	/// before its first [`Self::authority`].
	pub(super) async fn check(
		&mut self,
		access: &mut Access,
		refs: impl IntoIterator<Item = ProvenanceRef>,
	) -> Result<()> {
		let new: BTreeSet<Uuid> = refs
			.into_iter()
			.map(|r| r.source_id)
			.filter(|id| self.checked.insert(*id))
			.collect();
		let tenant = access.identity.tenant.clone();
		for (source, thread) in db::restricted_threads(&mut access.tx, &tenant, new).await? {
			let readable = match thread {
				None => false,
				Some(thread) => match self.threads.get(&thread) {
					Some(readable) => *readable,
					None => {
						let subject = access.identity.subject.clone();
						let readable =
							crate::apps::identity::services::execution::conductor::participants::reads_thread(
								access, thread, subject,
							)
							.await?;
						self.threads.insert(thread, readable);
						readable
					}
				},
			};
			if !readable {
				self.lost.insert(source);
			}
		}
		Ok(())
	}

	/// The authority over these sources, held until the caller's transaction ends.
	pub(super) async fn authority(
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
