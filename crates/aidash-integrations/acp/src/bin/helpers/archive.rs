//! Bounded, symlink-safe gzip-compressed tar archives for `/profile` bundles
//! and `/session` archives exchanged with Aidash's internal ACP control API
//! (ADR 0279).

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use std::{
	fs,
	io::{self, Read, Write},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
	path::{Component, Path, PathBuf},
};

const MAX_FILES: usize = 4096;
const MAX_DEPTH: usize = 64;

fn invalid(msg: &str) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn validate_relative(path: &Path) -> io::Result<PathBuf> {
	let mut clean = PathBuf::new();
	let mut depth = 0usize;
	for component in path.components() {
		match component {
			Component::CurDir => {}
			Component::Normal(part) => {
				depth += 1;
				if depth > MAX_DEPTH {
					return Err(invalid("archive path depth exceeded"));
				}
				let text = part
					.to_str()
					.ok_or_else(|| invalid("non-utf8 archive path"))?;
				if text.is_empty() || text.contains('/') || text.contains('\0') {
					return Err(invalid("invalid archive path component"));
				}
				clean.push(part);
			}
			Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
				return Err(invalid("unsafe archive path component"));
			}
		}
	}
	if clean.as_os_str().is_empty() {
		return Err(invalid("empty archive path"));
	}
	Ok(clean)
}

fn collect_entries(
	root: &Path,
	rel: &Path,
	depth: usize,
	entries: &mut Vec<(PathBuf, bool, u64)>,
	budget: &mut u64,
) -> io::Result<()> {
	if depth > MAX_DEPTH {
		return Err(invalid("directory depth exceeded"));
	}
	let full = if rel.as_os_str().is_empty() {
		root.to_path_buf()
	} else {
		root.join(rel)
	};
	let mut items = Vec::new();
	for entry in fs::read_dir(&full)? {
		let entry = entry?;
		items.push(entry.file_name());
	}
	items.sort();
	for name in items {
		let child_rel = rel.join(&name);
		let child_full = full.join(&name);
		let meta = fs::symlink_metadata(&child_full)?;
		let file_type = meta.file_type();
		if file_type.is_symlink() {
			// Skip symlinks so untrusted repo/harness artifacts cannot exfiltrate
			// files outside the mounted emptyDir.
			continue;
		}
		if entries.len() >= MAX_FILES {
			return Err(invalid("archive entry limit exceeded"));
		}
		if file_type.is_dir() {
			entries.push((child_rel.clone(), true, 0));
			collect_entries(root, &child_rel, depth + 1, entries, budget)?;
		} else if file_type.is_file() {
			let size = meta.len();
			*budget = budget
				.checked_sub(size)
				.ok_or_else(|| invalid("archive byte budget exceeded"))?;
			entries.push((child_rel, false, size));
		}
	}
	Ok(())
}

/// Pack regular files and directories inside `root` into a deterministic
/// gzip-compressed tar archive bounded by `max_bytes`.
pub(crate) fn pack_directory(root: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
	let mut entries = Vec::new();
	let mut budget = max_bytes;
	if root.try_exists()? {
		collect_entries(root, Path::new(""), 0, &mut entries, &mut budget)?;
	}
	let encoder = GzEncoder::new(Vec::new(), Compression::fast());
	let mut builder = tar::Builder::new(encoder);
	builder.follow_symlinks(false);
	for (rel, is_dir, size) in entries {
		let full = root.join(&rel);
		if is_dir {
			let mut header = tar::Header::new_gnu();
			header.set_entry_type(tar::EntryType::Directory);
			header.set_size(0);
			header.set_mode(0o700);
			header.set_mtime(0);
			header.set_cksum();
			builder.append_data(&mut header, &rel, io::empty())?;
		} else {
			let mut file = fs::File::open(&full)?;
			let mut header = tar::Header::new_gnu();
			header.set_entry_type(tar::EntryType::Regular);
			header.set_size(size);
			let mode = fs::metadata(&full)?.permissions().mode() & 0o700;
			header.set_mode(if mode == 0 { 0o600 } else { mode });
			header.set_mtime(0);
			header.set_cksum();
			builder.append_data(&mut header, &rel, &mut file)?;
		}
	}
	let encoder = builder.into_inner()?;
	encoder.finish()
}

