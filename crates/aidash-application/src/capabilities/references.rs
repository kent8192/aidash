//! Upload, immutable mounts, parser dispatch and receipt recovery share current authority.
use crate::{
	Error, Result,
	capabilities::{extraction, multipart::SNIFF_BYTES},
	ports::{
		capabilities::{
			execution_pod::ExecutionPodErrorCode,
			references::{ReferenceRepository, ReferenceScope, StagedText},
		},
		uploads::{UploadBytes, UploadedFile},
	},
};
use aidash_domain::{
	capabilities::{
		ReferenceAttachment,
		operations::{FileScope, MountedFile as FileEntry},
		records::Record,
		references::{
			EXTRACTION_SUFFIX, REFERENCE_SET_ROOT,
			lifecycle::{
				self, Added, FromUpload, Readability, Reference, Upload, finish_extraction,
			},
		},
	},
	registry::AgentConfig,
};
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;
/// Loads a Reference record. Only a write needs the row exclusively. A read
/// stays shared so a person opening a file never waits for a step that holds a
/// copy of it, and a step never waits on its own outer transaction.
async fn load(scope: &mut dyn ReferenceScope, id: Uuid, shared: bool) -> Result<Record> {
	if shared {
		scope
			.load_many(&[id])
			.await?
			.into_iter()
			.next()
			.ok_or_else(|| Error::NotFound("resource unavailable".into()))
	} else {
		scope.load(id).await
	}
}
fn unusable(record: &Record) -> bool {
	matches!(record.state.as_str(), "revoked" | "expired")
}
pub async fn get(scope: &mut dyn ReferenceScope, id: Uuid, action: &str) -> Result<Record> {
	let record = load(scope, id, action == "reference.read").await?;
	if record.owner != scope.principal() || unusable(&record) {
		return Err(Error::NotFound("reference unavailable".into()));
	}
	scope
		.require(id, &record.owner, action)
		.await
		.map_err(|_| Error::NotFound("reference unavailable".into()))?;
	Ok(record)
}
/// The record of a Reference its caller may revoke. Unlike `get`, this does not
/// require the caller to be the uploader: the Tenant's policy decides who holds
/// `reference.delete` on it (#826), so a file stays stoppable after its uploader
/// leaves. Anyone the policy refuses gets the same `NotFound` as for a missing
/// file, so they cannot learn that it exists. Reading stays with the uploader.
async fn revocable(scope: &mut dyn ReferenceScope, id: Uuid, shared: bool) -> Result<Record> {
	let record = load(scope, id, shared).await?;
	if unusable(&record) {
		return Err(Error::NotFound("reference unavailable".into()));
	}
	scope
		.require(id, &record.owner, "reference.delete")
		.await
		.map_err(|_| Error::NotFound("reference unavailable".into()))?;
	Ok(record)
}
/// What a person about to revoke needs to know: the revision to send back and
/// the state. It is the record, so the caller must pick those fields; it never
/// carries content, and it needs `reference.delete`, not `reference.read`.
pub async fn revocation(scope: &mut dyn ReferenceScope, id: Uuid) -> Result<Record> {
	revocable(scope, id, true).await
}
pub async fn inspect(scope: &mut dyn ReferenceScope, id: Uuid) -> Result<Reference> {
	Ok(lifecycle::view(&get(scope, id, "reference.read").await?)?)
}
/// The bytes one read of an upload asks for after its first.
const EXAMINED_PART: u64 = 4 << 20;

/// What a finished upload's bytes say about it.
pub struct Examined {
	digest: String,
	media_type: &'static str,
	readability: Readability,
}

