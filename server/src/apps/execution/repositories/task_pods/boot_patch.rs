//! The patch a Task Layer's next Pod writes over the volume before it runs a
//! command, and which saved copies of the Layer hold it (ADR 0255 §2c).
//!
//! The Pod writes the whole patch before it reports ready, and the server sends
//! a command only to a Pod it saw run (#1731). So nothing is written over a
//! patch before the server marks it installed: a copy taken under that mark
//! holds the patch with whatever the Task wrote since, and any other copy lacks
//! some of it and gets all of it laid over. A copy whose Pod got ready while it
//! was read could be either, so it is taken again
//! ([`lifecycle::Capture::overtaken`]).
use super::{materialize::read::ReadyTree, *};
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::scratch::space_base::LayerPatch;
use aidash_domain::scratch::lifecycle::CheckpointState;
use reinhardt::db::orm::Json;
use serde::{Deserialize, Serialize};

/// A Layer's boot patch as its row and a copy's provenance record it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct BootPatch {
	#[serde(flatten)]
	pub patch: LayerPatch,
	#[serde(default)]
	restore_bytes: Option<i64>,
	/// Whether the Layer's volume has all of it.
	#[serde(default)]
	pub installed: bool,
	/// The checkpoint whose files it gives back to a Layer that got a new
	/// volume. It writes every file that copy or its own patch had, and deletes
	/// what the patch it took the place of had deleted there.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub resumes: Option<Uuid>,
}

impl BootPatch {
	/// The recorded `version` as a patch no Pod wrote yet. Installing it writes
	/// `restore_bytes` more than restoring the copy it is laid over.
	pub(super) fn new(
		version: &SpaceBaseVersion,
		restore_bytes: i64,
		resumes: Option<Uuid>,
	) -> Self {
		Self {
			patch: LayerPatch {
				id: Uuid::new_v4(),
				digest: version.digest.clone(),
				manifest_bytes: version.manifest_bytes as u64,
			},
			restore_bytes: Some(restore_bytes),
			installed: false,
			resumes,
		}
	}

	/// The patch of `layer`, installed or not.
	pub(super) fn of(layer: &TaskLayer) -> Result<Option<Self>> {
		Ok(layer
			.boot_patch
			.as_ref()
			.map(|patch| serde_json::from_value(patch.0.clone()))
			.transpose()?)
	}

	/// The patch the Layer had when `copy` was taken.
	pub(super) fn captured(copy: &LayerCheckpoint) -> Result<Option<Self>> {
		Ok(copy
			.input_patch_provenance
			.as_ref()
			.and_then(|provenance| provenance.0.get("boot_patch"))
			.filter(|patch| !patch.is_null())
			.map(|patch| serde_json::from_value(patch.clone()))
			.transpose()?)
	}

	/// Record it as the patch of `layer`.
	pub(super) fn save(&self, layer: &mut TaskLayer) -> Result<()> {
		layer.boot_patch = Some(Json(serde_json::to_value(self)?));
		Ok(())
	}

	/// What installing it writes beyond the copy it is laid over.
	pub(super) fn restore_bytes(&self) -> Result<i64> {
		self.restore_bytes
			.ok_or_else(|| Error::Internal("a Task Layer patch has no recorded size".into()))
	}

	/// Whether the saved copy `checkpoint`, taken while the Layer had the patch
	/// `captured`, lacks some of it.
	fn missing_from(&self, checkpoint: Uuid, captured: Option<&Self>, has_volume: bool) -> bool {
		match captured {
			Some(held) if held.patch.id == self.patch.id => !held.installed,
			// The volume that had it is gone, or was made from this copy.
			_ if !has_volume || self.resumes == Some(checkpoint) => true,
			// An earlier copy of a volume in use is read as it was taken.
			_ => !self.installed && self.resumes.is_none(),
		}
	}
}

