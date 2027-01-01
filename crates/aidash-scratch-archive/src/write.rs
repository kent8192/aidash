use crate::{ArchiveError, Fingerprint, Options, Written, walk::Walk};
use flate2::{Compression, write::GzEncoder};
use std::{
	io::{self, Write},
	path::Path,
};
use tar::Builder;

/// Write an archive of `root` to `output`. An error leaves a part of an archive
/// there, which no reader accepts as a whole one.
pub fn write(root: &Path, options: &Options, output: impl Write) -> Result<Written, ArchiveError> {
	// Learn the size and initial tree state first, so a save over the quota writes nothing
	// and a mutation to an entry ahead of the reader is caught as Unstable.
	let before = survey(root, options)?;
	before.within_quota()?;
	let before_fingerprint = before.fingerprint().digest;
	let encoder = GzEncoder::new(output, Compression::fast());
	let mut walk = Walk::over(root, options, Some(Builder::new(encoder)))?;
	let fingerprint = walk.fingerprint().digest;
	// Each file is whole, and only the same tree before and afterwards shows that they belong
	// together. Private files have no common state to lose.
	if options.faithful
		&& (walk.pre_fingerprint() != before_fingerprint
			|| survey(root, options)?.fingerprint().digest != fingerprint)
	{
		return Err(ArchiveError::Unstable);
	}
	let encoder = walk.close()?.expect("the walk has an output");
	encoder.finish()?.flush()?;
	Ok(Written {
		sha256: std::mem::take(&mut walk.tree).finish(),
		bytes: walk.bytes,
		excluded: walk.excluded,
		excluded_more: walk.excluded_more,
		fingerprint,
	})
}

/// Look at a directory without reading its files.
/// On Linux (including gVisor), also probes `/proc/*/fdinfo` for open writers beneath `root`.
pub fn fingerprint(root: &Path, options: &Options) -> Result<Fingerprint, ArchiveError> {
	let mut fp = survey(root, options)?.fingerprint();
	fp.open_writers = count_open_writers(root);
	Ok(fp)
}

/// Parse the octal `flags:` field from Linux `/proc/<pid>/fdinfo/<fd>` and return
/// whether `O_WRONLY` (`0o1`) or `O_RDWR` (`0o2`) is set.
pub fn parse_fdinfo_write_flag(fdinfo: &str) -> Option<bool> {
	for line in fdinfo.lines() {
		let Some(rest) = line.strip_prefix("flags:") else {
			continue;
		};
		let flags = u64::from_str_radix(rest.trim(), 8).ok()?;
		return Some((flags & 0o3) != 0);
	}
	None
}

#[cfg(target_os = "linux")]
fn count_open_writers(root: &Path) -> Option<u32> {
	use std::fs;
	// Verify that `/proc/self/fdinfo` actually exposes parseable `flags:` lines
	// before trusting a zero count (fail-closed if procfs is hidden or restricted).
	let self_fdinfo = fs::read_dir("/proc/self/fdinfo").ok()?;
	let mut probed_flags = false;
	for entry in self_fdinfo.flatten().take(16) {
		if let Ok(text) = fs::read_to_string(entry.path())
			&& parse_fdinfo_write_flag(&text).is_some()
		{
			probed_flags = true;
			break;
		}
	}
	if !probed_flags {
		return None;
	}
	let canonical_root = fs::canonicalize(root).ok()?;
	let self_pid = std::process::id();
	let proc_entries = fs::read_dir("/proc").ok()?;
	let mut writers = 0u32;
	for entry in proc_entries.flatten() {
		let Some(pid) = entry
			.file_name()
			.to_str()
			.and_then(|s| s.parse::<u32>().ok())
		else {
			continue;
		};
		if pid == self_pid {
			continue;
		}
		let fd_dir = entry.path().join("fd");
		let Ok(fds) = fs::read_dir(&fd_dir) else {
			continue;
		};
		for fd in fds.flatten() {
			let Ok(target) = fs::read_link(fd.path()) else {
				continue;
			};
			// Handle Linux ` (deleted)` suffix on unlinked open files beneath `root`.
			let under_root = target.starts_with(&canonical_root)
				|| target
					.to_str()
					.and_then(|s| s.strip_suffix(" (deleted)"))
					.is_some_and(|s| Path::new(s).starts_with(&canonical_root));
			if !under_root {
				continue;
			}
			let info_path = entry.path().join("fdinfo").join(fd.file_name());
			let Ok(text) = fs::read_to_string(&info_path) else {
				continue;
			};
			if parse_fdinfo_write_flag(&text) == Some(true) {
				writers = writers.saturating_add(1);
			}
		}
	}
	Some(writers)
}

#[cfg(not(target_os = "linux"))]
fn count_open_writers(_root: &Path) -> Option<u32> {
	None
}

fn survey<'a>(root: &Path, options: &'a Options) -> Result<Walk<'a, io::Sink>, ArchiveError> {
	Walk::over(root, options, None)
}