/// How the file with these bytes is read, decided from its parts: a book is
/// never held whole to look at its first bytes (#1168). A PDF or Office file is
/// decided by its first bytes; only text is read on, part by part, to check it
/// is UTF-8 throughout.
pub async fn examine(bytes: &mut dyn UploadBytes, file: &UploadedFile) -> Result<Examined> {
	let mut check = lifecycle::ReadabilityCheck::default();
	let mut media_type = lifecycle::sniffed_media_type(&[]);
	let mut offset = 0;
	while offset < file.size {
		let limit = if offset == 0 {
			SNIFF_BYTES as u64
		} else {
			EXAMINED_PART
		};
		let part = bytes.read(offset, limit).await?;
		if part.is_empty() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		if offset == 0 {
			media_type = lifecycle::sniffed_media_type(&part);
		}
		offset += part.len() as u64;
		if check.feed(&part).is_some() {
			break;
		}
	}
	Ok(Examined {
		digest: file.digest.clone(),
		media_type,
		readability: check.finish(),
	})
}

/// This subject's finished upload, once it may become a Reference file.
async fn admitted(scope: &mut dyn ReferenceScope, upload: Uuid) -> Result<UploadedFile> {
	if !scope.limits()?.admission {
		return Err(Error::Conflict("CAPABILITIES_DISABLED".into()));
	}
	scope.require_upload().await?;
	scope.uploaded(upload).await
}

/// The upload whose bytes [`examine`] must read before [`from_upload`], or
/// `None` when they are not needed: the upload was taken before, or the subject
/// already has a Reference with this content.
pub async fn to_examine(
	scope: &mut dyn ReferenceScope,
	upload: Uuid,
) -> Result<Option<UploadedFile>> {
	let file = admitted(scope, upload).await?;
	if file.claim.is_some() || scope.find_existing(&file.digest).await?.is_some() {
		return Ok(None);
	}
	Ok(Some(file))
}

