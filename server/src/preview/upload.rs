//! Copy only this lease's private working files. Avoid following links while
//! listing directories and use the standard fenced file tool for every read.
use super::*;
use crate::registry::Runner;
use aidash_domain::preview::live::Limits;
use aidash_integrations::runner::PodLease;
use aidash_runner_protocol::{FileWriteRequest, PreviewStartRequest, PreviewTarget};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cap_std::fs::Dir;
use std::path::Path;

pub(super) async fn limits(port: u16) -> Result<Limits> {
	#[derive(Default, Deserialize)]
	struct Profile {
		preview_port: Option<u16>,
		preview_maximum_seconds: Option<i64>,
	}
	// Helm gives the Worker the capability profile, not the DNS configuration
	// of the public listener.
	let profile: Profile = match env::var_os("AIDASH_CAPABILITY_PROFILE") {
		None => Profile::default(),
		Some(path) => serde_json::from_slice(&tokio::fs::read(path).await?)?,
	};
	let expected = match profile.preview_port {
		Some(port) => port,
		None if domain()?.is_some() => live::pod_port()?,
		None => return Err(Error::Conflict("PREVIEW_UNAVAILABLE".into())),
	};
	if port != expected {
		return Err(Error::Invalid(
			"Live preview unavailable on this port".into(),
		));
	}
	let defaults = Limits::default();
	let absolute = profile
		.preview_maximum_seconds
		.unwrap_or(defaults.absolute_seconds);
	Ok(Limits::new(defaults.idle_seconds.min(absolute), absolute)?)
}

fn paths(root: &Path) -> Result<Vec<String>> {
	let mut pending = vec![(
		Dir::open_ambient_dir(root, cap_std::ambient_authority())?,
		String::new(),
	)];
	let mut files = Vec::new();
	while let Some((dir, prefix)) = pending.pop() {
		for child in dir.entries()? {
			let entry = child?;
			let name = entry.file_name().into_string().map_err(|_| denied())?;
			if prefix.is_empty() && name.eq_ignore_ascii_case(".aidash") {
				continue;
			}
			let path = format!("{prefix}{name}");
			aidash_domain::registry::rules::validate_path(&path)?;
			let kind = entry.file_type()?;
			if kind.is_dir() {
				#[cfg(unix)]
				let subdir = {
					use cap_std::fs::{OpenOptions, OpenOptionsExt};
					let mut options = OpenOptions::new();
					options
						.read(true)
						.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
					Dir::from_std_file(dir.open_with(name, &options)?.into_std())
				};
				#[cfg(not(unix))]
				let subdir = dir.open_dir(name)?;
				pending.push((subdir, format!("{path}/")));
			} else if kind.is_file() {
				files.push(path)
			} else {
				return Err(denied());
			}
		}
	}
	Ok(files)
}

async fn admitted(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: Uuid,
) -> app::Result<PodLease> {
	store
		.transact(outside, auth.workspace_id, |state, now| {
			let run = state.participant(auth, now)?;
			if !live::by_id(state, operation, now)?.is_some_and(|(owner, p)| {
				owner == auth && p.state() == aidash_domain::preview::live::State::Starting
			}) {
				return Err(denied().into());
			}
			Ok(live::lease(auth, run.lease_expires_at.ok_or_else(denied)?))
		})
		.await
}

pub(super) async fn dispatch(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	operation: Uuid,
	runner: &Runner,
	request: &PreviewStartRequest,
) -> app::Result<PreviewTarget> {
	let lease = admitted(store, outside, auth, operation).await?;
	runner
		.http
		.pod(&lease)
		.ensure(outside, &runner.image, 1, None)
		.await?;
	let root = crate::worker::volume(store, outside, auth).await?;
	let names = outside
		.exclusive(async || tokio::task::spawn_blocking(move || paths(&root)).await)
		.await
		.map_err(|e| app::Error::Port(Box::new(e)))??;
	for path in names {
		let bytes = crate::worker::read_private(store, outside, auth, &path).await?;
		let mut offset = 0;
		loop {
			let end = (offset + 1024 * 1024).min(bytes.len());
			let write = FileWriteRequest {
				scratch_space_id: request.scratch_space_id.clone(),
				run_id: request.run_id.clone(),
				path: path.clone(),
				data: STANDARD.encode(&bytes[offset..end]),
				offset: offset as u64,
				final_chunk: end == bytes.len(),
				mode: Some(0o644),
			};
			let lease = admitted(store, outside, auth, operation).await?;
			let written = runner.http.pod(&lease).file_write(outside, &write).await?;
			if written.size != end as u64 {
				return Err(app::Error::Conflict("incomplete preview file".into()));
			}
			if write.final_chunk {
				break;
			}
			offset = end;
		}
	}
	let lease = admitted(store, outside, auth, operation).await?;
	runner
		.http
		.pod(&lease)
		.preview_start(outside, request)
		.await
}
