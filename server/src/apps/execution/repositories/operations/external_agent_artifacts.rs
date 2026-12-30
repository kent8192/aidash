//! Copy a verified artifact receipt into the Run's Scratch Space.
use crate::{apps::execution::services::acp_control, store::Store};
use aidash_application::{
	Error, Result,
	capabilities::pod::files as scratch,
	external_agent::{ResolvedMaterial, TransferFile},
	ports::capabilities::{pod_operations::PodContext, runner::RunnerTransport},
};
use aidash_domain::{
	capabilities::faults::PodEnd,
	external_agent::{AcpProfileKey, JOBS_PATH, Material},
	registry::rules::validate_path,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
pub(super) async fn retain(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	profile: Option<&AcpProfileKey>,
	runner: &dyn RunnerTransport,
	pod: &PodContext,
	run: Uuid,
	job: Uuid,
	max_bytes: u64,
	files: &[TransferFile],
	materials: &[ResolvedMaterial],
	output_prefix: Option<&str>,
) -> Result<Value> {
	let mut paths = BTreeSet::new();
	let total_bytes = files
		.iter()
		.try_fold(0u64, |total, file| total.checked_add(file.size));
	if files.len() > 1024
		|| files.iter().any(|file| !paths.insert(&file.path))
		|| total_bytes.is_none_or(|bytes| bytes > max_bytes.min(1 << 30))
	{
		return Err(Error::Invalid(
			"External Agent artifacts exceed the workspace limits".into(),
		));
	}
	let total_bytes = total_bytes.unwrap_or(0);
	let destinations = destinations(files, materials, job, output_prefix)?;
	// Everything is fetched and checked before the first write. A write that fails
	// part way leaves no receipt, and the next pass writes the same bytes to the
	// same paths again; a full disk is recorded on the job instead.
	// Keep `_spool_guard` declared before `spool` so the file descriptor closes
	// before `SpoolFile::drop` unlinks the path and releases the budget.
	let (_spool_guard, mut spool) = acp_control::open_acp_spool_file(
		store.step_admission.spool(),
		tenant,
		total_bytes,
		"external_agent_artifacts",
	)
	.await
	.map_err(Error::from)?;
	let map_spool_io = |err: std::io::Error| match &_spool_guard {
		Some(guard) => guard.map_io_error(err),
		None => io_error(err),
	};
	for file in files {
		download(outside, store, profile, runner, job, file, &mut spool).await?;
	}
	spool.rewind().await.map_err(map_spool_io)?;
	let mut retained = Vec::with_capacity(files.len());
	for (file, path) in files.iter().zip(destinations) {
		let bytes = (&mut spool).take(file.size);
		let written = scratch::write_stream(
			outside,
			pod,
			&run.to_string(),
			&path,
			bytes,
			file.size,
			None,
		)
		.await?;
		if let scratch::Written::Unfinished(end) = written {
			return Err(if matches!(end, PodEnd::WriteDiskFull { .. }) {
				Error::Invalid(format!(
					"saving stopped midway, so some of the files may have been written: {end}"
				))
			} else {
				Error::Conflict(end.to_string())
			});
		}
		retained.push(json!({"path":path,"digest":file.digest,"size":file.size}));
	}
	Ok(json!(retained))
}

/// Where each file goes, in order. Two files that would land on one path, or a
/// file that would land where another needs a directory, fail the whole set.
///
/// A material that came from the Item Output Folder goes back to the path it was
/// admitted from, so an edit replaces the earlier Participant's version. An edited
/// copy of any other input stays a new file: a seat never writes to its inputs.
fn destinations(
	files: &[TransferFile],
	materials: &[ResolvedMaterial],
	job: Uuid,
	output_prefix: Option<&str>,
) -> Result<Vec<String>> {
	let prefix = output_prefix
		.map(|p| p.trim_start_matches("/work/").trim_matches('/'))
		.filter(|p| !p.is_empty());
	let below = |path: &str| {
		prefix
			.and_then(|prefix| path.strip_prefix(prefix))
			.is_some_and(|rest| rest.starts_with('/'))
	};
	let mut taken = BTreeSet::new();
	let paths = files
		.iter()
		.map(|file| {
			validate_path(&file.path)?;
			let original = materials
				.iter()
				.find(|material| material.file.path == file.path)
				.and_then(|material| match &material.source {
					Material::Scratch { path, .. } => Some(path),
					_ => None,
				})
				.filter(|path| below(path));
			let path = match (original, prefix) {
				(Some(original), _) => original.clone(),
				(None, Some(_)) if below(&file.path) => file.path.clone(),
				(None, Some(prefix)) => format!("{prefix}/{}", file.path),
				(None, None) => format!("external-agent/{job}/{}", file.path),
			};
			validate_path(&path)?;
			if !taken.insert(path.clone()) {
				return Err(collision(&path));
			}
			Ok(path)
		})
		.collect::<Result<Vec<_>>>()?;
	for path in &paths {
		if let Some((at, _)) = path
			.match_indices('/')
			.find(|(at, _)| taken.contains(&path[..*at]))
		{
			return Err(collision(&path[..at]));
		}
	}
	Ok(paths)
}

fn collision(path: &str) -> Error {
	Error::Invalid(format!(
		"The External Agent returned more than one file for {path}"
	))
}

struct HashingWriter<'a> {
	inner: &'a mut tokio::fs::File,
	hasher: Sha256,
	written: u64,
}