/// Make a finished upload (tus 1.0, ADR 0168) a Reference file. The upload's
/// bytes become the original as they are, without a second copy; a subject's
/// file with the same content is returned instead of a duplicate. Taking the
/// same upload again answers with the Reference it became.
pub async fn from_upload(
	scope: &mut dyn ReferenceScope,
	input: FromUpload,
	examined: Option<Examined>,
) -> Result<Added> {
	let file = admitted(scope, input.upload_id).await?;
	let path = input.path.unwrap_or_else(|| file.filename.clone());
	// The Source refuses a path its extraction could collide with, so refuse it
	// here rather than add a file that no Source can bind.
	if !aidash_domain::capabilities::references::valid_path(&path) {
		return Err(Error::Invalid("INVALID_PATH".into()));
	}
	let added = |reference: Reference, reused: bool| Added {
		attachment: ReferenceAttachment {
			reference_id: reference.reference_id,
			digest: reference.digest.clone(),
			path: path.clone(),
		},
		reference,
		reused,
	};
	if let Some(claim) = &file.claim {
		let id = serde_json::from_value::<Uuid>(claim["reference_id"].clone())
			.map_err(|_| Error::Conflict("UPLOAD_CLAIMED".into()))?;
		let reused = claim["reused"] == true;
		return Ok(added(inspect(scope, id).await?, reused));
	}
	if let Some(existing) = scope.find_existing(&file.digest).await? {
		scope
			.claim_upload(
				file.id,
				&json!({"reference_id": existing.id, "reused": true}),
			)
			.await?;
		return Ok(added(lifecycle::view(&existing)?, true));
	}
	// The Reference that made the bytes unnecessary may be gone since then.
	let Some(examined) = examined.filter(|examined| examined.digest == file.digest) else {
		return Err(Error::Conflict("UPLOAD_CHANGED".into()));
	};
	let media_type = if lifecycle::is_reference_media_type(&file.media_type) {
		file.media_type.clone()
	} else {
		examined.media_type.to_owned()
	};
	let upload = Upload {
		idempotency_key: file.id,
		name: file.filename.clone(),
		media_type,
		size: file.size,
		digest: file.digest.clone(),
	};
	lifecycle::validate_upload(&upload)?;
	let id = Uuid::new_v4();
	let (file_id, digest) = scope
		.adopt_upload(file.id, &json!({"reference_id": id, "reused": false}))
		.await?;
	let mut record = scope
		.insert(
			id,
			"uploading",
			json!({"input":upload,"identity":scope.identity(),"uploaded_bytes":upload.size}),
			None,
		)
		.await?;
	let original = FileEntry {
		file_id,
		path: upload.name,
		digest,
		size: upload.size,
		media_type: upload.media_type,
		scope: FileScope::References,
		provenance: json!({"kind":"reference","id":id}),
	};
	settle(&mut record, &original, examined.readability);
	scope.update(&mut record).await?;
	Ok(added(lifecycle::view(&record)?, false))
}
/// Text is ready at once. Only a file the parser must open waits for a Pod.
fn settle(record: &mut Record, original: &FileEntry, readability: Readability) {
	record.data["original"] = json!(original);
	record.expires_at = None;
	match readability {
		Readability::Parser => {
			record.data["operation_id"] = json!(Uuid::new_v4());
			record.state = "extracting".into();
		}
		Readability::Text => {
			record.data["plain_text"] = json!(true);
			record.data["extraction_state"] = json!("ready");
			record.state = "ready".into();
		}
		Readability::Unsupported => {
			record.data["extraction_state"] = json!("unsupported");
			record.state = "ready".into();
		}
	}
}
pub async fn revoke(scope: &mut dyn ReferenceScope, id: Uuid, revision: i64) -> Result<()> {
	let mut record = revocable(scope, id, false).await?;
	if record.revision != revision {
		return Err(Error::Conflict("REFERENCE_CHANGED".into()));
	}
	record.state = "revoked".into();
	record.expires_at = Some(Utc::now());
	scope.update(&mut record).await
}
/// Revoking one file refuses new Runs of every Agent version that binds it,
/// and the error names the file's path, so a Run never starts with part of
/// its Reference set missing (ADR 0114). Run start checks this; the file tools
/// then read the set through [`bound_files`].
pub async fn require_bound(scope: &mut dyn ReferenceScope, config: &AgentConfig) -> Result<()> {
	if config.reference_attachments.is_empty() {
		return Ok(());
	}
	let ids = config
		.reference_attachments
		.iter()
		.map(|attachment| attachment.reference_id)
		.collect::<Vec<_>>();
	let records = scope
		.load_many(&ids)
		.await?
		.into_iter()
		.map(|record| (record.id, record))
		.collect::<std::collections::BTreeMap<_, _>>();
	for attachment in &config.reference_attachments {
		let record = records
			.get(&attachment.reference_id)
			.filter(|record| !matches!(record.state.as_str(), "revoked" | "expired"))
			.ok_or_else(|| {
				Error::NotFound(format!("reference unavailable: {}", attachment.path))
			})?;
		if record.state != "ready" {
			return Err(Error::Conflict("REFERENCE_NOT_READY".into()));
		}
	}
	Ok(())
}
/// A Run reads the Reference files its Agent version binds. Run admission has
/// already established that this person may run that version, whose Sources are
/// approved, so neither the uploader nor a `reference.read` grant is asked for
/// here (ADR 0114). Only a revoked or removed file stops it.
pub async fn bound_files(
	scope: &mut dyn ReferenceScope,
	config: &AgentConfig,
) -> Result<Vec<FileEntry>> {
	// A Reference set has no count, size or text cap: the Tenant's storage
	// bounds its files (#1168 decision 5). Its files are read with file tools.
	if !config.reference_attachments.is_empty() && !config.core_capabilities.files {
		return Err(Error::Invalid("REFERENCE_SET_REQUIRES_FILES".into()));
	}
	let mut files = Vec::new();
	let ids = config
		.reference_attachments
		.iter()
		.map(|attachment| attachment.reference_id)
		.collect::<Vec<_>>();
	if ids.iter().collect::<std::collections::BTreeSet<_>>().len() != ids.len() {
		return Err(Error::Invalid("DUPLICATE_REFERENCE".into()));
	}
	let records = scope
		.load_many(&ids)
		.await?
		.into_iter()
		.map(|record| (record.id, record))
		.collect::<std::collections::BTreeMap<_, _>>();
	for attachment in &config.reference_attachments {
		let Some(record) = records
			.get(&attachment.reference_id)
			.filter(|record| record.state == "ready")
		else {
			continue;
		};
		let mut original: FileEntry = serde_json::from_value(record.data["original"].clone())?;
		if original.digest != attachment.digest {
			return Err(Error::Conflict("REFERENCE_CHANGED".into()));
		}
		let path = format!("{REFERENCE_SET_ROOT}/{}", attachment.path);
		if let Some(mut extracted) =
			serde_json::from_value::<Option<FileEntry>>(record.data["extraction"].clone())?
		{
			extracted.path = format!("{path}{EXTRACTION_SUFFIX}");
			files.push(extracted);
		}
		original.path = path;
		files.push(original);
	}
	if aidash_domain::capabilities::operations::has_input_path_collision(&files) {
		return Err(Error::Invalid("REFERENCE_PATH_COLLISION".into()));
	}
	Ok(files)
}
/// Read and publish only while the same extraction is still authorized.
/// The Runner sees the committed operation identity and no open scope.
struct Extraction<'a> {
	repository: &'a dyn ReferenceRepository,
	expected: Record,
	output: Option<Box<dyn StagedText>>,
	size: u64,
	digest: Option<String>,
}

