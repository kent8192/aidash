//! Limits on the capacity a Deployment pays for (ADR 0146 amendment, #1168
//! decisions 1–4). Whoever runs the Deployment sets them in its configuration
//! and they apply to every Workspace alike. An unset limit means no limit.
use crate::{Error, Result};

/// How long one file search slice runs by default before it returns what it
/// found so far with a cursor (#1168 decision 10).
pub const DEFAULT_SEARCH_SECONDS: u64 = 5;
/// The longest slice a Deployment may set. It protects the Runner's file
/// call. The file helper stops after 30 s and the exec request after 45 s.
/// Reaching either deadline would fail the call. A slice checks the
/// clock between lines and files, so it ends within the line being read;
/// 20 s leaves 10 s of the helper's budget for that line, the walk to it and
/// the answer. A longer slice needs a longer helper budget, not a setting.
pub const MAX_SEARCH_SECONDS: u64 = 20;
/// How full the Local object store's own volume may become by default before
/// a write is refused with `object_storage_full` (#1168 decision 3).
pub const DEFAULT_OBJECT_STORAGE_FULL_PERCENT: u8 = 90;

/// The Deployment-wide values of `[deployment]` that bound capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentCapacity {
	/// See [`DEFAULT_SEARCH_SECONDS`].
	pub search_seconds: u64,
	/// See [`DEFAULT_OBJECT_STORAGE_FULL_PERCENT`].
	pub object_storage_full_percent: u8,
	/// The bytes of files, Artifacts and unfinished uploads one Workspace may keep.
	pub retained_bytes: Option<u64>,
	/// The largest Scratch Space of one Run.
	pub scratch_capacity_bytes: Option<u64>,
}

impl Default for DeploymentCapacity {
	fn default() -> Self {
		Self {
			search_seconds: DEFAULT_SEARCH_SECONDS,
			object_storage_full_percent: DEFAULT_OBJECT_STORAGE_FULL_PERCENT,
			retained_bytes: None,
			scratch_capacity_bytes: None,
		}
	}
}

impl DeploymentCapacity {
	pub fn validate(&self) -> Result<()> {
		if !(1..=MAX_SEARCH_SECONDS).contains(&self.search_seconds) {
			return Err(Error::Invalid(format!(
				"file_search_seconds must be 1 to {MAX_SEARCH_SECONDS}: the Runner's file helper stops a call after 30 s"
			)));
		}
		if !(1..=100).contains(&self.object_storage_full_percent) {
			return Err(Error::Invalid(
				"object_storage_full_percent must be 1 to 100".into(),
			));
		}
		for (name, value) in [
			("retained_bytes", self.retained_bytes),
			("scratch_capacity_bytes", self.scratch_capacity_bytes),
		] {
			if value.is_some_and(|value| value == 0 || value > i64::MAX as u64) {
				return Err(Error::Invalid(format!(
					"{name} must be 1 to {} when set; leave it unset for no limit",
					i64::MAX
				)));
			}
		}
		Ok(())
	}
}

/// The `STORAGE_QUOTA` refusal, naming the usage the write would reach and the limit.
pub fn storage_quota(usage: u64, limit: u64) -> String {
	format!(
		"STORAGE_QUOTA: Workspace storage would reach {usage} bytes, over its limit of {limit} bytes"
	)
}

/// The `object_storage_full` refusal for Local object storage: the volume the
/// store lives on would pass the Deployment's percentage.
pub fn object_storage_full(volume: &str, used: u64, total: u64, percent: u8) -> String {
	format!(
		"object_storage_full: the object store volume {volume} would hold {used} of {total} bytes, over the Deployment's {percent} %"
	)
}

/// Whether writing `additional` bytes to a volume of `total` bytes with
/// `available` free would pass `percent` full.
pub fn passes_percent(total: u64, available: u64, additional: u64, percent: u8) -> bool {
	let used = total.saturating_sub(available).saturating_add(additional);
	u128::from(used) * 100 > u128::from(total) * u128::from(percent)
}

#[cfg(test)]
mod tests;
