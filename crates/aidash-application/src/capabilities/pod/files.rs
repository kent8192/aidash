//! File tools on the Scratch Space go through the Runner's bounded `/v2` file
//! routes, never through shell commands or the server's disk (#745).
use super::{ensure, tool_error};
use crate::{
	CapacityPending, Error, Result,
	ports::capabilities::{
		execution_pod::{
			ExecutionPodError, ExecutionPodErrorCode, ExecutionPodErrorRecovery,
			FileManifestRequest, FileManifestResult, FilePatchRequest, FileReadRequest,
			FileSearchRequest, FileWriteRequest, ManifestFile, PodOutage, SearchPosition,
			WaitClass,
		},
		files::VolumeIdentity,
		pod_operations::PodContext,
	},
};
use aidash_domain::capabilities::faults::{OversizedResult, PodEnd, PodFault};
use aidash_domain::capabilities::files::{Representation, ScratchRead, ScratchSearch, SearchMode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// The most a Runner file route moves in one call.
pub const CHUNK_BYTES: usize = 1024 * 1024;
/// The most matches one Runner search page returns. It bounds the Runner's
/// response, not the search: the next page continues with the cursor.
pub const SEARCH_RESULTS: usize = 500;

pub(crate) fn unavailable(error: &ExecutionPodError) -> bool {
	matches!(
		error,
		ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::PodUnavailable,
			..
		}
	)
}

/// The Runner refused the call before running it because it holds a different
/// Task Pod placement: the Pod was stopped and the server placed a new
/// generation (#1376). Only `/v2/pods/ensure` adopts a new placement, so the
/// call is safe to repeat after one.
pub(crate) fn stale(error: &ExecutionPodError) -> bool {
	matches!(
		error,
		ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::StaleGeneration,
			..
		}
	)
}

/// The error of a call already repeated after an ensure. A placement that is
/// still stale ends the call with a result the Agent reads, instead of an
/// outage the Run would retry without end: nothing ran, and the next call
/// resolves the placement again.
pub(crate) fn retried_error(error: ExecutionPodError) -> Error {
	if stale(&error) {
		return PodFault::TaskPodPlacementChanged.into();
	}
	tool_error(error)
}

/// A successful ensure followed by another pre-dispatch refusal is not a
/// lost answer. Admission failures still follow the shared outage policy.
fn retried_read_error(error: ExecutionPodError) -> Error {
	if unavailable(&error) {
		return PodFault::TaskPodStopped.into();
	}
	if stale(&error) {
		return PodFault::TaskPodPlacementChanged.into();
	}
	read_error(error)
}

/// The error of a call that only reads. A helper that stopped changed nothing, which
/// [`tool_error`] cannot say, since a write's helper may have.
fn read_error(error: ExecutionPodError) -> Error {
	match error {
		ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::FileHelperFailed,
			message,
			..
		} => PodFault::FileReadFailed { words: message }.into(),
		error => tool_error(error),
	}
}

/// Make a Runner call; a stopped or replaced Pod is started once and the call
/// repeated. A file call changes nothing when the Pod is unavailable or the
/// placement is stale, so repeating it is safe. A helper that failed on a
/// running Pod (`file_helper_failed`) may have changed files, so that call is
/// never repeated.
macro_rules! in_pod {
	($outside:expr, $context:expr, $call:expr) => {
		in_pod!(
			$outside,
			$context,
			$call,
			crate::capabilities::pod::files::retried_error,
			crate::capabilities::pod::tool_error
		)
	};
	($outside:expr, $context:expr, $call:expr, $after_ensure:path, $first:path) => {
		match $call.await {
			Err(error)
				if crate::capabilities::pod::files::unavailable(&error)
					|| crate::capabilities::pod::files::stale(&error) =>
			{
				crate::capabilities::pod::ensure($outside, $context)
					.await
					.map_err(crate::capabilities::pod::files::retried_error)?;
				$call.await.map_err($after_ensure)
			}
			other => other.map_err($first),
		}
	};
}
pub(crate) use in_pod;

