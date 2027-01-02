use crate::{Hashed, MAX_DEPTH, Options, Tree};
use flate2::read::GzDecoder;
use std::{
	fs::{self, DirBuilder, OpenOptions, Permissions},
	io::{self, Read},
	os::unix::{
		ffi::OsStrExt,
		fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
	},
	path::{Component, Path, PathBuf},
	time::{Duration, UNIX_EPOCH},
};
use tar::{Archive, EntryType};

/// The padding after the last entry. More than that is no archive of ours.
const MAX_PADDING: u64 = 64 * 1024;

fn refused(reason: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Fill the empty directory `root` from an archive, and return the digest of its tree.
pub fn read(archive: impl Read, root: &Path, options: &Options) -> io::Result<String> {
	entries(archive, Some(root), options)
}

/// The digest of the tree in an archive, which is read to its end.
pub fn verify(archive: impl Read, options: &Options) -> io::Result<String> {
	entries(archive, None, options)
}

fn entries(archive: impl Read, root: Option<&Path>, options: &Options) -> io::Result<String> {
	let (mut bytes, mut count) = (options.quota_bytes, options.max_entries);
	let mut tree = Tree::default();
	let mut links = Vec::new();
	let mut modes = Vec::new();
	let mut archive = Archive::new(GzDecoder::new(archive));
	for entry in archive.entries()? {
		let mut entry = entry?;
		let size = entry.size();
		let left = bytes.checked_sub(size).zip(count.checked_sub(1));
		(bytes, count) = left.ok_or_else(|| refused("the archive is too large"))?;
		let inside = inside(&entry.path()?)?;
		let path = root.map(|root| root.join(&inside));
		let mode = entry.header().mode()? & 0o777;
		if let Some(parent) = path.as_deref().and_then(Path::parent) {
			private_directory(parent)?;
		}
		match entry.header().entry_type() {
			EntryType::Directory => {
				tree.directory(&inside, mode);
				if let Some(path) = path {
					private_directory(&path)?;
					modes.push((path, mode));
				}
			}
			EntryType::Regular => {
				tree.file(&inside, mode, size);
				let modified = Duration::from_secs(entry.header().mtime()?);
				let mut content = Hashed(&mut entry, &mut tree, options.cancel.as_deref());
				let Some(path) = path else {
					if io::copy(&mut content, &mut io::sink())? != size {
						return Err(io::ErrorKind::UnexpectedEof.into());
					}
					continue;
				};
				let mut file = OpenOptions::new()
					.write(true)
					.create_new(true)
					.mode(0o600)
					.open(&path)?;
				if io::copy(&mut content, &mut file)? != size {
					return Err(io::ErrorKind::UnexpectedEof.into());
				}
				if options.faithful {
					file.set_modified(UNIX_EPOCH + modified)?;
					file.set_permissions(Permissions::from_mode(mode))?;
				}
			}
			EntryType::Symlink if options.faithful => {
				let target = entry
					.link_name()?
					.ok_or_else(|| refused("a link to nowhere"))?
					.into_owned();
				tree.link(&inside, target.as_os_str().as_bytes());
				links.extend(path.map(|path| (path, target)));
			}
			_ => return Err(refused("an entry that is neither a file nor a directory")),
		}
	}
	// Only the end of the compressed stream carries its checksum.
	let mut padding = archive.into_inner().take(MAX_PADDING + 1);
	if io::copy(&mut padding, &mut io::sink())? > MAX_PADDING {
		return Err(refused("data after the last entry"));
	}
	// Until the last file is there, no link may lead one elsewhere, and no
	// directory may be closed to it.
	for (path, target) in links {
		symlink(target, path)?;
	}
	if options.faithful {
		for (path, mode) in modes.into_iter().rev() {
			fs::set_permissions(path, Permissions::from_mode(mode))?;
		}
	}
	Ok(tree.finish())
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
pub fn empty(root: &Path) -> io::Result<()> {
	for entry in fs::read_dir(root)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			remove_tree(&entry.path())?;
		} else {
			fs::remove_file(entry.path())?;
		}
	}
	Ok(())
}

/// Remove a directory even if something in it is closed to its owner.
pub fn remove_tree(path: &Path) -> io::Result<()> {
	match fs::remove_dir_all(path) {
		Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
			open_up(path)?;
			fs::remove_dir_all(path)
		}
		removed => removed,
	}
}

fn open_up(directory: &Path) -> io::Result<()> {
	fs::set_permissions(directory, Permissions::from_mode(0o700))?;
	for entry in fs::read_dir(directory)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			open_up(&entry.path())?;
		}
	}
	Ok(())
}
