//! One pass over a directory. It surveys the tree, and writes it if it has an
//! output. Everything is opened beneath the root and never through a link.
use crate::{
	ArchiveError, CancelledIo, DIRECTORY, Fingerprint, Hashed, LARGEST, MAX_DEPTH, MAX_EXCLUDED,
	MAX_EXCLUDED_BYTES, Options, Rules, Tree, open_file,
};
use rustix::{
	fs::{
		AtFlags, Dir, FileType, Mode, OFlags, RawMode, Stat, chmodat, fchmod, fstat, openat,
		readlinkat, statat,
	},
	io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
	collections::BTreeMap,
	ffi::{CStr, OsStr},
	io::{self, Read, Write},
	os::{fd::AsFd, fd::OwnedFd, unix::ffi::OsStrExt},
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tar::{Builder, EntryType, Header};

pub(crate) struct Walk<'a, W: Write> {
	options: &'a Options,
	rules: Rules,
	output: Option<Builder<W>>,
	pub(crate) tree: Tree,
	/// Matches the tree as it stood before this pass temporarily widened any `0o000` files.
	pre_stamps: Sha256,
	/// Matches the tree as this pass leaves it, including any `ctime` bump from restoring modes.
	stamps: Sha256,
	newest: Option<SystemTime>,
	entries: usize,
	pub(crate) bytes: u64,
	/// The bytes below the first two levels, to name what takes the space.
	places: BTreeMap<PathBuf, u64>,
	pub(crate) excluded: Vec<String>,
	excluded_bytes: usize,
	pub(crate) excluded_more: u32,
}

impl<'a, W: Write> Walk<'a, W> {
	pub(crate) fn over(
		root: &Path,
		options: &'a Options,
		output: Option<Builder<W>>,
	) -> Result<Self, ArchiveError> {
		let root = rustix::fs::open(root, DIRECTORY, Mode::empty())?;
		let rules = if options.faithful && options.apply_rules {
			Rules::load(|name| open_file(&root, name, OFlags::RDONLY))?
		} else {
			Rules::default()
		};
		let root_stat = fstat(&root)?;
		let mut walk = Self {
			options,
			rules,
			output,
			tree: Tree::default(),
			pre_stamps: Sha256::new(),
			stamps: Sha256::new(),
			newest: mtime_of(&root_stat),
			entries: 0,
			bytes: 0,
			places: BTreeMap::new(),
			excluded: Vec::new(),
			excluded_bytes: 0,
			excluded_more: 0,
		};
		walk.directory(&root, Path::new(""), 0)?;
		Ok(walk)
	}

	/// Finish the archive, and return its output.
	pub(crate) fn close(&mut self) -> io::Result<Option<W>> {
		self.output.take().map(Builder::into_inner).transpose()
	}

	pub(crate) fn pre_fingerprint(&self) -> String {
		format!("{:x}", self.pre_stamps.clone().finalize())
	}

	pub(crate) fn fingerprint(&self) -> Fingerprint {
		Fingerprint {
			digest: format!("{:x}", self.stamps.clone().finalize()),
			newest_change: self.newest,
			bytes: self.bytes,
			open_writers: None,
			excluded: self.excluded.clone(),
			excluded_more: self.excluded_more,
		}
	}

	pub(crate) fn within_quota(&self) -> Result<(), ArchiveError> {
		if self.bytes <= self.options.quota_bytes {
			return Ok(());
		}
		let mut largest: Vec<_> = self
			.places
			.iter()
			.map(|(path, bytes)| (named(path), *bytes))
			.collect();
		largest.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
		largest.truncate(LARGEST);
		Err(ArchiveError::QuotaExceeded {
			bytes: self.bytes,
			limit: self.options.quota_bytes,
			largest,
		})
	}

