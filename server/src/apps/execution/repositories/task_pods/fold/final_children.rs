//! The logical upper at the instant a parent completes. Its immutable child inputs
//! can be committed with the parent without changing a still-running preview's PVC.
use super::*;

/// Keep what the Fold did not publish: `None` when nothing is left. `own` is
/// what the parent changed over the tree [`restore`] lays the archive on. The
/// size counts each distinct blob once.
pub(super) async fn retain(
	outside: &mut aidash_application::OutsideTx,
	children: FinalChildren,
	draft: &mut Draft,
	accepted: &BTreeSet<String>,
	own: BTreeMap<String, Option<Digest>>,
) -> Result<Option<(NewVersion, i64)>> {
	let Some((mut manifest, index)) = children.leftovers(accepted, own) else {
		return Ok(None);
	};
	let index = draft.add(serde_json::to_vec(&index)?);
	manifest.insert("index.json".into(), index);
	let total = sizes(outside, draft, manifest.values().copied())
		.await?
		.into_values()
		.try_fold(0u64, u64::checked_add)
		.and_then(|total| i64::try_from(total).ok())
		.ok_or_else(|| Error::Conflict("retained layer size overflow".into()))?;
	Ok(Some((draft.version(manifest)?, total)))
}

/// The size of every one of `digests`.
pub(super) async fn sizes(
	outside: &mut aidash_application::OutsideTx,
	draft: &Draft,
	digests: impl Iterator<Item = Digest>,
) -> Result<HashMap<Digest, u64>> {
	let digests: BTreeSet<_> = digests.collect();
	let sizes = draft.sizes(outside, digests.iter().copied()).await?;
	if sizes.len() != digests.len() {
		return Err(Error::Conflict("invalid child Fold blob inventory".into()));
	}
	Ok(sizes)
}

/// Whether `layer`'s retained version is an archive written by [`retain`]
/// rather than a tree of files.
pub(in super::super) fn archived(layer: &TaskLayer) -> bool {
	layer.retained_version_id.is_some() && layer.retained_bytes.is_some()
}

/// Lay a retained archive over `work`, the base and the saved patch of the
/// Layer it was kept for (#1769 T30).
pub(in super::super) async fn restore(
	draft: &Draft,
	archive: &SpaceBaseVersion,
	work: &mut Files,
) -> Result<()> {
	let invalid = || Error::Invalid("invalid retained Task Layer archive".into());
	let files = draft.files(archive).await?;
	let index = *files.get("index.json").ok_or_else(invalid)?;
	let index = draft.read(index, MAX_BYTES).await?;
	aidash_domain::scratch::fold::children::restore(&index, &files, work).ok_or_else(invalid)
}
