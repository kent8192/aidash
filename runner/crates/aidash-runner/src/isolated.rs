//! ADR 0237 isolated execution profiles: Journal evaluation and Document processing.
//!
//! Matches the typed manifest/chunk, durable job-to-execution binding, cancel,
//! and receipt/ACK contract established by D3/D4 (#1944, #1168, #2054, #2057).
use crate::{
	Controller, IsolatedControl, Reply, absent,
	admission::{DocumentFailure, Profile},
	allocation::Origin,
	bad, changed, conflict,
	journal::{mkdir, read, save},
	now, refusal,
	refusal::unwritten,
	unavailable,
};
use aidash_runner_protocol::{ExecutionPodErrorCode, canonical::canonical_json, isolated::*};
use axum::http::StatusCode;
use base64::{
	Engine,
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use k8s_openapi::api::core::v1::Pod;
use serde::Serialize;
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	fs::{self, File},
	io::{Read, Seek, SeekFrom, Write},
	os::unix::fs::{MetadataExt, OpenOptionsExt},
	path::{Path, PathBuf},
	time::Duration,
};
use tokio::time::sleep;
use uuid::Uuid;

const JOURNAL: &str = "journal_eval";
const DOCUMENT: &str = "document";
const CHUNK_LIMIT: usize = 4 << 20;
const RUNNER_DISK_LIMIT_PERCENT: u64 = 90;
const SANDBOX_TOOLS: &str = "/opt/aidash/aidash-sandbox-tools";
/// How often a running operation looks for space on a full state volume. Only its
/// worker can record how it ended, so it waits until an operator freed some.
const SPACE_RETRY: Duration = Duration::from_secs(1);
const ABSENT_JOB: &str = "unknown Document job";
const ABSENT_SESSION: &str = "unknown Journal session";

/// Points at which a test holds a submission.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Pause {
	/// The input is claimed, and its digest is not verified yet.
	Verify,
	/// After the background active check and immediately before acquiring the create fence.
	BeforeCreateFence,
	/// `begin_work` succeeded, and the durable create-intent has not been written yet.
	CreateIntent,
	/// The Pod is created and ready, immediately before running the profile.
	InSandbox,
	/// `settle_work` observed `cancel == true` and released `isolated_lock`, before retiring.
	CancelRetire,
	/// `cancel_document` persisted `cancel = true` and released `isolated_lock`, before retiring.
	CancelDocumentRetire,
	/// The worker saw no cancellation, and its outcome is not recorded yet.
	Settle,
}

#[cfg(test)]
pub(crate) async fn pause_before_create_fence(operation: Uuid) {
	tests::pause(Pause::BeforeCreateFence, operation).await;
}

#[cfg(test)]
pub(crate) async fn pause_create_intent(operation: Uuid) {
	tests::pause(Pause::CreateIntent, operation).await;
}

#[cfg(test)]
pub(crate) async fn pause_in_sandbox(operation: Uuid) {
	tests::pause(Pause::InSandbox, operation).await;
}

#[cfg(test)]
pub(crate) fn check_test_space(path: &Path) -> std::io::Result<()> {
	tests::space(path)
}

#[derive(Clone, Debug)]
pub(crate) struct ActiveIsolatedRecord {
	pub(crate) path: PathBuf,
	pub(crate) submission_id: Option<String>,
	pub(crate) digest: String,
}

/// Exact attempt and Pod identity created by one isolated execution.
#[derive(Clone, Debug, Default)]
pub(crate) struct CreatedAttempt {
	pub(crate) attempt_id: Option<Uuid>,
	pub(crate) pod_uid: Option<String>,
}

/// Identity fence scoping isolated Pod retirement so a stale worker or cancel
/// can never stop a replacement submission's Pod.
#[derive(Clone, Copy, Default)]
pub(crate) struct RetireTarget<'a> {
	pub(crate) active: Option<&'a ActiveIsolatedRecord>,
	pub(crate) attempt_id: Option<Uuid>,
	pub(crate) pod_uid: Option<&'a str>,
}

/// The durable isolated job record is absent, cancelled, terminal, corrupt,
/// or superseded by a newer submission, so creating a Pod is forbidden.
#[derive(Debug, Clone)]
pub(crate) struct IsolatedRecordInactive;

impl std::fmt::Display for IsolatedRecordInactive {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("isolated record is no longer active")
	}
}

impl std::error::Error for IsolatedRecordInactive {}

enum ActiveRecordState {
	Active,
	/// Same submission is marked cancelled on disk, not yet termination-confirmed.
	NeedsCancelSettlement,
	/// Record is missing, corrupt, or already terminal for this submission.
	Inactive,
	/// A different submission now occupies `record_path` for this operation ID.
	Superseded,
}

