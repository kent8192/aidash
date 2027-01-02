//! Files beneath one directory, reached without following a symlink. An External
//! Agent fills its own directories, and a link it leaves there must not lead the
//! process that serves it to the person's sign-in.

use std::{
	fs::{File, remove_dir_all, remove_file, symlink_metadata},
	io,
	os::fd::OwnedFd,
	path::Path,
};

use aidash_runner_protocol::job::valid_path;
use rustix::{
	fs::{self, AtFlags, Mode, OFlags},
	path::Arg,
};

/// Opens a directory that is not reached through a link.
pub const DIRECTORY: OFlags = OFlags::DIRECTORY
	.union(OFlags::NOFOLLOW)
	.union(OFlags::CLOEXEC);

/// One name in an open directory.
pub struct Entry {
	directory: OwnedFd,
	name: String,
}

impl Entry {
	/// Find the relative `path` in `root`, making the directories on the way if
	/// `create` is set.
	pub fn find(root: &Path, path: &str, create: bool) -> io::Result<Self> {
		if !valid_path(path) {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let mut directory = fs::open(root, DIRECTORY, Mode::empty())?;
		let mut parts = path.split('/');
		let name = parts.next_back().expect("a valid path has a last part");
		for part in parts {
			if create
				&& let Err(error) = fs::mkdirat(&directory, part, Mode::RWXU)
				&& error != rustix::io::Errno::EXIST
			{
				return Err(error.into());
			}
			directory = fs::openat(&directory, part, DIRECTORY, Mode::empty())?;
		}
		Ok(Self {
			directory,
			name: name.to_owned(),
		})
	}

	/// The entry called `name` in the same directory.
	pub fn beside(&self, name: String) -> io::Result<Self> {
		Ok(Self {
			directory: self.directory.try_clone()?,
			name,
		})
	}

	/// Open a regular file for reading.
	pub fn open(&self) -> io::Result<File> {
		open_file(&self.directory, &*self.name, OFlags::RDONLY)
	}

	/// Open a regular file for writing so its bytes can be zeroed before unlink,
	/// relaxing a read-only mode when owned by this process.
	pub fn open_write_for_zeroize(&self) -> io::Result<File> {
		match open_file(&self.directory, &*self.name, OFlags::WRONLY) {
			Ok(file) => Ok(file),
			Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
				let _ = fs::chmodat(
					&self.directory,
					&*self.name,
					Mode::RUSR | Mode::WUSR,
					AtFlags::empty(),
				);
				open_file(&self.directory, &*self.name, OFlags::WRONLY)
			}
			Err(err) => Err(err),
		}
	}

	/// Create a file that does not exist yet.
	pub fn create(&self) -> io::Result<File> {
		let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY;
		open_file(&self.directory, &*self.name, flags)
	}

	/// Give the file the name of `target`, replacing what has it.
	pub fn rename(&self, target: &Self) -> io::Result<()> {
		let (from, to) = (&self.directory, &target.directory);
		Ok(fs::renameat(from, &*self.name, to, &*target.name)?)
	}

	pub fn remove(&self) -> io::Result<()> {
		let flags = AtFlags::empty();
		Ok(fs::unlinkat(&self.directory, &*self.name, flags)?)
	}
}

/// Open the regular file `name` in an open directory.
pub fn open_file(directory: &OwnedFd, name: impl Arg, flags: OFlags) -> io::Result<File> {
	// Opening a FIFO would otherwise wait for its writer.
	let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
	let file = File::from(fs::openat(directory, name, flags, Mode::RUSR | Mode::WUSR)?);
	if !file.metadata()?.is_file() {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	Ok(file)
}

/// Remove what is at `path`, if anything is. A link goes itself, not its target.
pub fn remove(path: &Path) -> io::Result<()> {
	let removed = match symlink_metadata(path) {
		Ok(found) if found.is_dir() => remove_dir_all(path),
		Ok(_) => remove_file(path),
		Err(error) => Err(error),
	};
	match removed {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
		_ => Ok(()),
	}
}