/// Safely unpack a gzip-compressed tar archive into `root`, rejecting symlinks,
/// parent traversal, absolute paths, and archives exceeding `max_bytes`.
pub(crate) fn unpack_directory(root: &Path, archive: &[u8], max_bytes: u64) -> io::Result<()> {
	if archive.is_empty() {
		return Ok(());
	}
	if !root.try_exists()? {
		fs::DirBuilder::new()
			.mode(0o700)
			.recursive(true)
			.create(root)?;
	}
	let decoder = GzDecoder::new(archive);
	let mut tar_archive = tar::Archive::new(decoder);
	let mut count = 0usize;
	let mut remaining = max_bytes;
	for entry in tar_archive.entries()? {
		let entry = entry?;
		count += 1;
		if count > MAX_FILES {
			return Err(invalid("archive entry limit exceeded"));
		}
		let kind = entry.header().entry_type();
		if !(kind.is_file() || kind.is_dir()) {
			return Err(invalid("unsupported archive entry type"));
		}
		let rel = validate_relative(&entry.path()?)?;
		let dest = root.join(&rel);
		if kind.is_dir() {
			if let Ok(meta) = fs::symlink_metadata(&dest)
				&& !meta.is_dir()
			{
				return Err(invalid("archive directory collides with non-directory"));
			}
			fs::DirBuilder::new()
				.mode(0o700)
				.recursive(true)
				.create(&dest)?;
		} else {
			let size = entry.header().size()?;
			remaining = remaining
				.checked_sub(size)
				.ok_or_else(|| invalid("archive byte budget exceeded"))?;
			if let Some(parent) = dest.parent() {
				fs::DirBuilder::new()
					.mode(0o700)
					.recursive(true)
					.create(parent)?;
			}
			let mode = entry.header().mode().unwrap_or(0o600) & 0o700;
			let mut out = fs::OpenOptions::new()
				.write(true)
				.create(true)
				.truncate(true)
				.mode(if mode == 0 { 0o600 } else { mode })
				.open(&dest)?;
			let mut limited = entry.take(size + 1);
			let copied = io::copy(&mut limited, &mut out)?;
			if copied != size {
				return Err(invalid("archive file size mismatch"));
			}
			out.flush()?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pack_and_unpack_round_trips_files_and_skips_symlinks() {
		let src = tempfile::tempdir().unwrap();
		fs::create_dir_all(src.path().join("nested")).unwrap();
		fs::write(src.path().join("nested/token.json"), b"{\"ok\":true}").unwrap();
		std::os::unix::fs::symlink("/etc/hosts", src.path().join("escape")).unwrap();

		let bytes = pack_directory(src.path(), 1 << 20).unwrap();
		let dst = tempfile::tempdir().unwrap();
		unpack_directory(dst.path(), &bytes, 1 << 20).unwrap();

		assert_eq!(
			fs::read(dst.path().join("nested/token.json")).unwrap(),
			b"{\"ok\":true}"
		);
		assert!(!dst.path().join("escape").exists());
	}

	#[test]
	fn unpack_rejects_traversal_and_oversized_archives() {
		let encoder = GzEncoder::new(Vec::new(), Compression::fast());
		let mut builder = tar::Builder::new(encoder);
		let mut header = tar::Header::new_gnu();
		header.set_entry_type(tar::EntryType::Symlink);
		header.set_size(0);
		header.set_cksum();
		builder
			.append_link(&mut header, "bad-link", "/etc/passwd")
			.unwrap();
		let bad = builder.into_inner().unwrap().finish().unwrap();

		let dst = tempfile::tempdir().unwrap();
		assert!(unpack_directory(dst.path(), &bad, 1 << 20).is_err());

		let src = tempfile::tempdir().unwrap();
		fs::write(src.path().join("big.bin"), vec![1u8; 2048]).unwrap();
		let big = pack_directory(src.path(), 4096).unwrap();
		assert!(unpack_directory(dst.path(), &big, 1024).is_err());
	}
}