/// The one of `copies` that tells what the volume behind `copy` held.
///
/// A Pod that ended before it got ready may have written only some of a patch
/// that gives a copy back. What it wrote does not say which names were one file,
/// which folders were deleted or what was left to write. No command ran there, so
/// the copy given back, with the Layer's patch over it, says all of it. Whoever
/// reads a copy goes by this, or two of them would lay one patch over different
/// files.
pub(super) fn whole<'a>(
	copies: &'a [LayerCheckpoint],
	copy: &'a LayerCheckpoint,
) -> Result<&'a LayerCheckpoint> {
	let given_back = BootPatch::captured(copy)?
		.filter(|patch| !patch.installed)
		.and_then(|patch| patch.resumes);
	Ok(copies
		.iter()
		.find(|row| Some(row.id) == given_back && row.state == CheckpointState::Saved.as_str())
		.unwrap_or(copy))
}

/// Record whether the volume of `layer` has its patch.
pub(super) fn mark(layer: &mut TaskLayer, installed: bool) -> Result<()> {
	match BootPatch::of(layer)? {
		Some(patch) if patch.installed != installed => BootPatch { installed, ..patch }.save(layer),
		_ => Ok(()),
	}
}

/// The patch of `layer` that its saved copy `checkpoint`, taken while the Layer
/// had the patch `captured`, lacks. The files of that copy are its own with this
/// patch over them.
pub(super) fn lacking(
	layer: &TaskLayer,
	checkpoint: Uuid,
	captured: Option<&BootPatch>,
) -> Result<Option<BootPatch>> {
	Ok(BootPatch::of(layer)?
		.filter(|patch| patch.missing_from(checkpoint, captured, layer.has_volume)))
}

/// What [`lacking`] finds for the copy behind `tree`, as a consumer of its
/// files lays it over them.
pub(super) fn uninstalled(layer: &TaskLayer, tree: &ReadyTree) -> Result<Option<LayerPatch>> {
	Ok(lacking(layer, tree.checkpoint, tree.patch.as_ref())?.map(|patch| patch.patch))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A copy holds the patch exactly when it was taken under the mark that the
	/// volume has it. A copy from before the patch lacks it once the volume is
	/// gone. While the volume is in use only two such copies do: that of a volume
	/// no Pod wrote the patch to yet, and the one the patch gives back.
	#[rstest::rstest]
	#[case::taken_with_it(Some(true), true, true, None, false)]
	#[case::taken_with_it_before_a_stow(Some(true), false, true, None, false)]
	#[case::taken_before_a_pod_wrote_it(Some(false), true, true, None, true)]
	#[case::taken_before_it_from_a_volume_that_is_gone(None, false, true, None, true)]
	#[case::taken_before_it_and_no_pod_wrote_it(None, true, false, None, true)]
	#[case::taken_before_it_from_the_volume_in_use(None, true, true, None, false)]
	#[case::the_copy_it_gives_back(None, true, true, Some(true), true)]
	#[case::an_older_copy_than_it_gives_back(None, true, false, Some(false), false)]
	fn a_copy_lacks_the_patch_it_was_not_taken_with(
		#[case] captured: Option<bool>,
		#[case] has_volume: bool,
		#[case] installed: bool,
		#[case] gives_back_this_copy: Option<bool>,
		#[case] lacks: bool,
	) {
		let copy = Uuid::from_u128(1);
		let patch = BootPatch {
			patch: LayerPatch {
				id: Uuid::from_u128(2),
				digest: String::new(),
				manifest_bytes: 0,
			},
			restore_bytes: Some(0),
			installed,
			resumes: gives_back_this_copy.map(|this| if this { copy } else { Uuid::from_u128(3) }),
		};
		let earlier = BootPatch {
			patch: LayerPatch {
				id: Uuid::from_u128(4),
				..patch.patch.clone()
			},
			installed: true,
			..patch.clone()
		};
		let held = match captured {
			Some(installed) => Some(BootPatch {
				installed,
				..patch.clone()
			}),
			// What the Layer had before the patch says nothing about it.
			None => Some(earlier),
		};

		assert_eq!(patch.missing_from(copy, held.as_ref(), has_volume), lacks);
		if captured.is_none() {
			assert_eq!(patch.missing_from(copy, None, has_volume), lacks);
		}
	}
}
