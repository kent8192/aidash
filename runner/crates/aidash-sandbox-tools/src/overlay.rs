use std::{fs, io, path::Path};

pub fn publish(pending: &Path, destination: &Path) -> io::Result<()> {
	if !pending.symlink_metadata()?.is_dir() {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	match destination.symlink_metadata() {
		Ok(meta) if meta.is_dir() => exchange(pending, destination)?,
		Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
		Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(pending, destination)?,
		Err(e) => return Err(e),
	}
	fs::File::open(
		destination
			.parent()
			.filter(|p| !p.as_os_str().is_empty())
			.unwrap_or(Path::new(".")),
	)?
	.sync_all()
}

#[cfg(target_os = "linux")]
fn exchange(from: &Path, to: &Path) -> io::Result<()> {
	use std::{ffi::CString, os::unix::ffi::OsStrExt};
	let from = CString::new(from.as_os_str().as_bytes())?;
	let to = CString::new(to.as_os_str().as_bytes())?;
	// SAFETY: both NUL-terminated paths live until renameat2 returns.
	if unsafe {
		libc::renameat2(
			libc::AT_FDCWD,
			from.as_ptr(),
			libc::AT_FDCWD,
			to.as_ptr(),
			libc::RENAME_EXCHANGE,
		)
	} != 0
	{
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

#[cfg(not(target_os = "linux"))]
fn exchange(_: &Path, _: &Path) -> io::Result<()> {
	// A two-rename fallback can lose the live tree on interruption.
	Err(io::ErrorKind::Unsupported.into())
}
