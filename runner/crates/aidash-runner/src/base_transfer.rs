//! Resumable immutable blobs, then a bounded, backpressured stream to the node.
use crate::{
	Controller, Reply, bad,
	kube_transport::{Exec, Outcome},
	refusal::unwritten,
	unavailable,
};
use aidash_runner_protocol::task::PruneChunk;
use axum::{
	body::Bytes,
	http::{Method, StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File},
	io::{Read, Seek, SeekFrom, Write},
	path::{Path, PathBuf},
	time::Duration,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub(crate) fn digest(value: &str) -> Reply<&str> {
	if value.len() != 64
		|| !value
			.bytes()
			.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
	{
		return Err(bad());
	}
	Ok(value)
}
pub(crate) fn staging(root: &Path, space: &str) -> Reply<PathBuf> {
	let id = Uuid::parse_str(space).map_err(|_| bad())?;
	Ok(root.join("task-pods/base-transfer").join(id.to_string()))
}
fn publish(path: &Path) -> std::io::Result<bool> {
	let tmp = path.with_extension("partial");
	let mut hash = Sha256::new();
	let mut f = File::open(&tmp)?;
	std::io::copy(&mut f, &mut hash)?;
	let ok = path.file_name().unwrap().to_str() == Some(hex::encode(hash.finalize()).as_str());
	if ok {
		f.sync_all()?;
		fs::rename(tmp, path)?
	} else {
		fs::remove_file(tmp)?
	}
	match fs::remove_file(path.with_extension("length")) {
		Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
		_ => {}
	}
	File::open(path.parent().unwrap())?.sync_all()?;
	Ok(ok)
}
pub(crate) fn chunk(folder: &Path, r: &PruneChunk) -> Reply<bool> {
	let _active = active(folder).map_err(|_| unavailable())?;
	let path = folder.join(digest(&r.digest)?);
	if path.is_file() {
		return Ok(true);
	}
	let bytes = STANDARD.decode(&r.data).map_err(|_| bad())?;
	let (at, last) = (r.offset, r.complete);
	if bytes.len() > 1 << 20 {
		return Err(crate::too_large("a prune chunk exceeds 1 MiB"));
	}
	fs::create_dir_all(folder).map_err(unwritten)?;
	let mut file = File::options()
		.create(true)
		.append(true)
		.read(true)
		.open(path.with_extension("partial"))
		.map_err(unwritten)?;
	let size = file.metadata().map_err(|_| unavailable())?.len();
	if at > size || last && (!bytes.is_empty() || size != at) {
		return Err(bad());
	}
	let overlap = bytes.len().min((size - at) as usize);
	let mut existing = vec![0; overlap];
	file.seek(SeekFrom::Start(at))
		.and_then(|_| file.read_exact(&mut existing))
		.map_err(|_| unavailable())?;
	if existing != bytes[..overlap] {
		return Err(crate::changed());
	}
	file.write_all(&bytes[overlap..]).map_err(unwritten)?;
	if last && !publish(&path).map_err(unwritten)? {
		return Err(bad());
	}
	Ok(true)
}
/// The declared length of a blob that is still incomplete. A crash after the
/// last write but before the rename leaves every byte in the partial: publish
/// it when it verifies, else start the upload over, so that a full offset is
/// never reported for a blob nothing can read (#1769 T21).
fn declared(path: &Path) -> Reply<Option<u64>> {
	let side = path.with_extension("length");
	let length = match fs::read_to_string(&side) {
		Ok(text) => text.parse::<u64>().map_err(|_| bad())?,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
		Err(_) => return Err(unavailable()),
	};
	match size(&path.with_extension("partial"))? {
		Some(held) if held >= length => {
			publish(path).map_err(unwritten)?;
			Ok(None)
		}
		// An empty blob whose partial was never created.
		None if length == 0 => {
			fs::remove_file(&side).map_err(unwritten)?;
			Ok(None)
		}
		_ => Ok(Some(length)),
	}
}
fn size(path: &Path) -> Reply<Option<u64>> {
	match path.metadata() {
		Ok(m) => Ok(Some(m.len())),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(_) => Err(unavailable()),
	}
}
fn transfer(parts: &Parts, body: Bytes, path: &Path) -> Reply<Response> {
	let header = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok());
	let mut res = StatusCode::NO_CONTENT.into_response();
	let h = res.headers_mut();
	if parts.method == Method::OPTIONS {
		h.insert("tus-version", "1.0.0".parse().unwrap());
		h.insert("tus-extension", "creation-defer-length".parse().unwrap());
		return Ok(res);
	}
	if header("tus-resumable") != Some("1.0.0") {
		return Ok(([("tus-version", "1.0.0")], StatusCode::PRECONDITION_FAILED).into_response());
	}
	let mut complete = size(path)?;
	let tmp = path.with_extension("partial");
	let side = path.with_extension("length");
	let mut stored = complete;
	if complete.is_none() {
		stored = declared(path)?;
		if stored.is_none() {
			// The recovery may have published the blob.
			complete = size(path)?;
			stored = complete;
		}
	}
	let mut offset = complete.or(size(&tmp)?).unwrap_or(0);
	if parts.method == Method::HEAD {
		if let Some(n) = stored {
			h.insert("upload-length", n.into());
		} else {
			h.insert("upload-defer-length", "1".parse().unwrap());
		}
		*res.status_mut() = StatusCode::OK;
	} else if parts.method == Method::PATCH {
		if header("content-type") != Some("application/offset+octet-stream") {
			return Ok(StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response());
		}
		let number = |n: &str| {
			header(n)
				.map(str::parse::<u64>)
				.transpose()
				.map_err(|_| bad())
		};
		if number("content-length")? != Some(body.len() as u64) {
			return Err(bad());
		}
		if number("upload-offset")?.ok_or_else(bad)? != offset {
			return Ok(StatusCode::CONFLICT.into_response());
		}
		if complete.is_none() {
			let declared = number("upload-length")?;
			let length = stored.or(declared);
			offset = offset.checked_add(body.len() as u64).ok_or_else(bad)?;
			if stored.zip(declared).is_some_and(|(a, b)| a != b)
				|| length.is_some_and(|n| n < offset)
			{
				return Err(bad());
			}
			fs::create_dir_all(path.parent().unwrap()).map_err(unwritten)?;
			if stored.is_none()
				&& let Some(n) = declared
			{
				crate::journal::save(&side, &Value::from(n)).map_err(unwritten)?;
			}
			let mut f = File::options()
				.append(true)
				.create(true)
				.open(&tmp)
				.map_err(unwritten)?;
			f.write_all(&body)
				.and_then(|_| f.sync_all())
				.map_err(unwritten)?;
			if length == Some(offset) && !publish(path).map_err(unwritten)? {
				return Ok(StatusCode::from_u16(460).unwrap().into_response());
			}
		}
	} else {
		return Ok(StatusCode::METHOD_NOT_ALLOWED.into_response());
	}
	res.headers_mut().insert("upload-offset", offset.into());
	Ok(res)
}
fn installed(output: &crate::kube_transport::Output) -> bool {
	!output.truncated
		&& serde_json::from_slice::<Value>(&output.data).is_ok_and(|reply| reply["has"] == true)
}

