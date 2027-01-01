//! RunScratch owns generation-specific mounts, measured archives and fencing.
//! File tools only see the live volume, never a checkpoint or its parent.
use crate::Store;
use aidash_application::{Error, OutsideTx, Result};
use aidash_domain::{
	CheckpointPolicy, CheckpointPurpose, CheckpointRecord, RunAuthority, ScratchSpace,
};
use aidash_harness::recovery::{SaveError, ScratchStorage};
use aidash_integrations::scratch::RunScratch;
use async_trait::async_trait;
use cap_std::{
	ambient_authority,
	fs::{Dir, OpenOptions},
};
use std::{
	io::{self, Read, Write},
	path::{Path, PathBuf},
	sync::Arc,
};
use uuid::Uuid;

/// A file for what does not stay in memory. It has no name, and is gone when it is closed. It lies
/// on the disk of the Scratch Spaces, because a Worker may write nowhere else.
pub(super) fn spool() -> io::Result<std::fs::File> {
	let dir = ["AIDASH_SCRATCH_DIR", "AIDASH_WORKER_SPOOL_DIR"]
		.into_iter()
		.find_map(std::env::var_os)
		.map_or_else(std::env::temp_dir, PathBuf::from);
	tempfile::tempfile_in(dir)
}

pub(super) fn checkpoint_quota() -> Result<u64> {
	match std::env::var("AIDASH_CHECKPOINT_QUOTA_BYTES") {
		Ok(value) => value
			.parse::<u64>()
			.ok()
			.filter(|bytes| *bytes >= CheckpointPolicy::MIN_QUOTA_BYTES)
			.ok_or_else(|| {
				Error::Invalid(format!(
					"AIDASH_CHECKPOINT_QUOTA_BYTES must be an integer of at least {}",
					CheckpointPolicy::MIN_QUOTA_BYTES
				))
			}),
		Err(std::env::VarError::NotPresent) => Ok(CheckpointPolicy::default().quota_bytes),
		Err(error) => Err(Error::Invalid(error.to_string())),
	}
}

fn storage(store: &Store) -> Result<RunScratch<Store>> {
	let quota_bytes = checkpoint_quota()?;
	#[cfg(test)]
	if let Some(root) = &store.test_root {
		return Ok(RunScratch::new(
			Arc::new(store.clone()),
			root.path().join("scratch"),
			store.blobs.clone(),
			quota_bytes,
		));
	}
	let root = std::env::var_os("AIDASH_SCRATCH_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| {
			std::env::var_os("AIDASH_WORKER_SPOOL_DIR")
				.map(PathBuf::from)
				.unwrap_or_else(std::env::temp_dir)
				.join("aidash-workspace-scratch")
		});
	Ok(RunScratch::new(
		Arc::new(store.clone()),
		root,
		store.blobs.clone(),
		quota_bytes,
	))
}

#[async_trait]
impl ScratchStorage for Store {
	async fn is_mounted(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		storage(self)?.is_mounted(outside, auth).await
	}
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		storage(self)?.verify(outside, auth, record).await
	}
	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()> {
		storage(self)?.mount(outside, auth, record).await
	}
	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		storage(self)?
			.checkpoint(outside, auth, through_step, purpose)
			.await
	}
	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		crate::registry::retire_run_pods(self, outside, space).await;
		crate::acp::purge(self, outside, space).await?;
		storage(self)?.purge(outside, space).await
	}
}

fn file_error(e: io::Error) -> Error {
	match e.kind() {
		io::ErrorKind::NotFound => Error::NotFound("private file".into()),
		io::ErrorKind::InvalidInput
		| io::ErrorKind::AlreadyExists
		| io::ErrorKind::NotADirectory => Error::Invalid("Invalid private file path".into()),
		_ => Error::Port(Box::new(e)),
	}
}

fn target<'a>(root: &Path, path: &'a str, create: bool) -> Result<(Dir, &'a str)> {
	aidash_domain::registry::rules::validate_path(path)?;
	if path
		.split('/')
		.next()
		.is_some_and(|name| name.eq_ignore_ascii_case(".aidash"))
		|| path.split('/').count() > 128
	{
		return Err(Error::Invalid(
			"Reserved or overly deep private path".into(),
		));
	}
	let mut dir = Dir::open_ambient_dir(root, ambient_authority()).map_err(file_error)?;
	let mut names = path.split('/');
	let file = names
		.next_back()
		.ok_or_else(|| Error::Invalid("Missing private file name".into()))?;
	for name in names {
		if create
			&& let Err(error) = dir.create_dir(name)
			&& error.kind() != io::ErrorKind::AlreadyExists
		{
			return Err(file_error(error));
		}
		if !dir.symlink_metadata(name).map_err(file_error)?.is_dir() {
			return Err(Error::Invalid("Expected a private directory".into()));
		}
		#[cfg(unix)]
		{
			use cap_std::fs::OpenOptionsExt;
			let mut options = OpenOptions::new();
			options
				.read(true)
				.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
			dir = Dir::from_std_file(
				dir.open_with(name, &options)
					.map_err(file_error)?
					.into_std(),
			);
		}
		#[cfg(not(unix))]
		{
			dir = dir.open_dir(name).map_err(file_error)?;
		}
	}
	Ok((dir, file))
}

/// Work on the files of the Run. Its authority is checked before and after, however many there are.
async fn in_volume<T: Send + 'static>(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	work: impl FnOnce(&Path) -> Result<T> + Send + 'static,
) -> Result<T> {
	let root = volume(store, outside, auth).await?;
	let output = outside
		.exclusive(async || {
			tokio::task::spawn_blocking(move || work(&root))
				.await
				.map_err(|error| Error::Port(Box::new(error)))?
		})
		.await?;
	volume(store, outside, auth).await?;
	Ok(output)
}

