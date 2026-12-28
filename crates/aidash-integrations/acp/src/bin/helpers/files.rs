//! The Pod's working directory is the /work mount. Resolve every component
//! relative to an open directory, including during artifact discovery.
use aidash_runner_protocol::job::{self, CHUNK_BYTES, Manifest, WORK_BYTES};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::{
	ffi::{CString, OsString},
	fs::File,
	io::{self, Read, Write},
	os::fd::OwnedFd,
};
use uuid::Uuid;

const DIRECTORY: OFlags = OFlags::DIRECTORY
	.union(OFlags::NOFOLLOW)
	.union(OFlags::CLOEXEC);
const MAX_TRAVERSAL_DIRS: usize = 8192;
const MAX_TRAVERSAL_DEPTH: usize = 128;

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
	prefix: Option<&str>,
	depth: usize,
	visited_dirs: &mut usize,
	files: &mut Vec<job::File>,
	budget: &mut u64,
) -> io::Result<()> {
	if depth > MAX_TRAVERSAL_DEPTH {
		return Err(invalid());
	}
	let mut folders: Vec<CString> = Vec::new();
	let mut names: Vec<CString> = Vec::new();
	for entry in fs::Dir::read_from(dir)? {
		let entry = entry?;
		let raw = entry.file_name();
		if matches!(raw.to_bytes(), b"." | b"..") {
			continue;
		}
		let kind =
			FileType::from_raw_mode(fs::statat(dir, raw, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
		match kind {
			FileType::Directory => {
				*visited_dirs += 1;
				if *visited_dirs > MAX_TRAVERSAL_DIRS {
					return Err(invalid());
				}
				folders.push(raw.to_owned());
			}
			FileType::RegularFile => {
				if files.len() + names.len() >= 1024 {
					return Err(invalid());
				}
				names.push(raw.to_owned());
			}
			_ => {}
		}
	}
	names.sort();
	folders.sort();
	for raw in names {
		let prefix = prefix.ok_or_else(invalid)?;
		let name = raw.to_str().map_err(|_| invalid())?;
		let path = format!("{prefix}{name}");
		if !job::valid_path(&path) {
			return Err(invalid());
		}
		let file = open_file(dir, name, false)?;
		let size = file.metadata()?.len();
		*budget = budget.checked_sub(size).ok_or_else(invalid)?;
		files.push(job::File {
			id: Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes()),
			path,
			size,
			digest: transfer(file, io::sink(), size)?,
		});
	}
	for raw in folders {
		let child_prefix = prefix.and_then(|p| raw.to_str().ok().map(|name| format!("{p}{name}/")));
		let child = fs::openat(dir, raw.as_c_str(), DIRECTORY, Mode::empty())?;
		scan(
			&child,
			child_prefix.as_deref(),
			depth + 1,
			visited_dirs,
			files,
			budget,
		)?;
	}
	Ok(())
}

/// Scan a workspace directory rooted at `root` without following symlinks and
/// return its validated file manifest (ADR 0279).
pub fn scan_dir(root: &std::path::Path) -> io::Result<Manifest> {
	let dir = fs::open(root, DIRECTORY, Mode::empty())?;
	let mut files = Vec::new();
	let mut budget = WORK_BYTES;
	let mut visited_dirs = 0;
	scan(
		&dir,
		Some(""),
		0,
		&mut visited_dirs,
		&mut files,
		&mut budget,
	)?;
	Manifest::try_from(files).map_err(|_| invalid())
}

/// Incrementally writes and verifies an admitted input file in `root/path`
/// without buffering the entire file in memory or following symlinks.
/// Removes the partial file on drop unless [`Self::finish`] succeeds.
pub struct VerifiedInputWriter {
	dir: OwnedFd,
	name: String,
	file: File,
	hash: Sha256,
	written: u64,
	expected_size: u64,
	expected_digest: String,
	finished: bool,
}

impl VerifiedInputWriter {
	pub fn open(
		root: &std::path::Path,
		path: &str,
		expected_size: u64,
		expected_digest: &str,
	) -> io::Result<Self> {
		if !job::valid_path(path)
			|| expected_size > WORK_BYTES
			|| expected_digest.len() != 64
			|| !expected_digest
				.bytes()
				.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
		{
			return Err(invalid());
		}
		let mut dir = fs::open(root, DIRECTORY, Mode::empty())?;
		let mut parts = path.split('/');
		let name = parts.next_back().ok_or_else(invalid)?.to_owned();
		for part in parts {
			if let Err(err) = fs::mkdirat(&dir, part, Mode::RWXU)
				&& err != rustix::io::Errno::EXIST
			{
				return Err(err.into());
			}
			dir = fs::openat(&dir, part, DIRECTORY, Mode::empty())?;
		}
		let file = open_file(&dir, &name, true)?;
		Ok(Self {
			dir,
			name,
			file,
			hash: Sha256::new(),
			written: 0,
			expected_size,
			expected_digest: expected_digest.to_owned(),
			finished: false,
		})
	}

	pub fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
		let next = self
			.written
			.checked_add(chunk.len() as u64)
			.ok_or_else(invalid)?;
		if next > self.expected_size {
			return Err(invalid());
		}
		self.hash.update(chunk);
		self.file.write_all(chunk)?;
		self.written = next;
		Ok(())
	}

	pub fn finish(mut self) -> io::Result<()> {
		if self.written != self.expected_size {
			return Err(invalid());
		}
		self.file.flush()?;
		let digest = format!("{:x}", self.hash.finalize_reset());
		if digest != self.expected_digest {
			return Err(invalid());
		}
		self.finished = true;
		Ok(())
	}
}