#[test]
fn only_an_explicit_cache_hit_skips_the_transfer() {
	use crate::kube_transport::Output;
	for (data, truncated, expected) in [
		(r#"{"has":true}"#, false, true),
		(r#"{"has":false}"#, false, false),
		(r#"{"has":"true"}"#, false, false),
		(r#"{"has":true}"#, true, false),
		("{}", false, false),
		("", false, false),
	] {
		assert_eq!(
			installed(&Output {
				data: data.as_bytes().to_vec(),
				truncated
			}),
			expected
		);
	}
}

impl Controller {
	pub(crate) async fn tus(
		&self,
		parts: &Parts,
		body: Bytes,
		space: Uuid,
		id: &str,
	) -> Reply<Response> {
		let path = staging(&self.global_root, &space.to_string())?.join(digest(id)?);
		let _guard = self.task_lock.lock().await;
		let _active = active(path.parent().unwrap()).map_err(|_| unavailable())?;
		let mut r = transfer(parts, body, &path).into_response();
		r.extensions_mut().insert(crate::refusal::Tus);
		r.headers_mut()
			.insert("tus-resumable", "1.0.0".parse().unwrap());
		Ok(r)
	}
	pub(crate) async fn materialize(
		&self,
		guard: &str,
		space: &str,
		mut request: Value,
	) -> Reply<()> {
		let folder = staging(&self.global_root, space)?;
		let _active = active(&folder).map_err(|_| unavailable())?;
		let version = digest(request["version"].as_str().ok_or_else(bad)?)?;
		if request["space"] != space {
			return Err(bad());
		}
		let manifest = if version == hex::encode(Sha256::digest(b"{}")) {
			b"{}".to_vec()
		} else {
			tokio::fs::read(folder.join(version))
				.await
				.map_err(|_| unavailable())?
		};
		if hex::encode(Sha256::digest(&manifest)) != version {
			return Err(bad());
		}
		let files: serde_json::Map<String, Value> =
			serde_json::from_slice(&manifest).map_err(|_| bad())?;
		let mut paths = files
			.values()
			.map(|v| Ok(folder.join(digest(v.as_str().ok_or_else(bad)?)?)))
			.collect::<Reply<Vec<_>>>()?;
		let config = &self.config["node_guard"];
		let guards = self
			.kube
			.namespace(config["namespace"].as_str().ok_or_else(unavailable)?)
			.ok_or_else(unavailable)?;
		// The caller pinned this Space and version on this guard. On a hit
		// the guard exits after the manifest, so feeding it a large body
		// can block the exec transport before it reports completion.
		let probe = guards
			.exec(Exec {
				pod: guard.into(),
				container: config["container"].as_str().unwrap_or("guard").into(),
				command: vec![
					"/opt/aidash/aidash-node-guard".into(),
					"node-cache".into(),
					"has".into(),
				],
				input: serde_json::json!({"space":space,"version":version})
					.to_string()
					.into_bytes(),
				cap: 8192,
				deadline: Duration::from_secs(45),
			})
			.await;
		if matches!(probe.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			&& installed(&probe.stdout)
		{
			// Still send the manifest. The guard validates the marker
			// and updates its usage time under the cache lock. A lost
			// entry fails the transfer rather than yielding a receipt.
			paths.clear();
		}
		request["manifest_bytes"] = manifest.len().into();
		let (mut writer, reader) = tokio::io::duplex(1 << 20);
		let send = async move {
			writer.write_all(request.to_string().as_bytes()).await?;
			writer.write_all(b"\n").await?;
			writer.write_all(&manifest).await?;
			for path in paths {
				let mut file = tokio::fs::File::open(path).await?;
				writer.write_u64(file.metadata().await?.len()).await?;
				tokio::io::copy(&mut file, &mut writer).await?;
			}
			writer.shutdown().await
		};
		let exec = guards.exec_stream(
			Exec {
				pod: guard.into(),
				container: config["container"].as_str().unwrap_or("guard").into(),
				command: vec![
					"/opt/aidash/aidash-node-guard".into(),
					"node-cache".into(),
					"space".into(),
				],
				input: vec![],
				cap: 8192,
				deadline: Duration::from_secs(1800),
			},
			Box::new(reader),
		);
		tokio::pin!(exec);
		let result = tokio::select! {r=&mut exec=>r,_=send=>exec.await};
		match result.outcome {
			Outcome::Remote(s) if s.status.as_deref() == Some("Success") => Ok(()),
			_ => Err(unavailable()),
		}
	}
}
#[test]
fn duplicate_chunks_and_conflicting_offsets() {
	let tmp = tempfile::tempdir().unwrap();
	let id = hex::encode(Sha256::digest(b"abc"));
	let mut r = PruneChunk {
		digest: id.clone(),
		data: "YWJj".into(),
		complete: false,
		offset: 0,
	};
	for _ in 0..2 {
		assert!(chunk(tmp.path(), &r).is_ok())
	}
	r.data = "YQ==".into();
	r.offset = 1;
	assert!(chunk(tmp.path(), &r).is_err());
	r.data = String::new();
	r.offset = 3;
	r.complete = true;
	assert!(chunk(tmp.path(), &r).is_ok());
	assert_eq!(fs::read(tmp.path().join(id)).unwrap(), b"abc");
}
#[test]
fn tus_checks_offsets_and_resets_corrupt_transfer() {
	let tmp = tempfile::tempdir().unwrap();
	let target = tmp.path().join(hex::encode(Sha256::digest(b"abc")));
	let send = |at: u64, data: &'static [u8]| {
		let (parts, _) = axum::http::Request::builder()
			.method(Method::PATCH)
			.header("tus-resumable", "1.0.0")
			.header("upload-offset", at)
			.header("upload-length", 3)
			.header("content-length", data.len())
			.header("content-type", "application/offset+octet-stream")
			.body(())
			.unwrap()
			.into_parts();
		transfer(&parts, Bytes::from_static(data), &target).into_response()
	};
	assert_eq!(send(0, b"a").headers()["upload-offset"], "1");
	assert_eq!(send(0, b"a").status(), 409);
	assert_eq!(send(1, b"dd").status(), 460);
	assert!(!target.exists());
	assert_eq!(send(0, b"abc").status(), 204);
	assert_eq!(fs::read(target).unwrap(), b"abc");
}
#[test]
fn head_recovers_a_final_write_interrupted_before_the_rename() {
	let tmp = tempfile::tempdir().unwrap();
	let head = |target: &Path| {
		let (parts, _) = axum::http::Request::builder()
			.method(Method::HEAD)
			.header("tus-resumable", "1.0.0")
			.body(())
			.unwrap()
			.into_parts();
		transfer(&parts, Bytes::new(), target).into_response()
	};
	// (the blob, what the partial holds, the offset and length HEAD answers)
	for (data, held, offset, length) in [
		(&b"good"[..], Some(&b"good"[..]), "4", Some("4")),
		(b"fail", Some(b"faxx"), "0", None),
		(b"long", Some(b"longer"), "0", None),
		(b"part", Some(b"pa"), "2", Some("4")),
		(b"", Some(b""), "0", Some("0")),
		(b"", None, "0", None),
	] {
		let folder = tmp.path().join(Uuid::new_v4().to_string());
		fs::create_dir(&folder).unwrap();
		let target = folder.join(hex::encode(Sha256::digest(data)));
		fs::write(target.with_extension("length"), data.len().to_string()).unwrap();
		if let Some(held) = held {
			fs::write(target.with_extension("partial"), held).unwrap();
		}
		// The answer holds when it is asked again.
		for _ in 0..2 {
			let answer = head(&target);
			assert_eq!(answer.status(), 200);
			assert_eq!(answer.headers()["upload-offset"], offset);
			assert_eq!(
				answer
					.headers()
					.get("upload-length")
					.map(|v| v.to_str().unwrap()),
				length
			);
		}
		// A blob reported in full is readable.
		assert_eq!(target.is_file(), length == Some(offset));
		assert_eq!(
			target.with_extension("partial").exists(),
			held == Some(b"pa")
		);
	}
}

fn active(folder: &Path) -> std::io::Result<File> {
	crate::journal::mkdir(folder)?;
	let f = File::open(folder)?;
	f.lock_shared()?;
	f.set_modified(std::time::SystemTime::now())?;
	Ok(f)
}

pub(crate) fn expire(root: &Path) -> std::io::Result<()> {
	let staging = root.join("task-pods/base-transfer");
	if !staging.is_dir() {
		return Ok(());
	}
	for entry in fs::read_dir(staging)? {
		let entry = entry?;
		if !entry.file_type()?.is_dir()
			|| Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
		{
			continue;
		}
		let dir = File::open(entry.path())?;
		if dir.try_lock().is_ok()
			&& dir
				.metadata()?
				.modified()?
				.elapsed()
				.is_ok_and(|age| age > Duration::from_secs(3600))
		{
			fs::remove_dir_all(entry.path())?;
		}
	}
	Ok(())
}
