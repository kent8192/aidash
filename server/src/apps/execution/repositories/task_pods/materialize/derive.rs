//! One pass over a saved archive into the four Checkpoint Tree artifacts
//! (ADR 0239 §2b): the Upper manifest, the effective work tree, the inherited
//! layout and the restore footprint. Only the physical capture inputs are
//! used; no consumer's patch is applied here.
use super::super::{
	fold::{self, Files, Unrepresentable},
	snapshot::{Entry, VerifiedSpool},
};
use super::Failure;
use crate::Result;
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::{
	capabilities::Digest,
	scratch::{lifecycle::MaterializationErrorKind, space_base::SpaceBaseManifest},
};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	sync::Arc,
};

/// The Upper manifest's entry listing every archive member.
pub(super) const UPPER_JSON: &str = "upper.json";
/// The inherited layout's entry, as a live hand-off writes it.
pub(super) const LAYOUT_JSON: &str = "layout.json";

/// One Space Base version of the tree, built in memory.
pub(super) struct TreeVersion {
	pub digest: Digest,
	pub bytes: u64,
	/// Every distinct blob the manifest names.
	pub members: BTreeSet<Digest>,
}

impl TreeVersion {
	fn of(files: Files, memory: &mut HashMap<Digest, Arc<Vec<u8>>>) -> Result<Self> {
		let manifest = SpaceBaseManifest::new(files)?;
		let canonical = manifest.canonical_bytes();
		let digest = Digest::from_bytes(Sha256::digest(&canonical).into());
		let bytes = canonical.len() as u64;
		let members = manifest.files().map(|(_, d)| d).collect();
		memory.insert(digest, Arc::new(canonical));
		Ok(Self {
			digest,
			bytes,
			members,
		})
	}
}

/// What one archive derives into.
pub(super) struct Derived {
	pub upper: TreeVersion,
	pub work: TreeVersion,
	pub layout: TreeVersion,
	/// The small blobs the tree adds: `upper.json`, `layout.json` and the
	/// three manifests.
	pub memory: HashMap<Digest, Arc<Vec<u8>>>,
	/// Each distinct archive file and its spool range.
	pub ranges: HashMap<Digest, (u64, u64)>,
	pub retained_bytes: u64,
	pub restore_bytes: u64,
	pub spool: VerifiedSpool,
}

impl Derived {
	/// The three versions in a fixed order.
	pub(super) fn versions(&self) -> [&TreeVersion; 3] {
		[&self.upper, &self.work, &self.layout]
	}
}

/// Load the work files of the capture's base and the layout of its
/// inherited version. A missing or unreadable input is an `Input` failure.
pub(super) async fn inputs(
	blobs: &dyn BlobStore,
	tenant: &str,
	base: (&str, u64),
	inherited: Option<(&str, u64)>,
) -> std::result::Result<(Files, BTreeMap<String, serde_json::Value>), Failure> {
	fold::load_release_inputs_with(blobs, tenant, base, inherited)
		.await
		.map_err(|error| Failure::classify(error, MaterializationErrorKind::Input))
}

/// Derive the tree from `spool` over the capture inputs.
pub(super) async fn derive(
	spool: VerifiedSpool,
	work: Files,
	layout: BTreeMap<String, serde_json::Value>,
) -> std::result::Result<Derived, Failure> {
	let archive = |error: crate::Error| Failure::classify(error, MaterializationErrorKind::Archive);
	let members = spool.members().await.map_err(archive)?;
	// A path no tree can hold is the archive's, not a parse error.
	for path in members.keys() {
		if let Err(error) = aidash_domain::registry::rules::validate_path(path) {
			return Err(Failure::Failed(
				MaterializationErrorKind::Unrepresentable,
				format!("Task Layer archive member {path:?}: {error}"),
			));
		}
	}
	// Each physical member with its file size, if it is a file. The layout
	// a Runner restores has no size; the Upper manifest records it.
	let physical: Vec<(String, Option<u64>)> = members
		.iter()
		.map(|(path, member)| {
			let size = match member.entry {
				Entry::File { size, .. } => Some(size),
				_ => None,
			};
			(path.clone(), size)
		})
		.collect();
	let restore_bytes = spool.restore_bytes().await.map_err(archive)?;
	let acquired = fold::derive_release(spool, members, work, layout, Unrepresentable::Record)
		.await
		.map_err(archive)?;
	let mut memory = HashMap::new();
	let ranges: HashMap<Digest, (u64, u64)> = acquired
		.files
		.values()
		.map(|blob| (blob.digest, (blob.offset, blob.size)))
		.collect();
	let retained_bytes = ranges.values().map(|&(_, size)| size).sum();

	// Every physical member as the layout records it (kind, digest,
	// metadata, `ctime_ns`, symlink, hardlink, FIFO; a whiteout is kind
	// `deleted`, an opaque directory kind `opaque`), plus each file's size.
	let upper: BTreeMap<&String, serde_json::Value> = physical
		.iter()
		.filter_map(|(path, size)| {
			let mut entry = acquired.layout.get(path)?.clone();
			if let Some(size) = size {
				entry["size"] = serde_json::json!(size);
			}
			Some((path, entry))
		})
		.collect();
	let upper_json = serde_json::to_vec(&upper).map_err(|error| archive(error.into()))?;
	let upper_digest = Digest::from_bytes(Sha256::digest(&upper_json).into());
	memory.insert(upper_digest, Arc::new(upper_json));
	let mut upper_files: Files = ranges
		.keys()
		.map(|digest| (format!("files/{digest}"), *digest))
		.collect();
	upper_files.insert(UPPER_JSON.into(), upper_digest);

	// The same bytes and manifest a live hand-off publishes
	// (`fold::persist_acquired_release_with`).
	let layout_json =
		serde_json::to_vec(&acquired.layout).map_err(|error| archive(error.into()))?;
	let layout_digest = Digest::from_bytes(Sha256::digest(&layout_json).into());
	memory.insert(layout_digest, Arc::new(layout_json));
	let mut layout_files = Files::new();
	for entry in acquired.layout.values() {
		if let Some(digest) = entry["digest"].as_str() {
			let parsed: Digest = digest.parse().map_err(|_| {
				Failure::Failed(
					MaterializationErrorKind::Archive,
					format!("invalid layout digest {digest}"),
				)
			})?;
			layout_files.insert(format!("files/{digest}"), parsed);
		}
	}
	layout_files.insert(LAYOUT_JSON.into(), layout_digest);

	Ok(Derived {
		upper: TreeVersion::of(upper_files, &mut memory).map_err(archive)?,
		work: TreeVersion::of(acquired.work, &mut memory).map_err(archive)?,
		layout: TreeVersion::of(layout_files, &mut memory).map_err(archive)?,
		memory,
		ranges,
		retained_bytes,
		restore_bytes,
		spool: acquired.spool,
	})
}
