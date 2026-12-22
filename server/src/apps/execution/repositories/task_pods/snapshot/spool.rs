//! Synchronous, positioned I/O on one archive spool file.
//!
//! Private to `snapshot` and blocking: these functions run only on the
//! blocking pool through `offload` (ADR 0255 section 4, enforced by
//! `scripts/static_checks.py blocking-io`). Every read and write names its
//! offset, so concurrent operations on one spool never race on a shared
//! file cursor.
use crate::{Error, Result};
use aidash_domain::capabilities::Digest;
use sha2::{Digest as _, Sha256};

/// Buffer for hashing a range without holding it in memory.
const HASH_BUFFER: usize = 64 * 1024;

/// A new anonymous spool file in `dir`, removed by the OS when its last
/// handle closes. `None` is the host's temporary directory.
pub(super) fn create(dir: Option<&std::path::Path>) -> Result<std::fs::File> {
	Ok(match dir {
		Some(dir) => tempfile::tempfile_in(dir)?,
		None => tempfile::tempfile()?,
	})
}

/// Append `data` at `offset` and fold it into the running archive digest.
pub(super) fn write_hashed(
	file: &std::fs::File,
	offset: u64,
	data: &[u8],
	digest: &mut Sha256,
) -> Result<()> {
	write_all_at(file, data, offset)?;
	digest.update(data);
	Ok(())
}

/// Read `size` bytes at `offset`.
pub(super) fn read_range(file: &std::fs::File, offset: u64, size: u64) -> Result<Vec<u8>> {
	let size = usize::try_from(size)
		.map_err(|_| Error::Invalid("snapshot range exceeds addressable memory".into()))?;
	let mut buf = vec![0u8; size];
	read_exact_at(file, &mut buf, offset)?;
	Ok(buf)
}

/// The SHA-256 digest of each `(offset, size)` range, in order.
pub(super) fn hash_ranges(file: &std::fs::File, ranges: &[(u64, u64)]) -> Result<Vec<Digest>> {
	let mut buf = vec![0u8; HASH_BUFFER];
	let mut digests = Vec::with_capacity(ranges.len());
	for &(offset, size) in ranges {
		let mut sha = Sha256::new();
		let mut position = offset;
		let mut remaining = size;
		while remaining > 0 {
			let want = usize::try_from(remaining.min(buf.len() as u64))
				.map_err(|_| Error::Invalid("snapshot range overflow".into()))?;
			read_exact_at(file, &mut buf[..want], position)?;
			sha.update(&buf[..want]);
			position += want as u64;
			remaining -= want as u64;
		}
		digests.push(Digest::from_bytes(sha.finalize().into()));
	}
	Ok(digests)
}

/// Fill `buf` from `offset` without moving any shared cursor.
pub(super) fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> Result<()> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::FileExt as _;
		file.read_exact_at(buf, offset)?;
	}
	#[cfg(windows)]
	{
		use std::os::windows::fs::FileExt as _;
		let mut done = 0;
		while done < buf.len() {
			let read = file.seek_read(&mut buf[done..], offset + done as u64)?;
			if read == 0 {
				return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
			}
			done += read;
		}
	}
	Ok(())
}

fn write_all_at(file: &std::fs::File, data: &[u8], offset: u64) -> Result<()> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::FileExt as _;
		file.write_all_at(data, offset)?;
	}
	#[cfg(windows)]
	{
		use std::os::windows::fs::FileExt as _;
		let mut done = 0;
		while done < data.len() {
			let written = file.seek_write(&data[done..], offset + done as u64)?;
			if written == 0 {
				return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
			}
			done += written;
		}
	}
	Ok(())
}
