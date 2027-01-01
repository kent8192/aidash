//! Read only beneath the source directory capability. The destination, if
//! present, is always fresh and inaccessible to the guest while copying.
use crate::scratch_ignore::ScratchIgnore;
use aidash_domain::agent_plugin::stdio_session::{DATA_DIR, PLUGINS_DIR};
use cap_std::{ambient_authority, fs::Dir};
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File},
	io::{self, BufRead, Read, Write},
	path::{Component, Path, PathBuf},
};

pub(super) fn measure(source: &Path, destination: Option<&Path>) -> io::Result<String> {
	let dir = Dir::open_ambient_dir(source, ambient_authority())?;
	hash_tree(&dir, destination, &ScratchIgnore::default(), u64::MAX)
}

pub(super) fn checkpoint(source: &Path, destination: &Path) -> io::Result<String> {
	let dir = Dir::open_ambient_dir(source, ambient_authority())?;
	let ignore =
		ScratchIgnore::load(|name| open_regular(&dir, name.as_ref()).map(|(file, _)| file))?;
	hash_tree(
		&dir,
		Some(destination),
		&ignore,
		aidash_runner_protocol::job::WORK_BYTES,
	)
}

fn open_regular(
	source: &Dir,
	name: &Path,
) -> io::Result<(cap_std::fs::File, cap_std::fs::Metadata)> {
	let mut options = cap_std::fs::OpenOptions::new();
	options.read(true);
	#[cfg(unix)]
	{
		use cap_std::fs::OpenOptionsExt;
		options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
	}
	let file = source.open_with(name, &options)?;
	let metadata = file.metadata()?;
	if !metadata.is_file() {
		return Err(invalid_file());
	}
	Ok((file, metadata))
}

fn hash_tree(
	dir: &Dir,
	destination: Option<&Path>,
	ignore: &ScratchIgnore,
	mut remaining: u64,
) -> io::Result<String> {
	let mut digest = Sha256::new();
	visit(
		dir,
		Path::new(""),
		destination,
		&mut digest,
		ignore,
		&mut remaining,
	)?;
	Ok(format!("{:x}", digest.finalize()))
}

fn visit(
	source: &Dir,
	parent: &Path,
	destination: Option<&Path>,
	digest: &mut Sha256,
	ignore: &ScratchIgnore,
	remaining: &mut u64,
) -> io::Result<()> {
	let mut names = source
		.entries()?
		.map(|entry| entry.map(|e| e.file_name()))
		.collect::<io::Result<Vec<_>>>()?;
	names.sort_unstable();
	for name in names {
		let relative = parent.join(&name);
		if relative == Path::new(DATA_DIR) || relative == Path::new(PLUGINS_DIR) {
			continue;
		}
		if relative.components().count() > 128 {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				"Scratch tree too deep",
			));
		}
		let metadata = source.symlink_metadata(&name)?;
		if ignore.excludes(&relative, metadata.is_dir()) {
			continue;
		}
		let target = destination.map(|d| d.join(&relative));
		let bytes = relative.as_os_str().as_encoded_bytes();
		digest.update((bytes.len() as u64).to_be_bytes());
		digest.update(bytes);
		if metadata.is_dir() {
			digest.update(b"d");
			if let Some(target) = target {
				fs::create_dir(target)?;
			}
			visit(
				&source.open_dir(name)?,
				&relative,
				destination,
				digest,
				ignore,
				remaining,
			)?;
		} else if metadata.is_file() {
			digest.update(b"f");
			let (file, opened) = open_regular(source, name.as_ref())?;
			*remaining = remaining.checked_sub(opened.len()).ok_or_else(|| {
				io::Error::new(
					io::ErrorKind::FileTooLarge,
					"Scratch checkpoint exceeds storage quota",
				)
			})?;
			let mut output = target.map(File::create_new).transpose()?;
			#[cfg(unix)]
			{
				use cap_std::fs::MetadataExt;
				use std::os::unix::fs::PermissionsExt;
				if opened.nlink() != 1
					|| opened.ino() != metadata.ino()
					|| opened.dev() != metadata.dev()
				{
					return Err(invalid_file());
				}
				let mode = opened.mode() & 0o777;
				digest.update(mode.to_be_bytes());
				if let Some(output) = output.as_ref() {
					output.set_permissions(fs::Permissions::from_mode(mode))?;
				}
			}
			let mut bytes = (&file).take(opened.len());
			let mut content = Sha256::new();
			let mut buffer = vec![0; 65536];
			loop {
				let n = bytes.read(&mut buffer)?;
				if n == 0 {
					break;
				}
				content.update(&buffer[..n]);
				if let Some(output) = output.as_mut() {
					output.write_all(&buffer[..n])?;
				}
			}
			let after = file.metadata()?;
			if bytes.limit() != 0
				|| after.len() != opened.len()
				|| after.modified()? != opened.modified()?
			{
				return Err(io::Error::other("file changed during checkpoint"));
			}
			digest.update(content.finalize());
		} else {
			return Err(invalid_file());
		}
	}
	Ok(())
}

