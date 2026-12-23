//! The logical upper at the instant a parent completes. Its immutable child inputs
//! can be committed with the parent without changing a still-running preview's PVC.
use super::*;

/// Keep what the Fold did not publish: `None` when nothing is left. The
/// size counts each distinct blob once.
pub(super) async fn retain(
	children: FinalChildren,
	draft: &mut Draft,
	accepted: &BTreeSet<String>,
) -> Result<Option<(NewVersion, i64)>> {
	let Some((mut manifest, index)) = children.leftovers(accepted) else {
		return Ok(None);
	};
	let index = draft.add(serde_json::to_vec(&index)?);
	manifest.insert("index.json".into(), index);
	let total = sizes(draft, manifest.values().copied())
		.await?
		.into_values()
		.try_fold(0u64, u64::checked_add)
		.and_then(|total| i64::try_from(total).ok())
		.ok_or_else(|| Error::Conflict("retained layer size overflow".into()))?;
	Ok(Some((draft.version(manifest)?, total)))
}

/// The size of every one of `digests`.
pub(super) async fn sizes(
	draft: &Draft,
	digests: impl Iterator<Item = Digest>,
) -> Result<HashMap<Digest, u64>> {
	let digests: BTreeSet<_> = digests.collect();
	let sizes = draft.sizes(digests.iter().copied()).await?;
	if sizes.len() != digests.len() {
		return Err(Error::Conflict("invalid child Fold blob inventory".into()));
	}
	Ok(sizes)
}