pub async fn check_current(scope: &mut dyn ReferenceScope, expected: &Record) -> Result<()> {
	let current = get(scope, expected.id, "reference.upload").await?;
	if current.revision != expected.revision
		|| current.state != "extracting"
		|| current.data != expected.data
		|| current.owner != expected.owner
	{
		return Err(Error::Conflict("REFERENCE_CHANGED".into()));
	}
	Ok(())
}

/// The object that holds an extracted text.
pub struct StoredText {
	pub file_id: Uuid,
	pub size: u64,
	pub digest: String,
}

/// Record the outcome of an extraction, naming the text its caller stored.
pub async fn record_extraction(
	scope: &mut dyn ReferenceScope,
	record: &mut Record,
	text: Option<StoredText>,
) -> Result<()> {
	if let Some(StoredText {
		file_id,
		size,
		digest,
	}) = text
	{
		record.data["extraction"] = json!(FileEntry {
			file_id,
			path: "extracted.txt".into(),
			size,
			digest,
			media_type: "text/plain; charset=utf-8".into(),
			scope: FileScope::References,
			provenance: json!({"kind":"reference","id":record.id,"locations":"page, slide or sheet/cell labels; pages are separated by form feeds"}),
		});
	}
	scope.update(record).await
}

impl Extraction<'_> {
	async fn read_chunk(
		&self,
		outside: &mut crate::OutsideTx,
		file: &FileEntry,
		offset: u64,
	) -> Result<Vec<u8>> {
		self.repository
			.read_checked_chunk(outside, &self.expected, file, offset)
			.await
	}

	async fn request(
		&self,
		outside: &mut crate::OutsideTx,
		method: &str,
		path: &str,
		mut body: Option<Value>,
	) -> Result<Value> {
		if method == "POST"
			&& path == extraction::JOBS
			&& let Some(input) = &mut body
		{
			input["usage_tenant"] = json!(self.expected.tenant);
		}
		self.repository.request(outside, method, path, body).await
	}

	async fn update(&mut self, outside: &mut crate::OutsideTx, record: &mut Record) -> Result<()> {
		let output = match self.output.take() {
			Some(text) => {
				let digest = self
					.digest
					.take()
					.ok_or_else(|| Error::Internal("reference output holds no digest".into()))?;
				Some((text, self.size, digest))
			}
			None => None,
		};
		self.repository
			.update_checked(outside, &self.expected, record, output)
			.await
	}
}

