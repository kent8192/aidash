//! Persist external test environment ownership and make cleanup retryable.
use serde::{Deserialize, Serialize};
use std::{
	ffi::OsStr,
	fs, io,
	path::{Path, PathBuf},
	process::Command,
};

#[derive(Serialize, Deserialize)]
pub(super) struct State {
	pub pki_dir: PathBuf,
	pub containers: Vec<String>,
	pub database_url: String,
	pub nats_url: Option<String>,
}

/// Start only with a missing or reserved empty state file. Never overwrite
/// a prior incomplete cleanup's ownership information.
pub(super) fn begin(path: &Path, state: &State) -> io::Result<()> {
	match fs::metadata(path) {
		Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {}
		Ok(_) => {
			return Err(io::Error::new(
				io::ErrorKind::AlreadyExists,
				"state already exists",
			));
		}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(error),
	}
	record(path, state)
}

pub(super) fn record(path: &Path, state: &State) -> io::Result<()> {
	let directory = path
		.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."));
	fs::create_dir_all(directory)?;
	let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
	serde_json::to_writer_pretty(&mut temporary, state).map_err(io::Error::other)?;
	temporary.as_file_mut().sync_all()?;
	temporary.persist(path).map_err(|error| error.error)?;
	Ok(())
}

/// Retain all RAII guards until their cleanup IDs have been atomically saved.
/// An error drops the containers and PKI instead of leaving an unrecorded
/// external environment.
pub(super) fn persist_ownership<P, N>(
	path: &Path,
	state: &State,
	pki: tempfile::TempDir,
	postgres: P,
	nats: Option<N>,
) -> io::Result<()> {
	record(path, state)?;
	let _ = pki.keep();
	std::mem::forget(postgres);
	if let Some(nats) = nats {
		std::mem::forget(nats);
	}
	Ok(())
}

fn remove_container(docker: &OsStr, id: &str) -> Result<(), String> {
	let output = Command::new(docker)
		.args(["rm", "-fv", id])
		.output()
		.map_err(|error| format!("remove container {id}: {error}"))?;
	let stderr = String::from_utf8_lossy(&output.stderr);
	// A prior cleanup may have removed the container before persisting the
	// remaining IDs. An absent container already satisfies the cleanup request.
	if output.status.success() || stderr.contains(&format!("No such container: {id}")) {
		Ok(())
	} else {
		Err(format!("remove container {id}: {stderr}"))
	}
}

pub(super) fn stop(path: &Path, docker: &OsStr) -> Result<(), String> {
	let bytes = match fs::read(path) {
		Ok(bytes) => bytes,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(format!("read state: {error}")),
	};
	// The invoking script reserves an empty state file before starting. If
	// startup fails before ownership transfer there is nothing to stop.
	if bytes.is_empty() {
		return remove_state(path).map_err(|error| format!("remove empty state: {error}"));
	}
	let mut state: State =
		serde_json::from_slice(&bytes).map_err(|error| format!("parse state: {error}"))?;
	let mut problems = Vec::new();
	state
		.containers
		.retain(|id| match remove_container(docker, id) {
			Ok(()) => false,
			Err(error) => {
				problems.push(error);
				true
			}
		});
	if state.containers.is_empty() {
		match fs::remove_dir_all(&state.pki_dir) {
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => problems.push(format!("remove PKI: {error}")),
		}
	}
	if problems.is_empty() {
		remove_state(path).map_err(|error| format!("remove state: {error}"))
	} else {
		// Keep the remaining IDs and the PKI until their cleanup succeeds.
		// If rewriting fails the previous state is still available to retry.
		if let Err(error) = record(path, &state) {
			problems.push(format!("persist remaining state: {error}"));
		}
		Err(problems.join("; "))
	}
}

