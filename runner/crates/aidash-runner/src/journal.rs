//! Durable JSON records behind a storage boundary (ADR 0278):
//! - local filesystem storage for local development and single-machine tests;
//! - fenced PostgreSQL storage (`runner` schema) when `DATABASE_URL` is configured.
pub(crate) mod postgres;

use aidash_runner_protocol::canonical::canonical_json;
use serde_json::Value;
use std::{
	collections::BTreeMap,
	fs::{self, File, OpenOptions},
	io::{self, Write},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::{Path, PathBuf},
	sync::{Arc, LazyLock, Mutex, Weak},
};
use uuid::Uuid;

type PostgresRegistry = BTreeMap<PathBuf, Weak<postgres::PostgresJournal>>;
static POSTGRES_ROOTS: LazyLock<Mutex<PostgresRegistry>> = LazyLock::new(Default::default);

pub(crate) fn register_postgres(root: &Path, store: &Arc<postgres::PostgresJournal>) {
	if let Ok(mut roots) = POSTGRES_ROOTS.lock() {
		roots.retain(|_, v| v.strong_count() > 0);
		roots.insert(root.to_owned(), Arc::downgrade(store));
	}
}

fn postgres_for(path: &Path) -> Option<(Arc<postgres::PostgresJournal>, String)> {
	let roots = POSTGRES_ROOTS.lock().ok()?;
	for ancestor in path.ancestors() {
		if let Some(store) = roots.get(ancestor).and_then(Weak::upgrade) {
			let rel = path.strip_prefix(ancestor).ok()?;
			let key = rel.to_string_lossy().replace('\\', "/");
			return Some((store, key));
		}
	}
	None
}

pub(crate) fn read(path: &Path) -> io::Result<Value> {
	Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub(crate) fn mkdir(path: &Path) -> io::Result<()> {
	if !path.is_dir() {
		if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
			mkdir(parent)?;
		}
		fs::DirBuilder::new()
			.mode(0o700)
			.recursive(true)
			.create(path)?;
		if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
			File::open(parent)?.sync_all()?;
		}
	}
	Ok(())
}

/// Write a journal record directly to the local filesystem mirror without
/// looping back into PostgreSQL (used during leader hydration).
pub(crate) fn write_local_only(path: &Path, value: &Value) -> io::Result<()> {
	let dir = path
		.parent()
		.ok_or_else(|| io::Error::other("journal directory missing"))?;
	mkdir(dir)?;
	let temp = dir.join(format!(".{}.new", Uuid::new_v4()));
	let mut file = OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&temp)?;
	let result = (|| {
		file.write_all(canonical_json(value, true).as_bytes())?;
		file.sync_all()?;
		fs::rename(&temp, path)?;
		File::open(dir)?.sync_all()
	})();
	if result.is_err() {
		let _ = fs::remove_file(temp);
	}
	result
}

pub(crate) fn save(path: &Path, value: &Value) -> io::Result<()> {
	if value.get("proxy_credential").is_some() || value["request"].get("proxy_credential").is_some()
	{
		return Err(io::Error::other("credential in durable record"));
	}
	if let Some((store, key)) = postgres_for(path) {
		// Commit fenced PostgreSQL state first; if the leader lease or fencing
		// epoch was lost, fail before mutating the local mirror.
		store.put_relative(&key, value)?;
	}
	let dir = path
		.parent()
		.ok_or_else(|| io::Error::other("journal directory missing"))?;
	mkdir(dir)?;
	let temp = dir.join(format!(".{}.new", Uuid::new_v4()));
	let mut file = OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&temp)?;
	let result = (|| {
		file.write_all(canonical_json(value, true).as_bytes())?;
		file.sync_all()?;
		crate::allocation::commit(path, value, || {
			fs::rename(&temp, path)?;
			File::open(dir)?.sync_all()
		})
	})();
	if result.is_err() {
		let _ = fs::remove_file(temp);
	}
	result
}

pub(crate) fn remove(path: &Path) -> io::Result<()> {
	if let Some((store, key)) = postgres_for(path) {
		store.delete_relative(&key)?;
	}
	match fs::remove_file(path) {
		Ok(()) => Ok(()),
		Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(err) => Err(err),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;
	use std::os::unix::fs::PermissionsExt;

	#[test]
	fn restart_recovers_the_committed_record() -> io::Result<()> {
		let fixture: Value =
			serde_json::from_str(include_str!("../../../fixtures/wire-parity-golden.json"))?;
		let golden = &fixture["journal"];
		let wire = golden["wire"].as_str().unwrap();
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("state/operation.json");
		save(&path, &golden["record"])?;
		// A restarted Runner reads the same record and writes the same bytes.
		assert_eq!(fs::read_to_string(&path)?, wire);
		let record = read(&path)?;
		assert_eq!(record, golden["record"]);
		save(&path, &record)?;
		assert_eq!(fs::read_to_string(&path)?, wire);
		assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
		// A refused write leaves the committed record and no other file.
		for refused in [
			json!({"proxy_credential":"secret"}),
			json!({"request":{"proxy_credential":"secret"}}),
		] {
			assert!(save(&path, &refused).is_err());
		}
		assert_eq!(read(&path)?, record);
		assert_eq!(fs::read_dir(path.parent().unwrap())?.count(), 1);
		Ok(())
	}
}