struct ExtractionTarget<'a, 'o, 'r> {
	outside: &'o mut crate::OutsideTx,
	scope: &'a mut Extraction<'r>,
	original: &'a FileEntry,
}

#[async_trait::async_trait]
impl extraction::OneShotPort for ExtractionTarget<'_, '_, '_> {
	async fn original_part(&mut self, offset: u64) -> Result<Vec<u8>> {
		if offset >= self.original.size {
			return Ok(Vec::new());
		}
		self.scope
			.read_chunk(self.outside, self.original, offset)
			.await
	}
}

/// Whether a Runner refusal says its state volume has no room for the
/// document; the extraction waits and retries, naming the volume.
fn wait_for_disk(record: &mut Record, reason: String) {
	// Persist the wait so a new worker does not immediately upload again.
	let seconds = record.data["disk_retry_seconds"]
		.as_i64()
		.unwrap_or(5)
		.saturating_mul(2)
		.clamp(10, 300);
	record.data["disk_retry_seconds"] = json!(seconds);
	record.data["disk_retry_at"] = json!(Utc::now().timestamp() + seconds);
	record.data["extraction_state"] = json!("runner_disk_full");
	record.data["extraction_reason"] = json!(format!("{reason}. Retrying in {seconds} seconds."));
}

fn disk_full(error: &Error) -> Option<String> {
	(error.runner_code() == Some(&ExecutionPodErrorCode::RunnerDiskFull)).then(|| error.to_string())
}

#[async_trait::async_trait]
impl extraction::OutputTransfer for ExtractionTarget<'_, '_, '_> {
	async fn request(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
		self.scope.request(self.outside, method, path, body).await
	}
	async fn begin(&mut self, size: u64) -> Result<()> {
		let mut output = self.scope.repository.stage_text()?;
		output.begin(size).await?;
		self.scope.output = Some(output);
		self.scope.size = size;
		Ok(())
	}
	async fn write(&mut self, bytes: &[u8]) -> Result<()> {
		self.scope
			.output
			.as_mut()
			.ok_or_else(|| Error::Internal("reference output is not open".into()))?
			.write(bytes)
			.await
	}
	async fn finish(&mut self, digest: &str) -> Result<()> {
		self.scope
			.output
			.as_mut()
			.ok_or_else(|| Error::Internal("reference output is not open".into()))?
			.finish(digest)
			.await?;
		self.scope.digest = Some(digest.to_owned());
		Ok(())
	}
}