enum IsolatedRun {
	Completed(Option<V>, CreatedAttempt),
	DiskFull(crate::Failure),
	Superseded,
}
fn persist(path: &Path, value: &V) -> Reply<()> {
	#[cfg(test)]
	tests::space(path).map_err(unwritten)?;
	save(path, value).map_err(unwritten)
}
/// The request does not match the operation the Runner holds.
fn mismatch() -> crate::Failure {
	conflict("The isolated operation does not match this request")
}
/// The record at `path`; a missing one is refused with `missing`.
fn recorded(path: &Path, missing: &str) -> Reply<V> {
	read(path).map_err(|error| {
		if error.kind() == std::io::ErrorKind::NotFound {
			absent(missing)
		} else {
			unavailable()
		}
	})
}
/// `measured` says what the request would use and the limit it meets (ADR 0146).
fn disk_full_err(root: &Path, measured: &str) -> crate::Failure {
	refusal(
		StatusCode::INSUFFICIENT_STORAGE,
		ExecutionPodErrorCode::RunnerDiskFull,
		&format!("the Runner state volume {} {measured}", root.display()),
	)
}
fn chunk_too_large() -> crate::Failure {
	crate::too_large(&format!("an input chunk exceeds {CHUNK_LIMIT} bytes"))
}
/// Identifies a request without its chunk, which is only transport framing.
fn manifest_digest(request: &impl Serialize) -> Reply<String> {
	let mut manifest = serde_json::to_value(request).map_err(|_| bad())?;
	manifest.as_object_mut().ok_or_else(bad)?.remove("chunk");
	Ok(canonical_digest(&manifest))
}
/// Identifies a committed intent. The transport names the Tenant on each send.
fn intent_digest(job: &DocumentJob) -> Reply<String> {
	let mut intent = serde_json::to_value(job).map_err(|_| bad())?;
	let fields = intent.as_object_mut().ok_or_else(bad)?;
	fields.remove("chunk");
	fields.remove("usage_tenant");
	Ok(canonical_digest(&intent))
}
fn valid_digest(s: &str) -> bool {
	s.len() == 64
		&& s.bytes()
			.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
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
/// Settle a record whose writer is confirmed stopped and left no output.
fn settle(record: &mut V, status: &str, error: V) {
	record["status"] = json!(status);
	record["termination_confirmed"] = json!(true);
	record["writer_frozen"] = json!(false);
	record["stdout"] = json!("");
	record["truncated"] = json!(false);
	record["files"] = json!([]);
	record["error"] = error;
	record["completed_at"] = json!(now());
	record["result_digest"] = json!(result_digest(record));
}
/// Keep a record pending: its writer may still run, so it has no result.
fn leave_unconfirmed(record: &mut V) {
	record["termination_confirmed"] = json!(false);
	record["writer_frozen"] = json!(false);
	if let Some(fields) = record.as_object_mut() {
		for key in ["files", "stdout", "result_digest"] {
			fields.remove(key);
		}
	}
}
fn request_cancel(record: &mut V) {
	record["cancel"] = json!(true);
	if matches!(
		record["status"].as_str(),
		Some("awaiting_files" | "verifying" | "running")
	) {
		record["status"] = json!("cancelling");
	}
}
/// The caller has the result, so only its proof is kept.
fn acknowledge(record: &mut V) {
	record["acknowledged"] = json!(true);
	if let Some(fields) = record.as_object_mut() {
		fields.remove("files");
		fields.remove("stdout");
	}
}
fn receipt_with_disk_wait(
	record: &V,
	wait: Option<&crate::controller::IsolatedDiskWait>,
) -> Reply<IsolatedReceipt> {
	let mut reply = receipt(record)?;
	if let Some(wait) = wait {
		match wait {
			crate::controller::IsolatedDiskWait::BeginWork { reason } => {
				reply.disk_wait_reason = Some(reason.clone());
			}
			crate::controller::IsolatedDiskWait::Settling { reason } => {
				if reply.status == "running" {
					reply.status = "finishing".into();
				}
				reply.disk_wait_reason = Some(reason.clone());
			}
		}
	}
	Ok(reply)
}
fn receipt(record: &V) -> Reply<IsolatedReceipt> {
	let journal = record["profile"] == JOURNAL;
	let frozen = record["writer_frozen"] == true;
	let stopped = record["termination_confirmed"] == true;
	let acked = record["acknowledged"] == true;
	// To a caller, the check of the whole input is a part of the run.
	let status = match record["status"].as_str() {
		Some("verifying") => json!("running"),
		_ => record["status"].clone(),
	};
	let mut reply = json!({
		"profile": record["profile"],
		"operation_id": record["operation_id"],
		"status": status,
		"writer_frozen": frozen,
		"termination_confirmed": stopped,
		"acknowledged": acked,
		"error": V::Null,
	});
	if let Some(rd) = record["result_digest"].as_str()
		&& !acked
	{
		if result_digest(record) != rd {
			return Err(mismatch());
		}
		reply["result_digest"] = json!(rd);
		if stopped || (journal && frozen) {
			for key in ["stdout", "truncated", "error"] {
				reply[key] = record[key].clone();
			}
			reply["files"] = record.get("files").cloned().unwrap_or_else(|| json!([]));
		}
	}
	serde_json::from_value(reply).map_err(|_| unavailable())
}
/// Only programs of the image with positional arguments, and the outputs each
/// may leave. Never a command text.
fn document_command(operation: &DocumentOperation) -> Reply<(Vec<String>, Vec<String>)> {
	let python = |script: &str| vec!["python3".to_owned(), "-I".into(), script.into()];
	let encoded = |options| {
		serde_json::to_string(options)
			.ok()
			.filter(|options| options.len() <= 8192)
			.ok_or_else(bad)
	};
	Ok(match operation {
		DocumentOperation::VerifyFold {} => (
			vec![
				"python3".into(),
				"-I".into(),
				"-c".into(),
				include_str!("isolated/verify_fold.py").into(),
				"/references/original".into(),
				"/work".into(),
			],
			vec![],
		),
		DocumentOperation::Extract { mode } => {
			let mut cmd = python("/opt/aidash/extract.py");
			match mode {
				ExtractMode::Action(ExtractAction::All) => {}
				ExtractMode::Action(ExtractAction::Count) => cmd.push("--count".into()),
				ExtractMode::Budget(seconds) => cmd.push(seconds.to_string()),
			}
			(cmd, vec!["extracted.txt".into(), "outline.json".into()])
		}
		DocumentOperation::Render { page, options } => (
			vec![
				SANDBOX_TOOLS.into(),
				"render".into(),
				page.to_string(),
				URL_SAFE_NO_PAD.encode(encoded(options)?),
			],
			vec!["page.png".into()],
		),
		DocumentOperation::RenderOffice {
			page,
			options,
			format,
		} => {
			let format = match format {
				OfficeFormat::Docx => "docx",
				OfficeFormat::Xlsx => "xlsx",
				OfficeFormat::Pptx => "pptx",
			};
			(
				vec![
					"/usr/bin/python3".into(),
					"-I".into(),
					"/opt/aidash/render_office.py".into(),
					"/references/original".into(),
					"/work/document.pdf".into(),
					format.into(),
					page.to_string(),
					encoded(options)?,
				],
				vec!["document.pdf".into()],
			)
		}
		DocumentOperation::Documents { action, output } => {
			let output = output.as_ref();
			let (action, extensions) = match action {
				DocumentAction::Read => ("read", &[".txt"][..]),
				DocumentAction::Create => ("create", &[".docx", ".xlsx", ".pptx", ".pdf"][..]),
			};
			if !extensions.iter().any(|ext| output.ends_with(ext)) {
				return Err(bad());
			}
			// Without this, documents.py accepts only sources below /work.
			let mut cmd = vec!["/usr/bin/env".into(), "AIDASH_ISOLATED_DOCUMENT=1".into()];
			cmd.extend(python("/opt/aidash/documents.py"));
			cmd.extend([action.into(), "/references/original".into(), output.into()]);
			(cmd, vec![output.into()])
		}
	})
}
fn stage_chunk(
	path: &Path,
	offset: u64,
	data: &[u8],
	total_size: u64,
	check_disk: impl FnOnce(u64) -> Reply<()>,
) -> Reply<u64> {
	if data.len() > CHUNK_LIMIT {
		return Err(chunk_too_large());
	}
	if offset > total_size || offset + data.len() as u64 > total_size {
		return Err(bad());
	}
	if let Some(parent) = path.parent() {
		mkdir(parent).map_err(unwritten)?;
	}
	let existing_len = match fs::metadata(path) {
		Ok(meta) => meta.len(),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
		Err(_) => return Err(unavailable()),
	};
	if offset > existing_len {
		return Err(mismatch());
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
			.map_err(unwritten)?;
		f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
		f.write_all(data)
			.and_then(|_| f.sync_all())
			.map_err(unwritten)?;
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
	f.read_exact(&mut prior).map_err(|_| unavailable())?;
	if prior != data[..overlap] {
		return Err(changed());
	}
	if data.len() > overlap {
		check_disk((data.len() - overlap) as u64)?;
		f.write_all(&data[overlap..])
			.and_then(|_| f.sync_all())
			.map_err(unwritten)?;
	}
	Ok(f.metadata().map_err(|_| unavailable())?.len())
}
fn verify_input_digest(path: &Path, expected_size: u64, expected_digest: &str) -> Reply<()> {
	let mut f = File::open(path).map_err(|_| mismatch())?;
	if f.metadata().map_err(|_| unavailable())?.len() != expected_size {
		return Err(mismatch());
	}
	let mut hasher = Sha256::new();
	let copied = std::io::copy(&mut f, &mut hasher).map_err(|_| unavailable())?;
	if copied != expected_size || hex::encode(hasher.finalize()) != expected_digest {
		return Err(mismatch());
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

/// One validated submission of either profile.
struct Submission {
	operation: Uuid,
	/// The Journal session, with the Run and the Runner instance it names.
	session: Option<(Uuid, Uuid, Uuid)>,
	usage_tenant: String,
	digest: String,
	/// Only a document job can be cancelled before it arrives.
	intent: Option<String>,
	input_size: u64,
	input_digest: String,
	chunk: Option<InputChunk>,
	release_on_ack: bool,
	work: Profile,
}

impl Controller {
	pub(crate) fn isolated_root(&self) -> PathBuf {
		self.root.join("isolated")
	}
	fn document_path(&self, op: Uuid) -> Reply<PathBuf> {
		// The previous Runner used the journal root for all operations.
		// Its record cannot establish absence or authorize another writer.
		if self
			.root
			.join(format!("{op}.json"))
			.try_exists()
			.map_err(|_| unavailable())?
		{
			return Err(unavailable());
		}
		Ok(self.isolated_root().join(format!("document-{op}.json")))
	}
	fn isolated_input_path(&self, op: Uuid) -> PathBuf {
		self.isolated_root().join(format!("{op}.input"))
	}
	fn isolated_output_dir(&self, op: Uuid) -> PathBuf {
		self.isolated_root().join(format!("{op}.files"))
	}
	fn isolated_output_journal_dir(&self, op: Uuid) -> PathBuf {
		self.isolated_root().join("outputs").join(op.to_string())
	}
	fn isolated_output_journal_key(op: Uuid, object_id: &str) -> String {
		format!("isolated/outputs/{op}/{object_id}.json")
	}
	fn drop_isolated_files(&self, op: Uuid) {
		let _ = fs::remove_file(self.isolated_input_path(op));
		let output_dir = self.isolated_output_dir(op);
		let journal_dir = self.isolated_output_journal_dir(op);
		if let Some(pg) = &self.postgres_journal {
			let mut ids = std::collections::BTreeSet::new();
			if let Ok(entries) = fs::read_dir(&output_dir) {
				for entry in entries.flatten() {
					if let Some(name) = entry.file_name().to_str() {
						ids.insert(name.to_owned());
					}
				}
			}
			if let Ok(entries) = fs::read_dir(&journal_dir) {
				for entry in entries.flatten() {
					if let Some(name) = entry.file_name().to_str()
						&& let Some(object_id) = name.strip_suffix(".json")
					{
						ids.insert(object_id.to_owned());
					}
				}
			}
			for object_id in ids {
				let key = Self::isolated_output_journal_key(op, &object_id);
				if let Err(err) = pg.delete_relative(&key) {
					tracing::warn!(%err, %key, "failed to delete persisted Document output");
				}
			}
		}
		let _ = fs::remove_dir_all(output_dir);
		let _ = fs::remove_dir_all(journal_dir);
	}
	fn isolated_output_entry_op(key: &str) -> Option<(Uuid, &str)> {
		let rest = key.strip_prefix("isolated/outputs/")?;
		let (op_str, file_name) = rest.split_once('/')?;
		if file_name.is_empty() || file_name.contains('/') || !file_name.ends_with(".json") {
			return None;
		}
		Some((Uuid::parse_str(op_str).ok()?, file_name))
	}
	fn isolated_output_reclaimable(&self, op: Uuid) -> bool {
		for prefix in ["document", "query"] {
			let path = self.isolated_root().join(format!("{prefix}-{op}.json"));
			match path.try_exists() {
				Ok(false) => continue,
				// Fail closed if metadata cannot be read so live outputs are never deleted.
				Err(_) => return false,
				Ok(true) => {
					let Ok(record) = read(&path) else {
						return false;
					};
					let acknowledged = record["acknowledged"] == true;
					let confirmed_cancelled =
						record["status"] == "cancelled" && record["termination_confirmed"] == true;
					if !acknowledged && !confirmed_cancelled {
						return false;
					}
				}
			}
		}
		true
	}
	/// Reclaim persisted `isolated/outputs/{op}/*.json` entries whose operation
	/// is already acknowledged, confirmed-cancelled, or released. Queries
	/// PostgreSQL directly so retries succeed even after local output
	/// directories were removed or the Runner was replaced (ADR 0278).
	///
	/// Database calls run on the blocking pool: this shares a task with lease
	/// expiry supervision, which must still step down while PostgreSQL stalls.
	pub(crate) async fn gc_isolated_outputs(&self) {
		let Some(pg) = &self.postgres_journal else {
			return;
		};
		if pg.fencing_epoch().is_none() {
			return;
		}
		let lister = pg.clone();
		let listed =
			tokio::task::spawn_blocking(move || lister.list_keys_with_prefix("isolated/outputs/"))
				.await
				.unwrap_or_else(|err| Err(std::io::Error::other(err)));
		let keys = match listed {
			Ok(keys) => keys,
			Err(err) => {
				tracing::warn!(%err, "failed to list persisted isolated output keys for GC");
				return;
			}
		};
		for key in keys {
			let Some((op, file_name)) = Self::isolated_output_entry_op(&key) else {
				continue;
			};
			// Held through the deletion so the operation cannot be submitted
			// again under the same key between the decision and the delete.
			let _guard = self.isolated_lock.lock().await;
			if !self.isolated_output_reclaimable(op) {
				continue;
			}
			let deleter = pg.clone();
			let target = key.clone();
			let deleted = tokio::task::spawn_blocking(move || deleter.delete_relative(&target))
				.await
				.unwrap_or_else(|err| Err(std::io::Error::other(err)));
			if let Err(err) = deleted {
				tracing::warn!(%err, %key, "deferred deletion of acknowledged isolated output");
				if pg.fencing_epoch().is_none() {
					return;
				}
				continue;
			}
			let journal_dir = self.isolated_output_journal_dir(op);
			let _ = fs::remove_file(journal_dir.join(file_name));
			let _ = fs::remove_dir(&journal_dir);
		}
	}
	fn check_staging_disk(&self, incoming: u64) -> Reply<()> {
		if incoming == 0 {
			return Ok(());
		}
		let root = self.isolated_root();
		mkdir(&root).map_err(unwritten)?;
		let stat = rustix::fs::statvfs(&root).map_err(|_| unavailable())?;
		let total = u128::from(stat.f_blocks) * u128::from(stat.f_frsize);
		if total == 0 {
			return Err(unavailable());
		}
		let used =
			u128::from(stat.f_blocks.saturating_sub(stat.f_bfree)) * u128::from(stat.f_frsize);
		let available = u128::from(stat.f_bavail) * u128::from(stat.f_frsize);
		let limit_pct = u128::from(
			self.config["disk_limit_percent"]
				.as_u64()
				.unwrap_or(RUNNER_DISK_LIMIT_PERCENT),
		);
		let wanted = used + u128::from(incoming);
		let full = wanted * 100 > limit_pct * total || u128::from(incoming) > available;
		let budget = self.config["staging_bytes"].as_u64();
		if !full && budget.is_none() {
			return Ok(());
		}
		let mut staged = 0_u64;
		let mut largest = 0_u64;
		for entry in fs::read_dir(&root).map_err(|_| unavailable())? {
			let entry = entry.map_err(|_| unavailable())?;
			if entry.path().extension().is_some_and(|ext| ext == "input") {
				let size = match entry.metadata() {
					Ok(meta) => meta.len(),
					Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
					Err(_) => return Err(unavailable()),
				};
				staged = staged.saturating_add(size);
				largest = largest.max(size);
			}
		}
		let projected = staged.saturating_add(incoming);
		if full || budget.is_some_and(|limit| projected > limit) {
			// Keep other uploads' sizes in operator logs, out of Tenant responses.
			let device = fs::metadata(&root).map_err(|_| unavailable())?.dev();
			tracing::warn!(path = %root.display(), device, used = %used, total = %total,
				available = %available, limit_pct = %limit_pct, incoming, staged, largest,
				"document staging refused; check the journal mount and free space");
			let measured = if let Some(limit) = budget.filter(|limit| projected > *limit) {
				format!("would hold {projected} staged bytes (limit {limit})")
			} else {
				let share = wanted * 10_000 / total;
				format!(
					"would be {}.{:02}% used (limit {limit_pct}%) after adding {incoming} bytes, {available} bytes available. Check the journal mount and free space",
					share / 100,
					share % 100
				)
			};
			return Err(disk_full_err(&root, &measured));
		}
		Ok(())
	}
	/// The limits of a job that are not in its types.
	fn check_document(&self, job: &DocumentJob) -> Reply<()> {
		let limits = self.isolated_limits();
		if !valid_digest(&job.input.digest)
			|| job.output_bytes.get() > limits.output_bytes
			|| job.disk_bytes.get() > limits.disk_bytes
		{
			return Err(bad());
		}
		Ok(())
	}
	fn isolated_limits(&self) -> DocumentLimits {
		let limit = |key: &str, default: u32| {
			self.config[key]
				.as_u64()
				.map_or(default, |n| u32::try_from(n).unwrap_or(u32::MAX))
		};
		DocumentLimits {
			output_bytes: limit("output_bytes", 8 << 20),
			disk_bytes: limit("working_bytes", 64 << 20),
		}
	}
	// Called before admission, under exclusive ownership of the journal. A
	// crashed process cannot adopt stdout from the old exec websocket.
	pub(crate) async fn recover_isolated(&self) -> anyhow::Result<()> {
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		let selector = format!("aidash-isolated=true,aidash-instance={instance}");
		for pod in self.kube.list(&selector).await? {
			self.stop_isolated_pod(&pod)
				.await
				.map_err(|cause| anyhow::anyhow!("isolated Pod stop unconfirmed: {cause}"))?;
		}
		anyhow::ensure!(
			!self
				.isolated_stop_pending(None)
				.map_err(|_| anyhow::anyhow!("allocation index unavailable"))?,
			"isolated Pod missing without stop proof"
		);
		let root = self.isolated_root();
		if root.try_exists()? {
			for entry in fs::read_dir(&root)? {
				let path = entry?.path();
				let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
					continue;
				};
				if name.starts_with("script-") && name.ends_with(".json") {
					// Its Pod is gone now, and an example test may run again.
					if read(&path)?["termination_confirmed"] != true {
						crate::journal::remove(&path)?;
					}
					continue;
				}
				if !(name.starts_with("document-") || name.starts_with("query-"))
					|| !name.ends_with(".json")
				{
					continue;
				}
				let operation = {
					let _lock = self.isolated_lock.lock().await;
					if !path.try_exists()? {
						continue;
					}
					let record = read(&path)?;
					if !matches!(
						record["status"].as_str(),
						Some("verifying" | "running" | "cancelling")
					) {
						continue;
					}
					record["operation_id"]
						.as_str()
						.and_then(|s| Uuid::parse_str(s).ok())
				};
				let retired = match operation {
					Some(op) => self.retire_isolated(op).await.is_ok(),
					None => true,
				};
				let _lock = self.isolated_lock.lock().await;
				if !path.try_exists()? {
					continue;
				}
				let mut record = read(&path)?;
				if matches!(
					record["status"].as_str(),
					Some("verifying" | "running" | "cancelling")
				) {
					if !retired {
						record["termination_confirmed"] = json!(false);
					} else {
						if let Some(op) = operation {
							self.drop_isolated_files(op);
						}
						if record["cancel"] == true {
							settle(&mut record, "cancelled", V::Null);
						} else {
							let error = json!("runner restarted before completion");
							settle(&mut record, "failed", error);
						}
					}
					save(&path, &record)?;
				}
			}
		}
		Ok(())
	}
	/// Held while the Pod of an operation is created, and while a stop looks for it.
	pub(crate) fn isolated_start(&self, operation: Uuid) -> Reply<crate::controller::Lock> {
		self.session_lock(format!("isolated:{operation}"))
	}
	/// Whether a stop was recorded for this operation.
	pub(crate) fn isolated_cancelled(&self, operation: Uuid) -> bool {
		["document", "query"].iter().any(|prefix| {
			read(
				&self
					.isolated_root()
					.join(format!("{prefix}-{operation}.json")),
			)
			.is_ok_and(|record| record["cancel"] == true)
		})
	}
	/// Stop the writer of an operation and delete its Pod (unscoped startup cleanup).
	pub(crate) async fn retire_isolated(&self, operation: Uuid) -> Reply<()> {
		self.retire_isolated_for(operation, RetireTarget::default())
			.await
	}
	/// Stop the writer of an operation only after validating submission, attempt,
	/// and Pod UID identity under the same starting fence used to authorize creation.
	pub(crate) async fn retire_isolated_for(
		&self,
		operation: Uuid,
		target: RetireTarget<'_>,
	) -> Reply<()> {
		let name = format!("operation-{operation}");
		let starting = self.isolated_start(operation)?;
		let _starting = starting.lock().await;
		if let Some(active) = target.active {
			let _guard = self.isolated_lock.lock().await;
			self.read_active_for_settlement(active)?;
		}
		let found = self.kube.get(&name).await.map_err(|_| unavailable())?;
		let Some(pod) = found else {
			return if self.isolated_stop_pending(Some(operation))? {
				Err(unavailable())
			} else {
				Ok(())
			};
		};
		let instance = self.index()?.instance.to_string();
		let owner = pod
			.metadata
			.labels
			.as_ref()
			.and_then(|l| l.get("aidash-instance"));
		if owner != Some(&instance) {
			return Err(unavailable());
		}
		if let Some(want_uid) = target.pod_uid
			&& pod.metadata.uid.as_deref() != Some(want_uid)
		{
			return Err(unavailable());
		}
		if let Some(want_attempt) = target.attempt_id {
			let want_attempt = want_attempt.to_string();
			let pod_attempt = pod
				.metadata
				.annotations
				.as_ref()
				.and_then(|notes| notes.get("aidash/attempt"))
				.map(String::as_str);
			if pod_attempt != Some(want_attempt.as_str()) {
				return Err(unavailable());
			}
		}
		if let Some(active) = target.active {
			let pod_sub = pod
				.metadata
				.annotations
				.as_ref()
				.and_then(|notes| notes.get("aidash/submission"))
				.map(String::as_str);
			if pod_sub != active.submission_id.as_deref() {
				return Err(unavailable());
			}
		}
		self.stop_isolated_pod(&pod).await?;
		if self.isolated_stop_pending(Some(operation))? {
			return Err(unavailable());
		}
		Ok(())
	}
	/// Only the node guard, or the loss of the whole Node, proves that a started
	/// container stopped. Without that proof the Pod stays, and a later stop asks
	/// again (ADR 0237).
	async fn stop_isolated_pod(&self, pod: &Pod) -> Reply<()> {
		let name = pod.metadata.name.as_deref().ok_or_else(unavailable)?;
		let area = name.strip_prefix("operation-").ok_or_else(unavailable)?;
		let uid = pod.metadata.uid.as_deref().ok_or_else(unavailable)?;
		// Both containers share the sandbox. When only the staging container
		// started, bind the termination proof to it instead.
		let statuses = pod
			.status
			.as_ref()
			.and_then(|s| s.container_statuses.as_ref());
		let container = ["execution", "stage"].into_iter().find_map(|name| {
			let status = statuses?.iter().find(|c| c.name == name)?;
			let id = status.container_id.as_deref().filter(|id| !id.is_empty())?;
			Some((name, id))
		});
		// The guard forgets a container that is gone. Its proof is kept with the allocation.
		let proven = self.stop_recorded_for(uid);
		// Kubernetes gave the Pod up with its Node, so no writer is left to stop.
		let evidence = json!(pod);
		let gone = crate::allocation::node_lost(&evidence);
		if !proven
			&& !gone && container.is_none()
			&& (evidence["status"]["phase"] == "Running"
				|| crate::allocation::has_start_evidence(&evidence))
		{
			// Wait for an identity the guard can use. Deletion could lose it for good.
			return Err(unavailable());
		}
		if let Some((role, container)) = container
			&& !proven
			&& !gone
		{
			let node = pod
				.spec
				.as_ref()
				.and_then(|s| s.node_name.as_deref())
				.ok_or_else(unavailable)?;
			let container = container
				.strip_prefix("containerd://")
				.ok_or_else(unavailable)?;
			let guard = self.guard_name(node).await?;
			let image = pod
				.spec
				.iter()
				.flat_map(|s| &s.containers)
				.find(|c| c.name == role)
				.and_then(|c| c.image.as_deref())
				.or(self.config["image"].as_str());
			let term = json!({
				"action": "terminate",
				"area_id": area,
				"pod_uid": uid,
				"epoch": 1,
				"image": image,
				"container_id": container,
				"container_name": role,
			});
			if self.guard_call(&guard, &term).await?["termination_confirmed"] != true {
				return Err(unavailable());
			}
		}
		self.dispose(pod, container.is_some() || proven || gone)
			.await
			.map_err(|_| unavailable())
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
	/// Stage a chunk. The last one runs the work and answers its receipt.
	async fn submit_isolated(&self, submission: Submission) -> Reply<IsolatedReceipt> {
		let Submission {
			operation: op,
			session,
			usage_tenant,
			digest,
			intent,
			input_size,
			input_digest,
			chunk,
			release_on_ack,
			work,
		} = submission;
		if usage_tenant.is_empty() || !valid_digest(&input_digest) {
			return Err(bad());
		}
		let chunk = match chunk {
			Some(InputChunk { offset, data }) => {
				let data = STANDARD.decode(data).map_err(|_| bad())?;
				if data.len() > CHUNK_LIMIT {
					return Err(chunk_too_large());
				}
				if offset > input_size || offset + data.len() as u64 > input_size {
					return Err(bad());
				}
				Some((offset, data))
			}
			None => None,
		};
		let sid = session.map(|(session, ..)| session);

		let root = self.isolated_root();
		let (prefix, profile) = if sid.is_some() {
			("query", JOURNAL)
		} else {
			("document", DOCUMENT)
		};
		let record_path = if sid.is_none() {
			self.document_path(op)?
		} else {
			root.join(format!("{prefix}-{op}.json"))
		};
		let input_path = self.isolated_input_path(op);

		let submission_id = {
			let session_lock = match sid {
				Some(session_id) => Some(self.session_lock(format!("journal-{session_id}"))?),
				None => None,
			};
			let _session_guard = match &session_lock {
				Some(lock) => Some(lock.lock().await),
				None => None,
			};
			if let Some((session_id, run_id, instance)) = session {
				let session_path = root.join(format!("session-{session_id}.json"));
				let binding = recorded(&session_path, ABSENT_SESSION)?;
				let current_instance = self.index()?.instance;
				if binding["run_id"] != run_id.to_string()
					|| binding["instance"] != current_instance.to_string()
					|| instance != current_instance
					|| binding["closed"] == true
				{
					return Err(mismatch());
				}
			}
			let _guard = self.isolated_lock.lock().await;
			let mut record = if record_path.try_exists().map_err(|_| unavailable())? {
				let saved = read(&record_path).map_err(|_| unavailable())?;
				if let Some(refused) = saved["refused_intent"].as_str() {
					if intent.as_deref() != Some(refused) {
						return Err(mismatch());
					}
					return receipt(&saved);
				}
				if saved["profile"] != profile
					|| saved["session_id"].as_str() != sid.map(|s| s.to_string()).as_deref()
					|| saved["digest"] != digest
				{
					return Err(mismatch());
				}
				saved
			} else {
				// A request without a chunk only reads the receipt of earlier work.
				let Some((offset, _)) = &chunk else {
					return Err(absent("unknown isolated operation"));
				};
				if !self.config["node_guard"].is_object() || !self.admitted() {
					return Err(unavailable());
				}
				if *offset != 0 {
					return Err(bad());
				}
				if sid.is_none() {
					self.check_staging_disk(input_size)?;
				}
				let initial = json!({
					"profile": profile,
					"operation_id": op.to_string(),
					"submission_id": Uuid::new_v4().to_string(),
					"pod_name": format!("operation-{op}"),
					"session_id": sid.map(|s| s.to_string()),
					"usage_tenant": usage_tenant,
					"digest": digest,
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
			if chunk.is_some()
				&& let Some(wait) = self.disk_wait_for(op, &record)
			{
				let reason = match wait {
					crate::controller::IsolatedDiskWait::BeginWork { reason }
					| crate::controller::IsolatedDiskWait::Settling { reason } => reason,
				};
				return Err(refusal(
					StatusCode::INSUFFICIENT_STORAGE,
					ExecutionPodErrorCode::RunnerDiskFull,
					&reason,
				));
			}
			if record["status"] == "awaiting_files"
				&& let Some((offset, data)) = chunk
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
				let wait = self.disk_wait_for(op, &record);
				return receipt_with_disk_wait(&record, wait.as_ref());
			}
			record["submission_id"].as_str().map(str::to_owned)
		};

		#[cfg(test)]
		tests::pause(Pause::Verify, op).await;

		let verify_path = input_path.clone();
		let verified = tokio::task::spawn_blocking(move || {
			verify_input_digest(&verify_path, input_size, &input_digest)
		})
		.await
		.map_err(|_| unavailable())?;

		let active = ActiveIsolatedRecord {
			path: record_path.clone(),
			submission_id,
			digest: digest.clone(),
		};
		let origin = Origin {
			tenant: usage_tenant,
			digest,
		};
		let refused = match self.begin_work(op, &active, &verified).await {
			Err(full) if *full.code() == ExecutionPodErrorCode::RunnerDiskFull => {
				self.set_disk_wait(
					op,
					active.submission_id.as_deref(),
					crate::controller::IsolatedDiskWait::BeginWork {
						reason: full.message().to_owned(),
					},
				);
				let controller = self.clone();
				let bg_active = active.clone();
				tokio::spawn(async move {
					loop {
						sleep(SPACE_RETRY).await;
						match controller.begin_work(op, &bg_active, &verified).await {
							Err(still_full)
								if *still_full.code() == ExecutionPodErrorCode::RunnerDiskFull =>
							{
								controller.set_disk_wait(
									op,
									bg_active.submission_id.as_deref(),
									crate::controller::IsolatedDiskWait::BeginWork {
										reason: still_full.message().to_owned(),
									},
								);
							}
							Ok(Some(_)) | Err(_) => {
								controller.clear_disk_wait(op, bg_active.submission_id.as_deref());
								return;
							}
							Ok(None) => {
								controller.clear_disk_wait(op, bg_active.submission_id.as_deref());
								break;
							}
						}
					}
					controller
						.run_and_settle_in_background(op, sid, bg_active, work, origin)
						.await;
				});
				return Err(full);
			}
			begun => begun?,
		};
		if let Some(receipt) = refused {
			return Ok(receipt);
		}

		let (outcome, attempt) = match self
			.run_isolated_ephemeral(op, work.clone(), origin.clone(), &active)
			.await
		{
			IsolatedRun::DiskFull(full) => {
				self.set_disk_wait(
					op,
					active.submission_id.as_deref(),
					crate::controller::IsolatedDiskWait::BeginWork {
						reason: full.message().to_owned(),
					},
				);
				let controller = self.clone();
				let bg_active = active.clone();
				tokio::spawn(async move {
					sleep(SPACE_RETRY).await;
					controller
						.run_and_settle_in_background(op, sid, bg_active, work, origin)
						.await;
				});
				return Err(full);
			}
			IsolatedRun::Superseded => match self.active_record_state(&active).await {
				ActiveRecordState::NeedsCancelSettlement => (None, CreatedAttempt::default()),
				ActiveRecordState::Superseded => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					return Err(conflict("the isolated operation was superseded"));
				}
				ActiveRecordState::Inactive | ActiveRecordState::Active => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					let _guard = self.isolated_lock.lock().await;
					let record = self.read_active_for_settlement(&active)?;
					return receipt(&record);
				}
			},
			IsolatedRun::Completed(outcome, attempt) => (outcome, attempt),
		};
		match self
			.settle_work(op, sid, &active, &attempt, outcome.as_ref())
			.await
		{
			Err(full) if *full.code() == ExecutionPodErrorCode::RunnerDiskFull => {
				self.set_disk_wait(
					op,
					active.submission_id.as_deref(),
					crate::controller::IsolatedDiskWait::Settling {
						reason: full.message().to_owned(),
					},
				);
				let controller = self.clone();
				let bg_active = active.clone();
				tokio::spawn(async move {
					sleep(SPACE_RETRY).await;
					controller
						.settle_in_background(op, sid, &bg_active, &attempt, outcome.as_ref())
						.await;
				});
				Err(full)
			}
			settled => settled,
		}
	}
	fn set_disk_wait(
		&self,
		op: Uuid,
		submission_id: Option<&str>,
		wait: crate::controller::IsolatedDiskWait,
	) {
		let mut map = self.isolated_disk_wait.lock().unwrap();
		if let Some(existing) = map.get(&op)
			&& existing.submission_id.as_deref() != submission_id
		{
			return;
		}
		map.insert(
			op,
			crate::controller::ScopedDiskWait {
				submission_id: submission_id.map(str::to_owned),
				wait,
			},
		);
	}
	fn clear_disk_wait(&self, op: Uuid, submission_id: Option<&str>) {
		let mut map = self.isolated_disk_wait.lock().unwrap();
		if map
			.get(&op)
			.is_some_and(|entry| entry.submission_id.as_deref() == submission_id)
		{
			map.remove(&op);
		}
	}
	fn disk_wait_for(&self, op: Uuid, record: &V) -> Option<crate::controller::IsolatedDiskWait> {
		let map = self.isolated_disk_wait.lock().unwrap();
		let entry = map.get(&op)?;
		if entry.submission_id.as_deref() == record["submission_id"].as_str() {
			Some(entry.wait.clone())
		} else {
			None
		}
	}
	fn matches_active(record: &V, active: &ActiveIsolatedRecord) -> bool {
		record["digest"].as_str() == Some(active.digest.as_str())
			&& record["submission_id"].as_str() == active.submission_id.as_deref()
	}
	fn read_active_for_settlement(&self, active: &ActiveIsolatedRecord) -> Reply<V> {
		let record = recorded(&active.path, ABSENT_JOB)?;
		if !Self::matches_active(&record, active) {
			return Err(conflict("the isolated operation was superseded"));
		}
		Ok(record)
	}
	async fn active_record_state(&self, active: &ActiveIsolatedRecord) -> ActiveRecordState {
		let _guard = self.isolated_lock.lock().await;
		let Ok(record) = read(&active.path) else {
			return ActiveRecordState::Inactive;
		};
		if !Self::matches_active(&record, active) {
			return ActiveRecordState::Superseded;
		}
		if record["acknowledged"] == true {
			return ActiveRecordState::Inactive;
		}
		if record["cancel"] == true {
			if record["status"] == "cancelled" && record["termination_confirmed"] == true {
				return ActiveRecordState::Inactive;
			}
			return ActiveRecordState::NeedsCancelSettlement;
		}
		if record["status"] == "running" {
			ActiveRecordState::Active
		} else {
			ActiveRecordState::Inactive
		}
	}
	pub(crate) async fn isolated_record_still_active(&self, active: &ActiveIsolatedRecord) -> bool {
		matches!(
			self.active_record_state(active).await,
			ActiveRecordState::Active
		)
	}
	async fn settle_in_background(
		&self,
		op: Uuid,
		sid: Option<Uuid>,
		active: &ActiveIsolatedRecord,
		attempt: &CreatedAttempt,
		outcome: Option<&V>,
	) {
		loop {
			match self.settle_work(op, sid, active, attempt, outcome).await {
				Err(still_full) if *still_full.code() == ExecutionPodErrorCode::RunnerDiskFull => {
					self.set_disk_wait(
						op,
						active.submission_id.as_deref(),
						crate::controller::IsolatedDiskWait::Settling {
							reason: still_full.message().to_owned(),
						},
					);
					sleep(SPACE_RETRY).await;
				}
				_ => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					break;
				}
			}
		}
	}
	async fn run_and_settle_in_background(
		&self,
		op: Uuid,
		sid: Option<Uuid>,
		active: ActiveIsolatedRecord,
		work: Profile,
		origin: Origin,
	) {
		let (outcome, attempt) = loop {
			match self.active_record_state(&active).await {
				ActiveRecordState::Inactive | ActiveRecordState::Superseded => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					return;
				}
				ActiveRecordState::NeedsCancelSettlement => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					break (None, CreatedAttempt::default());
				}
				ActiveRecordState::Active => {}
			}
			match self
				.run_isolated_ephemeral(op, work.clone(), origin.clone(), &active)
				.await
			{
				IsolatedRun::DiskFull(still_full) => {
					if matches!(
						self.active_record_state(&active).await,
						ActiveRecordState::Active | ActiveRecordState::NeedsCancelSettlement
					) {
						self.set_disk_wait(
							op,
							active.submission_id.as_deref(),
							crate::controller::IsolatedDiskWait::BeginWork {
								reason: still_full.message().to_owned(),
							},
						);
					}
					sleep(SPACE_RETRY).await;
				}
				IsolatedRun::Superseded => match self.active_record_state(&active).await {
					ActiveRecordState::NeedsCancelSettlement => {
						self.clear_disk_wait(op, active.submission_id.as_deref());
						break (None, CreatedAttempt::default());
					}
					ActiveRecordState::Inactive
					| ActiveRecordState::Superseded
					| ActiveRecordState::Active => {
						self.clear_disk_wait(op, active.submission_id.as_deref());
						return;
					}
				},
				IsolatedRun::Completed(outcome, attempt) => {
					self.clear_disk_wait(op, active.submission_id.as_deref());
					break (outcome, attempt);
				}
			}
		};
		self.settle_in_background(op, sid, &active, &attempt, outcome.as_ref())
			.await;
	}
	async fn run_isolated_ephemeral(
		&self,
		op: Uuid,
		work: Profile,
		origin: Origin,
		active: &ActiveIsolatedRecord,
	) -> IsolatedRun {
		let mut attempt = CreatedAttempt::default();
		match self
			.ephemeral(op, work, Some(origin), Some(active), Some(&mut attempt))
			.await
		{
			Ok(value) => IsolatedRun::Completed(Some(value), attempt),
			Err(failure) => {
				if failure.downcast_ref::<IsolatedRecordInactive>().is_some() {
					return IsolatedRun::Superseded;
				}
				if let Some(full) =
					failure.downcast_ref::<crate::allocation::CreateIntentDiskFull>()
				{
					return IsolatedRun::DiskFull(refusal(
						StatusCode::INSUFFICIENT_STORAGE,
						ExecutionPodErrorCode::RunnerDiskFull,
						&full.0,
					));
				}
				let error = match failure.downcast_ref::<DocumentFailure>() {
					Some(cause) => json!({"code": cause.code, "message": cause.message}),
					None => json!({
						"code": "SANDBOX_FAILED",
						"message": "The isolated sandbox did not complete the operation",
					}),
				};
				let retired = match self
					.retire_isolated_for(
						op,
						RetireTarget {
							active: Some(active),
							attempt_id: attempt.attempt_id,
							pod_uid: attempt.pod_uid.as_deref(),
						},
					)
					.await
				{
					Ok(()) => true,
					Err(err)
						if matches!(
							err.code(),
							ExecutionPodErrorCode::OperationConflict
								| ExecutionPodErrorCode::OperationNotFound
						) =>
					{
						return IsolatedRun::Superseded;
					}
					Err(_) => false,
				};
				if retired {
					IsolatedRun::Completed(
						Some(json!({
							"status": "failed",
							"stdout": "",
							"truncated": false,
							"writer_frozen": false,
							"termination_confirmed": true,
							"files": [],
							"error": error,
						})),
						attempt,
					)
				} else {
					IsolatedRun::Completed(None, attempt)
				}
			}
		}
	}
	/// Record that the work of a verified input begins, or answer the receipt of
	/// an operation that must not run.
	async fn begin_work(
		&self,
		op: Uuid,
		active: &ActiveIsolatedRecord,
		verified: &Reply<()>,
	) -> Reply<Option<IsolatedReceipt>> {
		let record_path = &active.path;
		let _guard = self.isolated_lock.lock().await;
		let mut record = read(record_path).map_err(|_| unavailable())?;
		if record["digest"].as_str() != Some(active.digest.as_str())
			|| record["submission_id"].as_str() != active.submission_id.as_deref()
		{
			return Err(conflict("the isolated operation was superseded"));
		}
		if record["cancel"] == true {
			if record["status"] == "cancelled" && record["termination_confirmed"] == true {
				return receipt(&record).map(Some);
			}
			self.drop_isolated_files(op);
			settle(&mut record, "cancelled", V::Null);
			persist(record_path, &record)?;
			return receipt(&record).map(Some);
		}
		if let Err(err) = verified {
			record["cancel"] = json!(true);
			settle(&mut record, "cancelled", V::Null);
			persist(record_path, &record)?;
			self.drop_isolated_files(op);
			return Err(err.clone());
		}
		if record["status"] != "verifying" {
			return receipt(&record).map(Some);
		}
		record["status"] = json!("running");
		persist(record_path, &record)?;
		Ok(None)
	}
	/// Publish what the work left, or the cancellation that came first.
	async fn settle_work(
		&self,
		op: Uuid,
		sid: Option<Uuid>,
		active: &ActiveIsolatedRecord,
		attempt: &CreatedAttempt,
		outcome: Option<&V>,
	) -> Reply<IsolatedReceipt> {
		let record_path = &active.path;
		let cancelled_in_flight = {
			let _guard = self.isolated_lock.lock().await;
			self.read_active_for_settlement(active)?["cancel"] == true
		};
		#[cfg(test)]
		if cancelled_in_flight {
			tests::pause(Pause::CancelRetire, op).await;
		}
		let cancel_retired = if cancelled_in_flight {
			match self
				.retire_isolated_for(
					op,
					RetireTarget {
						active: Some(active),
						attempt_id: attempt.attempt_id,
						pod_uid: attempt.pod_uid.as_deref(),
					},
				)
				.await
			{
				Ok(()) => true,
				Err(err)
					if matches!(
						err.code(),
						ExecutionPodErrorCode::OperationConflict
							| ExecutionPodErrorCode::OperationNotFound
					) =>
				{
					return Err(err);
				}
				Err(_) => false,
			}
		} else {
			false
		};
		#[cfg(test)]
		tests::pause(Pause::Settle, op).await;
		let _guard = self.isolated_lock.lock().await;
		let mut current = self.read_active_for_settlement(active)?;
		// Fence publication: if cancel won while the worker was executing,
		// discard outputs and never publish a late successful artifact.
		// Preserve an already confirmed terminal cancellation unchanged, and
		// never claim termination_confirmed or delete staged files until retirement succeeds.
		if current["cancel"] == true {
			if current["status"] == "cancelled" && current["termination_confirmed"] == true {
				// This worker may have copied outputs after the cancellation.
				self.drop_isolated_files(op);
				return receipt(&current);
			}
			if cancel_retired {
				self.drop_isolated_files(op);
				settle(&mut current, "cancelled", V::Null);
			} else {
				leave_unconfirmed(&mut current);
				current["status"] = json!("cancelling");
			}
			persist(record_path, &current)?;
			return receipt(&current);
		}
		let Some(outcome) = outcome else {
			// Execution failed and retirement could not be confirmed: keep pending/unconfirmed
			// and preserve staged files until retirement succeeds.
			leave_unconfirmed(&mut current);
			persist(record_path, &current)?;
			return receipt(&current);
		};
		self.save_outputs(op, &outcome["outputs"])?;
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
		persist(record_path, &current)?;
		let _ = fs::remove_file(self.isolated_input_path(op));
		if let Some(session_id) = sid {
			let sp = self
				.isolated_root()
				.join(format!("session-{session_id}.json"));
			if let Ok(mut sess) = read(&sp) {
				sess["completed_at"] = current["completed_at"].clone();
				let _ = persist(&sp, &sess);
			}
		}
		receipt(&current)
	}
	/// Keep the output bytes of a stopped operation until its acknowledgement.
	fn save_outputs(&self, op: Uuid, outputs: &V) -> Reply<()> {
		let Some(outputs) = outputs.as_object() else {
			return Ok(());
		};
		let dir = self.isolated_output_dir(op);
		for (object, data) in outputs {
			let Some(b64) = data.as_str() else {
				return Err(unavailable());
			};
			let decoded = STANDARD.decode(b64).map_err(|_| unavailable())?;
			if let Some(pg) = &self.postgres_journal {
				// Persist output bytes in PostgreSQL before advertising a
				// durable completion receipt so failover/rollout retains them
				// without a journal PVC (ADR 0278).
				let key = Self::isolated_output_journal_key(op, object);
				pg.put_relative(&key, &json!({ "data": b64 }))
					.map_err(unwritten)?;
			}
			mkdir(&dir)
				.and_then(|()| {
					#[cfg(test)]
					tests::space(&dir)?;
					fs::write(dir.join(object), decoded)
				})
				.map_err(unwritten)?;
		}
		Ok(())
	}
}

#[async_trait::async_trait]
impl IsolatedControl for Controller {
	async fn create_session(&self, request: CreateJournalSession) -> Reply<JournalSession> {
		if !self.admitted() || !self.config["node_guard"].is_object() {
			return Err(unavailable());
		}
		let session = JournalSession {
			session_id: Uuid::new_v4(),
			run_id: request.run_id,
			instance: self.index()?.instance,
		};
		let path = format!("session-{}.json", session.session_id);
		persist(&self.isolated_root().join(path), &json!(session))?;
		Ok(session)
	}

	async fn session(&self, session: Uuid) -> Reply<JournalSessionState> {
		let path = self.isolated_root().join(format!("session-{session}.json"));
		let binding = recorded(&path, ABSENT_SESSION)?;
		let instance = self.index()?.instance.to_string();
		Ok(JournalSessionState {
			session_id: session,
			live: binding["closed"] != true && binding["instance"] == instance,
		})
	}

	async fn query(&self, session: Uuid, request: JournalQuery) -> Reply<IsolatedReceipt> {
		let seconds = u64::from(request.seconds.get());
		if seconds > 600 || request.code.len() > 65536 {
			return Err(bad());
		}
		self.submit_isolated(Submission {
			operation: request.operation_id,
			session: Some((session, request.run_id, request.instance)),
			digest: manifest_digest(&request)?,
			intent: None,
			input_size: request.input.size,
			input_digest: request.input.digest,
			chunk: request.chunk,
			usage_tenant: request.usage_tenant,
			release_on_ack: false,
			work: Profile::Query {
				code: request.code,
				input_path: self.isolated_input_path(request.operation_id),
				seconds,
			},
		})
		.await
	}

	async fn acknowledge_query(
		&self,
		session: Uuid,
		ack: JournalAck,
	) -> Reply<IsolatedAcknowledged> {
		let op = ack.operation_id;
		let _guard = self.isolated_lock.lock().await;
		let path = self.isolated_root().join(format!("query-{op}.json"));
		let mut record = recorded(&path, "unknown Journal query")?;
		if record["session_id"] != session.to_string()
			|| record["writer_frozen"] != true
			|| record["result_digest"] != ack.result_digest
		{
			return Err(mismatch());
		}
		receipt(&record)?;
		acknowledge(&mut record);
		persist(&path, &record)?;
		self.drop_isolated_files(op);
		Ok(IsolatedAcknowledged { acknowledged: true })
	}

	async fn stop_session(
		&self,
		session: Uuid,
		request: StopJournalSession,
	) -> Reply<JournalStopped> {
		let root = self.isolated_root();
		let lock = self.session_lock(format!("journal-{session}"))?;
		let path = root.join(format!("session-{session}.json"));
		let active_query = {
			let _session_guard = lock.lock().await;
			let _isolated_guard = self.isolated_lock.lock().await;
			let mut binding = recorded(&path, ABSENT_SESSION)?;
			let current_instance = self.index()?.instance;
			if binding["run_id"] != request.run_id.to_string()
				|| binding["instance"] != current_instance.to_string()
				|| request.instance != current_instance
			{
				return Err(mismatch());
			}
			binding["closed"] = json!(true);
			persist(&path, &binding)?;
			let active_op = binding["operation_id"]
				.as_str()
				.and_then(|s| Uuid::parse_str(s).ok());
			if let Some(op) = active_op {
				let qpath = root.join(format!("query-{op}.json"));
				if let Ok(mut q) = read(&qpath) {
					let active = ActiveIsolatedRecord {
						path: qpath.clone(),
						submission_id: q["submission_id"].as_str().map(str::to_owned),
						digest: q["digest"].as_str().unwrap_or_default().to_owned(),
					};
					request_cancel(&mut q);
					persist(&qpath, &q)?;
					Some((op, active))
				} else {
					None
				}
			} else {
				None
			}
		};
		// Retire outside session_lock and isolated_lock so in-flight
		// queries or other stops cannot deadlock or block for 600s.
		if let Some((op, ref active)) = active_query {
			match self
				.retire_isolated_for(
					op,
					RetireTarget {
						active: Some(active),
						attempt_id: None,
						pod_uid: None,
					},
				)
				.await
			{
				Ok(()) => {}
				Err(err)
					if matches!(
						err.code(),
						ExecutionPodErrorCode::OperationConflict
							| ExecutionPodErrorCode::OperationNotFound
					) => {}
				Err(_) => {
					return Ok(JournalStopped {
						termination_confirmed: false,
					});
				}
			}
		}
		let _session_guard = lock.lock().await;
		let _isolated_guard = self.isolated_lock.lock().await;
		if let Some((op, ref active)) = active_query
			&& let Ok(mut q) = read(&active.path)
			&& Self::matches_active(&q, active)
		{
			q["termination_confirmed"] = json!(true);
			if q["status"] == "cancelling" {
				q["status"] = json!("cancelled");
			}
			q["acknowledged"] = json!(true);
			q["completed_at"] = json!(now());
			persist(&active.path, &q)?;
			self.drop_isolated_files(op);
		}
		let mut binding = read(&path).map_err(|_| unavailable())?;
		binding["termination_confirmed"] = json!(true);
		binding["completed_at"] = json!(now());
		persist(&path, &binding)?;
		Ok(JournalStopped {
			termination_confirmed: true,
		})
	}

	async fn document_limits(&self) -> Reply<DocumentLimits> {
		Ok(self.isolated_limits())
	}

	async fn submit_document(&self, job: DocumentJob) -> Reply<IsolatedReceipt> {
		self.check_document(&job)?;
		let (args, outputs) = document_command(&job.operation)?;
		let op = job.operation_id;
		self.submit_isolated(Submission {
			operation: op,
			session: None,
			digest: manifest_digest(&job)?,
			intent: Some(intent_digest(&job)?),
			input_size: job.input.size,
			input_digest: job.input.digest,
			chunk: job.chunk,
			usage_tenant: job.usage_tenant,
			release_on_ack: job.release_on_ack,
			work: Profile::Document {
				input_path: self.isolated_input_path(op),
				input_size: job.input.size,
				args,
				outputs,
				output_bytes: job.output_bytes.get().into(),
				disk_bytes: job.disk_bytes.get().into(),
				seconds: job.seconds.get().into(),
			},
		})
		.await
	}

	async fn document(&self, operation: Uuid) -> Reply<IsolatedReceipt> {
		let _guard = self.isolated_lock.lock().await;
		let record = recorded(&self.document_path(operation)?, ABSENT_JOB)?;
		let wait = self.disk_wait_for(operation, &record);
		receipt_with_disk_wait(&record, wait.as_ref())
	}

	async fn cancel_document(
		&self,
		op: Uuid,
		intent: Option<CancelDocumentJob>,
	) -> Reply<IsolatedReceipt> {
		let intent = match intent {
			Some(CancelDocumentJob { instance, job }) => {
				if job.operation_id != op {
					return Err(bad());
				}
				// The limits of a new job do not apply: they may have shrunk since
				// this one was sent, and it must still be possible to end it.
				if !valid_digest(&job.input.digest) {
					return Err(bad());
				}
				document_command(&job.operation)?;
				Some((instance, intent_digest(&job)?, job.release_on_ack))
			}
			None => None,
		};
		let path = self.document_path(op)?;
		let active = {
			let _guard = self.isolated_lock.lock().await;
			let current_instance = self.index()?.instance;
			if !path.try_exists().map_err(|_| unavailable())? {
				// Another instance has another journal, whose silence proves
				// nothing, so its cancellation stays absent.
				let Some((_, refused, release_on_ack)) =
					intent.filter(|(instance, ..)| *instance == current_instance)
				else {
					return Err(absent(ABSENT_JOB));
				};
				let mut record = json!({
					"profile": DOCUMENT,
					"operation_id": op.to_string(),
					"pod_name": format!("operation-{op}"),
					"digest": refused,
					"refused_intent": refused,
					"release_on_ack": release_on_ack,
					"cancel": true,
					"acknowledged": false,
				});
				settle(&mut record, "cancelled", V::Null);
				persist(&path, &record)?;
				return receipt(&record);
			}
			let mut record = recorded(&path, ABSENT_JOB)?;
			if let Some(refused) = record["refused_intent"].as_str() {
				if let Some((instance, wanted, _)) = &intent {
					if *instance != current_instance {
						return Err(absent(ABSENT_JOB));
					}
					if wanted != refused {
						return Err(mismatch());
					}
				}
				return receipt(&record);
			}
			if record["status"] == "cancelled" && record["termination_confirmed"] == true {
				return receipt(&record);
			}
			let active = ActiveIsolatedRecord {
				path: path.clone(),
				submission_id: record["submission_id"].as_str().map(str::to_owned),
				digest: record["digest"].as_str().unwrap_or_default().to_owned(),
			};
			request_cancel(&mut record);
			persist(&path, &record)?;
			active
		};
		#[cfg(test)]
		tests::pause(Pause::CancelDocumentRetire, op).await;
		// Retire outside isolated_lock so in-flight workers cannot deadlock,
		// scoped to the exact submission identity captured above.
		self.retire_isolated_for(
			op,
			RetireTarget {
				active: Some(&active),
				attempt_id: None,
				pod_uid: None,
			},
		)
		.await?;
		let _guard = self.isolated_lock.lock().await;
		let mut record = self.read_active_for_settlement(&active)?;
		if record["status"] == "cancelled" && record["termination_confirmed"] == true {
			self.clear_disk_wait(op, active.submission_id.as_deref());
			return receipt(&record);
		}
		self.drop_isolated_files(op);
		settle(&mut record, "cancelled", V::Null);
		persist(&path, &record)?;
		self.clear_disk_wait(op, active.submission_id.as_deref());
		receipt(&record)
	}

	async fn acknowledge_document(
		&self,
		op: Uuid,
		ack: DocumentAck,
	) -> Reply<IsolatedAcknowledged> {
		let path = self.document_path(op)?;
		let _guard = self.isolated_lock.lock().await;
		let mut record = recorded(&path, ABSENT_JOB)?;
		if !receipt(&record)?.termination_confirmed || record["result_digest"] != ack.result_digest
		{
			return Err(mismatch());
		}
		let submission_id = record["submission_id"].as_str().map(str::to_owned);
		self.drop_isolated_files(op);
		if record["release_on_ack"] == true {
			let _ = crate::journal::remove(&path);
		} else {
			acknowledge(&mut record);
			persist(&path, &record)?;
		}
		self.clear_disk_wait(op, submission_id.as_deref());
		Ok(IsolatedAcknowledged { acknowledged: true })
	}

	async fn document_output(
		&self,
		op: Uuid,
		file: OutputName,
		offset: u64,
	) -> Reply<DocumentChunk> {
		let _guard = self.isolated_lock.lock().await;
		let record = recorded(&self.document_path(op)?, ABSENT_JOB)?;
		let current = receipt(&record)?;
		if !current.termination_confirmed || record["result_digest"].is_null() {
			return Err(mismatch());
		}
		let output = current
			.files
			.unwrap_or_default()
			.into_iter()
			.find(|output| output.path == file)
			.ok_or_else(|| conflict("the Document job wrote no such output"))?;
		if offset > output.size {
			return Err(bad());
		}
		let local_path = self.isolated_output_dir(op).join(&output.object_id);
		let buf = match File::open(&local_path) {
			Ok(mut f) => {
				f.seek(SeekFrom::Start(offset)).map_err(|_| unavailable())?;
				let mut buf = Vec::new();
				f.take(CHUNK_LIMIT as u64)
					.read_to_end(&mut buf)
					.map_err(|_| unavailable())?;
				buf
			}
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
				// After failover or rolling replacement, read the hydrated
				// PostgreSQL-persisted output bundle instead of failing.
				let journal_path = self
					.isolated_output_journal_dir(op)
					.join(format!("{}.json", output.object_id));
				let entry = recorded(&journal_path, ABSENT_JOB)?;
				let b64 = entry["data"].as_str().ok_or_else(unavailable)?;
				let bytes = STANDARD.decode(b64).map_err(|_| unavailable())?;
				let start = usize::try_from(offset).map_err(|_| bad())?;
				if start > bytes.len() {
					return Err(bad());
				}
				let end = start.saturating_add(CHUNK_LIMIT).min(bytes.len());
				bytes[start..end].to_vec()
			}
			Err(_) => return Err(unavailable()),
		};
		Ok(DocumentChunk {
			data: STANDARD.encode(&buf),
			offset,
			size: output.size,
			digest: output.digest,
		})
	}
}

#[cfg(test)]
mod tests;