fn remove_state(path: &Path) -> io::Result<()> {
	match fs::remove_file(path) {
		Ok(()) => Ok(()),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(error),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	};

	struct Guard(Arc<AtomicUsize>);

	impl Drop for Guard {
		fn drop(&mut self) {
			self.0.fetch_add(1, Ordering::SeqCst);
		}
	}

	fn state(pki_dir: PathBuf) -> State {
		State {
			pki_dir,
			containers: vec!["postgres".into(), "nats".into()],
			database_url: "fixture".into(),
			nats_url: Some("fixture".into()),
		}
	}

	#[test]
	fn failed_state_persistence_drops_both_containers_and_pki() {
		let directory = tempfile::tempdir().unwrap();
		let impossible_path = directory.path().join("not-a-file");
		fs::create_dir(&impossible_path).unwrap();
		let pki = tempfile::tempdir().unwrap();
		let pki_path = pki.path().to_owned();
		let dropped = Arc::new(AtomicUsize::new(0));
		assert!(
			persist_ownership(
				&impossible_path,
				&state(pki_path.clone()),
				pki,
				Guard(dropped.clone()),
				Some(Guard(dropped.clone())),
			)
			.is_err()
		);
		assert_eq!(dropped.load(Ordering::SeqCst), 2);
		assert!(!pki_path.exists());
	}

	#[test]
	fn startup_records_postgres_before_the_next_service_can_fail() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("state.json");
		let dropped = Arc::new(AtomicUsize::new(0));
		let pki = tempfile::tempdir().unwrap();
		let pki_path = pki.path().to_owned();
		let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let pki = pki;
			let mut state = state(pki.path().to_owned());
			state.containers.clear();
			begin(&path, &state).unwrap();
			let _postgres = Guard(dropped.clone());
			state.containers.push("postgres".into());
			record(&path, &state).unwrap();
			panic!("NATS startup failed");
		}));
		assert!(failure.is_err());
		assert_eq!(dropped.load(Ordering::SeqCst), 1);
		assert!(!pki_path.exists());
		// If container Drop also failed, the caller can still remove the
		// previously started PostgreSQL by its recorded ID.
		let remaining: State = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
		assert_eq!(remaining.containers, ["postgres"]);
		assert!(begin(&path, &state(pki_path)).is_err());
	}

	#[cfg(unix)]
	#[test]
	fn stop_retains_failed_container_and_retries_without_touching_others() {
		use std::os::unix::fs::PermissionsExt;
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("state.json");
		let pki = directory.path().join("pki");
		fs::create_dir(&pki).unwrap();
		record(&path, &state(pki.clone())).unwrap();

		let docker = directory.path().join("docker");
		fs::write(
			&docker,
			"#!/bin/sh\nset -eu\n[ \"$1\" = rm ] && [ \"$2\" = -fv ]\ncd -- \"$(dirname -- \"$0\")\"\nprintf '%s\\n' \"$3\" >> attempts\nif [ \"$3\" = nats ] && [ ! -e allow ]; then\n  echo 'temporary Docker error' >&2\n  exit 1\nfi\n",
		)
		.unwrap();
		fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();

		let error = stop(&path, docker.as_os_str()).unwrap_err();
		assert!(error.contains("temporary Docker error"), "{error}");
		let remaining: State = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
		assert_eq!(remaining.containers, ["nats"]);
		assert!(pki.is_dir());
		fs::write(directory.path().join("allow"), "").unwrap();
		stop(&path, docker.as_os_str()).unwrap();
		assert!(!path.exists());
		assert!(!pki.exists());
		assert_eq!(
			fs::read_to_string(directory.path().join("attempts")).unwrap(),
			"postgres\nnats\nnats\n"
		);
	}

	#[test]
	fn malformed_state_is_not_discarded() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("state.json");
		fs::write(&path, "{").unwrap();
		assert!(stop(&path, OsStr::new("unreachable-docker")).is_err());
		assert_eq!(fs::read_to_string(path).unwrap(), "{");
	}
}