/// Advance one Reference file's extraction by one step. The dispatch intent is
/// committed before the Runner is asked, so a lost reply only observes or
/// resumes the same parser. The extractor writes its text to a file that is
/// fetched in parts (#1168 decision 6); nothing here holds the whole text.
pub async fn drive(
	outside: &mut crate::OutsideTx,
	repository: &dyn ReferenceRepository,
	id: Uuid,
) -> Result<()> {
	let snapshot = repository.snapshot(outside, id).await?;
	let (limits, mut record) = repository.read_for_drive(outside, &snapshot, id).await?;
	let mut scope = Extraction {
		repository,
		expected: record.clone(),
		output: None,
		size: 0,
		digest: None,
	};
	if record.state != "extracting" {
		return Ok(());
	}
	let original: FileEntry = serde_json::from_value(record.data["original"].clone())?;
	let operation: Uuid = serde_json::from_value(record.data["operation_id"].clone())?;
	let digest = aidash_domain::registry::rules::digest(&json!(["extract/1", id, original]));
	if !limits.admission && record.data["instance"].is_null() {
		// No dispatch intent was committed, so rollback can stop this
		// upload without contacting or starting an execution environment.
		record.state = "ready".into();
		record.expires_at = None;
		record.data["extraction_state"] = json!("admission_disabled");
		return scope.update(outside, &mut record).await;
	}
	if limits.admission && record.data["extraction_state"] == "runner_disk_full" {
		if record.data["disk_retry_at"]
			.as_i64()
			.is_some_and(|at| at > Utc::now().timestamp())
		{
			return Ok(());
		}
		record.data["disk_retry_at"] = Value::Null;
	}
	let health = if limits.admission {
		match repository.verified_health(outside).await {
			Ok(health) => health,
			Err(_) => {
				// Keep the original and retry after whoever runs the Deployment repairs the
				// deployment; never start a parser under different limits.
				record.data["extraction_state"] = json!("runtime_unavailable");
				return scope.update(outside, &mut record).await;
			}
		}
	} else {
		scope.request(outside, "GET", "/v1/health", None).await?
	};
	let image = limits
		.runner_image
		.as_deref()
		.ok_or_else(|| Error::Internal("capability limits name no Runner image".into()))?;
	if health["verified"] != true || health["image"] != image {
		return Err(Error::Conflict("EXTRACTOR_UNAVAILABLE".into()));
	}
	if record.data["instance"].is_null() {
		// Count the pages first: the extraction gets 30 s for each
		// (#1168 decision 6). A document the count cannot open settles now.
		let counted = {
			let mut target = ExtractionTarget {
				outside,
				scope: &mut scope,
				original: &original,
			};
			extraction::count(
				&mut target,
				&extraction::Original {
					size: original.size,
					digest: original.digest.clone(),
				},
			)
			.await
		};
		let units = match counted {
			Ok(extraction::Counted::Units(units)) => units,
			Ok(extraction::Counted::Settled(state)) => {
				finish_extraction(&mut record, &state, &digest);
				record.data["receipt_pending"] = json!(false);
				return scope.update(outside, &mut record).await;
			}
			Err(error) => {
				let Some(reason) = disk_full(&error) else {
					return Err(error);
				};
				wait_for_disk(&mut record, reason);
				return scope.update(outside, &mut record).await;
			}
		};
		// The admission intent survives a lost HTTP reply. Retrying this
		// immutable operation identity only observes or resumes that parser.
		// The command and its time, from the counted pages, are pinned with it.
		let seconds = extraction::rules::document_seconds(units);
		let mut target = ExtractionTarget {
			outside,
			scope: &mut scope,
			original: &original,
		};
		let job = extraction::manifest(
			&mut target,
			&extraction::Original {
				size: original.size,
				digest: original.digest.clone(),
			},
			operation,
			extraction::extract(seconds)?,
			seconds,
		)
		.await?;
		record.data["instance"] = health["instance"].clone();
		record.data["dispatch_pending"] = json!(true);
		record.data["document_job"] = json!(job);
		if record.data["extraction_state"] == "runner_disk_full" {
			record.data["disk_retry_seconds"] = Value::Null;
			record.data["extraction_state"] = Value::Null;
		}
		record.data["extraction_reason"] = Value::Null;
		return scope.update(outside, &mut record).await;
	}
	let path = extraction::path(operation);
	if record.data["instance"] != health["instance"] {
		// Only an extraction that was sent can be lost. This Runner may also be
		// the one that accepted it, when the reply did not arrive.
		let unsent =
			record.data["dispatch_pending"] == true && record.data["extraction_sent"] != true;
		let kept = unsent
			|| record.data["document_job"].is_object()
				&& scope.request(outside, "GET", &path, None).await?["status"] != "absent";
		if !kept {
			lifecycle::lose_extraction(&mut record, limits.admission);
			return scope.update(outside, &mut record).await;
		}
		record.data["instance"] = health["instance"].clone();
	}
	if !record.data["document_job"].is_object() {
		// This row names no Document job, so no Runner route can start it (ADR
		// 0237). An absence the Runner verifies means the extraction is lost and
		// starts anew as an isolated job; any other answer keeps the row.
		if scope.request(outside, "GET", &path, None).await?["status"] != "absent" {
			return Err(Error::Conflict("Missing document job identity".into()));
		}
		lifecycle::lose_extraction(&mut record, limits.admission);
		return scope.update(outside, &mut record).await;
	}
	let observed = if !limits.admission {
		scope
			.request(
				outside,
				"POST",
				&format!("{path}/cancel"),
				Some(extraction::cancel_body(&record.data)?),
			)
			.await?
	} else if record.data["dispatch_pending"] == true {
		if record.data["extraction_sent"] != true {
			// Saved first, so that a lost reply still counts as a request.
			record.data["extraction_sent"] = json!(true);
			scope.update(outside, &mut record).await?;
			scope.expected = record.clone();
		}
		let mut target = ExtractionTarget {
			outside,
			scope: &mut scope,
			original: &original,
		};
		match extraction::upload(
			&mut target,
			serde_json::from_value(record.data["document_job"].clone())?,
		)
		.await
		{
			Ok(observed) => {
				// There is room again, so an earlier wait no longer applies.
				if record.data["extraction_state"] == "runner_disk_full" {
					record.data["disk_retry_seconds"] = Value::Null;
					record.data["extraction_state"] = Value::Null;
					record.data["extraction_reason"] = Value::Null;
				}
				observed
			}
			Err(error) => {
				// No room on the Runner's state volume: keep the intent and
				// retry, showing the person which volume is full.
				let Some(reason) = disk_full(&error) else {
					return Err(error);
				};
				wait_for_disk(&mut record, reason);
				return scope.update(outside, &mut record).await;
			}
		}
	} else {
		scope.request(outside, "GET", &path, None).await?
	};
	let observed = if observed["status"] != "absent" {
		extraction::verify(operation, observed)?
	} else {
		observed
	};
	if let Some(reason) = observed["disk_wait_reason"].as_str() {
		wait_for_disk(&mut record, reason.to_owned());
		return scope.update(outside, &mut record).await;
	}
	if record.data["extraction_state"] == "runner_disk_full" {
		record.data["disk_retry_seconds"] = Value::Null;
		record.data["extraction_state"] = Value::Null;
		record.data["extraction_reason"] = Value::Null;
	}
	if observed["termination_confirmed"] == true {
		record.data["result_digest"] = observed["result_digest"].clone();
	}
	match observed["status"].as_str() {
		Some("completed") if observed["termination_confirmed"] == true => {
			if !limits.admission {
				finish_extraction(&mut record, "admission_disabled", &digest);
				return scope.update(outside, &mut record).await;
			}
			let mut target = ExtractionTarget {
				outside,
				scope: &mut scope,
				original: &original,
			};
			let Some(extracted) =
				extraction::settle_extraction(&mut target, operation, &observed).await?
			else {
				finish_extraction(&mut record, "extraction_failed", &digest);
				return scope.update(outside, &mut record).await;
			};
			record.data["pages_without_text"] = json!(extracted.summary.pages_without_text);
			record.data["skipped_pages"] = json!(extracted.summary.skipped_pages);
			// Top-level PDF bookmarks, for a Reference Document's table of contents.
			record.data["bookmarks"] = json!(extracted.bookmarks);
			record.data["bookmarks_omitted"] = json!(extracted.bookmarks_omitted);
			record.data["page_count"] = json!(extracted.summary.page_count);
			finish_extraction(&mut record, &extracted.summary.state, &digest);
		}
		Some("failed" | "cancelled") if observed["termination_confirmed"] == true => {
			finish_extraction(
				&mut record,
				if limits.admission {
					"extraction_failed"
				} else {
					"admission_disabled"
				},
				&digest,
			);
		}
		Some("uncertain") if observed["termination_confirmed"] != true => {
			return Err(Error::Conflict("EXTRACTOR_STOP_PENDING".into()));
		}
		Some("uncertain") => finish_extraction(&mut record, "extraction_failed", &digest),
		// The Runner lost its record. That says nothing about the document.
		Some("absent") if limits.admission => lifecycle::lose_extraction(&mut record, true),
		Some("absent") => {
			record.state = "ready".into();
			record.expires_at = None;
			record.data["extraction_state"] = json!("admission_disabled");
		}
		Some("accepted" | "starting" | "running" | "finishing" | "cancelling") => {
			record.data["dispatch_pending"] = json!(false);
		}
		_ => return Err(Error::Conflict("EXTRACTION_STATE_UNAVAILABLE".into())),
	}
	scope.update(outside, &mut record).await
}
#[derive(Default)]
pub struct Cursor {
	active: Uuid,
	receipt: Uuid,
}
pub async fn sweep(
	outside: &mut crate::OutsideTx,
	repository: &dyn ReferenceRepository,
	cursor: &mut Cursor,
) -> Result<()> {
	let ids = repository.active(outside, cursor.active).await?;
	if ids.is_empty() {
		cursor.active = Uuid::nil();
	}
	for id in ids {
		cursor.active = id;
		if let Err(error) = Box::pin(drive(outside, repository, id)).await {
			tracing::warn!(%id,%error,"reference extraction pending");
			outside.continue_after(error)?;
		}
	}
	let receipts = repository.receipts(outside, cursor.receipt).await?;
	cursor.receipt = lifecycle::next_receipt_cursor(&receipts);
	for (id, data) in receipts {
		// One unreadable row must not hold back the rest of the batch.
		let operation: Uuid = match serde_json::from_value(data["operation_id"].clone()) {
			Ok(operation) => operation,
			Err(error) => {
				metrics::counter!(
					"aidash_background_service_failures_total",
					"service" => "capabilities.references"
				)
				.increment(1);
				tracing::warn!(%id,%error,"skipping a reference receipt that cannot be read");
				continue;
			}
		};
		let path = extraction::path(operation);
		let Some(digest) = data["result_digest"].as_str() else {
			continue;
		};
		let answer = repository
			.request(
				outside,
				"POST",
				&format!("{path}/ack"),
				Some(extraction::proof(digest)),
			)
			.await;
		let acknowledged = match answer {
			Ok(reply) if reply["acknowledged"] == true => true,
			// The result is saved here, and the Runner keeps nothing to release.
			Err(error)
				if error.runner_code() == Some(&ExecutionPodErrorCode::OperationNotFound) =>
			{
				true
			}
			_ => reacknowledge(outside, repository, operation, &path, Some(digest)).await,
		};
		if acknowledged {
			repository.acknowledge(outside, id).await?;
		}
	}
	Ok(())
}