/// Read text from a Scratch Space file. A read that ends inside a UTF-8
/// character stops before it, and `next_offset` continues from there.
pub async fn read(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	input: ScratchRead,
	read_bytes: usize,
) -> Result<Value> {
	aidash_domain::registry::rules::validate_path(&input.path)?;
	if matches!(input.representation, Some(Representation::PageImage)) || input.page.is_some() {
		return Err(PodFault::ScratchPageImage.into());
	}
	if matches!(
		input.representation,
		Some(Representation::Metadata | Representation::ModelInput)
	) {
		let has_range = input.offset.is_some() || input.max_bytes.is_some();
		if has_range && matches!(input.representation, Some(Representation::ModelInput)) {
			return Err(PodFault::ScratchImageWithRange.into());
		}
		// No size is checked beforehand (#1168 decision 12).
		let (digest, bytes) = read_snapshot(outside, context, &input.path, u64::MAX).await?;
		if input
			.expected_digest
			.is_some_and(|expected| expected != digest)
		{
			return Err(PodFault::FileChanged.into());
		}
		let media_type = aidash_domain::provider::detect_image(&bytes);
		let selection = if matches!(input.representation, Some(Representation::ModelInput)) {
			if media_type.is_none() {
				return Err(PodFault::UnsupportedScratchImage.into());
			}
			Some(aidash_domain::media::ScratchImageSelection {
				scratch_path: input.path.clone(),
				expected_digest: digest.clone(),
			})
		} else {
			None
		};
		let mut result = json!({
			"metadata":{"scratch_path":input.path,"digest":digest,"size":bytes.len(),"media_type":media_type},
			"selection":selection
		});
		if has_range {
			result["input_correction"] = json!({"ignored":{"offset":input.offset,"max_bytes":input.max_bytes},"reason":"metadata has no text range"});
		}
		return Ok(result);
	}

	// A larger request reads the Run's most; `truncated` and `next_offset` say
	// where the rest starts (#1168 decision 9).
	let limit = input.max_bytes.unwrap_or(read_bytes).min(read_bytes);
	if limit == 0 {
		return Err(PodFault::InvalidReadRange.into());
	}
	// Three leading bytes cover every UTF-8 scalar that can straddle the offset.
	let requested = input.offset.unwrap_or(0);
	let read_start = requested.saturating_sub(3);
	let request = FileReadRequest {
		scratch_space_id: context.scratch_space_id().to_owned(),
		path: input.path.clone(),
		offset: Some(read_start),
		limit: u32::try_from(limit.saturating_add(3).min(CHUNK_BYTES)).expect("bounded read"),
	};
	let chunk = in_pod!(
		outside,
		context,
		context.runtime.file_read(outside, &request),
		retried_read_error,
		read_error
	)?;
	let bytes = STANDARD.decode(&chunk.data).map_err(|_| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"decode file",
			"invalid Runner file encoding",
		)
	})?;
	let base = read_start.min(chunk.size);
	let mut start = usize::try_from(requested.min(chunk.size) - base).expect("at most three bytes");
	if start > bytes.len() {
		return Err(Error::upstream(
			crate::upstream::Service::Runner,
			"read file range",
			"incomplete Runner file range",
		));
	}
	while !crate::capabilities::projection::boundary(&bytes, start) {
		start -= 1;
	}
	let offset = base + start as u64;
	let bytes = &bytes[start..bytes.len().min(start.saturating_add(limit))];
	let text = match std::str::from_utf8(bytes) {
		Ok(text) => text,
		// A character cut by the end of the range is read next time.
		Err(error) if error.error_len().is_none() => {
			std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("valid prefix")
		}
		Err(_) => {
			return Err(PodFault::NotUtf8AtOffset.into());
		}
	};
	let end = offset + text.len() as u64;
	if text.is_empty() && offset < chunk.size {
		return Err(PodFault::ReadBudget.into());
	}
	let more = end < chunk.size;
	let mut result = json!({
		"path": input.path,
		"content": text,
		"encoding": "utf8",
		"size": chunk.size,
		"next_offset": more.then_some(end),
		"truncated": more,
	});
	if requested != offset {
		result["input_correction"] = json!({"field":"offset","requested":requested,"used":offset});
	}
	Ok(result)
}

/// List one page on the caller's fenced Task Pod. Retrying a refused page
/// preserves its selectors, cursor and file limit.
pub async fn manifest_page(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	request: &FileManifestRequest,
) -> Result<FileManifestResult> {
	in_pod!(
		outside,
		context,
		context.runtime.file_manifest(outside, request),
		retried_read_error,
		read_error
	)
}

