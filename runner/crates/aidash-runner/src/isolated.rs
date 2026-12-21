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
	let mut reply = json!({
		"profile": record["profile"],
		"operation_id": record["operation_id"],
		"status": record["status"],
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
		if (journal && frozen) || (!journal && stopped) {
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
				let mut cmd = python;
				cmd.extend([
					"/opt/aidash/render.py".into(),
					page.to_string(),
					URL_SAFE_NO_PAD.encode(options),
				]);
				Ok((cmd, vec!["page.png".into()]))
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
fn stage_chunk(path: &Path, offset: u64, data: &[u8], total_size: u64) -> Reply<u64> {
	if offset > total_size || data.len() > CHUNK_LIMIT || offset + data.len() as u64 > total_size {
		return Err(bad());
	}
	if let Some(parent) = path.parent() {
		mkdir(parent).map_err(|_| unavailable())?;
	}
	let mut f = File::options()
		.mode(0o600)
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(path)
		.map_err(|_| unavailable())?;
	let len = f.metadata().map_err(|_| unavailable())?.len();
	if offset > len {
		return Err(status_err(StatusCode::CONFLICT));
	}
	f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
	if offset == len {
		f.write_all(data)
			.and_then(|_| f.sync_all())
			.map_err(|_| unavailable())?;
	} else {
		let overlap = (len - offset).min(data.len() as u64) as usize;
		let mut prior = vec![0u8; overlap];
		if f.read_exact(&mut prior).is_err() || prior != data[..overlap] {
			return Err(status_err(StatusCode::CONFLICT));
		}
		if data.len() > overlap {
			f.write_all(&data[overlap..])
				.and_then(|_| f.sync_all())
				.map_err(|_| unavailable())?;
		}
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
			let name = pod.metadata.name.context("missing isolated pod name")?;
			anyhow::ensure!(name.starts_with("operation-"), "unexpected isolated pod");
			let uid = pod.metadata.uid.context("missing isolated pod UID")?;
			self.kube
				.delete(&name, &uid, Duration::from_secs(70))
				.await?;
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
				if matches!(record["status"].as_str(), Some("running" | "cancelling")) {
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
						record["completed_at"] = json!(now());
					} else {
						record["termination_confirmed"] = json!(false);
					}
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
			self.kube
				.delete(
					&name,
					&pod.metadata.uid.ok_or_else(unavailable)?,
					Duration::from_secs(70),
				)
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

		let (profile, doc_spec, code) = if let Some(session_id) = sid {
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
			let session_path = self
				.isolated_root()
				.join(format!("session-{session_id}.json"));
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
			(JOURNAL, None, Some(code))
		} else {
			check_exact_keys(
				&b,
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
			)?;
			if b["profile"] != DOCUMENT || source["path"] != "original" {
				return Err(bad());
			}
			let output_bytes = positive_u32(&b["output_bytes"])?;
			let disk_bytes = positive_u32(&b["disk_bytes"])?;
			let max_output = self.config["output_bytes"].as_u64().unwrap_or(8 << 20);
			let max_disk = self.config["working_bytes"].as_u64().unwrap_or(64 << 20);
			if output_bytes > max_output || disk_bytes > max_disk || input_size > disk_bytes {
				return Err(bad());
			}
			let (args, outputs) = document_command(&b["operation"])?;
			(
				DOCUMENT,
				Some((args, outputs, output_bytes, disk_bytes)),
				None,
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
			let _guard = self.isolated_lock.lock().await;
			let mut record = if record_path.try_exists().map_err(|_| unavailable())? {
				let saved = read(&record_path).map_err(|_| unavailable())?;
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
				let initial = json!({
					"profile": profile,
					"operation_id": op.to_string(),
					"pod_name": format!("operation-{op}"),
					"session_id": sid.map(|s| s.to_string()),
					"usage_tenant": usage_tenant,
					"digest": request_digest,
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

			let mut ready_to_run = false;
			if record["status"] == "awaiting_files"
				&& let Some((offset, data)) = parsed_chunk
			{
				if !self.admitted() {
					return Err(unavailable());
				}
				stage_chunk(&input_path, offset, &data, input_size)?;
				if offset + data.len() as u64 == input_size {
					if let Err(err) = verify_input_digest(&input_path, input_size, &input_digest) {
						record["status"] = json!("cancelled");
						record["cancel"] = json!(true);
						record["termination_confirmed"] = json!(true);
						record["completed_at"] = json!(now());
						persist(&record_path, &record)?;
						self.drop_isolated_files(op);
						return Err(err);
					}
					record["status"] = json!("running");
					persist(&record_path, &record)?;
					ready_to_run = true;
				}
			}
			if !ready_to_run {
				return json_reply(receipt(&record)?);
			}
		}

		let exec_profile = if let Some((args, outputs, output_bytes, disk_bytes)) = doc_spec {
			Profile::Document {
				input_path: input_path.clone(),
				args,
				outputs,
				output_bytes,
				disk_bytes,
				seconds,
				output_dir: self.isolated_output_dir(op),
			}
		} else {
			Profile::Query {
				code: code.unwrap_or_default(),
				input_path: input_path.clone(),
				seconds,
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
		let _guard = self.isolated_lock.lock().await;
		let mut current = read(&record_path).map_err(|_| unavailable())?;
		// Fence publication: if cancel won while the worker was executing,
		// discard outputs and never publish a late successful artifact.
		// Never claim termination_confirmed or delete staged files until retirement succeeds.
		if current["cancel"] == true {
			current["writer_frozen"] = json!(false);
			if let Some(obj) = current.as_object_mut() {
				obj.remove("files");
				obj.remove("stdout");
				obj.remove("result_digest");
			}
			if cancel_retired {
				self.drop_isolated_files(op);
				current["status"] = json!("cancelled");
				current["termination_confirmed"] = json!(true);
				current["completed_at"] = json!(now());
			} else {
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
				let lock = self.session_lock(format!("journal-{session}"))?;
				let _guard = lock.lock().await;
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
				let _guard = lock.lock().await;
				let path = root.join(format!("session-{session}.json"));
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
				if let Some(active_op) = binding["operation_id"]
					.as_str()
					.and_then(|s| Uuid::parse_str(s).ok())
				{
					let qpath = root.join(format!("query-{active_op}.json"));
					if let Ok(mut q) = read(&qpath) {
						q["cancel"] = json!(true);
						if self.retire_isolated(active_op).await.is_err() {
							persist(&qpath, &q)?;
							return json_reply(json!({"termination_confirmed": false}));
						}
						q["termination_confirmed"] = json!(true);
						if q["status"] == "awaiting_files" || q["status"] == "running" {
							q["status"] = json!("cancelled");
						}
						q["acknowledged"] = json!(true);
						q["completed_at"] = json!(now());
						persist(&qpath, &q)?;
						self.drop_isolated_files(active_op);
					}
				}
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
						if !b.as_object().is_some_and(|m| m.is_empty()) {
							return Err(bad());
						}
						{
							let _guard = self.isolated_lock.lock().await;
							let mut record = match read(&path) {
								Ok(v) => v,
								Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
									return Ok(StatusCode::NOT_FOUND.into_response());
								}
								Err(_) => return Err(unavailable()),
							};
							if record["profile"] != DOCUMENT {
								return Ok(StatusCode::NOT_FOUND.into_response());
							}
							record["cancel"] = json!(true);
							if matches!(
								record["status"].as_str(),
								Some("awaiting_files" | "running")
							) {
								record["status"] = json!("cancelling");
							}
							persist(&path, &record)?;
						}
						// Retire outside isolated_lock so in-flight workers cannot deadlock.
						self.retire_isolated(op).await?;
						let _guard = self.isolated_lock.lock().await;
						let mut record = read(&path).map_err(|_| unavailable())?;
						self.drop_isolated_files(op);
						if record["status"] != "completed" || record["cancel"] == true {
							record["status"] = json!("cancelled");
							record["writer_frozen"] = json!(false);
							if let Some(obj) = record.as_object_mut() {
								obj.remove("files");
								obj.remove("stdout");
								obj.remove("result_digest");
							}
						}
						record["termination_confirmed"] = json!(true);
						record["completed_at"] = json!(now());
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
						record["acknowledged"] = json!(true);
						if let Some(obj) = record.as_object_mut() {
							obj.remove("files");
							obj.remove("stdout");
						}
						persist(&path, &record)?;
						self.drop_isolated_files(op);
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
	}
}
