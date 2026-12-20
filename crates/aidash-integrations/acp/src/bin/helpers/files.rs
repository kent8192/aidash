//! The Pod's working directory is the /work mount. Resolve every component
//! relative to an open directory, including during artifact discovery.
use aidash_runner_protocol::job::{self, CHUNK_BYTES, Manifest, WORK_BYTES};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::{
	ffi::OsString,
	fs::File,
	io::{self, Read, Write},
	os::fd::OwnedFd,
};
use uuid::Uuid;

const DIRECTORY: OFlags = OFlags::DIRECTORY
	.union(OFlags::NOFOLLOW)
	.union(OFlags::CLOEXEC);

fn invalid() -> io::Error {
	io::ErrorKind::InvalidData.into()
}

fn open_file(dir: &OwnedFd, name: &str, create: bool) -> io::Result<File> {
	let flags = OFlags::NOFOLLOW
		| OFlags::NONBLOCK
		| OFlags::CLOEXEC
		| if create {
			OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY
		} else {
			OFlags::RDONLY
		};
	let file = File::from(fs::openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?);
	if !file.metadata()?.is_file() {
		return Err(invalid());
	}
	Ok(file)
}

fn transfer(mut src: impl Read, mut dest: impl Write, mut remaining: u64) -> io::Result<String> {
	let mut hash = Sha256::new();
	let mut buf = vec![0; CHUNK_BYTES.min(64 * 1024) as usize];
	while remaining > 0 {
		let len = remaining.min(buf.len() as u64) as usize;
		src.read_exact(&mut buf[..len])?;
		hash.update(&buf[..len]);
		dest.write_all(&buf[..len])?;
		remaining -= len as u64;
	}
	if src.read(&mut buf[..1])? != 0 {
		return Err(invalid());
	}
	dest.flush()?;
	Ok(format!("{:x}", hash.finalize()))
}

fn scan(
	dir: &OwnedFd,
	prefix: &str,
	files: &mut Vec<job::File>,
	budget: &mut u64,
) -> io::Result<()> {
	let mut folders = Vec::new();
	let mut names = Vec::new();
	for entry in fs::Dir::read_from(dir)? {
		let entry = entry?;
		let name = entry.file_name().to_str().map_err(|_| invalid())?;
		if matches!(name, "." | "..") {
			continue;
		}
		let kind =
			FileType::from_raw_mode(fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
		match kind {
			FileType::Directory => folders.push(name.to_owned()),
			FileType::RegularFile => {
				if files.len() + names.len() >= 1024 {
					return Err(invalid());
				}
				names.push(name.to_owned())
			}
			_ => {}
		}
	}
	names.sort();
	folders.sort();
	for name in names {
		let path = format!("{prefix}{name}");
		if !job::valid_path(&path) {
			return Err(invalid());
		}
		let file = open_file(dir, &name, false)?;
		let size = file.metadata()?.len();
		*budget = budget.checked_sub(size).ok_or_else(invalid)?;
		files.push(job::File {
			id: Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes()),
			path,
			size,
			digest: transfer(file, io::sink(), size)?,
		});
	}
	for name in folders {
		let path = format!("{prefix}{name}");
		if !job::valid_path(&path) {
			return Err(invalid());
		}
		let child = fs::openat(dir, name.as_str(), DIRECTORY, Mode::empty())?;
		scan(&child, &format!("{path}/"), files, budget)?;
	}
	Ok(())
}

pub fn run(args: &[OsString]) -> io::Result<()> {
	let mut dir = fs::open(".", DIRECTORY, Mode::empty())?;
	if args == ["manifest"] {
		let mut files = Vec::new();
		let mut budget = WORK_BYTES;
		scan(&dir, "", &mut files, &mut budget)?;
		println!(
			"{}",
			serde_json::to_string(&Manifest::try_from(files).map_err(|_| invalid())?)?
		);
		return Ok(());
	}
	let [action, path, size, digest] = args else {
		return Err(invalid());
	};
	let path = path.to_str().ok_or_else(invalid)?;
	let size = size
		.to_str()
		.and_then(|s| s.parse::<u64>().ok())
		.ok_or_else(invalid)?;
	let expected = digest.to_str().ok_or_else(invalid)?;
	let create = action == "stage";
	if (!create && action != "fetch")
		|| !job::valid_path(path)
		|| size > WORK_BYTES
		|| expected.len() != 64
		|| !expected
			.bytes()
			.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	{
		return Err(invalid());
	}
	let mut parts = path.split('/');
	let name = parts.next_back().ok_or_else(invalid)?;
	for part in parts {
		if create
			&& let Err(err) = fs::mkdirat(&dir, part, Mode::RWXU)
			&& err != rustix::io::Errno::EXIST
		{
			return Err(err.into());
		}
		dir = fs::openat(&dir, part, DIRECTORY, Mode::empty())?;
	}
	let file = open_file(&dir, name, create)?;
	let actual = if create {
		transfer(io::stdin().lock(), file, size)
	} else {
		transfer(file, io::stdout().lock(), size)
	};
	if actual.as_deref().ok() != Some(expected) {
		if create {
			let _ = fs::unlinkat(&dir, name, AtFlags::empty());
		}
		return Err(invalid());
	}
	Ok(())
}
