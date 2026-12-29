//! Read only beneath the source directory capability. The destination, if
//! present, is always fresh and inaccessible to the guest while copying.
use aidash_domain::agent_plugin::stdio_session::{DATA_DIR, PLUGINS_DIR};
use cap_std::{ambient_authority, fs::Dir};
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File},
	io::{self, Read, Write},
	path::Path,
};

pub(super) fn measure(source: &Path, destination: Option<&Path>) -> io::Result<String> {
	let dir = Dir::open_ambient_dir(source, ambient_authority())?;
	let mut digest = Sha256::new();
	visit(&dir, Path::new(""), destination, &mut digest)?;
	Ok(format!("{:x}", digest.finalize()))
}

fn visit(
	source: &Dir,
	parent: &Path,
	destination: Option<&Path>,
	digest: &mut Sha256,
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
		let target = destination.map(|d| d.join(&relative));
		let bytes = relative.as_os_str().as_encoded_bytes();
		digest.update((bytes.len() as u64).to_be_bytes());
		digest.update(bytes);
		if metadata.is_dir() {
			digest.update(b"d");
			if let Some(target) = target {
				fs::create_dir(target)?;
			}
			visit(&source.open_dir(name)?, &relative, destination, digest)?;
		} else if metadata.is_file() {
			digest.update(b"f");
			let mut options = cap_std::fs::OpenOptions::new();
			options.read(true);
			#[cfg(unix)]
			{
				use cap_std::fs::OpenOptionsExt;
				options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
			}
			let mut file = source.open_with(name, &options)?;
			let opened = file.metadata()?;
			if !opened.is_file() {
				return Err(invalid_file());
			}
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
			let mut content = Sha256::new();
			let mut buffer = vec![0; 65536];
			loop {
				let n = file.read(&mut buffer)?;
				if n == 0 {
					break;
				}
				content.update(&buffer[..n]);
				if let Some(output) = output.as_mut() {
					output.write_all(&buffer[..n])?;
				}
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