fn invalid_file() -> io::Error {
	io::Error::new(
		io::ErrorKind::InvalidData,
		"Scratch archive requires plain files",
	)
}

/// Serialize a host-only copy in name order. Each entry is the length of its
/// path, the path and `d`, or `f` with the mode, size and content of a file.
pub(super) fn pack(root: &Path, parent: &Path, output: &mut impl Write) -> io::Result<()> {
	let mut names = fs::read_dir(root.join(parent))?
		.map(|entry| entry.map(|e| e.file_name()))
		.collect::<io::Result<Vec<_>>>()?;
	names.sort_unstable();
	for name in names {
		let relative = parent.join(name);
		let source = root.join(&relative);
		let bytes = relative.as_os_str().as_encoded_bytes();
		output.write_all(&(bytes.len() as u64).to_be_bytes())?;
		output.write_all(bytes)?;
		let metadata = fs::symlink_metadata(&source)?;
		if metadata.is_dir() {
			output.write_all(b"d")?;
			pack(root, &relative, output)?;
		} else if metadata.is_file() {
			output.write_all(b"f")?;
			output.write_all(&mode(&metadata).to_be_bytes())?;
			output.write_all(&metadata.len().to_be_bytes())?;
			if io::copy(&mut File::open(source)?, output)? != metadata.len() {
				return Err(invalid_file());
			}
		} else {
			return Err(invalid_file());
		}
	}
	Ok(())
}

/// Write the entries of [`pack`] beneath `root`, a fresh empty directory.
pub(super) fn unpack(input: &mut impl BufRead, root: &Path) -> io::Result<()> {
	while !input.fill_buf()?.is_empty() {
		let length = u64::from_be_bytes(array(input)?);
		let mut path = Vec::new();
		input.take(length).read_to_end(&mut path)?;
		let path = decode(path)?;
		if !path.components().all(|c| matches!(c, Component::Normal(_))) {
			return Err(invalid_file());
		}
		let target = root.join(path);
		match array(input)? {
			[b'd'] => fs::create_dir(target)?,
			[b'f'] => {
				let mode = u32::from_be_bytes(array(input)?);
				let size = u64::from_be_bytes(array(input)?);
				let mut file = File::create_new(target)?;
				if io::copy(&mut input.take(size), &mut file)? != size {
					return Err(invalid_file());
				}
				set_mode(&file, mode)?;
			}
			_ => return Err(invalid_file()),
		}
	}
	Ok(())
}

fn array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
	let mut bytes = [0; N];
	input.read_exact(&mut bytes)?;
	Ok(bytes)
}

#[cfg(unix)]
fn decode(path: Vec<u8>) -> io::Result<PathBuf> {
	use std::os::unix::ffi::OsStringExt;
	Ok(std::ffi::OsString::from_vec(path).into())
}

#[cfg(not(unix))]
fn decode(path: Vec<u8>) -> io::Result<PathBuf> {
	String::from_utf8(path)
		.map(PathBuf::from)
		.map_err(|_| invalid_file())
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata) -> u32 {
	use std::os::unix::fs::PermissionsExt;
	metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode(_: &fs::Metadata) -> u32 {
	0
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) -> io::Result<()> {
	use std::os::unix::fs::PermissionsExt;
	file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
}

#[cfg(not(unix))]
fn set_mode(_: &File, _: u32) -> io::Result<()> {
	Ok(())
}
