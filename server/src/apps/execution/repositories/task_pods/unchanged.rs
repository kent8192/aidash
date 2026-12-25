//! Which files of a Task's sandbox are still those of its Space Base (ADR 0253
//! Section 3).
use super::*;
use crate::apps::workspaces::repositories::lineage::outputs::SpaceBaseAt;
use aidash_application::tenancy::TenancyScope;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The files that a Task's own layer left as the Space Base has them that it
/// started from. Only these keep the Deliverable they have there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Unchanged {
	base: Option<SpaceBaseAt>,
	paths: BTreeSet<String>,
}

impl Unchanged {
	/// The Space Base that has the file at `path`, when the Task did not change it.
	pub(crate) fn base_of(&self, path: &str) -> Option<SpaceBaseAt> {
		self.base.filter(|_| self.paths.contains(path))
	}
}

/// Compare `files`, the digests by path in the sandbox of `task`, with what its layer
/// started from. A layer that started from the tree of another Task has that tree
/// between itself and the Space Base, so both must have the file. Reads the
/// manifests outside the transaction that finds them, so no caller may hold one:
/// that is checked also for a Task without a Space Base (ADR 0224).
pub(crate) async fn unchanged(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	task: Uuid,
	mut files: BTreeMap<&str, &str>,
) -> Result<Unchanged> {
	crate::database::provider_io::require_no_transaction("Space Base comparison");
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_discarded().eq(false))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let Some((base, layer)) = layer.and_then(|layer| Some((space_base_at(&layer)?, layer))) else {
		return Ok(Unchanged::default());
	};
	let mut versions = Vec::with_capacity(2);
	for id in BTreeSet::from([layer.base_version_id, SpaceAncestor::of(&layer).id]) {
		versions.push(stint::version(&mut tx, id).await?);
	}
	tx.commit().await?;
	for version in versions {
		let known = fold::load_base(
			store,
			tenant,
			&version.digest,
			version.manifest_bytes as u64,
		)
		.await?;
		files.retain(|path, digest| {
			known
				.get(*path)
				.is_some_and(|known| known.to_string() == *digest)
		});
	}
	Ok(Unchanged {
		base: Some(base),
		paths: files.into_keys().map(str::to_owned).collect(),
	})
}

/// The Space Base that `layer` lies over, with the Folds it rests on. `None` when
/// none of them was recorded.
pub(super) fn space_base_at(layer: &TaskLayer) -> Option<SpaceBaseAt> {
	SpaceAncestor::of(layer).seq.map(|seq| SpaceBaseAt {
		space_id: layer.scratch_space_id,
		seq,
	})
}
