//! ADR 0237 isolated execution profiles: Journal evaluation and Document processing.
//!
//! Matches the typed manifest/chunk, durable job-to-execution binding, cancel,
//! and receipt/ACK contract established by D3/D4 (#1944, #1168, #2054, #2057).
use crate::{
	Controller, Reply,
	admission::Profile,
	bad,
	journal::{mkdir, read, save},
	unavailable,
};
use aidash_runner_protocol::canonical::canonical_json;
use axum::{
	Json,
	body::Bytes,
	http::{Method, StatusCode, request::Parts},
	response::{IntoResponse, Response},
};
use base64::{
	Engine,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File},
	io::{Read, Seek, SeekFrom, Write},
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const JOURNAL: &str = "journal_eval";
const DOCUMENT: &str = "document";
const CHUNK_LIMIT: usize = 4 << 20;
const RUNNER_DISK_LIMIT_PERCENT: u64 = 90;
const SANDBOX_TOOLS: &str = "/opt/aidash/aidash-sandbox-tools";

#[cfg(test)]
type SettlementHook = (
	tokio::sync::oneshot::Sender<()>,
	tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
fn settlement_hooks() -> &'static std::sync::Mutex<std::collections::HashMap<Uuid, SettlementHook>>
{
	static HOOKS: std::sync::OnceLock<
		std::sync::Mutex<std::collections::HashMap<Uuid, SettlementHook>>,
	> = std::sync::OnceLock::new();
	HOOKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn verify_hooks() -> &'static std::sync::Mutex<std::collections::HashMap<Uuid, SettlementHook>> {
	static HOOKS: std::sync::OnceLock<
		std::sync::Mutex<std::collections::HashMap<Uuid, SettlementHook>>,
	> = std::sync::OnceLock::new();
	HOOKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
async fn maybe_pause_during_verify(op: Uuid) {
	let hook = verify_hooks().lock().unwrap().remove(&op);
	if let Some((entered, release)) = hook {
		let _ = entered.send(());
		let _ = release.await;
	}
}

#[cfg(test)]
async fn maybe_pause_before_final_lock(op: Uuid) {
	let hook = settlement_hooks().lock().unwrap().remove(&op);
	if let Some((entered, release)) = hook {
		let _ = entered.send(());
		let _ = release.await;
	}
}

fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn id(s: &str) -> Reply<Uuid> {
	let parsed = Uuid::parse_str(s).map_err(|_| bad())?;
	if parsed.to_string() != s {
		return Err(bad());
	}
	Ok(parsed)
}
fn field(body: &V, key: &str) -> Reply<Uuid> {
	id(body[key].as_str().ok_or_else(bad)?)
}
fn persist(path: &Path, value: &V) -> Reply<()> {
	save(path, value).map_err(|_| unavailable())
}
fn json_reply(value: V) -> Reply<Response> {
	Ok(Json(value).into_response())
}
fn status_err(code: StatusCode) -> crate::Failure {
	let mut err = bad();
	err.0 = code;
	err
}
fn disk_full_err(root: &Path) -> crate::Failure {
	let mut err = bad();
	err.0 = StatusCode::INSUFFICIENT_STORAGE;
	err.1.message = format!(
		"runner_disk_full: the Runner state volume {} lacks staging capacity",
		root.display()
	);
	err
}
fn intent_digest(job: &V) -> String {
	let mut map = job.as_object().cloned().unwrap_or_default();
	map.remove("chunk");
	map.remove("usage_tenant");
	if map.get("release_on_ack") == Some(&V::Bool(false)) {
		map.remove("release_on_ack");
	}
	canonical_digest(&V::Object(map))
}
fn positive_u32(v: &V) -> Reply<u64> {
	v.as_u64()
		.filter(|&n| n > 0 && n <= u32::MAX as u64)
		.ok_or_else(bad)
}
fn valid_digest(s: &str) -> bool {
	s.len() == 64
		&& s.bytes()
			.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn valid_output_name(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= 64
		&& name
			.as_bytes()
			.first()
			.is_some_and(u8::is_ascii_alphanumeric)
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn canonical_digest(value: &V) -> String {
	hex::encode(Sha256::digest(canonical_json(value, true)))
}
fn result_digest(record: &V) -> String {
	let mut map = serde_json::Map::new();
	for key in [
		"operation_id",
		"digest",
		"status",
		"stdout",
		"error",
		"files",
		"truncated",
		"writer_frozen",
		"termination_confirmed",
	] {
		map.insert(key.into(), record.get(key).cloned().unwrap_or(V::Null));
	}
	canonical_digest(&V::Object(map))
}
fn receipt(record: &V) -> Reply<V> {
	let journal = record["profile"] == JOURNAL;
	let frozen = record["writer_frozen"] == true;
	let stopped = record["termination_confirmed"] == true;
	let acked = record["acknowledged"] == true;
	let public_status = if record["status"] == "verifying" {
		json!("uploading")
	} else {
		record["status"].clone()
	};
	let mut reply = json!({
		"profile": record["profile"],
		"operation_id": record["operation_id"],
		"status": public_status,
		"writer_frozen": frozen,
		"termination_confirmed": stopped,
		"acknowledged": acked,
		"error": V::Null,
	});
	if let Some(rd) = record["result_digest"].as_str()
		&& !acked
	{
		if result_digest(record) != rd {
			return Err(status_err(StatusCode::CONFLICT));
		}
		reply["result_digest"] = json!(rd);
		if stopped || (journal && frozen) {
			reply["stdout"] = record["stdout"].clone();
			reply["truncated"] = record["truncated"].clone();
			reply["error"] = record.get("error").cloned().unwrap_or(V::Null);
			reply["files"] = record
				.get("files")
				.cloned()
				.unwrap_or_else(|| V::Array(vec![]));
		}
	}
	Ok(reply)
}
fn check_exact_keys(v: &V, expected: &[&str]) -> Reply<()> {
	let obj = v.as_object().ok_or_else(bad)?;
	if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
		return Err(bad());
	}
	Ok(())
}
fn document_command(operation: &V) -> Reply<(Vec<String>, Vec<String>)> {
	let kind = operation["kind"].as_str().ok_or_else(bad)?;
	let python = vec!["python3".into(), "-I".into()];
	match kind {
		"extract" => {
			check_exact_keys(operation, &["kind", "mode"])?;
			let mut cmd = python;
			cmd.push("/opt/aidash/extract.py".into());
			match &operation["mode"] {
				V::String(s) if s == "all" => {}
				V::String(s) if s == "count" => cmd.push("--count".into()),
				V::Number(_) => cmd.push(positive_u32(&operation["mode"])?.to_string()),
				_ => return Err(bad()),
			}
			Ok((cmd, vec!["extracted.txt".into(), "outline.json".into()]))
		}
		"render" | "render_office" => {
			if kind == "render_office" {
				check_exact_keys(operation, &["kind", "page", "options", "format"])?;
			} else {
				check_exact_keys(operation, &["kind", "page", "options"])?;
			}
			let page = positive_u32(&operation["page"])?;
			if !operation["options"].is_object() {
				return Err(bad());
			}
			let options = serde_json::to_vec(&operation["options"]).map_err(|_| bad())?;
			if options.len() > 8192 {
				return Err(bad());
			}
			if kind == "render" {
				Ok((
					vec![
						SANDBOX_TOOLS.into(),
						"render".into(),
						page.to_string(),
						URL_SAFE_NO_PAD.encode(options),
					],
					vec!["page.png".into()],
				))
			} else {
				let fmt = operation["format"]
					.as_str()
					.filter(|f| matches!(*f, "docx" | "xlsx" | "pptx"))
					.ok_or_else(bad)?;
				Ok((
					vec![
						"/usr/bin/python3".into(),
						"-I".into(),
						"/opt/aidash/render_office.py".into(),
						"/references/original".into(),
						"/work/document.pdf".into(),
						fmt.into(),
						page.to_string(),
						String::from_utf8(options).map_err(|_| bad())?,
					],
					vec!["document.pdf".into()],
				))
			}
		}
		"documents" => {
			check_exact_keys(operation, &["kind", "action", "output"])?;
			let action = operation["action"]
				.as_str()
				.filter(|a| matches!(*a, "read" | "create"))
				.ok_or_else(bad)?;
			let output = operation["output"]
				.as_str()
				.filter(|n| valid_output_name(n))
				.ok_or_else(bad)?;
			let ext_ok = if action == "read" {
				output.ends_with(".txt")
			} else {
				[".docx", ".xlsx", ".pptx", ".pdf"]
					.iter()
					.any(|ext| output.ends_with(ext))
			};
			if !ext_ok {
				return Err(bad());
			}
			let mut cmd = python;
			cmd.extend([
				"/opt/aidash/documents.py".into(),
				action.into(),
				"/references/original".into(),
				output.into(),
			]);
			Ok((cmd, vec![output.into()]))
		}
		_ => Err(bad()),
	}
}
fn check_keys_with_optional(v: &V, required: &[&str], optional: &[&str]) -> Reply<()> {
	let obj = v.as_object().ok_or_else(bad)?;
	if !required.iter().all(|k| obj.contains_key(*k)) {
		return Err(bad());
	}
	if !obj
		.keys()
		.all(|k| required.contains(&k.as_str()) || optional.contains(&k.as_str()))
	{
		return Err(bad());
	}
	Ok(())
}
fn stage_chunk(
	path: &Path,
	offset: u64,
	data: &[u8],
	total_size: u64,
	check_disk: impl FnOnce(u64) -> Reply<()>,
) -> Reply<u64> {
	if offset > total_size || data.len() > CHUNK_LIMIT || offset + data.len() as u64 > total_size {
		return Err(bad());
	}
	if let Some(parent) = path.parent() {
		mkdir(parent).map_err(|_| unavailable())?;
	}
	let existing_len = match fs::metadata(path) {
		Ok(meta) => meta.len(),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
		Err(_) => return Err(unavailable()),
	};
	if offset > existing_len {
		return Err(status_err(StatusCode::CONFLICT));
	}
	if offset == existing_len {
		check_disk(data.len() as u64)?;
		let mut f = File::options()
			.mode(0o600)
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(path)
			.map_err(|_| unavailable())?;
		f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
		f.write_all(data)
			.and_then(|_| f.sync_all())
			.map_err(|_| unavailable())?;
		return Ok(f.metadata().map_err(|_| unavailable())?.len());
	}
	let mut f = File::options()
		.mode(0o600)
		.read(true)
		.write(true)
		.open(path)
		.map_err(|_| unavailable())?;
	f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
	let overlap = (existing_len - offset).min(data.len() as u64) as usize;
	let mut prior = vec![0u8; overlap];
	if f.read_exact(&mut prior).is_err() || prior != data[..overlap] {
		return Err(status_err(StatusCode::CONFLICT));
	}
	if data.len() > overlap {
		check_disk((data.len() - overlap) as u64)?;
		f.write_all(&data[overlap..])
			.and_then(|_| f.sync_all())
			.map_err(|_| unavailable())?;
	}
	Ok(f.metadata().map_err(|_| unavailable())?.len())
}
fn verify_input_digest(path: &Path, expected_size: u64, expected_digest: &str) -> Reply<()> {
	let mut f = File::open(path).map_err(|_| status_err(StatusCode::CONFLICT))?;
	if f.metadata().map_err(|_| unavailable())?.len() != expected_size {
		return Err(status_err(StatusCode::CONFLICT));
	}
	let mut hasher = Sha256::new();
	let copied = std::io::copy(&mut f, &mut hasher).map_err(|_| unavailable())?;
	if copied != expected_size || hex::encode(hasher.finalize()) != expected_digest {
		return Err(status_err(StatusCode::CONFLICT));
	}
	Ok(())
}
fn activity(root: &Path) -> std::io::Result<(usize, f64)> {
	let mut count = 0;
	let mut last = 0.0_f64;
	if root.try_exists()? {
		for entry in fs::read_dir(root)? {
			let path = entry?.path();
			let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
				continue;
			};
			if !name.ends_with(".json") {
				continue;
			}
			let record = read(&path)?;
			if name.starts_with("session-") {
				if record["closed"] != true && record["termination_confirmed"] != true {
					count += 1;
				}
			} else if record["termination_confirmed"] != true {
				count += 1;
			}
			last = last.max(record["completed_at"].as_f64().unwrap_or_default());
		}
	}
	Ok((count, last))
}

impl Controller {
	fn isolated_root(&self) -> PathBuf {
		self.root.join("isolated")
	}
	fn isolated_input_path(&self, op: Uuid) -> PathBuf {
		self.isolated_root().join(format!("{op}.input"))
	}
	fn isolated_output_dir(&self, op: Uuid) -> PathBuf {
		self.isolated_root().join(format!("{op}.files"))
	}
	fn drop_isolated_files(&self, op: Uuid) {
		let _ = fs::remove_file(self.isolated_input_path(op));
		let _ = fs::remove_dir_all(self.isolated_output_dir(op));
	}
	fn check_staging_disk(&self, incoming: u64) -> Reply<()> {
		if incoming == 0 {
			return Ok(());
		}
		let root = self.isolated_root();
		mkdir(&root).map_err(|_| unavailable())?;
		if let Some(limit) = self.config.get("staging_bytes").and_then(V::as_u64) {
			let mut staged = 0u64;
			if let Ok(entries) = fs::read_dir(&root) {
				for entry in entries.flatten() {
					let path = entry.path();
					if path
						.file_name()
						.and_then(|n| n.to_str())
						.is_some_and(|n| n.ends_with(".input"))
						&& let Ok(meta) = fs::metadata(&path)
					{
						staged = staged.saturating_add(meta.len());
					}
				}
			}
			if staged.saturating_add(incoming) > limit {
				return Err(disk_full_err(&root));
			}
		}
		if let Ok(st) = rustix::fs::statvfs(&root) {
			let total = u128::from(st.f_blocks) * u128::from(st.f_frsize);
			let used = u128::from(st.f_blocks.saturating_sub(st.f_bfree)) * u128::from(st.f_frsize);
			let limit_pct = u128::from(
				self.config
					.get("disk_limit_percent")
					.and_then(V::as_u64)
					.unwrap_or(RUNNER_DISK_LIMIT_PERCENT),
			);
			if total > 0 && (used + u128::from(incoming)) * 100 > limit_pct * total {
				return Err(disk_full_err(&root));
			}
		}
		Ok(())
	}
	fn validate_document_manifest(
		&self,
		job: &V,
		allow_empty_tenant: bool,
	) -> Reply<(Vec<String>, Vec<String>, u64, u64, u64, String, bool)> {
		check_keys_with_optional(
			job,
			&[
				"profile",
				"operation_id",
				"usage_tenant",
				"seconds",
				"input",
				"operation",
				"output_bytes",
				"disk_bytes",
			],
			&["chunk", "release_on_ack"],
		)?;
		if job["profile"] != DOCUMENT {
			return Err(bad());
		}
		let _ = field(job, "operation_id")?;
		let _ = positive_u32(&job["seconds"])?;
		let tenant = job["usage_tenant"].as_str().ok_or_else(bad)?;
		if !allow_empty_tenant && tenant.is_empty() {
			return Err(bad());
		}
		let source = &job["input"];
		check_exact_keys(source, &["path", "size", "digest"])?;
		if source["path"] != "original" {
			return Err(bad());
		}
		let input_size = source["size"].as_u64().ok_or_else(bad)?;
		let input_digest = source["digest"]
			.as_str()
			.filter(|d| valid_digest(d))
			.ok_or_else(bad)?
			.to_owned();
		let output_bytes = positive_u32(&job["output_bytes"])?;
		let disk_bytes = positive_u32(&job["disk_bytes"])?;
		let max_output = self.config["output_bytes"].as_u64().unwrap_or(8 << 20);
		let max_disk = self.config["working_bytes"].as_u64().unwrap_or(64 << 20);
		if output_bytes > max_output || disk_bytes > max_disk {
			return Err(bad());
		}
		let release_on_ack = match job.get("release_on_ack") {
			None => false,
			Some(v) => v.as_bool().ok_or_else(bad)?,
		};
		let (args, outputs) = document_command(&job["operation"])?;
		Ok((
			args,
			outputs,
			output_bytes,
			disk_bytes,
			input_size,
			input_digest,
			release_on_ack,
		))
	}
	// Called before admission, under exclusive ownership of the journal. A
	// crashed process cannot adopt stdout from the old exec websocket.
	pub(crate) async fn recover_isolated(&self) -> anyhow::Result<()> {
		use anyhow::Context;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		let selector = format!("aidash-isolated=true,aidash-instance={instance}");
		for pod in self.kube.list(&selector).await? {
			let name = pod
				.metadata
				.name
				.as_deref()
				.context("missing isolated pod name")?;
			anyhow::ensure!(name.starts_with("operation-"), "unexpected isolated pod");
			self.retire_isolated_pod(&pod).await?;
		}
		let root = self.isolated_root();
		if root.try_exists()? {
			for entry in fs::read_dir(&root)? {
				let path = entry?.path();
				let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
					continue;
				};
				if !(name.starts_with("document-") || name.starts_with("query-"))
					|| !name.ends_with(".json")
				{
					continue;
				}
				let mut record = read(&path)?;
				let had_worker_active = record["worker_active"] == true;
				if had_worker_active {
					// No worker task from a previous Runner process is alive after restart.
					record["worker_active"] = json!(false);
				}
				if matches!(
					record["status"].as_str(),
					Some("verifying" | "running" | "cancelling")
				) {
					let retired = if let Some(op) = record["operation_id"]
						.as_str()
						.and_then(|s| Uuid::parse_str(s).ok())
					{
						self.retire_isolated(op).await.is_ok()
					} else {
						true
					};
					if retired {
						if let Some(op) = record["operation_id"]
							.as_str()
							.and_then(|s| Uuid::parse_str(s).ok())
						{
							self.drop_isolated_files(op);
						}
						record["status"] = json!(if record["cancel"] == true {
							"cancelled"
						} else {
							"failed"
						});
						record["termination_confirmed"] = json!(true);
						record["writer_frozen"] = json!(false);
						record["stdout"] = json!("");
						record["truncated"] = json!(false);
						record["files"] = json!([]);
						record["error"] = if record["cancel"] == true {
							V::Null
						} else {
							json!("runner restarted before completion")
						};
						record["completed_at"] = json!(now());
						record["result_digest"] = json!(result_digest(&record));
					} else {
						record["termination_confirmed"] = json!(false);
					}
					save(&path, &record)?;
				} else if had_worker_active {
					save(&path, &record)?;
				}
			}
		}
		Ok(())
	}
	async fn retire_isolated(&self, operation: Uuid) -> Reply<()> {
		let name = format!("operation-{operation}");
		if let Some(pod) = self.kube.get(&name).await.map_err(|_| unavailable())? {
			let instance = self.index()?.instance.to_string();
			if pod
				.metadata
				.labels
				.as_ref()
				.and_then(|l| l.get("aidash-instance"))
				!= Some(&instance)
			{
				return Err(unavailable());
			}
			// Terminate via node guard if the container is already bound, then delete Pod.
			if let (Some(node), Some(uid), Some(cid)) = (
				pod.spec.as_ref().and_then(|s| s.node_name.as_deref()),
				pod.metadata.uid.as_deref(),
				pod.status
					.as_ref()
					.and_then(|s| s.container_statuses.as_ref())
					.and_then(|l| l.iter().find(|c| c.name == "execution"))
					.and_then(|c| c.container_id.as_deref())
					.and_then(|s| s.strip_prefix("containerd://")),
			) && let Ok(guard) = self.guard_name(node).await
			{
				let term = json!({
					"action": "terminate",
					"area_id": operation.to_string(),
					"pod_uid": uid,
					"epoch": 1,
					"image": self.config["image"],
					"container_id": cid,
				});
				let proof = self.guard_call(&guard, &term).await?;
				if proof["termination_confirmed"] != true {
					return Err(unavailable());
				}
			}
			self.retire_isolated_pod(&pod)
				.await
				.map_err(|_| unavailable())?;
		}
		Ok(())
	}
	pub(crate) async fn isolated_activity(&self) -> (usize, f64) {
		let (active, last) = activity(&self.isolated_root()).unwrap_or((1, 0.0));
		let live = self
			.kube
			.list("aidash-isolated=true")
			.await
			.map_or(1, |v| v.len());
		(active.max(live), last)
	}
	async fn submit_isolated(&self, mut b: V, sid: Option<Uuid>) -> Reply<Response> {
		let obj = b.as_object_mut().ok_or_else(bad)?;
		let chunk = obj.remove("chunk");
		if obj.get("release_on_ack") == Some(&V::Bool(false)) {
			obj.remove("release_on_ack");
		}
		let op = field(&b, "operation_id")?;
		let seconds = positive_u32(&b["seconds"])?;
		let usage_tenant = b["usage_tenant"]
			.as_str()
			.filter(|s| !s.is_empty())
			.ok_or_else(bad)?
			.to_owned();
		let source = &b["input"];
		check_exact_keys(source, &["path", "size", "digest"])?;
		let input_size = source["size"].as_u64().ok_or_else(bad)?;
		let input_digest = source["digest"]
			.as_str()
			.filter(|d| valid_digest(d))
			.ok_or_else(bad)?
			.to_owned();
		let request_digest = canonical_digest(&b);
		let doc_intent_digest = if sid.is_none() {
			Some(intent_digest(&b))
		} else {
			None
		};

		let (profile, doc_spec, code, journal_meta, release_on_ack) = if let Some(session_id) = sid
		{
			check_exact_keys(
				&b,
				&[
					"profile",
					"operation_id",
					"usage_tenant",
					"seconds",
					"input",
					"run_id",
					"instance",
					"epoch",
					"code",
				],
			)?;
			if b["profile"] != JOURNAL || source["path"] != "journal.jsonl" || seconds > 600 {
				return Err(bad());
			}
			positive_u32(&b["epoch"])?;
			let run_id = field(&b, "run_id")?;
			let instance = field(&b, "instance")?;
			let code = b["code"]
				.as_str()
				.filter(|s| s.len() <= 65536)
				.ok_or_else(bad)?
				.to_owned();
			(
				JOURNAL,
				None,
				Some(code),
				Some((session_id, run_id, instance)),
				false,
			)
		} else {
			let (args, outputs, output_bytes, disk_bytes, _, _, release_on_ack) =
				self.validate_document_manifest(&b, false)?;
			(
				DOCUMENT,
				Some((args, outputs, output_bytes, disk_bytes)),
				None,
				None,
				release_on_ack,
			)
		};

		let parsed_chunk = if let Some(ch) = chunk {
			check_exact_keys(&ch, &["offset", "data"])?;
			let offset = ch["offset"].as_u64().ok_or_else(bad)?;
			let data = STANDARD
				.decode(ch["data"].as_str().ok_or_else(bad)?)
				.map_err(|_| bad())?;
			if offset > input_size
				|| data.len() > CHUNK_LIMIT
				|| offset + data.len() as u64 > input_size
			{
				return Err(bad());
			}
			Some((offset, data))
		} else {
			None
		};

		let root = self.isolated_root();
		let prefix = if sid.is_some() { "query" } else { "document" };
		let record_path = root.join(format!("{prefix}-{op}.json"));
		let input_path = self.isolated_input_path(op);

		{
			let session_lock = if let Some((session_id, _, _)) = journal_meta {
				Some(self.session_lock(format!("journal-{session_id}"))?)
			} else {
				None
			};
			let _session_guard = match &session_lock {
				Some(lock) => Some(lock.lock().await),
				None => None,
			};
			if let Some((session_id, run_id, instance)) = journal_meta {
				let session_path = root.join(format!("session-{session_id}.json"));
				let binding = match read(&session_path) {
					Ok(v) => v,
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						return Ok(StatusCode::NOT_FOUND.into_response());
					}
					Err(_) => return Err(unavailable()),
				};
				let current_instance = self.index()?.instance;
				if binding["run_id"] != run_id.to_string()
					|| binding["instance"] != current_instance.to_string()
					|| instance != current_instance
					|| binding["closed"] == true
				{
					return Ok(StatusCode::CONFLICT.into_response());
				}
			}
			let _guard = self.isolated_lock.lock().await;
			let mut record = if record_path.try_exists().map_err(|_| unavailable())? {
				let saved = read(&record_path).map_err(|_| unavailable())?;
				if let Some(refused) = saved["refused_intent"].as_str() {
					if sid.is_some() || doc_intent_digest.as_deref() != Some(refused) {
						return Ok(StatusCode::CONFLICT.into_response());
					}
					return json_reply(receipt(&saved)?);
				}
				if saved["profile"] != profile
					|| saved["session_id"].as_str() != sid.map(|s| s.to_string()).as_deref()
					|| saved["digest"] != request_digest
				{
					return Ok(StatusCode::CONFLICT.into_response());
				}
				saved
			} else {
				if !self.config["node_guard"].is_object() || !self.admitted() {
					return Err(unavailable());
				}
				let Some((offset, _)) = &parsed_chunk else {
					return Err(bad());
				};
				if *offset != 0 {
					return Err(bad());
				}
				if sid.is_none() {
					self.check_staging_disk(input_size)?;
				}
				let initial = json!({
					"profile": profile,
					"operation_id": op.to_string(),
					"pod_name": format!("operation-{op}"),
					"session_id": sid.map(|s| s.to_string()),
					"usage_tenant": usage_tenant,
					"digest": request_digest,
					"release_on_ack": release_on_ack,
					"status": "awaiting_files",
					"cancel": false,
					"writer_frozen": false,
					"termination_confirmed": false,
					"acknowledged": false,
				});
				persist(&record_path, &initial)?;
				if let Some(session_id) = sid {
					let sp = root.join(format!("session-{session_id}.json"));
					if let Ok(mut sess) = read(&sp) {
						sess["operation_id"] = json!(op.to_string());
						persist(&sp, &sess)?;
					}
				}
				initial
			};

			let mut needs_verify = false;
			if record["status"] == "awaiting_files"
				&& let Some((offset, data)) = parsed_chunk
			{
				if !self.admitted() {
					return Err(unavailable());
				}
				stage_chunk(&input_path, offset, &data, input_size, |new_bytes| {
					if sid.is_none() {
						self.check_staging_disk(new_bytes)
					} else {
						Ok(())
					}
				})?;
				if offset + data.len() as u64 == input_size {
					// Claim the staged input under lock, then verify its SHA-256
					// outside `isolated_lock` so unrelated cancels/reads/ACKs proceed.
					record["status"] = json!("verifying");
					persist(&record_path, &record)?;
					needs_verify = true;
				}
			}
			if !needs_verify {
				return json_reply(receipt(&record)?);
			}
		}

		#[cfg(test)]
		maybe_pause_during_verify(op).await;

		let verify_path = input_path.clone();
		let verify_digest = input_digest.clone();
		let verified = tokio::task::spawn_blocking(move || {
			verify_input_digest(&verify_path, input_size, &verify_digest)
		})
		.await
		.map_err(|_| unavailable())?;

		{
			let _guard = self.isolated_lock.lock().await;
			let mut record = read(&record_path).map_err(|_| unavailable())?;
			if record["cancel"] == true {
				if record["status"] == "cancelled" && record["termination_confirmed"] == true {
					return json_reply(receipt(&record)?);
				}
				self.drop_isolated_files(op);
				record["status"] = json!("cancelled");
				record["termination_confirmed"] = json!(true);
				record["writer_frozen"] = json!(false);
				record["stdout"] = json!("");
				record["truncated"] = json!(false);
				record["files"] = json!([]);
				record["error"] = V::Null;
				record["completed_at"] = json!(now());
				record["result_digest"] = json!(result_digest(&record));
				persist(&record_path, &record)?;
				return json_reply(receipt(&record)?);
			}
			if let Err(err) = verified {
				record["status"] = json!("cancelled");
				record["cancel"] = json!(true);
				record["termination_confirmed"] = json!(true);
				record["writer_frozen"] = json!(false);
				record["stdout"] = json!("");
				record["truncated"] = json!(false);
				record["files"] = json!([]);
				record["error"] = V::Null;
				record["completed_at"] = json!(now());
				record["result_digest"] = json!(result_digest(&record));
				persist(&record_path, &record)?;
				self.drop_isolated_files(op);
				return Err(err);
			}
			if record["status"] != "verifying" {
				return json_reply(receipt(&record)?);
			}
			record["status"] = json!("running");
			record["worker_active"] = json!(true);
			persist(&record_path, &record)?;
		}

		let alloc_origin = crate::admission::AllocationOrigin {
			tenant: usage_tenant.clone(),
			area_id: sid.unwrap_or(op).to_string(),
			epoch: b["epoch"].as_u64().unwrap_or(1),
			wire_digest: request_digest.clone(),
		};
		let exec_profile = if let Some((args, outputs, output_bytes, disk_bytes)) = doc_spec {
			Profile::Document {
				input_path: input_path.clone(),
				input_size,
				args,
				outputs,
				output_bytes,
				disk_bytes,
				seconds,
				output_dir: self.isolated_output_dir(op),
				allocation: alloc_origin,
			}
		} else {
			Profile::Query {
				code: code.unwrap_or_default(),
				input_path: input_path.clone(),
				seconds,
				allocation: alloc_origin,
			}
		};
		let outcome = match self.ephemeral(op, exec_profile).await {
			Ok(value) => Some(value),
			Err(_) => {
				let retired = self.retire_isolated(op).await.is_ok();
				if retired {
					Some(json!({
						"status": "failed",
						"stdout": "",
						"truncated": false,
						"writer_frozen": false,
						"termination_confirmed": true,
						"files": [],
						"error": "isolated execution failed",
					}))
				} else {
					None
				}
			}
		};
		let cancelled_in_flight = {
			let _guard = self.isolated_lock.lock().await;
			read(&record_path).map_err(|_| unavailable())?["cancel"] == true
		};
		let cancel_retired = if cancelled_in_flight {
			self.retire_isolated(op).await.is_ok()
		} else {
			false
		};
		#[cfg(test)]
		maybe_pause_before_final_lock(op).await;
		let _guard = self.isolated_lock.lock().await;
		let mut current = read(&record_path).map_err(|_| unavailable())?;
		current["worker_active"] = json!(false);
		// Fence publication: if cancel won while the worker was executing,
		// discard outputs and never publish a late successful artifact.
		// Preserve an already confirmed terminal cancellation unchanged, and
		// never claim termination_confirmed or delete staged files until retirement succeeds.
		if current["cancel"] == true {
			if current["status"] == "cancelled" && current["termination_confirmed"] == true {
				return json_reply(receipt(&current)?);
			}
			current["writer_frozen"] = json!(false);
			if cancel_retired {
				self.drop_isolated_files(op);
				current["status"] = json!("cancelled");
				current["termination_confirmed"] = json!(true);
				current["stdout"] = json!("");
				current["truncated"] = json!(false);
				current["files"] = json!([]);
				current["error"] = V::Null;
				current["completed_at"] = json!(now());
				current["result_digest"] = json!(result_digest(&current));
			} else {
				if let Some(obj) = current.as_object_mut() {
					obj.remove("files");
					obj.remove("stdout");
					obj.remove("result_digest");
				}
				current["status"] = json!("cancelling");
				current["termination_confirmed"] = json!(false);
			}
			persist(&record_path, &current)?;
			return json_reply(receipt(&current)?);
		}
		let Some(outcome) = outcome else {
			// Execution failed and retirement could not be confirmed: keep pending/unconfirmed
			// and preserve staged files until retirement succeeds.
			current["termination_confirmed"] = json!(false);
			current["writer_frozen"] = json!(false);
			if let Some(obj) = current.as_object_mut() {
				obj.remove("files");
				obj.remove("stdout");
				obj.remove("result_digest");
			}
			persist(&record_path, &current)?;
			return json_reply(receipt(&current)?);
		};
		for key in [
			"status",
			"stdout",
			"truncated",
			"writer_frozen",
			"termination_confirmed",
			"files",
			"error",
		] {
			if let Some(v) = outcome.get(key) {
				current[key] = v.clone();
			}
		}
		current["completed_at"] = json!(now());
		current["result_digest"] = json!(result_digest(&current));
		persist(&record_path, &current)?;
		let _ = fs::remove_file(&input_path);
		if let Some(session_id) = sid {
			let sp = root.join(format!("session-{session_id}.json"));
			if let Ok(mut sess) = read(&sp) {
				sess["completed_at"] = current["completed_at"].clone();
				let _ = persist(&sp, &sess);
			}
		}
		json_reply(receipt(&current)?)
	}

	pub(crate) async fn isolated(&self, p: &Parts, body: Bytes) -> Reply<Response> {
		let parts = p
			.uri
			.path()
			.trim_start_matches('/')
			.split('/')
			.collect::<Vec<_>>();
		let b: V = if body.is_empty() {
			json!({})
		} else {
			serde_json::from_slice(&body).map_err(|_| bad())?
		};
		if !b.is_object() {
			return Err(bad());
		}
		let root = self.isolated_root();
		match (&p.method, parts.as_slice()) {
			(&Method::POST, ["v2", "journal-eval", "sessions"]) => {
				check_exact_keys(&b, &["profile", "run_id"])?;
				if b["profile"] != JOURNAL {
					return Err(bad());
				}
				let run_id = field(&b, "run_id")?;
				if !self.admitted() || !self.config["node_guard"].is_object() {
					return Err(unavailable());
				}
				let session = Uuid::new_v4();
				let instance = self.index()?.instance;
				let binding = json!({
					"session_id": session.to_string(),
					"run_id": run_id.to_string(),
					"instance": instance.to_string(),
				});
				persist(&root.join(format!("session-{session}.json")), &binding)?;
				json_reply(binding)
			}
			(&Method::GET, ["v2", "journal-eval", "sessions", key]) => {
				let session = id(key)?;
				let path = root.join(format!("session-{session}.json"));
				match read(&path) {
					Ok(v) => json_reply(v),
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						Ok(StatusCode::NOT_FOUND.into_response())
					}
					Err(_) => Err(unavailable()),
				}
			}
			(&Method::POST, ["v2", "journal-eval", "sessions", key, "query"]) => {
				let session = id(key)?;
				self.submit_isolated(b, Some(session)).await
			}
			(&Method::POST, ["v2", "journal-eval", "sessions", key, "ack"]) => {
				let session = id(key)?;
				check_exact_keys(&b, &["operation_id", "result_digest"])?;
				let op = field(&b, "operation_id")?;
				let want = b["result_digest"].as_str().ok_or_else(bad)?;
				let _guard = self.isolated_lock.lock().await;
				let path = root.join(format!("query-{op}.json"));
				let mut record = match read(&path) {
					Ok(v) => v,
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
						return Ok(StatusCode::NOT_FOUND.into_response());
					}
					Err(_) => return Err(unavailable()),
				};
				if record["profile"] != JOURNAL
					|| record["session_id"] != session.to_string()
					|| record["writer_frozen"] != true
					|| record["result_digest"].as_str() != Some(want)
				{
					return Ok(StatusCode::CONFLICT.into_response());
				}
				receipt(&record)?;
				record["acknowledged"] = json!(true);
				if let Some(obj) = record.as_object_mut() {
					obj.remove("stdout");
					obj.remove("files");
				}
				persist(&path, &record)?;
				self.drop_isolated_files(op);
				json_reply(json!({"acknowledged": true}))
			}
			(&Method::POST, ["v2", "journal-eval", "sessions", key, "stop"]) => {
				let session = id(key)?;
				check_exact_keys(&b, &["run_id", "instance"])?;
				let run_id = field(&b, "run_id")?;
				let instance = field(&b, "instance")?;
				let lock = self.session_lock(format!("journal-{session}"))?;
				let path = root.join(format!("session-{session}.json"));
				let active_op = {
					let _session_guard = lock.lock().await;
					let _isolated_guard = self.isolated_lock.lock().await;
					let mut binding = match read(&path) {
						Ok(v) => v,
						Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
							return Ok(StatusCode::NOT_FOUND.into_response());
						}
						Err(_) => return Err(unavailable()),
					};
					let current_instance = self.index()?.instance;
					if binding["run_id"] != run_id.to_string()
						|| binding["instance"] != current_instance.to_string()
						|| instance != current_instance
					{
						return Ok(StatusCode::CONFLICT.into_response());
					}
					binding["closed"] = json!(true);
					persist(&path, &binding)?;
					let active_op = binding["operation_id"]
						.as_str()
						.and_then(|s| Uuid::parse_str(s).ok());
					if let Some(op) = active_op {
						let qpath = root.join(format!("query-{op}.json"));
						if let Ok(mut q) = read(&qpath) {
							q["cancel"] = json!(true);
							if matches!(
								q["status"].as_str(),
								Some("awaiting_files" | "verifying" | "running")
							) {
								q["status"] = json!("cancelling");
							}
							persist(&qpath, &q)?;
						}
					}
					active_op
				};
				// Retire outside session_lock and isolated_lock so in-flight
				// queries or other stops cannot deadlock or block for 600s.
				if let Some(op) = active_op
					&& self.retire_isolated(op).await.is_err()
				{
					return json_reply(json!({"termination_confirmed": false}));
				}
				let _session_guard = lock.lock().await;
				let _isolated_guard = self.isolated_lock.lock().await;
				if let Some(op) = active_op {
					let qpath = root.join(format!("query-{op}.json"));
					if let Ok(mut q) = read(&qpath) {
						if q["worker_active"] == true {
							q["status"] = json!("cancelling");
							q["termination_confirmed"] = json!(false);
							persist(&qpath, &q)?;
							return json_reply(json!({"termination_confirmed": false}));
						}
						q["termination_confirmed"] = json!(true);
						if matches!(
							q["status"].as_str(),
							Some("awaiting_files" | "verifying" | "running" | "cancelling")
						) {
							q["status"] = json!("cancelled");
						}
						q["acknowledged"] = json!(true);
						q["completed_at"] = json!(now());
						persist(&qpath, &q)?;
						self.drop_isolated_files(op);
					}
				}
				let mut binding = read(&path).map_err(|_| unavailable())?;
				binding["termination_confirmed"] = json!(true);
				binding["completed_at"] = json!(now());
				persist(&path, &binding)?;
				json_reply(json!({"termination_confirmed": true}))
			}
			(&Method::GET, ["v2", "document-jobs", "limits"]) => {
				let output_bytes = self.config["output_bytes"]
					.as_u64()
					.unwrap_or(8 << 20)
					.min(u32::MAX as u64);
				let disk_bytes = self.config["working_bytes"]
					.as_u64()
					.unwrap_or(64 << 20)
					.min(u32::MAX as u64);
				json_reply(json!({"output_bytes": output_bytes, "disk_bytes": disk_bytes}))
			}
			(&Method::POST, ["v2", "document-jobs"]) => self.submit_isolated(b, None).await,
			(_, ["v2", "document-jobs", key, rest @ ..]) => {
				let op = id(key)?;
				let path = root.join(format!("document-{op}.json"));
				match (&p.method, rest) {
					(&Method::GET, []) => {
						let _guard = self.isolated_lock.lock().await;
						let record = match read(&path) {
							Ok(v) => v,
							Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
								return Ok(StatusCode::NOT_FOUND.into_response());
							}
							Err(_) => return Err(unavailable()),
						};
						json_reply(receipt(&record)?)
					}
					(&Method::POST, ["cancel"]) => {
						let typed_cancel = if b.as_object().is_some_and(|m| m.is_empty()) {
							None
						} else {
							check_exact_keys(&b, &["instance", "job"])?;
							let req_instance = field(&b, "instance")?;
							let job = &b["job"];
							if !job.is_object() || field(job, "operation_id")? != op {
								return Err(bad());
							}
							let (_, _, _, _, _, _, release_on_ack) =
								self.validate_document_manifest(job, true)?;
							Some((req_instance, intent_digest(job), release_on_ack))
						};
						{
							let _guard = self.isolated_lock.lock().await;
							let mut record = match read(&path) {
								Ok(v) => v,
								Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
									let Some((req_instance, refused, release_on_ack)) =
										typed_cancel
									else {
										return Ok(StatusCode::NOT_FOUND.into_response());
									};
									let current_instance = self.index()?.instance;
									if req_instance != current_instance {
										return Ok(StatusCode::NOT_FOUND.into_response());
									}
									let mut record = json!({
										"profile": DOCUMENT,
										"operation_id": op.to_string(),
										"pod_name": format!("operation-{op}"),
										"digest": refused,
										"refused_intent": refused,
										"release_on_ack": release_on_ack,
										"status": "cancelled",
										"cancel": true,
										"writer_frozen": false,
										"termination_confirmed": true,
										"acknowledged": false,
										"stdout": "",
										"truncated": false,
										"files": [],
										"error": V::Null,
										"completed_at": now(),
									});
									record["result_digest"] = json!(result_digest(&record));
									persist(&path, &record)?;
									return json_reply(receipt(&record)?);
								}
								Err(_) => return Err(unavailable()),
							};
							if record["profile"] != DOCUMENT {
								return Ok(StatusCode::NOT_FOUND.into_response());
							}
							if let Some(refused) = record["refused_intent"].as_str() {
								if let Some((req_instance, want_intent, _)) = &typed_cancel {
									if *req_instance != self.index()?.instance {
										return Ok(StatusCode::NOT_FOUND.into_response());
									}
									if want_intent != refused {
										return Ok(StatusCode::CONFLICT.into_response());
									}
								}
								return json_reply(receipt(&record)?);
							}
							if record["status"] == "cancelled"
								&& record["termination_confirmed"] == true
							{
								return json_reply(receipt(&record)?);
							}
							record["cancel"] = json!(true);
							if matches!(
								record["status"].as_str(),
								Some("awaiting_files" | "verifying" | "running")
							) {
								record["status"] = json!("cancelling");
							}
							persist(&path, &record)?;
						}
						// Retire outside isolated_lock so in-flight workers cannot deadlock.
						self.retire_isolated(op).await?;
						let _guard = self.isolated_lock.lock().await;
						let mut record = read(&path).map_err(|_| unavailable())?;
						if record["status"] == "cancelled"
							&& record["termination_confirmed"] == true
						{
							return json_reply(receipt(&record)?);
						}
						// Do not confirm termination while an in-flight worker can still
						// call kube.create(&pod); the worker clears worker_active once
						// ephemeral() settles and retires any Pod it created.
						if record["worker_active"] == true {
							record["status"] = json!("cancelling");
							record["termination_confirmed"] = json!(false);
							persist(&path, &record)?;
							return json_reply(receipt(&record)?);
						}
						self.drop_isolated_files(op);
						if record["status"] != "completed" || record["cancel"] == true {
							record["status"] = json!("cancelled");
							record["writer_frozen"] = json!(false);
							record["stdout"] = json!("");
							record["truncated"] = json!(false);
							record["files"] = json!([]);
							record["error"] = V::Null;
						}
						record["termination_confirmed"] = json!(true);
						record["completed_at"] = json!(now());
						record["result_digest"] = json!(result_digest(&record));
						persist(&path, &record)?;
						json_reply(receipt(&record)?)
					}
					(&Method::POST, ["ack"]) => {
						check_exact_keys(&b, &["result_digest"])?;
						let want = b["result_digest"].as_str().ok_or_else(bad)?;
						let _guard = self.isolated_lock.lock().await;
						let mut record = match read(&path) {
							Ok(v) => v,
							Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
								return Ok(StatusCode::NOT_FOUND.into_response());
							}
							Err(_) => return Err(unavailable()),
						};
						let current_receipt = receipt(&record)?;
						if current_receipt["termination_confirmed"] != true
							|| record["result_digest"].as_str() != Some(want)
						{
							return Ok(StatusCode::CONFLICT.into_response());
						}
						self.drop_isolated_files(op);
						if record["release_on_ack"] == true {
							let _ = fs::remove_file(&path);
						} else {
							record["acknowledged"] = json!(true);
							if let Some(obj) = record.as_object_mut() {
								obj.remove("files");
								obj.remove("stdout");
							}
							persist(&path, &record)?;
						}
						json_reply(json!({"acknowledged": true}))
					}
					(&Method::GET, ["files", file]) => {
						let _guard = self.isolated_lock.lock().await;
						let record = match read(&path) {
							Ok(v) => v,
							Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
								return Ok(StatusCode::NOT_FOUND.into_response());
							}
							Err(_) => return Err(unavailable()),
						};
						let current_receipt = receipt(&record)?;
						if current_receipt["termination_confirmed"] != true
							|| record["result_digest"].is_null()
						{
							return Ok(StatusCode::CONFLICT.into_response());
						}
						let Some(entry) = current_receipt["files"]
							.as_array()
							.and_then(|files| files.iter().find(|f| f["path"] == *file))
						else {
							return Ok(StatusCode::NOT_FOUND.into_response());
						};
						let offset = p
							.uri
							.query()
							.unwrap_or("")
							.split('&')
							.find_map(|s| s.strip_prefix("offset="))
							.unwrap_or("0")
							.parse::<u64>()
							.map_err(|_| bad())?;
						let size = entry["size"].as_u64().ok_or_else(unavailable)?;
						if offset > size {
							return Err(bad());
						}
						let object_id = entry["object_id"].as_str().ok_or_else(unavailable)?;
						let mut f = File::open(self.isolated_output_dir(op).join(object_id))
							.map_err(|_| status_err(StatusCode::NOT_FOUND))?;
						f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
						let mut buf = Vec::new();
						f.take(CHUNK_LIMIT as u64)
							.read_to_end(&mut buf)
							.map_err(|_| unavailable())?;
						json_reply(json!({
							"data": STANDARD.encode(&buf),
							"offset": offset,
							"size": size,
							"digest": entry["digest"],
						}))
					}
					_ => Ok(StatusCode::NOT_FOUND.into_response()),
				}
			}
			_ => Ok(StatusCode::NOT_FOUND.into_response()),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::kube_transport::{Exec, Execution, KubeTransport, Outcome, Output, Watch};
	use k8s_openapi::{
		api::{core::v1::Pod, networking::v1::NetworkPolicy},
		apimachinery::pkg::apis::meta::v1::Status,
	};
	use std::sync::{Arc, Mutex};

	#[test]
	fn document_dispatch_rejects_command_and_page_injection() {
		for op in [
			json!({"kind":"shell"}),
			json!({"kind":"extract","mode":"all","command":"sh"}),
			json!({"kind":"render","page":"1; id","options":{}}),
			json!({"kind":"documents","action":"read","output":"../escape.txt"}),
		] {
			assert!(document_command(&op).is_err(), "{op}");
		}
		let (args, outputs) = document_command(&json!({"kind":"extract","mode":"count"})).unwrap();
		assert_eq!(args, ["python3", "-I", "/opt/aidash/extract.py", "--count"]);
		assert_eq!(outputs, ["extracted.txt", "outline.json"]);
		let (render_args, render_outputs) =
			document_command(&json!({"kind":"render","page":1,"options":{"dpi":150}})).unwrap();
		assert_eq!(render_args[0], SANDBOX_TOOLS);
		assert_eq!(render_args[1], "render");
		assert_eq!(render_args[2], "1");
		assert_eq!(render_outputs, ["page.png"]);
	}

	#[derive(Clone, Default)]
	struct RaceKube {
		pods: Arc<Mutex<std::collections::HashMap<String, Pod>>>,
	}

	#[async_trait::async_trait]
	impl KubeTransport for RaceKube {
		fn namespace(&self, _: &str) -> Option<Arc<dyn KubeTransport>> {
			Some(Arc::new(self.clone()))
		}
		async fn create(&self, pod: &Pod) -> anyhow::Result<Pod> {
			let mut p = pod.clone();
			p.metadata.uid = Some("00000000-0000-0000-0000-000000000099".into());
			p.spec.get_or_insert_default().node_name = Some("test".into());
			p.status = Some(serde_json::from_value(json!({
				"phase": "Running",
				"conditions": [{"type": "Ready", "status": "True"}],
				"containerStatuses": [{
					"name": "execution",
					"ready": true,
					"restartCount": 0,
					"image": "runner",
					"imageID": "runner",
					"containerID": format!("containerd://{}", "a".repeat(64)),
					"state": {"running": {}}
				}]
			}))?);
			self.pods
				.lock()
				.unwrap()
				.insert(p.metadata.name.clone().unwrap(), p.clone());
			Ok(p)
		}
		async fn get(&self, name: &str) -> anyhow::Result<Option<Pod>> {
			Ok(self.pods.lock().unwrap().get(name).cloned())
		}
		async fn list(&self, labels: &str) -> anyhow::Result<Vec<Pod>> {
			if labels.contains("guard") {
				let guard: Pod = serde_json::from_value(json!({
					"metadata": {"name": "guard", "uid": "guard-uid"},
					"spec": {"nodeName": "test"},
					"status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}
				}))?;
				return Ok(vec![guard]);
			}
			Ok(self.pods.lock().unwrap().values().cloned().collect())
		}
		async fn delete(&self, name: &str, _: &str, _: Duration) -> anyhow::Result<()> {
			self.pods.lock().unwrap().remove(name);
			Ok(())
		}
		async fn patch(&self, name: &str, _: V) -> anyhow::Result<Pod> {
			self.pods
				.lock()
				.unwrap()
				.get(name)
				.cloned()
				.ok_or_else(|| anyhow::anyhow!("missing pod"))
		}
		async fn resize(&self, name: &str, patch: V) -> anyhow::Result<Pod> {
			self.patch(name, patch).await
		}
		fn watch(&self, _: &str) -> Watch {
			Box::pin(futures::stream::pending())
		}
		async fn apply_policy(&self, _: &NetworkPolicy) -> anyhow::Result<()> {
			Ok(())
		}
		async fn exec(&self, r: Exec) -> Execution {
			let cmd = r.command.join(" ");
			let payload = if cmd == "/opt/aidash/aidash-node-guard --capabilities" {
				json!({"protocol_version":"1.0.0","capabilities":["limits","freeze","read","terminate","v2_limits","v2_ready","node-cache"]})
			} else if cmd == "/opt/aidash/aidash-sandbox-tools --capabilities" {
				json!({"protocol_version":"1.0.0","capabilities":["render","overlay","browser"]})
			} else if cmd.contains("aidash-node-guard") {
				let req: V = serde_json::from_slice(&r.input).unwrap_or_default();
				match req["action"].as_str().unwrap_or("") {
					"limits" => {
						json!({"cpu":2.0,"memory_bytes":2147483648_u64,"processes":128,"host_tasks":512,"swap_bytes":0,"working_bytes":4096,"temporary_bytes":4096})
					}
					"freeze" => {
						json!({"writer_frozen":true,"pod_uid":req["pod_uid"],"container_id":req["container_id"]})
					}
					"read" => json!({"data": STANDARD.encode(b"ok")}),
					"terminate" => json!({"termination_confirmed":true}),
					_ => json!({}),
				}
			} else if cmd.contains("probe.py") {
				json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":true,"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{}})
			} else if cmd.contains("extract.py") {
				json!({"state":"ready","units":1,"output":"extracted.txt"})
			} else {
				json!({})
			};
			Execution {
				stdout: Output {
					data: serde_json::to_vec(&payload).unwrap(),
					truncated: false,
				},
				stderr: Output::default(),
				outcome: Outcome::Remote(Box::new(Status {
					status: Some("Success".into()),
					..Default::default()
				})),
			}
		}
	}

	async fn response_json(resp: Response) -> (StatusCode, V) {
		let status = resp.status();
		let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
			.await
			.unwrap();
		let value = serde_json::from_slice(&bytes).unwrap_or(V::Null);
		(status, value)
	}

	#[tokio::test]
	async fn worker_settlement_preserves_confirmed_cancellation_receipt() {
		let root = tempfile::tempdir().unwrap();
		let cfg = json!({
			"runtime_class": "runsc",
			"image": "runner",
			"node_guard": {"namespace": "guard", "selector": "app=node-guard"},
			"cpu": 2,
			"host_tasks": 512,
			"processes": 128,
			"memory_bytes": 2147483648_u64,
			"working_bytes": 4096,
			"temporary_bytes": 4096,
			"output_bytes": 4096,
		});
		let controller = Arc::new(Controller::new(
			Arc::new(RaceKube::default()),
			root.path().into(),
			cfg,
		));
		controller.initialize().await.unwrap();

		let op = Uuid::new_v4();
		let payload = b"hello";
		let digest = hex::encode(Sha256::digest(payload));
		let body = json!({
			"profile": "document",
			"operation_id": op,
			"usage_tenant": "tenant",
			"seconds": 30,
			"output_bytes": 1024,
			"disk_bytes": 2048,
			"operation": {"kind": "extract", "mode": "count"},
			"input": {"path": "original", "size": payload.len(), "digest": digest},
			"chunk": {"offset": 0, "data": STANDARD.encode(payload)},
		});

		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel();
		settlement_hooks()
			.lock()
			.unwrap()
			.insert(op, (entered_tx, release_rx));

		let worker_ctrl = Arc::clone(&controller);
		let worker = tokio::spawn(async move {
			let resp = worker_ctrl.submit_isolated(body, None).await.unwrap();
			response_json(resp).await
		});

		// Pause right after worker sampled `cancel == false`, before final isolated_lock.
		entered_rx.await.unwrap();

		// Complete cancellation while worker is paused.
		let cancel_req = axum::http::Request::builder()
			.method(Method::POST)
			.uri(format!("/v2/document-jobs/{op}/cancel"))
			.body(())
			.unwrap()
			.into_parts()
			.0;
		let (cancel_status, cancel_receipt) = response_json(
			controller
				.isolated(&cancel_req, Bytes::from_static(b"{}"))
				.await
				.unwrap(),
		)
		.await;
		assert_eq!(cancel_status, StatusCode::OK);
		assert_eq!(cancel_receipt["status"], "cancelled");
		assert_eq!(cancel_receipt["termination_confirmed"], true);
		assert!(cancel_receipt["result_digest"].as_str().is_some());

		// Resume worker settlement: it must keep the confirmed receipt unchanged.
		let _ = release_tx.send(());
		let (worker_status, worker_receipt) = worker.await.unwrap();
		assert_eq!(worker_status, StatusCode::OK);
		assert_eq!(worker_receipt, cancel_receipt);

		// Subsequent GET must retain that exact same terminal cancelled receipt.
		let get_req = axum::http::Request::builder()
			.method(Method::GET)
			.uri(format!("/v2/document-jobs/{op}"))
			.body(())
			.unwrap()
			.into_parts()
			.0;
		let (get_status, get_receipt) =
			response_json(controller.isolated(&get_req, Bytes::new()).await.unwrap()).await;
		assert_eq!(get_status, StatusCode::OK);
		assert_eq!(get_receipt, cancel_receipt);
	}

	#[tokio::test]
	async fn verify_input_digest_runs_outside_isolated_lock_and_fences_cancel() {
		let root = tempfile::tempdir().unwrap();
		let kube = RaceKube::default();
		let cfg = json!({
			"runtime_class": "runsc",
			"image": "runner",
			"node_guard": {"namespace": "guard", "selector": "app=node-guard"},
			"cpu": 2,
			"host_tasks": 512,
			"processes": 128,
			"memory_bytes": 2147483648_u64,
			"working_bytes": 4096,
			"temporary_bytes": 4096,
			"output_bytes": 4096,
		});
		let controller = Arc::new(Controller::new(
			Arc::new(kube.clone()),
			root.path().into(),
			cfg,
		));
		controller.initialize().await.unwrap();

		let op_a = Uuid::new_v4();
		let payload_a = vec![b'X'; 8192];
		let body_a = json!({
			"profile": "document",
			"operation_id": op_a,
			"usage_tenant": "tenant",
			"seconds": 30,
			"output_bytes": 1024,
			"disk_bytes": 2048,
			"operation": {"kind": "extract", "mode": "count"},
			"input": {
				"path": "original",
				"size": payload_a.len(),
				"digest": hex::encode(Sha256::digest(&payload_a)),
			},
			"chunk": {"offset": 0, "data": STANDARD.encode(&payload_a)},
		});

		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel();
		verify_hooks()
			.lock()
			.unwrap()
			.insert(op_a, (entered_tx, release_rx));

		let ctrl_a = Arc::clone(&controller);
		let worker_a = tokio::spawn(async move {
			let resp = ctrl_a.submit_isolated(body_a, None).await.unwrap();
			response_json(resp).await
		});

		// Wait until job A is parked in full-file digest verification outside isolated_lock.
		entered_rx.await.unwrap();

		// Unrelated job B can stage, cancel, and ACK while job A is verifying!
		let op_b = Uuid::new_v4();
		let payload_b = b"unrelated-doc";
		let body_b = json!({
			"profile": "document",
			"operation_id": op_b,
			"usage_tenant": "tenant",
			"seconds": 30,
			"output_bytes": 1024,
			"disk_bytes": 2048,
			"operation": {"kind": "extract", "mode": "count"},
			"input": {
				"path": "original",
				"size": payload_b.len(),
				"digest": hex::encode(Sha256::digest(payload_b)),
			},
			"chunk": {"offset": 0, "data": STANDARD.encode(&payload_b[..4])},
		});
		let (b_stage_status, b_stage) = tokio::time::timeout(Duration::from_secs(3), async {
			response_json(controller.submit_isolated(body_b, None).await.unwrap()).await
		})
		.await
		.expect("unrelated job blocked by job A digest verification");
		assert_eq!(b_stage_status, StatusCode::OK);
		assert_eq!(b_stage["status"], "awaiting_files");

		let cancel_b_req = axum::http::Request::builder()
			.method(Method::POST)
			.uri(format!("/v2/document-jobs/{op_b}/cancel"))
			.body(())
			.unwrap()
			.into_parts()
			.0;
		let (b_cancel_status, b_cancel) = tokio::time::timeout(Duration::from_secs(3), async {
			response_json(
				controller
					.isolated(&cancel_b_req, Bytes::from_static(b"{}"))
					.await
					.unwrap(),
			)
			.await
		})
		.await
		.expect("unrelated cancel blocked by job A digest verification");
		assert_eq!(b_cancel_status, StatusCode::OK);
		assert_eq!(b_cancel["status"], "cancelled");
		assert_eq!(b_cancel["termination_confirmed"], true);

		let ack_b_req = axum::http::Request::builder()
			.method(Method::POST)
			.uri(format!("/v2/document-jobs/{op_b}/ack"))
			.body(())
			.unwrap()
			.into_parts()
			.0;
		let ack_b_body =
			Bytes::from(json!({"result_digest": b_cancel["result_digest"]}).to_string());
		let (b_ack_status, b_ack) = tokio::time::timeout(Duration::from_secs(3), async {
			response_json(controller.isolated(&ack_b_req, ack_b_body).await.unwrap()).await
		})
		.await
		.expect("unrelated ACK blocked by job A digest verification");
		assert_eq!(b_ack_status, StatusCode::OK);
		assert_eq!(b_ack["acknowledged"], true);

		// Cancel job A while its verifier is still parked.
		let cancel_a_req = axum::http::Request::builder()
			.method(Method::POST)
			.uri(format!("/v2/document-jobs/{op_a}/cancel"))
			.body(())
			.unwrap()
			.into_parts()
			.0;
		let (a_cancel_status, a_cancel) = response_json(
			controller
				.isolated(&cancel_a_req, Bytes::from_static(b"{}"))
				.await
				.unwrap(),
		)
		.await;
		assert_eq!(a_cancel_status, StatusCode::OK);
		assert_eq!(a_cancel["status"], "cancelled");
		assert_eq!(a_cancel["termination_confirmed"], true);

		// Resume job A's verifier: it must NOT dispatch a Pod and must preserve the cancelled receipt.
		let _ = release_tx.send(());
		let (a_worker_status, a_worker) = worker_a.await.unwrap();
		assert_eq!(a_worker_status, StatusCode::OK);
		assert_eq!(a_worker, a_cancel);
		assert!(
			!kube
				.pods
				.lock()
				.unwrap()
				.contains_key(&format!("operation-{op_a}")),
			"cancelled job must not dispatch after paused verification"
		);
	}
}