	/// Take what an open directory holds. Another process may change it
	/// meanwhile, so an entry that is gone by now is passed over.
	fn directory(
		&mut self,
		directory: &OwnedFd,
		path: &Path,
		depth: usize,
	) -> Result<(), ArchiveError> {
		if depth > MAX_DEPTH {
			return Err(unsupported(path));
		}
		let mut names = Vec::new();
		for entry in Dir::read_from(directory)? {
			names.push(entry?.file_name().to_owned());
		}
		names.sort();
		for name in &names {
			self.options.check_cancelled()?;
			let path = path.join(OsStr::from_bytes(name.to_bytes()));
			if matches!(name.to_bytes(), b"." | b"..") || self.options.skip.contains(&path) {
				continue;
			}
			let found = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
				Ok(found) => found,
				Err(Errno::NOENT) => continue,
				Err(error) => return Err(error.into()),
			};
			let kind = FileType::from_raw_mode(found.st_mode);
			if self.rules.excludes(&path, kind == FileType::Directory) {
				self.exclude(&path, kind == FileType::Directory);
				continue;
			}
			if self.options.faithful && !is_valid_entry_name(name.to_bytes()) {
				return Err(unsupported(&path));
			}
			match kind {
				FileType::Directory => {
					let open = || Ok(openat(directory, name, DIRECTORY, Mode::empty())?);
					let Some(child) = readable(directory, name, found.st_mode, open, &path)? else {
						continue;
					};
					if self.options.skip_if_empty.contains(&path)
						&& self.is_effectively_empty(child.as_inner(), &path, depth + 1)?
					{
						child.restore()?;
						continue;
					}
					self.count()?;
					self.stamp(&path, b'd', &found, &found, false);
					// Track directory mtime for quiet-window detection (catches deletions)
					// without feeding directory times into the fingerprint digest.
					self.newest = self.newest.max(mtime_of(&found));
					let mode = self.mode(found.st_mode);
					self.tree.directory(&path, mode);
					if let Some(tar) = &mut self.output {
						let mut header = header(EntryType::Directory, mode);
						tar.append_data(&mut header, &path, io::empty())?;
					}
					let taken = self.directory(child.as_inner(), &path, depth + 1);
					child.restore()?;
					taken?;
				}
				FileType::RegularFile => self.file(directory, name, &path, &found)?,
				FileType::Symlink if self.options.faithful => {
					let target = match readlinkat(directory, name, Vec::new()) {
						Ok(target) => target,
						Err(Errno::NOENT | Errno::INVAL) => continue,
						Err(error) => return Err(error.into()),
					};
					self.count()?;
					self.stamp(&path, b'l', &found, &found, true);
					self.pre_stamps.update(target.to_bytes());
					self.stamps.update(target.to_bytes());
					self.tree.link(&path, target.to_bytes());
					if let Some(tar) = &mut self.output {
						link(tar, &path, target.to_bytes())?;
					}
				}
				// Only the process that made it can use it, and that is gone after a restore.
				FileType::Socket if self.options.faithful => self.exclude(&path, false),
				_ if self.options.faithful => return Err(unsupported(&path)),
				_ => {}
			}
		}
		Ok(())
	}

	fn file(
		&mut self,
		directory: &OwnedFd,
		name: &CStr,
		path: &Path,
		found: &Stat,
	) -> Result<(), ArchiveError> {
		if self.output.is_none() {
			self.count()?;
			self.take(path, size(found))?;
			self.stamp(path, b'f', found, found, true);
			return Ok(());
		}
		let open = || open_file(directory, name, OFlags::RDONLY);
		let Some(opened) = readable(directory, name, found.st_mode, open, path)? else {
			return Ok(());
		};
		let was_widened = opened.was_widened();
		let file = opened.restore()?;
		let before = fstat(&file)?;
		// Widening and restoring a `0o000` file updates only ctime; any other difference means
		// another writer changed or replaced the file between statat and open.
		if was_widened
			&& (before.st_dev != found.st_dev
				|| before.st_ino != found.st_ino
				|| before.st_mode != found.st_mode
				|| before.st_size != found.st_size
				|| before.st_mtime != found.st_mtime
				|| before.st_mtime_nsec != found.st_mtime_nsec)
		{
			return Err(ArchiveError::Unstable);
		}
		let size = size(&before);
		self.count()?;
		self.take(path, size)?;
		self.stamp(
			path,
			b'f',
			if was_widened { found } else { &before },
			&before,
			true,
		);
		let mode = self.mode(before.st_mode);
		let mut header = header(EntryType::Regular, mode);
		header.set_size(size);
		if self.options.faithful {
			header.set_mtime(u64::try_from(before.st_mtime).unwrap_or(0));
		}
		self.tree.file(path, mode, size);
		// Never turn a concurrent truncate into a zero-padded recovery point.
		let mut content = Hashed(
			(&file).take(size),
			&mut self.tree,
			self.options.cancel.as_deref(),
		);
		let tar = self.output.as_mut().expect("checked above");
		tar.append_data(&mut header, path, &mut content)
			.map_err(|error| {
				if error
					.get_ref()
					.is_some_and(|inner| inner.is::<CancelledIo>())
				{
					ArchiveError::Cancelled
				} else {
					error.into()
				}
			})?;
		let is_whole = content.0.limit() == 0;
		if !is_whole || changes(&fstat(&file)?) != changes(&before) {
			return Err(ArchiveError::Unstable);
		}
		Ok(())
	}

	fn count(&mut self) -> Result<(), ArchiveError> {
		self.entries += 1;
		let limit = self.options.max_entries;
		if self.entries > limit {
			return Err(ArchiveError::TooManyFiles { limit });
		}
		Ok(())
	}

	/// Returns true when every entry beneath `directory` is either skipped directly via
	/// `options.skip` or is another `skip_if_empty` directory that is itself effectively empty.
	fn is_effectively_empty(
		&self,
		directory: &OwnedFd,
		path: &Path,
		depth: usize,
	) -> Result<bool, ArchiveError> {
		if depth > MAX_DEPTH {
			return Ok(false);
		}
		let scan = openat(directory, ".", DIRECTORY, Mode::empty())?;
		for entry in Dir::read_from(&scan)? {
			self.options.check_cancelled()?;
			let entry = entry?;
			let name = entry.file_name();
			if matches!(name.to_bytes(), b"." | b"..") {
				continue;
			}
			let child_path = path.join(OsStr::from_bytes(name.to_bytes()));
			if self.options.skip.contains(&child_path) {
				continue;
			}
			let found = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
				Ok(found) => found,
				Err(Errno::NOENT) => continue,
				Err(error) => return Err(error.into()),
			};
			if FileType::from_raw_mode(found.st_mode) == FileType::Directory
				&& self.options.skip_if_empty.contains(&child_path)
			{
				let open = || Ok(openat(directory, name, DIRECTORY, Mode::empty())?);
				let Some(child) = readable(directory, name, found.st_mode, open, &child_path)?
				else {
					continue;
				};
				let empty = self.is_effectively_empty(child.as_inner(), &child_path, depth + 1);
				child.restore()?;
				if empty? {
					continue;
				}
			}
			return Ok(false);
		}
		Ok(true)
	}

	fn take(&mut self, path: &Path, size: u64) -> Result<(), ArchiveError> {
		self.bytes = self.bytes.saturating_add(size);
		*self
			.places
			.entry(path.iter().take(2).collect())
			.or_default() += size;
		// The survey before has measured the tree, so it has grown since then.
		if self.output.is_some() && self.bytes > self.options.quota_bytes {
			return Err(ArchiveError::Unstable);
		}
		Ok(())
	}

	fn exclude(&mut self, path: &Path, is_directory: bool) {
		if self.excluded_more > 0 || self.excluded.len() == MAX_EXCLUDED {
			self.excluded_more = self.excluded_more.saturating_add(1);
			return;
		}
		let mut name = named(path);
		if is_directory {
			name.push('/');
		}
		let cost = json_string_bytes(&name).saturating_add(1);
		if self.excluded_bytes.saturating_add(cost) > MAX_EXCLUDED_BYTES {
			self.excluded_more = self.excluded_more.saturating_add(1);
			return;
		}
		self.excluded_bytes += cost;
		self.excluded.push(name);
	}

	fn mode(&self, mode: RawMode) -> u32 {
		#[allow(clippy::useless_conversion, reason = "a u16 on macOS")]
		let mode = u32::from(mode);
		mode & if self.options.faithful { 0o777 } else { 0o700 }
	}

	/// Note what an entry looks like. What only excluded files change, such as the
	/// time of their directory, is left out.
	fn stamp(&mut self, path: &Path, kind: u8, pre: &Stat, post: &Stat, has_times: bool) {
		stamp_into(&mut self.pre_stamps, path, kind, pre, has_times);
		stamp_into(&mut self.stamps, path, kind, post, has_times);
		if !has_times {
			return;
		}
		let changes = changes(post);
		for (seconds, nanos) in [(changes[1], changes[2]), (changes[3], changes[4])] {
			let time = u64::try_from(seconds)
				.ok()
				.zip(u32::try_from(nanos).ok())
				.map(|(seconds, nanos)| UNIX_EPOCH + Duration::new(seconds, nanos));
			self.newest = self.newest.max(time);
		}
	}
}

