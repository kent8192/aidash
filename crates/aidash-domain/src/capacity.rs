//! Limits on the costs and capacity a Deployment pays for (ADR 0146 amendment,
//! #1168 decisions 1–4). Such a limit has no fixed number: it is a Deployment
//! setting with a per-Tenant override, only Deployment Administrators set it,
//! and unset means no limit.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

/// How long one file search slice runs by default before it returns what it
/// found so far with a cursor (#1168 decision 10).
pub const DEFAULT_SEARCH_SECONDS: u64 = 5;
/// The longest slice a Deployment may set. It protects the Runner's file
/// call: the file helper is stopped after 30 s (`FILE_OPERATION_SECONDS` in
/// `runner/files_v2.py`) and its `kubectl exec` after 45 s, and a slice that
/// ran into either would be refused instead of answering. A slice checks the
/// clock between lines and files, so it ends within the line being read;
/// 20 s leaves 10 s of the helper's budget for that line, the walk to it and
/// the answer. A longer slice needs a longer helper budget, not a setting.
pub const MAX_SEARCH_SECONDS: u64 = 20;
/// How full the Local object store's own volume may become by default before
/// a write is refused with `object_storage_full` (#1168 decision 3).
pub const DEFAULT_OBJECT_STORAGE_FULL_PERCENT: u8 = 90;

/// Limits protect the number of attachment records and the storage charged by one Completion Message.
pub const DEFAULT_COMPLETION_ATTACHMENT_FILES: u64 = 256;
pub const DEFAULT_COMPLETION_ATTACHMENT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// The Deployment-wide values of `[deployment]` that bound capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentCapacity {
	pub completion_attachment_files: u64,
	pub completion_attachment_bytes: u64,
	/// See [`DEFAULT_SEARCH_SECONDS`].
	pub search_seconds: u64,
	/// See [`DEFAULT_OBJECT_STORAGE_FULL_PERCENT`].
	pub object_storage_full_percent: u8,
	/// The Deployment's Scratch Space ceiling; `None` is no ceiling. A Tenant
	/// override or the Deployment row of [`CapacityLimits`] comes first.
	pub scratch_capacity_bytes: Option<u64>,
}

impl Default for DeploymentCapacity {
	fn default() -> Self {
		Self {
			search_seconds: DEFAULT_SEARCH_SECONDS,
			completion_attachment_files: DEFAULT_COMPLETION_ATTACHMENT_FILES,
			completion_attachment_bytes: DEFAULT_COMPLETION_ATTACHMENT_BYTES,
			object_storage_full_percent: DEFAULT_OBJECT_STORAGE_FULL_PERCENT,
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
		if self.scratch_capacity_bytes == Some(0) {
			return Err(Error::Invalid(
				"scratch_capacity_bytes must be positive when set; leave it unset for no ceiling"
					.into(),
			));
		}
		CapacityLimits {
			completion_attachment_files: Some(self.completion_attachment_files),
			completion_attachment_bytes: Some(self.completion_attachment_bytes),
			..Default::default()
		}
		.validate()
	}
}

/// The capacity limits Deployment Administrators set, for the whole
/// Deployment or for one Tenant. `None` leaves a limit unset.
#[derive(
	Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct CapacityLimits {
	/// Files in one Completion Message.
	#[serde(default)]
	pub completion_attachment_files: Option<u64>,
	/// Total bytes in one Completion Message.
	#[serde(default)]
	pub completion_attachment_bytes: Option<u64>,
	/// Tenant storage: the bytes of capability objects (Reference files,
	/// extractions, Thread Attachments, unfinished uploads) a Tenant may keep.
	#[serde(default)]
	pub retained_bytes: Option<u64>,
	/// The largest Scratch Space capacity a Tenant may set.
	#[serde(default)]
	pub scratch_capacity_bytes: Option<u64>,
}

impl CapacityLimits {
	/// What applies to a Tenant: its own value, else the Deployment's, else
	/// none. `fallback` is the `[deployment]` file's value, used last.
	pub fn effective(tenant: &Self, deployment: &Self, fallback: &DeploymentCapacity) -> Self {
		Self {
			completion_attachment_files: tenant
				.completion_attachment_files
				.or(deployment.completion_attachment_files)
				.or(Some(fallback.completion_attachment_files)),
			completion_attachment_bytes: tenant
				.completion_attachment_bytes
				.or(deployment.completion_attachment_bytes)
				.or(Some(fallback.completion_attachment_bytes)),
			retained_bytes: tenant.retained_bytes.or(deployment.retained_bytes),
			scratch_capacity_bytes: tenant
				.scratch_capacity_bytes
				.or(deployment.scratch_capacity_bytes)
				.or(fallback.scratch_capacity_bytes),
		}
	}

	pub fn check_completion_attachments(&self, count: usize, bytes: u64) -> Result<()> {
		if let Some(limit) = self.completion_attachment_files
			&& count as u64 > limit
		{
			return Err(Error::Invalid(format!(
				"A Completion Message can attach at most {limit} files (completion_attachment_files); requested {count}"
			)));
		}
		if let Some(limit) = self.completion_attachment_bytes
			&& bytes > limit
		{
			return Err(Error::Invalid(format!(
				"Completion Message attachments would total {bytes} bytes, exceeding the limit of {limit} bytes (completion_attachment_bytes)"
			)));
		}
		Ok(())
	}

	pub fn validate(&self) -> Result<()> {
		for (name, value, minimum) in [
			("retained_bytes", self.retained_bytes, 1),
			("scratch_capacity_bytes", self.scratch_capacity_bytes, 1),
			(
				"completion_attachment_files",
				self.completion_attachment_files,
				0,
			),
			(
				"completion_attachment_bytes",
				self.completion_attachment_bytes,
				0,
			),
		] {
			if value.is_some_and(|value| value < minimum || value > i64::MAX as u64) {
				return Err(Error::Invalid(format!(
					"{name} must be {minimum} to {} when set",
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
		"STORAGE_QUOTA: Tenant storage would reach {usage} bytes, over its limit of {limit} bytes"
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