fn read_regular(dir: Dir, name: &str) -> Result<Vec<u8>> {
	let mut options = OpenOptions::new();
	options.read(true);
	#[cfg(unix)]
	{
		use cap_std::fs::OpenOptionsExt;
		options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
	}
	let expected = dir.symlink_metadata(name).map_err(file_error)?;
	if !expected.is_file() {
		return Err(Error::Invalid("Expected a regular file".into()));
	}
	let mut file = dir.open_with(name, &options).map_err(file_error)?;
	let opened = file.metadata().map_err(file_error)?;
	if !opened.is_file() {
		return Err(Error::Invalid("Expected a regular file".into()));
	}
	#[cfg(unix)]
	{
		use cap_std::fs::MetadataExt;
		if opened.nlink() != 1 || opened.ino() != expected.ino() || opened.dev() != expected.dev() {
			return Err(Error::Invalid(
				"Expected a private file with one link".into(),
			));
		}
	}
	let mut bytes = Vec::new();
	file.read_to_end(&mut bytes).map_err(file_error)?;
	Ok(bytes)
}

pub(crate) async fn volume(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<PathBuf> {
	#[cfg(test)]
	store
		.volume_checks
		.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	storage(store)?.volume(outside, auth).await
}

pub(crate) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	path: &str,
) -> Result<Vec<u8>> {
	let path = path.to_owned();
	in_volume(store, outside, auth, move |root| {
		let (dir, name) = target(root, &path, false)?;
		read_regular(dir, name)
	})
	.await
}

fn write_regular(dir: Dir, name: &str, bytes: &[u8]) -> Result<()> {
	let pending = format!(".writing-{}", Uuid::new_v4());
	let mut file = dir
		.open_with(&pending, OpenOptions::new().create_new(true).write(true))
		.map_err(file_error)?;
	let result = (|| {
		file.write_all(bytes)?;
		file.sync_all()?;
		drop(file);
		dir.rename(&pending, &dir, name)
	})();
	if result.is_err() {
		let _ = dir.remove_file(&pending);
	}
	result.map_err(file_error)
}

pub(super) async fn save(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	path: &str,
	bytes: Vec<u8>,
) -> Result<()> {
	save_all(store, outside, auth, vec![(path.to_owned(), bytes)]).await
}

/// Save every file in turn. Each appears as a whole or not at all, and the first that is refused ends
/// it.
pub(super) async fn save_all(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	files: Vec<(String, Vec<u8>)>,
) -> Result<()> {
	if files.is_empty() {
		return Ok(());
	}
	in_volume(store, outside, auth, move |root| {
		files.iter().try_for_each(|(path, bytes)| {
			let (dir, name) = target(root, path, true)?;
			write_regular(dir, name, bytes)
		})
	})
	.await
}

/// Remove one file, and every directory that it leaves empty. One that is gone already is fine.
fn remove_regular(root: &Path, path: &str) -> Result<()> {
	let removed = target(root, path, false).and_then(|(dir, name)| {
		if !dir.symlink_metadata(name).map_err(file_error)?.is_dir() {
			dir.remove_file(name).map_err(file_error)?;
		}
		Ok(())
	});
	match removed {
		Ok(()) | Err(Error::NotFound(_) | Error::Invalid(_)) => {}
		Err(error) => return Err(error),
	}
	let mut path = path;
	while let Some((parent, _)) = path.rsplit_once('/') {
		// The first directory with something in it stays, and all above it.
		if target(root, parent, false)
			.and_then(|(dir, name)| dir.remove_dir(name).map_err(file_error))
			.is_err()
		{
			break;
		}
		path = parent;
	}
	Ok(())
}

pub(super) async fn remove(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	paths: Vec<String>,
) -> Result<()> {
	if paths.is_empty() {
		return Ok(());
	}
	in_volume(store, outside, auth, move |root| {
		paths.iter().try_for_each(|path| remove_regular(root, path))
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn removing_a_file_takes_the_directories_it_leaves_empty() {
		let root = tempfile::tempdir().unwrap();
		let root = root.path();
		for path in ["a/b/one", "a/two"] {
			let (dir, name) = target(root, path, true).unwrap();
			write_regular(dir, name, b"content").unwrap();
		}
		remove_regular(root, "a/b/one").unwrap();
		remove_regular(root, "a/b/one").unwrap();
		assert!(!root.join("a/b").exists() && root.join("a/two").exists());
		remove_regular(root, "a").unwrap();
		assert!(root.join("a/two").exists());
		remove_regular(root, "a/two").unwrap();
		assert!(!root.join("a").exists() && root.exists());
	}

	#[test]
	fn file_tools_stay_beneath_the_run_volume() {
		let root = tempfile::tempdir().unwrap();
		let root = root.path();
		let (dir, name) = target(root, "sub/path", true).unwrap();
		write_regular(dir, name, b"content").unwrap();
		let (dir, name) = target(root, "sub/path", false).unwrap();
		assert_eq!(read_regular(dir, name).unwrap(), b"content");
		for path in ["../escape", "/absolute", ".aidash/plugin-data/config"] {
			assert!(target(root, path, true).is_err());
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::symlink;
			symlink("sub", root.join("alias")).unwrap();
			assert!(target(root, "alias/file", true).is_err());
			symlink("sub/path", root.join("link")).unwrap();
			let (dir, name) = target(root, "link", false).unwrap();
			assert!(read_regular(dir, name).is_err());
			std::fs::hard_link(root.join("sub/path"), root.join("copy")).unwrap();
			let (dir, name) = target(root, "copy", false).unwrap();
			assert!(read_regular(dir, name).is_err());
		}
	}
}