fn mtime_of(stat: &Stat) -> Option<SystemTime> {
	let seconds = u64::try_from(stat.st_mtime).ok()?;
	let nanos = u32::try_from(stat.st_mtime_nsec).ok()?;
	Some(UNIX_EPOCH + Duration::new(seconds, nanos))
}

fn stamp_into(stamps: &mut Sha256, path: &Path, kind: u8, found: &Stat, has_times: bool) {
	let path = path.as_os_str().as_bytes();
	stamps.update((path.len() as u64).to_be_bytes());
	stamps.update(path);
	stamps.update([kind]);
	for part in [
		i128::from(found.st_dev),
		i128::from(found.st_ino),
		i128::from(found.st_mode),
	] {
		stamps.update(part.to_be_bytes());
	}
	if !has_times {
		return;
	}
	for part in changes(found) {
		stamps.update(part.to_be_bytes());
	}
}

/// The size and the times of the last change, which tell one state of a file from another.
fn changes(found: &Stat) -> [i128; 5] {
	[
		i128::from(found.st_size),
		i128::from(found.st_mtime),
		i128::from(found.st_mtime_nsec),
		i128::from(found.st_ctime),
		i128::from(found.st_ctime_nsec),
	]
}

fn size(found: &Stat) -> u64 {
	u64::try_from(found.st_size).unwrap_or(0)
}

