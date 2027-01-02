//! The Pod's directories as gzip-compressed tar archives, which Aidash keeps
//! between the jobs of one Run (ADR 0279).

use std::{
	ffi::{CStr, OsStr},
	fs::{self, DirBuilder, OpenOptions, Permissions},
	io::{self, Read, Write},
	os::{
		fd::OwnedFd,
		unix::{
			ffi::OsStrExt,
			fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
		},
	},
	path::{Component, Path, PathBuf},
	time::{Duration, UNIX_EPOCH},
};

use super::scratch_ignore::ScratchIgnore;
use aidash_acp::{
	beneath::{DIRECTORY, open_file},
	process::Harness,
};
use aidash_runner_protocol::job::WORK_BYTES;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rustix::{
	fs::{AtFlags, Dir, FileType, Mode, OFlags, RawMode, chmodat, openat, readlinkat, statat},
	io::Errno,
};
use tar::{Archive, Builder, EntryType, Header};

const MAX_DEPTH: usize = 128;

/// What an archive of a directory may hold.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Kept {
	bytes: u64,
	entries: usize,
	/// Whether links, modes and times are kept too. Without them an archive has
	/// only private files, and a link in one is refused.
	faithful: bool,
}

pub(crate) const SESSION: Kept = Kept {
	bytes: 256 << 20,
	entries: 4096,
	faithful: false,
};
/// The agent's Scratch Space, with its checkouts and build results.
pub(crate) const WORK: Kept = Kept {
	bytes: WORK_BYTES,
	entries: 200_000,
	faithful: true,
};

impl Kept {
	/// Take one entry with `bytes` bytes out of the allowance.
	fn take(&mut self, bytes: u64) -> io::Result<()> {
		let left = self.bytes.checked_sub(bytes);
		let entries = self.entries.checked_sub(1);
		let (Some(bytes), Some(entries)) = (left, entries) else {
			return Err(refused("the directory is too large to keep"));
		};
		(self.bytes, self.entries) = (bytes, entries);
		Ok(())
	}
}

fn refused(reason: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Write an archive of `root` to `output`, without the paths in `skip`.
pub(crate) fn pack(
	root: &Path,
	kept: Kept,
	skip: &[PathBuf],
	sessions: Option<(&Path, Harness)>,
	output: impl Write,
) -> io::Result<()> {
	let root = rustix::fs::open(root, DIRECTORY, Mode::empty())?;
	let ignore = if kept.faithful {
		ScratchIgnore::load(|name| open_file(&root, name, OFlags::RDONLY))?
	} else {
		ScratchIgnore::default()
	};
	let mut packer = Packer {
		ignore,
		tar: Builder::new(GzEncoder::new(output, Compression::fast())),
		left: kept,
		skip,
	};
	packer.add(&root, Path::new(""), 0)?;
	// The guest controls HOME and may still have running descendants.
	// Walk only the harness's session directories, never a link or a
	// guest-selected path under the restored session/home tree.
	if let Some((home, harness)) = sessions {
		let home = rustix::fs::open(home, DIRECTORY, Mode::empty())?;
		'session: for relative in harness.home_session_directories() {
			let mut dir = home.try_clone()?;
			for part in relative.split('/') {
				dir = match openat(&dir, part, DIRECTORY, Mode::empty()) {
					Ok(child) => child,
					Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue 'session,
					Err(e) => return Err(e.into()),
				};
			}
			packer.add(&dir, &Path::new("home").join(relative), 0)?;
		}
	}
	packer.tar.into_inner()?.finish()?.flush()
}

struct Packer<'a, W: Write> {
	tar: Builder<GzEncoder<W>>,
	left: Kept,
	skip: &'a [PathBuf],
	ignore: ScratchIgnore,
}

