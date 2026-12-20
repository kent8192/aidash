//! The on-disk representation remains readable by the Python rollback image.
use aidash_runner_protocol::canonical::canonical_json;
use serde_json::Value;
use std::{
	fs::{self, File, OpenOptions},
	io::{self, Write},
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::Path,
};
use uuid::Uuid;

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

pub(crate) fn save(path: &Path, value: &Value) -> io::Result<()> {
	if value.get("proxy_credential").is_some() || value["request"].get("proxy_credential").is_some()
	{
		return Err(io::Error::other("credential in durable record"));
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

#[cfg(test)]
mod tests {
	use super::*;
	use std::{os::unix::fs::PermissionsExt, process::Command};

	#[test]
	fn python_recovery_and_rollback() -> io::Result<()> {
		let dir = tempfile::tempdir()?;
		let path = dir.path().join("operation.json");
		let python = |script: &str| -> io::Result<()> {
			let source = format!(
				"import sys,json,pathlib,runner_journal\n\
                 p=pathlib.Path(sys.argv[1])\n\
                 g=json.load(open('fixtures/wire-parity-golden.json'))['journal']\n\
                 {script}"
			);
			let status = Command::new("python3")
				.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
				.args(["-B", "-c", &source])
				.arg(&path)
				.status()?;
			assert!(status.success());
			Ok(())
		};
		python("runner_journal.save(p,g['record'])")?;
		let record = read(&path)?;
		let fixture: Value =
			serde_json::from_str(include_str!("../../../fixtures/wire-parity-golden.json"))?;
		assert_eq!(record, fixture["journal"]["record"]);
		let original = fs::read(&path)?;
		save(&path, &record)?;
		assert_eq!(fs::read(&path)?, original);
		assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
		python("assert p.read_text()==g['wire'] and json.loads(p.read_bytes())==g['record']")?;
		assert!(
			save(
				&path,
				&serde_json::json!({"request":{"proxy_credential":"secret"}})
			)
			.is_err()
		);
		assert_eq!(fs::read(&path)?, original);
		Ok(())
	}
}