fn named(path: &Path) -> String {
	path.to_string_lossy().into_owned()
}

fn unsupported(path: &Path) -> ArchiveError {
	ArchiveError::UnsupportedFile { path: named(path) }
}

fn header(kind: EntryType, mode: u32) -> Header {
	let mut header = Header::new_gnu();
	header.set_entry_type(kind);
	header.set_size(0);
	header.set_mode(mode);
	header.set_mtime(0);
	header
}

/// Add a link with the exact bytes of its target. `Builder::append_link` writes
/// `a//b` as `a/b`, which is another link than the one in the digest.
fn link(tar: &mut Builder<impl Write>, path: &Path, target: &[u8]) -> io::Result<()> {
	let mut header = header(EntryType::Symlink, 0o777);
	if header.set_link_name_literal(target).is_err() {
		let mut long = Header::new_gnu();
		long.set_path("././@LongLink")?;
		long.set_entry_type(EntryType::GNULongLink);
		long.set_mode(0o644);
		long.set_size(target.len() as u64 + 1);
		long.set_cksum();
		tar.append(&long, target.chain(&[0][..]))?;
	}
	tar.append_data(&mut header, path, io::empty())
}

pub(crate) fn is_valid_entry_name(bytes: &[u8]) -> bool {
	std::str::from_utf8(bytes).is_ok()
}

/// Conservative UTF-8 byte length of `value` once JSON-quoted (including quotes and escapes).
fn json_string_bytes(value: &str) -> usize {
	let mut total = 2usize;
	for byte in value.bytes() {
		total = total.saturating_add(match byte {
			b'"' | b'\\' => 2,
			0x00..=0x1f => 6,
			_ => 1,
		});
	}
	total
}

/// An entry that may have been opened to its owner to be read. Its mode is restored even on error.
struct Opened<T: AsFd> {
	entry: Option<T>,
	closed: Option<Mode>,
}

impl<T: AsFd> Opened<T> {
	fn as_inner(&self) -> &T {
		self.entry.as_ref().expect("opened entry is still held")
	}

	fn was_widened(&self) -> bool {
		self.closed.is_some()
	}

	/// Give the entry the mode back that the Agent chose.
	fn restore(mut self) -> io::Result<T> {
		let entry = self.entry.take().expect("opened entry is still held");
		if let Some(mode) = self.closed.take() {
			fchmod(&entry, mode)?;
		}
		Ok(entry)
	}
}

impl<T: AsFd> Drop for Opened<T> {
	fn drop(&mut self) {
		if let (Some(entry), Some(mode)) = (&self.entry, self.closed.take()) {
			let _ = fchmod(entry, mode);
		}
	}
}

/// Open an entry, or `None` if it is gone. The Agent runs as the same user, so
/// an entry it closed even to itself is opened to its owner first.
fn readable<T: AsFd>(
	directory: &OwnedFd,
	name: &CStr,
	mode: RawMode,
	open: impl Fn() -> io::Result<T>,
	path: &Path,
) -> Result<Option<Opened<T>>, ArchiveError> {
	let closed = Mode::from_raw_mode(mode);
	let mut opened = open();
	let mut widened = None;
	// A directory can be readable and still refuse access to what it holds.
	let is_directory = FileType::from_raw_mode(mode) == FileType::Directory;
	let is_closed = match &opened {
		Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
		Ok(_) => is_directory && !closed.contains(Mode::XUSR),
	};
	if is_closed {
		match chmodat(directory, name, closed | Mode::RWXU, AtFlags::empty()) {
			Ok(()) => widened = Some(closed),
			Err(Errno::PERM | Errno::ACCESS) => return Err(unsupported(path)),
			Err(Errno::NOENT) => return Ok(None),
			Err(error) => return Err(error.into()),
		}
		opened = open();
	}
	match opened {
		Ok(entry) => Ok(Some(Opened {
			entry: Some(entry),
			closed: widened,
		})),
		Err(error) => {
			if let Some(mode) = widened {
				let _ = chmodat(directory, name, mode, AtFlags::empty());
			}
			match Errno::from_io_error(&error) {
				Some(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => Ok(None),
				Some(Errno::ACCESS | Errno::PERM) => Err(unsupported(path)),
				_ => Err(error.into()),
			}
		}
	}
}
