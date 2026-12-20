//! Copy a verified artifact receipt into the Run's Scratch Space.
use aidash_application::{
	Error, Result,
	capabilities::pod::files as scratch,
	external_agent::TransferFile,
	ports::capabilities::{pod_operations::PodContext, runner::RunnerTransport},
};
use aidash_domain::{external_agent::JOBS_PATH, registry::rules::validate_path};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use uuid::Uuid;

pub(super) async fn retain(
	runner: &dyn RunnerTransport,
	pod: &PodContext,
	run: Uuid,
	job: Uuid,
	max_bytes: u64,
	files: &[TransferFile],
	output_prefix: Option<&str>,
) -> Result<Value> {
	let mut paths = BTreeSet::new();
	if files.len() > 1024
		|| files.iter().any(|file| !paths.insert(&file.path))
		|| files
			.iter()
			.try_fold(0u64, |total, file| total.checked_add(file.size))
			.is_none_or(|bytes| bytes > max_bytes.min(1 << 30))
	{
		return Err(Error::Invalid(
			"External Agent artifacts exceed the workspace limits".into(),
		));
	}
	let prefix = output_prefix
		.map(|p| p.trim_start_matches("/work/").trim_matches('/'))
		.filter(|p| !p.is_empty());
	let destinations = files
		.iter()
		.map(|file| {
			validate_path(&file.path)?;
			let path = match prefix {
				Some(prefix) => {
					if file
						.path
						.strip_prefix(prefix)
						.is_some_and(|rest| rest.starts_with('/'))
					{
						file.path.clone()
					} else {
						format!("{prefix}/{}", file.path)
					}
				}
				None => format!("external-agent/{job}/{}", file.path),
			};
			validate_path(&path)?;
			Ok::<_, Error>(path)
		})
		.collect::<Result<Vec<_>>>()?;
	let mut retained = Vec::with_capacity(files.len());
	for (file, path) in files.iter().zip(destinations) {
		let bytes = download(runner, job, file).await?;
		scratch::write_stream(pod, &run.to_string(), &path, bytes, file.size, None).await?;
		retained.push(json!({"path":path,"digest":file.digest,"size":file.size}));
	}
	Ok(json!(retained))
}

async fn download(
	runner: &dyn RunnerTransport,
	job: Uuid,
	file: &TransferFile,
) -> Result<tokio::fs::File> {
	let temporary = tempfile::tempfile().map_err(io_error)?;
	let mut output = tokio::fs::File::from_std(temporary);
	let mut digest = Sha256::new();
	let mut offset = 0;
	while offset < file.size {
		let path = format!("{JOBS_PATH}/{job}/artifacts/{}?offset={offset}", file.id);
		let chunk = runner.request("GET", &path, None).await?;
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
	output.rewind().await.map_err(io_error)?;
	Ok(output)
}

fn integrity() -> Error {
	Error::Conflict("OBJECT_INTEGRITY".into())
}

fn io_error(error: std::io::Error) -> Error {
	Error::Internal(error.to_string())
}