/// Read only the manifest metadata and first `header_bytes` (e.g. 12 bytes for
/// magic signature validation) of a Scratch Space file without downloading the
/// whole file into worker RAM (ADR 0246).
pub async fn read_header(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	path: &str,
	header_bytes: u32,
) -> Result<(ManifestFile, Vec<u8>)> {
	let file = snapshot_file(outside, context, path).await?;
	let head = if file.size == 0 || header_bytes == 0 {
		Vec::new()
	} else {
		read_part_bounded(outside, context, &file, 0, header_bytes).await?
	};
	Ok((file, head))
}

/// Snapshot a single named file. Verify the bytes after the chunked read
/// against the Runner's manifest so edits during a read cannot mix versions.
pub async fn read_snapshot(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	path: &str,
	max_bytes: u64,
) -> Result<(String, Vec<u8>)> {
	use sha2::{Digest as _, Sha256};
	let file = snapshot_file(outside, context, path).await?;
	if file.size > max_bytes {
		return Err(Error::Invalid(
			"Scratch Space file read exceeds its byte limit".into(),
		));
	}
	let mut bytes = Vec::with_capacity(file.size as usize);
	while (bytes.len() as u64) < file.size {
		let block = read_part(outside, context, &file, bytes.len() as u64).await?;
		bytes.extend(block);
	}
	let digest = format!("{:x}", Sha256::digest(&bytes));
	if digest != file.sha256 {
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	Ok((digest, bytes))
}

/// The size and SHA-256 of one Scratch Space file, without reading it. Read
/// it with [`read_part`] and check the digest of what arrives: a file that
/// changes while it is read is refused with `FILE_CHANGED`.
pub async fn snapshot_file(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	path: &str,
) -> Result<ManifestFile> {
	aidash_domain::registry::rules::validate_path(path)?;
	let manifest = FileManifestRequest {
		scratch_space_id: context.scratch_space_id().to_owned(),
		root: path.to_owned(),
		ignore_files: Vec::new(),
		include: Vec::new(),
		exclude: Vec::new(),
		max_files: Some(1),
		after: None,
		missing_ok: false,
	};
	let discovered = manifest_page(outside, context, &manifest).await?;
	match discovered.files.as_slice() {
		[file] if file.path == path && !discovered.truncated => Ok(file.clone()),
		_ => Err(Error::Invalid(format!(
			"{path} is not a regular Scratch Space file"
		))),
	}
}

/// The bytes of `file` from `offset`, at most [`CHUNK_BYTES`]; never empty
/// before the end. A file whose size changed is refused with `FILE_CHANGED`.
pub async fn read_part(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	file: &ManifestFile,
	offset: u64,
) -> Result<Vec<u8>> {
	read_part_bounded(outside, context, file, offset, CHUNK_BYTES as u32).await
}

/// As [`read_part`], with a smaller transfer budget for the caller.
pub async fn read_part_bounded(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	file: &ManifestFile,
	offset: u64,
	limit: u32,
) -> Result<Vec<u8>> {
	let input = FileReadRequest {
		scratch_space_id: context.scratch_space_id().to_owned(),
		path: file.path.clone(),
		offset: Some(offset),
		limit: file
			.size
			.saturating_sub(offset)
			.min(CHUNK_BYTES as u64)
			.min(u64::from(limit)) as u32,
	};
	let chunk = in_pod!(
		outside,
		context,
		context.runtime.file_read(outside, &input),
		retried_read_error,
		read_error
	)?;
	let block = STANDARD.decode(chunk.data).map_err(|_| {
		Error::upstream(
			crate::upstream::Service::Runner,
			"decode file",
			"invalid Runner file encoding",
		)
	})?;
	if chunk.size != file.size || block.is_empty() || block.len() as u64 > u64::from(input.limit) {
		return Err(Error::Conflict("FILE_CHANGED".into()));
	}
	Ok(block)
}

/// Search Scratch Space files. In `path` mode the query matches paths, listed
/// from the selection `.gitignore` files leave; otherwise it matches lines.
/// A page holds at most `limits.search_bytes` of results (#1168 decision 10).
/// A line search runs for one slice of `limits.search_seconds` and then
/// answers with what it found and a `next_cursor`; it never refuses for time.
pub async fn search(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	input: ScratchSearch,
	limits: crate::ports::capabilities::files::Limits,
) -> Result<Value> {
	let requested = input.limit.unwrap_or(SEARCH_RESULTS);
	let limit = requested.min(SEARCH_RESULTS);
	if limit == 0
		|| input.query.len() > 1024
		|| (input.query.is_empty() && !matches!(input.mode, SearchMode::Path))
	{
		return Err(PodFault::InvalidScratchSearchBudget.into());
	}
	if let Some(path) = &input.path {
		aidash_domain::registry::rules::validate_path(path)?;
	}
	let with_correction = |mut result: Value| {
		if requested != limit {
			result["input_correction"] =
				json!({"field":"limit","requested":requested,"used":limit});
		}
		result
	};
	let max_bytes = limits.search_bytes;
	let query = search_digest(&input);
	let after = input
		.cursor
		.as_deref()
		.filter(|cursor| !cursor.trim().is_empty())
		.map(|cursor| decode_cursor(cursor, &query))
		.transpose()?;
	if matches!(input.mode, SearchMode::Path) {
		// Paths are listed in the manifest's path order, so a cursor is the last
		// path a page reached; each call looks at the next 10,000 files.
		let request = FileManifestRequest {
			scratch_space_id: context.scratch_space_id().to_owned(),
			root: input.path.clone().unwrap_or_else(|| ".".into()),
			ignore_files: aidash_domain::capabilities::files::default_ignore_files(),
			exclude: vec![],
			include: vec![],
			max_files: Some(10_000),
			after: after.map(|position| position.path),
			missing_ok: false,
		};
		let manifest = manifest_page(outside, context, &request).await?;
		let glob = input
			.glob
			.as_deref()
			.map(|glob| super::patterns::glob(glob, true))
			.transpose()
			.map_err(|_| Error::from(PodFault::InvalidGlob))?;
		let found: Vec<_> = manifest
			.files
			.iter()
			.filter(|file| file.path.contains(&input.query))
			.filter(|file| glob.as_ref().is_none_or(|glob| glob.is_match(&file.path)))
			.collect();
		let (page, cut) = within_bytes(
			found
				.iter()
				.take(limit)
				.map(|file| json!({"path": file.path, "size": file.size})),
			max_bytes,
		);
		let cut = cut || found.len() > page.len();
		if cut && page.is_empty() {
			return Err(PodFault::SearchResultTooLarge {
				result: OversizedResult::Path,
			}
			.into());
		}
		// A cut page continues after its last path; a full manifest after the
		// last file it looked at.
		let next = if cut {
			Some(found[page.len() - 1].path.clone())
		} else if manifest.truncated {
			manifest.files.last().map(|file| file.path.clone())
		} else {
			None
		};
		let next_cursor = next.map(|path| encode_cursor(&query, SearchPosition { path, line: 0 }));
		return Ok(with_correction(json!({
			"matches": page,
			"truncated": next_cursor.is_some(),
			"next_cursor": next_cursor,
		})));
	}
	let request = FileSearchRequest {
		scratch_space_id: context.scratch_space_id().to_owned(),
		pattern: input.query,
		path: input.path,
		glob: input.glob,
		regex: matches!(input.mode, SearchMode::Regex),
		max_results: u32::try_from(limit).expect("bounded search"),
		after,
		seconds: limits.search_seconds,
	};
	let found = in_pod!(
		outside,
		context,
		context.runtime.file_search(outside, &request),
		retried_read_error,
		read_error
	)?;
	let (page, cut) = within_bytes(
		found.matches.iter().map(|item| {
			let mut result =
				json!({"path": item.path, "location": {"line": item.line}, "snippet": item.text});
			if item.truncated {
				result["truncated"] = json!(true);
			}
			result
		}),
		max_bytes,
	);
	// A page cut by its bytes continues at the first match it left out.
	let next = if cut {
		let first_left = &found.matches[page.len()];
		Some(SearchPosition {
			path: first_left.path.clone(),
			line: first_left.line.saturating_sub(1),
		})
	} else {
		found.next
	};
	if page.is_empty() && cut {
		return Err(PodFault::SearchResultTooLarge {
			result: OversizedResult::Match,
		}
		.into());
	}
	let next_cursor = next.map(|position| encode_cursor(&query, position));
	Ok(with_correction(json!({
		"matches": page,
		"truncated": cut || found.truncated || next_cursor.is_some(),
		"next_cursor": next_cursor,
	})))
}

/// What a Scratch Space cursor is bound to: the same query over the same selection.
fn search_digest(input: &ScratchSearch) -> String {
	aidash_domain::registry::rules::digest(&json!([
		"scratch_search",
		input.query,
		input.mode,
		input.path,
		input.glob
	]))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ScratchCursor {
	query: String,
	path: String,
	line: u64,
}

fn encode_cursor(query: &str, position: SearchPosition) -> String {
	use base64::engine::general_purpose::URL_SAFE_NO_PAD;
	URL_SAFE_NO_PAD.encode(
		serde_json::to_vec(&ScratchCursor {
			query: query.to_owned(),
			path: position.path,
			line: position.line,
		})
		.expect("cursor serialization"),
	)
}

fn decode_cursor(cursor: &str, query: &str) -> Result<SearchPosition> {
	use base64::engine::general_purpose::URL_SAFE_NO_PAD;
	let invalid = || Error::from(PodFault::InvalidCursor);
	if cursor.len() > 8192 {
		return Err(invalid());
	}
	let decoded: ScratchCursor =
		serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?)
			.map_err(|_| invalid())?;
	if decoded.query != query {
		return Err(PodFault::StaleCursor.into());
	}
	aidash_domain::registry::rules::validate_path(&decoded.path)?;
	Ok(SearchPosition {
		path: decoded.path,
		line: decoded.line,
	})
}

/// The leading matches whose JSON fits `max_bytes`, and whether any was left out.
fn within_bytes(matches: impl Iterator<Item = Value>, max_bytes: usize) -> (Vec<Value>, bool) {
	let mut page = vec![];
	let mut used = 0_usize;
	for item in matches {
		used = used.saturating_add(item.to_string().len() + 1);
		if used > max_bytes {
			return (page, true);
		}
		page.push(item);
	}
	(page, false)
}

/// The volume behind the Run's Scratch Space now, named by the Pod that
/// serves it. Nothing has been sent when this fails.
pub async fn volume(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
) -> Result<VolumeIdentity> {
	let outage = |code, message| {
		Error::Port(Box::new(PodOutage {
			code,
			message,
			may_have_run: false,
		}))
	};
	let receipt = context.ensure(outside).await.map_err(|error| match error {
		ExecutionPodError::Remote { code, message, .. }
			if !matches!(code.wait_class(), WaitClass::Agent(_)) =>
		{
			outage(code, message)
		}
		other => retried_error(other),
	})?;
	let clears = receipt.clears;
	receipt
		.claim_uid
		.map(|claim_uid| VolumeIdentity { claim_uid, clears })
		.ok_or_else(|| {
			outage(
				ExecutionPodErrorCode::PodUnavailable,
				"the Runner did not name the Scratch Space volume".into(),
			)
		})
}

/// One dispatch of a claimed Scratch patch.
pub struct PatchDispatch {
	pub claim: uuid::Uuid,
	/// The volume the claim records; the Runner refuses any other.
	pub volume: VolumeIdentity,
	/// An earlier dispatch of this claim may have reached the volume.
	pub sent_before: bool,
	/// Storage writes are held: look the receipt up and apply nothing.
	pub held: Option<CapacityPending>,
}

/// What a dispatch of a claimed patch came to.
pub enum PatchOutcome {
	/// The Runner answered with what it changed.
	Applied(Value),
	/// It may have changed files. The claim stays pending, so a repeat of the idempotency key
	/// asks the Runner again.
	Unsettled(PodEnd),
}

/// The Runner answers that say what became of a claimed patch. The claim stays
/// pending, so the same idempotency key gets the same answer.
fn patch_answer(
	error: &ExecutionPodError,
	dispatch: &PatchDispatch,
) -> Option<Result<PatchOutcome>> {
	let ExecutionPodError::Remote { code, message, .. } = error else {
		return None;
	};
	let end = match code {
		ExecutionPodErrorCode::LayerGone if dispatch.sent_before => PodEnd::VolumeChangedAfterPatch,
		ExecutionPodErrorCode::LayerGone => {
			return Some(Err(PodFault::VolumeChangedBeforePatch.into()));
		}
		ExecutionPodErrorCode::PatchReceiptIncomplete => PodEnd::PatchPartlyApplied,
		ExecutionPodErrorCode::PatchReceiptUnavailable => match &dispatch.held {
			// The lookup found nothing; applying waits for the storage hold.
			Some(hold) => return Some(Err(Error::TaskPodCapacityPending(hold.clone()))),
			None => PodEnd::PatchReceiptMissing,
		},
		ExecutionPodErrorCode::FileHelperFailed => PodEnd::PatchHelperFailed {
			words: message.clone(),
		},
		ExecutionPodErrorCode::ScratchDiskFull => PodEnd::PatchDiskFull {
			words: message.clone(),
		},
		_ => return None,
	};
	Some(Ok(PatchOutcome::Unsettled(end)))
}

/// Apply a claimed Scratch patch. The helper keeps a receipt per claim, so a
/// repeated dispatch answers with the first result instead of applying again.
pub async fn patch(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	patch: String,
	dispatch: PatchDispatch,
) -> Result<PatchOutcome> {
	// Every path the patch names is checked here as well as by the Runner: a
	// patch that names one outside the Scratch Space is refused whole.
	let edits = aidash_domain::capabilities::patch::parse(&patch)?;
	let delete_only = !edits.is_empty()
		&& edits.iter().all(|edit| {
			matches!(
				edit.change,
				aidash_domain::capabilities::patch::Change::Delete
			)
		});
	let request = FilePatchRequest {
		delete_only,
		scratch_space_id: context.scratch_space_id().to_owned(),
		run_id: run_id.to_owned(),
		claim_id: dispatch.claim,
		apply: dispatch.held.is_none(),
		claim_uid: dispatch.volume.claim_uid.clone(),
		clears: dispatch.volume.clears,
		patch,
	};
	let sent_before = dispatch.sent_before;
	let answered: Result<PatchOutcome> = async {
		let (result, otherwise): (_, fn(ExecutionPodError) -> Error) =
			match context.runtime.file_patch(outside, &request).await {
				// Neither refusal ran anything, so the call is sent once more.
				Err(error) if unavailable(&error) || stale(&error) => {
					let resent = match ensure(outside, context).await {
						Ok(()) => context.runtime.file_patch(outside, &request).await,
						// The claim's volume is gone, as the send itself would have answered.
						Err(
							error @ ExecutionPodError::Remote {
								code: ExecutionPodErrorCode::LayerGone,
								..
							},
						) => Err(error),
						Err(error) => return Err(retried_error(error)),
					};
					(resent, retried_error)
				}
				result => (result, tool_error),
			};
		match result {
			Ok(result) => Ok(PatchOutcome::Applied(json!({"changed": result.changed}))),
			Err(error) => patch_answer(&error, &dispatch).unwrap_or_else(|| Err(otherwise(error))),
		}
	}
	.await;
	match answered {
		// An earlier dispatch may have applied the patch, so a refusal of this one does not
		// say that nothing ran.
		Err(error) if sent_before && error.reads_as_nothing_ran() => {
			Ok(PatchOutcome::Unsettled(PodEnd::ResultWithheld {
				words: error.words(),
			}))
		}
		answered => answered,
	}
}

/// The answer of a call that wrote its file whole, when `error` followed. A refusal says
/// that nothing ran, so it leaves as an `uncertain` receipt instead.
pub fn after_write(error: Error, key: &str) -> Result<Value> {
	if !(error.is_refusal() || error.reads_as_nothing_ran()) {
		return Err(error);
	}
	Ok(PodEnd::ResultWithheld {
		words: error.words(),
	}
	.receipt(key))
}

/// What a chunked write came to.
#[derive(Debug)]
pub enum Written {
	/// The file is whole under its final name, with this size.
	Whole(u64),
	/// The Runner stopped after it may have changed something.
	Unfinished(PodEnd),
}

/// The Runner answers that leave a write partly done. [`tool_error`] would report
/// them as errors, which say that nothing ran.
fn write_end(error: &ExecutionPodError) -> Option<PodEnd> {
	let ExecutionPodError::Remote { code, message, .. } = error else {
		return None;
	};
	match code {
		ExecutionPodErrorCode::FileHelperFailed => Some(PodEnd::WriteHelperFailed {
			words: message.clone(),
		}),
		ExecutionPodErrorCode::ScratchDiskFull => Some(PodEnd::WriteDiskFull {
			words: message.clone(),
		}),
		_ => None,
	}
}

/// Write bytes to a Scratch Space path in bounded chunks. The file appears
/// whole, under its final name, only after the last chunk.
pub async fn write(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	path: &str,
	bytes: &[u8],
	mode: Option<u32>,
) -> Result<Written> {
	aidash_domain::registry::rules::validate_path(path)?;
	let mut offset = 0;
	loop {
		let end = bytes.len().min(offset + CHUNK_BYTES);
		let request = FileWriteRequest {
			scratch_space_id: context.scratch_space_id().to_owned(),
			run_id: run_id.to_owned(),
			path: path.to_owned(),
			data: STANDARD.encode(&bytes[offset..end]),
			offset: offset as u64,
			final_chunk: end == bytes.len(),
			mode,
		};
		let size = match send_chunk(outside, context, &request).await? {
			Ok(size) => size,
			Err(end) => return Ok(Written::Unfinished(end)),
		};
		if end == bytes.len() {
			return Ok(Written::Whole(size));
		}
		offset = end;
	}
}

/// Send one chunk of a write: the size the Runner now holds, or how the write stopped.
async fn send_chunk(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	request: &FileWriteRequest,
) -> Result<std::result::Result<u64, PodEnd>> {
	let (answered, otherwise): (_, fn(ExecutionPodError) -> Error) =
		match context.runtime.file_write(outside, request).await {
			// Neither refusal ran anything, so the chunk is sent once more.
			Err(error) if unavailable(&error) || stale(&error) => {
				ensure(outside, context).await.map_err(retried_error)?;
				(
					context.runtime.file_write(outside, request).await,
					retried_error,
				)
			}
			result => (result, tool_error),
		};
	match answered {
		Ok(written) => Ok(Ok(written.size)),
		Err(error) => match write_end(&error) {
			Some(end) => Ok(Err(end)),
			None => Err(otherwise(error)),
		},
	}
}

/// Write `size` bytes from `reader` to a Scratch Space path, one chunk in
/// memory at a time. The file appears whole, under its final name, only after
/// the last chunk, and only when the reader gave exactly `size` bytes.
pub async fn write_stream<R: tokio::io::AsyncRead + Unpin + Send>(
	outside: &mut crate::OutsideTx,
	context: &PodContext,
	run_id: &str,
	path: &str,
	mut reader: R,
	size: u64,
	mode: Option<u32>,
) -> Result<Written> {
	use tokio::io::AsyncReadExt as _;
	aidash_domain::registry::rules::validate_path(path)?;
	let mut buffer = vec![0_u8; CHUNK_BYTES];
	let mut offset = 0_u64;
	loop {
		let mut filled = 0;
		while filled < buffer.len() {
			let read = reader
				.read(&mut buffer[filled..])
				.await
				.map_err(|error| Error::Internal(error.to_string()))?;
			if read == 0 {
				break;
			}
			filled += read;
		}
		let end = offset + filled as u64;
		let final_chunk = filled < buffer.len() || end >= size;
		if end > size || (final_chunk && end != size) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		let request = FileWriteRequest {
			scratch_space_id: context.scratch_space_id().to_owned(),
			run_id: run_id.to_owned(),
			path: path.to_owned(),
			data: STANDARD.encode(&buffer[..filled]),
			offset,
			final_chunk,
			mode,
		};
		let written = match send_chunk(outside, context, &request).await? {
			Ok(written) => written,
			Err(end) => return Ok(Written::Unfinished(end)),
		};
		if final_chunk {
			return Ok(Written::Whole(written));
		}
		offset = end;
	}
}

/// Start the Pod for a tool that needs it at once.
pub async fn started(outside: &mut crate::OutsideTx, context: &PodContext) -> Result<()> {
	ensure(outside, context).await.map_err(tool_error)
}

#[cfg(test)]
mod tests;
