//! The partition of a source that is too large for one extraction.
use super::*;

use aidash_domain::semantic::indexing::content_digest;

/// Pins the source payload and partition for each part of a queued source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OffloadVersion {
	digest: String,
	max_part_bytes: usize,
	part_count: usize,
}

impl OffloadVersion {
	pub(super) fn from_text(text: &str, max_part_bytes: usize) -> Option<Self> {
		let part_count = super::super::learning::offload_parts(text, max_part_bytes).len();
		(part_count != 0).then(|| Self {
			digest: content_digest(text),
			max_part_bytes,
			part_count,
		})
	}

	pub(super) fn part_count(&self) -> usize {
		self.part_count
	}

	pub(super) fn parts<'a>(&self, text: &'a str) -> Result<Vec<&'a str>> {
		if content_digest(text) != self.digest {
			return Err(Error::Conflict("extraction source changed".into()));
		}
		let parts = super::super::learning::offload_parts(text, self.max_part_bytes);
		if parts.len() != self.part_count {
			return Err(Error::Conflict("extraction partition changed".into()));
		}
		Ok(parts)
	}
}
