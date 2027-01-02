//! The one archive format of a Run's directories (ADR 0295): a gzip-compressed
//! tar. The Worker, the External Agent Pod and the Execution Pod all write it
//! with the same selection rules, so a checkpoint of one engine is read by all.

pub mod packages;
mod read;
mod rules;
mod walk;
mod write;

#[cfg(test)]
mod tests;

use sha2::{Digest, Sha256};
use std::{
	fs::File,
	io,
	os::fd::OwnedFd,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::SystemTime,
};

use rustix::{
	fs::{Mode, OFlags, openat},
	path::Arg,
};

pub use read::{empty, read, remove_tree, verify};
pub use rules::{RULES_FILE, Rules};
pub use write::{fingerprint, parse_fdinfo_write_flag, write, write_checked};

pub(crate) const MAX_DEPTH: usize = 128;
/// How many excluded paths a [`Written`] names.
pub const MAX_EXCLUDED: usize = 50;
/// Total serialized byte budget for named excluded paths, keeping wire metadata headers
/// well below `aidash_runner_protocol::task::MAX_ARCHIVE_FACTS_HEADER_BYTES` (64 KiB).
pub const MAX_EXCLUDED_BYTES: usize = 16 * 1024;
/// How many of the largest places a [`ArchiveError::QuotaExceeded`] names.
const LARGEST: usize = 5;
/// The most files, links and directories in one Scratch checkpoint.
pub const MAX_WORK_ENTRIES: usize = 200_000;

/// Opens a directory that is not reached through a link.
pub const DIRECTORY: OFlags = OFlags::DIRECTORY
	.union(OFlags::NOFOLLOW)
	.union(OFlags::CLOEXEC);

/// Open the regular file `name` in an open directory.
pub fn open_file(directory: &OwnedFd, name: impl Arg, flags: OFlags) -> io::Result<File> {
	// Opening a FIFO would otherwise wait for its writer.
	let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
	let file = File::from(openat(directory, name, flags, Mode::RUSR | Mode::WUSR)?);
	if !file.metadata()?.is_file() {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	Ok(file)
}

/// What an archive of a directory may hold.
#[derive(Debug, Clone)]
pub struct Options {
	/// The most bytes of file content, before compression.
	pub quota_bytes: u64,
	pub max_entries: usize,
	/// Paths below the root that Aidash writes itself.
	pub skip: Vec<PathBuf>,
	/// Directories created by Aidash only to hold skipped runtime files (for example
	/// `.agents` / `.claude` created solely for staged Skills); skipped when they hold
	/// no non-skipped entries so checkpoints and fingerprints stay identical to user state.
	pub skip_if_empty: Vec<PathBuf>,
	/// Whether links, modes and times are kept. Without them an archive has only
	/// private files, and a link in one is refused.
	faithful: bool,
	/// Whether default checkpoint exclusions and `.archiveignore` apply.
	apply_rules: bool,
	/// Set by a caller that drops a timed-out save, so blocking I/O stops at once.
	cancel: Option<Arc<AtomicBool>>,
}

impl Options {
	/// The Agent's Scratch Space, with its checkouts and build results.
	pub fn work(quota_bytes: u64) -> Self {
		Self {
			quota_bytes,
			max_entries: MAX_WORK_ENTRIES,
			skip: Vec::new(),
			skip_if_empty: Vec::new(),
			faithful: true,
			apply_rules: true,
			cancel: None,
		}
	}

	/// A faithful directory transfer (keeping links, modes and times) without
	/// applying checkpoint exclusion defaults or `.archiveignore` (ADR 0295 CK5).
	pub fn raw(quota_bytes: u64) -> Self {
		Self {
			quota_bytes,
			max_entries: MAX_WORK_ENTRIES,
			skip: Vec::new(),
			skip_if_empty: Vec::new(),
			faithful: true,
			apply_rules: false,
			cancel: None,
		}
	}

	/// A directory of private files, such as a sign-in.
	pub fn private(quota_bytes: u64, max_entries: usize) -> Self {
		Self {
			quota_bytes,
			max_entries,
			skip: Vec::new(),
			skip_if_empty: Vec::new(),
			faithful: false,
			apply_rules: false,
			cancel: None,
		}
	}

	#[must_use]
	pub fn without(mut self, skip: impl IntoIterator<Item = PathBuf>) -> Self {
		self.skip.extend(skip);
		self
	}

	#[must_use]
	pub fn without_empty_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
		self.skip_if_empty.extend(dirs);
		self
	}

	#[must_use]
	pub fn cancel_on(mut self, cancel: Arc<AtomicBool>) -> Self {
		self.cancel = Some(cancel);
		self
	}

	pub(crate) fn check_cancelled(&self) -> Result<(), ArchiveError> {
		if self
			.cancel
			.as_ref()
			.is_some_and(|flag| flag.load(Ordering::Relaxed))
		{
			return Err(ArchiveError::Cancelled);
		}
		Ok(())
	}
}