impl<W: Write> Packer<'_, W> {
	/// Add what an open directory holds. A process the agent left behind may
	/// still change it, so an entry that is gone by now is passed over.
	fn add(&mut self, directory: &OwnedFd, path: &Path, depth: usize) -> io::Result<()> {
		if depth > MAX_DEPTH {
			return Err(refused("the directory is nested too deeply to keep"));
		}
		let mut names = Vec::new();
		for entry in Dir::read_from(directory)? {
			names.push(entry?.file_name().to_owned());
		}
		names.sort();
		for name in &names {
			let path = path.join(OsStr::from_bytes(name.to_bytes()));
			if matches!(name.to_bytes(), b"." | b"..") || self.skip.contains(&path) {
				continue;
			}
			let Ok(found) = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) else {
				continue;
			};
			let kind = FileType::from_raw_mode(found.st_mode);
			if self.ignore.excludes(&path, kind == FileType::Directory) {
				continue;
			}
			match kind {
				FileType::Directory => {
					let open = || Ok(openat(directory, name, DIRECTORY, Mode::empty())?);
					let Some(child) = readable(directory, name, found.st_mode, open)? else {
						continue;
					};
					self.left.take(0)?;
					let mut header = self.header(EntryType::Directory, found.st_mode);
					self.tar.append_data(&mut header, &path, io::empty())?;
					self.add(&child, &path, depth + 1)?;
				}
				FileType::RegularFile => {
					let open = || open_file(directory, name, OFlags::RDONLY);
					let Some(file) = readable(directory, name, found.st_mode, open)? else {
						continue;
					};
					let metadata = file.metadata()?;
					let size = metadata.len();
					self.left.take(size)?;
					let mut header = self.header(EntryType::Regular, found.st_mode);
					header.set_size(size);
					if self.left.faithful {
						header.set_mtime(metadata.mtime().try_into().unwrap_or(0));
					}
					// Never turn a concurrent truncate into a zero-padded recovery point.
					let mut bytes = (&file).take(size);
					self.tar.append_data(&mut header, &path, &mut bytes)?;
					let after = file.metadata()?;
					if bytes.limit() != 0
						|| after.len() != size
						|| after.modified()? != metadata.modified()?
					{
						return Err(io::Error::other("file changed during archive"));
					}
				}
				FileType::Symlink if self.left.faithful => {
					let Ok(target) = readlinkat(directory, name, Vec::new()) else {
						continue;
					};
					self.left.take(0)?;
					let mut header = self.header(EntryType::Symlink, 0o777);
					let target = OsStr::from_bytes(target.to_bytes());
					self.tar.append_link(&mut header, &path, target)?;
				}
				_ => {}
			}
		}
		Ok(())
	}

	fn header(&self, kind: EntryType, mode: RawMode) -> Header {
		#[allow(clippy::useless_conversion, reason = "a u16 on macOS")]
		let mode = u32::from(mode);
		let kept = if self.left.faithful { 0o777 } else { 0o700 };
		let mut header = Header::new_gnu();
		header.set_entry_type(kind);
		header.set_size(0);
		header.set_mode(mode & kept);
		header.set_mtime(0);
		header
	}
}

