use crate::{ArchiveError, Fingerprint, Options, Written, walk::Walk};
use flate2::{Compression, write::GzEncoder};
#[cfg(any(target_os = "linux", test))]
use rustix::io::Errno;
#[cfg(any(target_os = "linux", test))]
use std::fs;
use std::{
	io::{self, Write},
	path::Path,
};
use tar::Builder;

/// Write an archive of `root` to `output`. An error leaves a part of an archive
/// there, which no reader accepts as a whole one.
pub fn write(root: &Path, options: &Options, output: impl Write) -> Result<Written, ArchiveError> {
	write_checked(root, options, None, false, output)
}

/// Write an archive of `root` to `output`, optionally enforcing a prior fingerprint
/// and quiet-tree verification (`open_writers == Some(0)` before and after packing)
/// so periodic captures cannot commit a half-written file across TOCTOU windows.
pub fn write_checked(
	root: &Path,
	options: &Options,
	expected_fingerprint: Option<&str>,
	require_quiet: bool,
	output: impl Write,
) -> Result<Written, ArchiveError> {
	if require_quiet && count_open_writers(root) != Some(0) {
		return Err(ArchiveError::Unstable);
	}
	// Learn the size and initial tree state first, so a save over the quota writes nothing
	// and a mutation to an entry ahead of the reader is caught as Unstable.
	let before = survey(root, options)?;
	before.within_quota()?;
	let before_fingerprint = before.fingerprint().digest;
	if expected_fingerprint.is_some_and(|expected| before_fingerprint != expected) {
		return Err(ArchiveError::Unstable);
	}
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
	if require_quiet && count_open_writers(root) != Some(0) {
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

/// Look at a directory without reading its files, enforcing `options.quota_bytes`
/// so over-quota trees are reported immediately (ADR 0295 CK26).
/// On Linux (including gVisor), also probes `/proc/*/fdinfo` for open writers beneath `root`.
pub fn fingerprint(root: &Path, options: &Options) -> Result<Fingerprint, ArchiveError> {
	let seen = survey(root, options)?;
	seen.within_quota()?;
	let mut fp = seen.fingerprint();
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

#[cfg(any(target_os = "linux", test))]
fn vanished(error: &io::Error) -> bool {
	error.kind() == io::ErrorKind::NotFound
		|| matches!(
			Errno::from_io_error(error),
			Some(Errno::NOENT | Errno::SRCH)
		)
}

/// Scan a procfs tree (`proc_root`, normally `/proc`) for processes other than `self_pid`
/// holding writable file descriptors under `canonical_root`.
/// Fails closed (`None`) whenever another process's FDs or `fdinfo` cannot be observed
/// (distinguishing vanished PIDs/FDs from permission or parsing errors).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn count_open_writers_in(
	proc_root: &Path,
	canonical_root: &Path,
	self_pid: u32,
) -> Option<u32> {
	// Verify that `<proc>/self/fdinfo` exposes parseable `flags:` lines before
	// trusting a zero count (fail-closed if procfs is hidden or restricted).
	let self_fdinfo = fs::read_dir(proc_root.join("self/fdinfo")).ok()?;
	let mut probed_flags = false;
	for entry in self_fdinfo.take(16) {
		let entry = match entry {
			Ok(entry) => entry,
			Err(error) if vanished(&error) => continue,
			Err(_) => return None,
		};
		match fs::read_to_string(entry.path()) {
			Ok(text) => {
				if parse_fdinfo_write_flag(&text).is_some() {
					probed_flags = true;
					break;
				}
			}
			Err(error) if vanished(&error) => continue,
			Err(_) => return None,
		}
	}
	if !probed_flags {
		return None;
	}
	let proc_entries = fs::read_dir(proc_root).ok()?;
	let mut writers = 0u32;
	for entry in proc_entries {
		let entry = match entry {
			Ok(entry) => entry,
			Err(error) if vanished(&error) => continue,
			Err(_) => return None,
		};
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
		let fds = match fs::read_dir(&fd_dir) {
			Ok(fds) => fds,
			Err(error) if vanished(&error) => continue,
			Err(_) => return None,
		};
		for fd in fds {
			let fd = match fd {
				Ok(fd) => fd,
				Err(error) if vanished(&error) => continue,
				Err(_) => return None,
			};
			let target = match fs::read_link(fd.path()) {
				Ok(target) => target,
				Err(error) if vanished(&error) => continue,
				Err(_) => return None,
			};
			// Handle Linux ` (deleted)` suffix on unlinked open files beneath `root`.
			let under_root = target.starts_with(canonical_root)
				|| target
					.to_str()
					.and_then(|s| s.strip_suffix(" (deleted)"))
					.is_some_and(|s| Path::new(s).starts_with(canonical_root));
			if !under_root {
				continue;
			}
			let info_path = entry.path().join("fdinfo").join(fd.file_name());
			let text = match fs::read_to_string(&info_path) {
				Ok(text) => text,
				Err(error) if vanished(&error) => continue,
				Err(_) => return None,
			};
			match parse_fdinfo_write_flag(&text) {
				Some(true) => writers = writers.saturating_add(1),
				Some(false) => {}
				None => return None,
			}
		}
	}
	Some(writers)
}

#[cfg(target_os = "linux")]
fn count_open_writers(root: &Path) -> Option<u32> {
	let canonical_root = fs::canonicalize(root).ok()?;
	count_open_writers_in(Path::new("/proc"), &canonical_root, std::process::id())
}

#[cfg(not(target_os = "linux"))]
fn count_open_writers(_root: &Path) -> Option<u32> {
	None
}

fn survey<'a>(root: &Path, options: &'a Options) -> Result<Walk<'a, io::Sink>, ArchiveError> {
	Walk::over(root, options, None)
}