impl tokio::io::AsyncWrite for HashingWriter<'_> {
	fn poll_write(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &[u8],
	) -> std::task::Poll<std::io::Result<usize>> {
		let poll = std::pin::Pin::new(&mut *self.inner).poll_write(cx, buf);
		if let std::task::Poll::Ready(Ok(n)) = &poll {
			self.hasher.update(&buf[..*n]);
			self.written += *n as u64;
		}
		poll
	}

	fn poll_flush(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::pin::Pin::new(&mut *self.inner).poll_flush(cx)
	}

	fn poll_shutdown(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::pin::Pin::new(&mut *self.inner).poll_shutdown(cx)
	}
}

async fn download(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	profile: Option<&AcpProfileKey>,
	runner: &dyn RunnerTransport,
	job: Uuid,
	file: &TransferFile,
	output: &mut tokio::fs::File,
) -> Result<()> {
	if let Some(profile) = profile {
		let mut writer = HashingWriter {
			inner: output,
			hasher: Sha256::new(),
			written: 0,
		};
		if let Some(copied) =
			acp_control::stream_staged_output(outside, store, profile, job, file.id, &mut writer)
				.await
				.map_err(Error::from)?
		{
			if copied != file.size
				|| writer.written != file.size
				|| format!("{:x}", writer.hasher.finalize()) != file.digest
			{
				return Err(integrity());
			}
			return Ok(());
		}
	}
	let mut digest = Sha256::new();
	let mut offset = 0;
	while offset < file.size {
		let path = format!("{JOBS_PATH}/{job}/artifacts/{}?offset={offset}", file.id);
		let chunk = runner.request(outside, "GET", &path, None).await?;
		let bytes = STANDARD
			.decode(chunk["data"].as_str().ok_or_else(integrity)?)
			.map_err(|_| integrity())?;
		let length = bytes.len() as u64;
		if chunk["offset"] != offset
			|| chunk["size"] != file.size
			|| chunk["digest"] != file.digest
			|| length == 0
			|| length > 4 << 20
			|| length > file.size - offset
		{
			return Err(integrity());
		}
		output.write_all(&bytes).await.map_err(io_error)?;
		digest.update(&bytes);
		offset += length;
	}
	if format!("{:x}", digest.finalize()) != file.digest {
		return Err(integrity());
	}
	Ok(())
}

fn integrity() -> Error {
	Error::Conflict("OBJECT_INTEGRITY".into())
}

fn io_error(error: std::io::Error) -> Error {
	Error::Internal(error.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn file(path: &str) -> TransferFile {
		serde_json::from_value(json!({
			"id": Uuid::new_v4(), "path": path, "digest": "0".repeat(64), "size": 1,
		}))
		.unwrap()
	}

	#[rstest::rstest]
	#[case::prefixed_twice(&["answer.txt", "queues/q/i/answer.txt"], false)]
	#[case::file_and_directory(&["report", "report/answer.txt"], false)]
	#[case::file_and_directory_after_prefix(&["queues/q/i/report/a.txt", "report"], false)]
	#[case::distinct(&["answer.txt", "answer.txt.bak", "queues/q/i/notes/answer.txt"], true)]
	fn one_destination_belongs_to_one_file(#[case] paths: &[&str], #[case] accepted: bool) {
		let files: Vec<_> = paths.iter().map(|path| file(path)).collect();
		let placed = destinations(&files, &[], Uuid::nil(), Some("/work/queues/q/i/"));
		assert_eq!(placed.is_ok(), accepted, "{placed:?}");
		if let Ok(placed) = placed {
			assert!(placed.iter().all(|path| path.starts_with("queues/q/i/")));
		}
	}

	#[test]
	fn an_edited_output_goes_back_and_an_edited_input_stays_a_new_file() {
		let material = |id: &str, path: &str| -> ResolvedMaterial {
			serde_json::from_value(json!({
				"source": {"kind": "scratch", "path": path, "expected_digest": "0".repeat(64)},
				"file": file(&format!("materials/{id}/{}", path.rsplit('/').next().unwrap())),
			}))
			.unwrap()
		};
		let materials = [
			material("1", "queues/q/i/notes/report.md"),
			material("2", "inputs/report.md"),
			material("3", "queues/q/i2/report.md"),
		];
		let edited: Vec<_> = materials.iter().map(|m| file(&m.file.path)).collect();
		let place = |files: &[TransferFile]| {
			destinations(files, &materials, Uuid::nil(), Some("/work/queues/q/i/"))
		};
		assert_eq!(
			place(&edited).unwrap(),
			[
				"queues/q/i/notes/report.md",
				"queues/q/i/materials/2/report.md",
				"queues/q/i/materials/3/report.md",
			]
		);
		// The edited copy and a file under the original name cannot both be kept.
		assert!(place(&[edited[0].clone(), file("queues/q/i/notes/report.md")]).is_err());
	}

	#[test]
	fn a_job_without_a_prefix_gets_its_own_directory() {
		let placed = destinations(&[file("answer.txt")], &[], Uuid::nil(), None).unwrap();
		assert_eq!(
			placed,
			[format!("external-agent/{}/answer.txt", Uuid::nil())]
		);
	}
}