impl Drop for VerifiedInputWriter {
	fn drop(&mut self) {
		if !self.finished {
			let _ = fs::unlinkat(&self.dir, self.name.as_str(), AtFlags::empty());
		}
	}
}

/// Write verified input bytes into `root/path` without following symlinks.
#[allow(dead_code)]
pub fn write_verified(
	root: &std::path::Path,
	path: &str,
	expected_size: u64,
	expected_digest: &str,
	bytes: &[u8],
) -> io::Result<()> {
	let mut writer = VerifiedInputWriter::open(root, path, expected_size, expected_digest)?;
	writer.write_chunk(bytes)?;
	writer.finish()
}

/// Read verified file bytes from `root/path` without following symlinks.
pub fn read_verified(
	root: &std::path::Path,
	path: &str,
	expected_size: u64,
	expected_digest: &str,
) -> io::Result<Vec<u8>> {
	if !job::valid_path(path)
		|| expected_size > WORK_BYTES
		|| expected_digest.len() != 64
		|| !expected_digest
			.bytes()
			.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	{
		return Err(invalid());
	}
	let mut dir = fs::open(root, DIRECTORY, Mode::empty())?;
	let mut parts = path.split('/');
	let name = parts.next_back().ok_or_else(invalid)?;
	for part in parts {
		dir = fs::openat(&dir, part, DIRECTORY, Mode::empty())?;
	}
	let file = open_file(&dir, name, false)?;
	let mut out = Vec::with_capacity(expected_size as usize);
	let actual = transfer(file, &mut out, expected_size)?;
	if actual != expected_digest {
		return Err(invalid());
	}
	Ok(out)
}

pub fn run(args: &[OsString]) -> io::Result<()> {
	let mut dir = fs::open(".", DIRECTORY, Mode::empty())?;
	if args == ["manifest"] {
		let mut files = Vec::new();
		let mut budget = WORK_BYTES;
		let mut visited_dirs = 0;
		scan(
			&dir,
			Some(""),
			0,
			&mut visited_dirs,
			&mut files,
			&mut budget,
		)?;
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