/// What a finished archive holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
	/// The digest of the tree: paths, kinds, modes, contents and link targets.
	/// Times are left out, so touching a file makes no other contents.
	pub sha256: String,
	/// The bytes of file content, before compression.
	pub bytes: u64,
	/// The first paths that the rules left out, and how many more there are.
	pub excluded: Vec<String>,
	pub excluded_more: u32,
	/// The [`Fingerprint::digest`] of what was written.
	pub fingerprint: String,
}

/// What tells a changed directory from an unchanged one without reading its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
	pub digest: String,
	pub newest_change: Option<SystemTime>,
	pub bytes: u64,
	/// Number of open file descriptors writing beneath `root` when `/proc/*/fdinfo`
	/// is readable (Linux / gVisor), or `None` when not inspectable.
	pub open_writers: Option<u32>,
	/// As in [`Written`]. Not in the digest: they may change while the rest is saved.
	pub excluded: Vec<String>,
	pub excluded_more: u32,
}

/// Why a directory cannot be saved.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
	#[error("invalid .archiveignore{}", line.map(|line| format!(" pattern on line {line}")).unwrap_or_default())]
	InvalidRules { line: Option<u32> },
	#[error("the files have {bytes} bytes, more than the quota of {limit}")]
	QuotaExceeded {
		bytes: u64,
		limit: u64,
		largest: Vec<(String, u64)>,
	},
	#[error("there are more than {limit} files")]
	TooManyFiles { limit: usize },
	#[error("{path} cannot be saved")]
	UnsupportedFile { path: String },
	#[error("files changed while they were saved")]
	Unstable,
	#[error("the save was cancelled")]
	Cancelled,
	#[error(transparent)]
	Io(#[from] io::Error),
}

impl From<rustix::io::Errno> for ArchiveError {
	fn from(error: rustix::io::Errno) -> Self {
		Self::Io(error.into())
	}
}

/// The digest of a tree, fed in the order of the archive.
#[derive(Default)]
pub(crate) struct Tree(Sha256);

impl Tree {
	fn entry(&mut self, path: &Path, kind: u8) {
		let path = path.as_os_str().as_encoded_bytes();
		self.0.update((path.len() as u64).to_be_bytes());
		self.0.update(path);
		self.0.update([kind]);
	}

	pub(crate) fn directory(&mut self, path: &Path, mode: u32) {
		self.entry(path, b'd');
		self.0.update(mode.to_be_bytes());
	}

	/// The `size` bytes of content follow through [`Hashed`].
	pub(crate) fn file(&mut self, path: &Path, mode: u32, size: u64) {
		self.entry(path, b'f');
		self.0.update(mode.to_be_bytes());
		self.0.update(size.to_be_bytes());
	}

	pub(crate) fn link(&mut self, path: &Path, target: &[u8]) {
		self.entry(path, b'l');
		self.0.update((target.len() as u64).to_be_bytes());
		self.0.update(target);
	}

	pub(crate) fn finish(self) -> String {
		format!("{:x}", self.0.finalize())
	}
}

/// Marker error carried across `std::io::Read` so `io::copy` stops at once instead of retrying
/// `ErrorKind::Interrupted`.
#[derive(Debug)]
pub(crate) struct CancelledIo;

impl std::fmt::Display for CancelledIo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("the save was cancelled")
	}
}

impl std::error::Error for CancelledIo {}

/// Passes content on and adds it to the digest.
pub(crate) struct Hashed<'a, R>(
	pub(crate) R,
	pub(crate) &'a mut Tree,
	pub(crate) Option<&'a AtomicBool>,
);

impl<R: io::Read> io::Read for Hashed<'_, R> {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		if self.2.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
			return Err(io::Error::other(CancelledIo));
		}
		let count = self.0.read(buffer)?;
		self.1.0.update(&buffer[..count]);
		Ok(count)
	}
}