/// Open an entry, or `None` if it is gone. The agent runs as the same user, so
/// an entry it closed even to itself is opened to its owner first.
fn readable<T>(
	directory: &OwnedFd,
	name: &CStr,
	mode: RawMode,
	open: impl Fn() -> io::Result<T>,
) -> io::Result<Option<T>> {
	let mut opened = open();
	if let Err(error) = &opened
		&& error.kind() == io::ErrorKind::PermissionDenied
	{
		let mode = Mode::from_raw_mode(mode) | Mode::RWXU;
		chmodat(directory, name, mode, AtFlags::empty())?;
		opened = open();
	}
	match opened {
		Ok(entry) => Ok(Some(entry)),
		Err(error) => match Errno::from_io_error(&error) {
			Some(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
			_ => Err(error),
		},
	}
}

/// Fill the empty directory `root` from an archive.
pub(crate) fn unpack(root: &Path, kept: Kept, archive: impl Read) -> io::Result<()> {
	let mut left = kept;
	let mut links = Vec::new();
	let mut modes = Vec::new();
	for entry in Archive::new(GzDecoder::new(archive)).entries()? {
		let mut entry = entry?;
		left.take(entry.size())?;
		let path = root.join(inside(&entry.path()?)?);
		let mode = entry.header().mode()? & 0o777;
		if let Some(parent) = path.parent() {
			private_directory(parent)?;
		}
		match entry.header().entry_type() {
			EntryType::Directory => {
				private_directory(&path)?;
				modes.push((path, mode));
			}
			EntryType::Regular => {
				let mut file = OpenOptions::new()
					.write(true)
					.create_new(true)
					.mode(0o600)
					.open(&path)?;
				let size = entry.size();
				if io::copy(&mut entry, &mut file)? != size {
					return Err(io::ErrorKind::UnexpectedEof.into());
				}
				if kept.faithful {
					let modified = Duration::from_secs(entry.header().mtime()?);
					file.set_modified(UNIX_EPOCH + modified)?;
					file.set_permissions(Permissions::from_mode(mode))?;
				}
			}
			EntryType::Symlink if kept.faithful => {
				let target = entry
					.link_name()?
					.ok_or_else(|| refused("a link to nowhere"))?;
				links.push((path, target.into_owned()));
			}
			_ => return Err(refused("an entry that is neither a file nor a directory")),
		}
	}
	// Until the last file is there, no link may lead one elsewhere, and no
	// directory may be closed to it.
	for (path, target) in links {
		symlink(target, path)?;
	}
	if kept.faithful {
		for (path, mode) in modes.into_iter().rev() {
			fs::set_permissions(path, Permissions::from_mode(mode))?;
		}
	}
	Ok(())
}

fn private_directory(path: &Path) -> io::Result<()> {
	DirBuilder::new().mode(0o700).recursive(true).create(path)
}

/// The path of an entry, if it stays inside the archive's directory.
fn inside(path: &Path) -> io::Result<PathBuf> {
	let mut inside = PathBuf::new();
	for part in path.components() {
		match part {
			Component::Normal(part) => inside.push(part),
			Component::CurDir => {}
			_ => return Err(refused("an entry outside the directory")),
		}
	}
	let depth = inside.components().count();
	if depth == 0 || depth > MAX_DEPTH + 1 {
		return Err(refused("an entry without a usable path"));
	}
	Ok(inside)
}

/// Remove everything a directory holds.
pub(crate) fn empty(root: &Path) -> io::Result<()> {
	for entry in fs::read_dir(root)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			fs::remove_dir_all(entry.path())?;
		} else {
			fs::remove_file(entry.path())?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::time::SystemTime;

	use super::*;

	fn packed(root: &Path, kept: Kept, skip: &[PathBuf]) -> Vec<u8> {
		let mut archive = Vec::new();
		pack(root, kept, skip, None, &mut archive).unwrap();
		archive
	}

	fn mode(path: &Path) -> u32 {
		fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
	}

	/// An archive with one entry of the given kind.
	fn single(kind: EntryType, path: &str) -> Vec<u8> {
		let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
		let mut header = Header::new_gnu();
		header.set_entry_type(kind);
		header.set_size(0);
		header.set_mode(0o600);
		header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
		header.set_link_name("/etc/passwd").unwrap();
		header.set_cksum();
		tar.append(&header, io::empty()).unwrap();
		tar.into_inner().unwrap().finish().unwrap()
	}

	#[test]
	fn a_session_keeps_private_files_and_no_links() {
		let from = tempfile::tempdir().unwrap();
		fs::create_dir(from.path().join("nested")).unwrap();
		fs::write(from.path().join(".archiveignore"), "*").unwrap();
		let token = from.path().join("nested/token.json");
		fs::write(&token, "{}").unwrap();
		fs::set_permissions(&token, Permissions::from_mode(0o644)).unwrap();
		symlink("/etc/hosts", from.path().join("escape")).unwrap();

		let to = tempfile::tempdir().unwrap();
		let archive = packed(from.path(), SESSION, &[]);
		unpack(to.path(), SESSION, &*archive).unwrap();
		let token = to.path().join("nested/token.json");
		assert_eq!(fs::read(&token).unwrap(), b"{}");
		assert_eq!(mode(&token), 0o600);
		assert!(fs::symlink_metadata(to.path().join("escape")).is_err());
	}

	#[test]
	fn the_scratch_space_comes_back_as_the_agent_left_it() {
		let from = tempfile::tempdir().unwrap();
		let path = |name: &str| from.path().join(name);
		fs::create_dir(path("env")).unwrap();
		fs::write(path("env/tool"), "transient").unwrap();
		fs::write(path(".aidashignore"), "latest\n").unwrap();
		fs::write(path(".archiveignore"), "*.tmp\n!keep.tmp\n").unwrap();
		fs::write(path("keep.tmp"), "keep").unwrap();
		fs::write(path("discard.tmp"), "discard").unwrap();
		fs::create_dir_all(path("closed/deep")).unwrap();
		fs::create_dir_all(path(".agents/skills/pinned")).unwrap();
		fs::create_dir_all(path(".agents/skills/own")).unwrap();
		for (name, content, mode) in [
			("closed/deep/program", "run", 0o755),
			("closed/unreadable", "kept", 0o000),
			(".agents/skills/pinned/SKILL.md", "pinned", 0o444),
			(".agents/skills/own/SKILL.md", "own", 0o644),
		] {
			fs::write(path(name), content).unwrap();
			fs::set_permissions(path(name), Permissions::from_mode(mode)).unwrap();
		}
		let built = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
		let program = OpenOptions::new()
			.write(true)
			.open(path("closed/deep/program"));
		program.unwrap().set_modified(built).unwrap();
		symlink("closed/deep", path("latest")).unwrap();
		symlink("/profile/token", path("dangling")).unwrap();
		fs::set_permissions(path("closed"), Permissions::from_mode(0o555)).unwrap();

		let pinned = [PathBuf::from(".agents/skills/pinned")];
		let archive = packed(from.path(), WORK, &pinned);
		assert!(path("env/tool").exists());
		let to = tempfile::tempdir().unwrap();
		unpack(to.path(), WORK, &*archive).unwrap();
		let path = |name: &str| to.path().join(name);
		assert!(!path("env").exists());
		assert!(!path("discard.tmp").exists());
		assert!(path("keep.tmp").exists());
		assert!(path(".aidashignore").exists());
		assert_eq!(fs::read(path("latest/program")).unwrap(), b"run");
		assert_eq!(mode(&path("closed/deep/program")), 0o755);
		assert_eq!(mode(&path("closed/unreadable")), 0o000);
		assert_eq!(mode(&path("closed")), 0o555);
		let restored = fs::metadata(path("closed/deep/program")).unwrap();
		assert_eq!(restored.modified().unwrap(), built);
		assert_eq!(
			fs::read_link(path("dangling")).unwrap(),
			Path::new("/profile/token")
		);
		assert!(path(".agents/skills/own/SKILL.md").exists());
		assert!(!path(".agents/skills/pinned").exists());

		// Let both directories be removed.
		for root in [&from, &to] {
			let closed = root.path().join("closed");
			fs::set_permissions(closed, Permissions::from_mode(0o755)).unwrap();
		}
	}

	#[test]
	fn a_file_that_shrinks_invalidates_the_save_until_a_stable_retry() {
		/// Cuts the file at the first output, when most of it is still unread.
		struct Cutting<'a>(&'a Path, Vec<u8>);
		impl Write for Cutting<'_> {
			fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
				if self.1.is_empty() {
					OpenOptions::new().write(true).open(self.0)?.set_len(0)?;
				}
				self.1.write(bytes)
			}
			fn flush(&mut self) -> io::Result<()> {
				Ok(())
			}
		}
		let from = tempfile::tempdir().unwrap();
		let log = from.path().join("log");
		let noise = fs::File::open("/dev/urandom").unwrap();
		io::copy(
			&mut noise.take(1 << 20),
			&mut fs::File::create(&log).unwrap(),
		)
		.unwrap();
		fs::write(from.path().join("next"), "whole").unwrap();
		let mut output = Cutting(&log, Vec::new());
		assert!(pack(from.path(), WORK, &[], None, &mut output).is_err());
		let retried = packed(from.path(), WORK, &[]);

		let to = tempfile::tempdir().unwrap();
		unpack(to.path(), WORK, &*retried).unwrap();
		assert_eq!(fs::metadata(to.path().join("log")).unwrap().len(), 0);
		assert_eq!(fs::read(to.path().join("next")).unwrap(), b"whole");
	}

	#[test]
	fn an_archive_that_leads_out_or_is_too_large_is_refused() {
		let to = tempfile::tempdir().unwrap();
		for (kept, archive) in [
			(SESSION, single(EntryType::Symlink, "link")),
			(WORK, single(EntryType::Fifo, "pipe")),
			(WORK, single(EntryType::Regular, "../escape")),
			(WORK, single(EntryType::Regular, "/etc/escape")),
			(WORK, single(EntryType::Directory, "./")),
			(WORK, Vec::new()),
		] {
			assert!(unpack(to.path(), kept, &*archive).is_err());
		}
		assert!(!to.path().parent().unwrap().join("escape").exists());

		let from = tempfile::tempdir().unwrap();
		fs::write(from.path().join("big"), vec![1; 2048]).unwrap();
		fs::write(from.path().join(".archiveignore"), "[bad").unwrap();
		assert!(pack(from.path(), WORK, &[], None, io::sink()).is_err());
		fs::remove_file(from.path().join(".archiveignore")).unwrap();
		let small = Kept {
			bytes: 1024,
			..WORK
		};
		assert!(pack(from.path(), small, &[], None, io::sink()).is_err());
		let archive = packed(from.path(), WORK, &[]);
		assert!(unpack(to.path(), small, &*archive).is_err());
		fs::write(from.path().join(".archiveignore"), "big").unwrap();
		pack(from.path(), small, &[], None, io::sink()).unwrap();
		let one = Kept { entries: 0, ..WORK };
		assert!(pack(from.path(), one, &[], None, io::sink()).is_err());
	}
}