/// Recovers a Document receipt whose persisted proof the Runner refused.
///
/// Acknowledging a stopped job may harvest output it had not yet collected,
/// which changes its result digest. The settled Reference keeps no output from
/// an uncertain job, so the refreshed receipt is acknowledged as it stands. A
/// receipt of this same operation that is already acknowledged, with its stop
/// confirmed, means an earlier pass acknowledged the refreshed receipt and
/// lost the reply, so it is done.
async fn reacknowledge(
	outside: &mut crate::OutsideTx,
	repository: &dyn ReferenceRepository,
	operation: Uuid,
	path: &str,
	persisted: Option<&str>,
) -> bool {
	use aidash_runner_protocol::isolated::{IsolatedProfile, IsolatedReceipt};
	let Ok(observed) = repository.request(outside, "GET", path, None).await else {
		return false;
	};
	let Ok(receipt) = serde_json::from_value::<IsolatedReceipt>(observed) else {
		return false;
	};
	if receipt.operation_id != operation
		|| receipt.profile != IsolatedProfile::Document
		|| !receipt.termination_confirmed
	{
		return false;
	}
	if receipt.acknowledged {
		return true;
	}
	let Some(digest) = receipt
		.result_digest
		.filter(|digest| Some(digest.as_str()) != persisted)
	else {
		return false;
	};
	matches!(
		repository
			.request(outside, "POST", &format!("{path}/ack"), Some(extraction::proof(&digest)))
			.await,
		Ok(reply) if reply["acknowledged"] == true
	)
}

#[cfg(test)]
mod extraction_tests;
#[cfg(test)]
mod tests;
