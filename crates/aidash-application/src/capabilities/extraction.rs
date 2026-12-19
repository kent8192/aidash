//! The Runner extractor and page renderer, shared by Reference files, Drive
//! indexing and Reference Documents (#1168 decisions 6–8).
//!
//! An extraction first counts the document's pages, slides or sheets with a
//! short operation, then extracts with 30 s for each one (decision 6), so its
//! time follows its work and needs no operator setting.
//!
//! A Reference file keeps its own durable extraction intent (see
//! `references::drive`): it counts with [`count`] and settles with
//! [`settle_extraction`]. Drive indexing, Reference Documents and `page_image`
//! run one-shot operations: [`extract_held`] leaves the finished extraction on
//! the Runner so its text can be streamed in parts with [`stream_text`], and
//! [`release`] then removes it; [`extract_once`] and [`render_once`] do all of
//! it at once. Neither side holds a whole document; only a caller that asks for
//! it holds a whole text.
use crate::{Error, Result, ports::capabilities::runner::RunnerTransport};
pub use aidash_domain::capabilities::extraction as rules;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rules::{Bookmark, CountSummary, OperationRequest, OutputFile, RenderSummary, Summary};
use serde_json::{Value, json};
use uuid::Uuid;

/// Where fetched output bytes go, in order.
#[async_trait]
pub trait OutputSink: Send {
	async fn begin(&mut self, size: u64) -> Result<()>;
	async fn write(&mut self, bytes: &[u8]) -> Result<()>;
	/// The bytes are complete; `digest` is their SHA-256, as the Runner saw them.
	async fn finish(&mut self, digest: &str) -> Result<()>;
}

/// Fetching an output: the Runner requests, made with the caller's authority,
/// and the place the bytes go.
#[async_trait]
pub trait OutputTransfer: Send {
	async fn request(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value>;
	async fn begin(&mut self, size: u64) -> Result<()>;
	async fn write(&mut self, bytes: &[u8]) -> Result<()>;
	async fn finish(&mut self, digest: &str) -> Result<()>;
}

/// The original document, read in parts from wherever it is stored.
#[async_trait]
pub trait OriginalSource: Send {
	/// The bytes from `offset`, at most 4 MiB; empty only at the end.
	async fn read_part(&mut self, offset: u64) -> Result<Vec<u8>>;
}

/// What a one-shot operation needs: Runner requests, the original and a sink.
pub trait OneShotPort: OutputTransfer + OriginalSource {}
impl<T: OutputTransfer + OriginalSource> OneShotPort for T {}

/// The original an operation stages under `/references/original`.
#[derive(Debug, Clone)]
pub struct Original {
	pub size: u64,
	/// Lowercase hexadecimal SHA-256 of the bytes.
	pub digest: String,
}

/// How a one-shot operation reaches the Runner.
pub struct OneShot<'a> {
	pub transport: &'a dyn RunnerTransport,
	/// The Tenant the Runner charges the operation to.
	pub tenant: &'a str,
}

/// What a finished extraction found. Its text, if any, went to the sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
	pub summary: Summary,
	/// Whether the sink received the text.
	pub text: bool,
	/// The PDF's top-level bookmarks, for a Reference Document's table of contents.
	pub bookmarks: Vec<Bookmark>,
	/// Why the bookmarks were not kept, when the outline passed its bound.
	pub bookmarks_omitted: Option<String>,
}

/// The bookmarks are kept in the record of the document they belong to; an
/// outline past this many bytes would bloat that row, so it is left out and
/// the extraction says so (ADR 0146).
pub const MAX_OUTLINE_BYTES: u64 = 1 << 20;

/// How much work a document is, or why it cannot be extracted at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Counted {
	Units(u64),
	/// An extraction state such as `encrypted` or `unsupported`.
	Settled(String),
}

/// Copy a declared output of a terminal operation, part by part.
pub async fn fetch_output(
	transfer: &mut dyn OutputTransfer,
	operation: Uuid,
	file: &OutputFile,
) -> Result<()> {
	transfer.begin(file.size).await?;
	let mut offset = 0_u64;
	while offset < file.size {
		let bytes = fetch_part(transfer, operation, file, offset).await?;
		transfer.write(&bytes).await?;
		offset += bytes.len() as u64;
	}
	transfer.finish(&file.digest).await
}

async fn fetch_part(
	transfer: &mut dyn OutputTransfer,
	operation: Uuid,
	file: &OutputFile,
	offset: u64,
) -> Result<Vec<u8>> {
	let part = transfer
		.request(
			"GET",
			&format!(
				"/v1/operations/{operation}/files/{}?offset={offset}",
				file.object_id
			),
			None,
		)
		.await?;
	let bytes = STANDARD
		.decode(part["data"].as_str().ok_or(Error::Forbidden)?)
		.map_err(|_| Error::Invalid("EXTRACTION_RESULT".into()))?;
	if bytes.is_empty() || offset + bytes.len() as u64 > file.size {
		return Err(Error::Conflict("EXTRACTION_OUTPUT_CHANGED".into()));
	}
	Ok(bytes)
}

/// The bookmarks a finished extraction wrote, read in parts, or why they were
/// left out.
async fn bookmarks(
	transfer: &mut dyn OutputTransfer,
	operation: Uuid,
	observed: &Value,
	summary: &Summary,
) -> Result<(Vec<Bookmark>, Option<String>)> {
	let Some(file) = summary
		.outline
		.as_deref()
		.and_then(|name| rules::output_file(observed, name))
	else {
		return Ok((Vec::new(), None));
	};
	if file.size > MAX_OUTLINE_BYTES {
		return Ok((
			Vec::new(),
			Some(format!(
				"the outline is {} bytes, more than the {MAX_OUTLINE_BYTES} a record keeps",
				file.size
			)),
		));
	}
	let mut bytes = Vec::new();
	while (bytes.len() as u64) < file.size {
		let part = fetch_part(transfer, operation, &file, bytes.len() as u64).await?;
		bytes.extend_from_slice(&part);
	}
	let bookmarks =
		serde_json::from_slice(&bytes).map_err(|_| Error::Invalid("EXTRACTION_RESULT".into()))?;
	Ok((bookmarks, None))
}

/// Read a completed extraction: its summary, its bookmarks, and its text. `None`
/// when the operation printed no whole summary or named an output it did not
/// write, which the caller records as a failed extraction.
pub async fn settle_extraction(
	transfer: &mut dyn OutputTransfer,
	operation: Uuid,
	observed: &Value,
) -> Result<Option<Extracted>> {
	let Some((summary, text)) = finished(observed) else {
		return Ok(None);
	};
	let (bookmarks, bookmarks_omitted) = bookmarks(transfer, operation, observed, &summary).await?;
	if let Some(file) = &text {
		fetch_output(transfer, operation, file).await?;
	}
	Ok(Some(Extracted {
		summary,
		text: text.is_some(),
		bookmarks,
		bookmarks_omitted,
	}))
}

/// The summary of a completed extraction and its text file, if it wrote one.
fn finished(observed: &Value) -> Option<(Summary, Option<OutputFile>)> {
	let summary = rules::summary::<Summary>(observed)?;
	if !rules::state_supported(&summary.state) {
		return None;
	}
	let text = match summary.output.as_deref() {
		Some(name) => Some(rules::output_file(observed, name)?),
		None => None,
	};
	Some((summary, text))
}

/// A one-shot operation's Runner requests, charged to its Tenant, its original
/// and the sink its output goes to.
struct Transport<'a> {
	transport: &'a dyn RunnerTransport,
	tenant: &'a str,
	source: &'a mut dyn OriginalSource,
	sink: Option<&'a mut dyn OutputSink>,
}

/// A Runner request charged to `tenant`.
async fn send(
	transport: &dyn RunnerTransport,
	tenant: &str,
	method: &str,
	path: &str,
	body: Option<Value>,
) -> Result<Value> {
	let mut body = body;
	if method == "POST"
		&& path == "/v1/operations"
		&& let Some(input) = &mut body
	{
		input["usage_tenant"] = json!(tenant);
	}
	transport.request(method, path, body.as_ref()).await
}

fn no_sink() -> Error {
	Error::Internal("one-shot operation has no output sink".into())
}

#[async_trait]
impl OutputTransfer for Transport<'_> {
	async fn request(&mut self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
		send(self.transport, self.tenant, method, path, body).await
	}
	async fn begin(&mut self, size: u64) -> Result<()> {
		self.sink.as_mut().ok_or_else(no_sink)?.begin(size).await
	}
	async fn write(&mut self, bytes: &[u8]) -> Result<()> {
		self.sink.as_mut().ok_or_else(no_sink)?.write(bytes).await
	}
	async fn finish(&mut self, digest: &str) -> Result<()> {
		self.sink.as_mut().ok_or_else(no_sink)?.finish(digest).await
	}
}

#[async_trait]
impl OriginalSource for Transport<'_> {
	async fn read_part(&mut self, offset: u64) -> Result<Vec<u8>> {
		self.source.read_part(offset).await
	}
}

fn terminal(observed: &Value) -> bool {
	matches!(
		observed["status"].as_str(),
		Some("completed" | "failed" | "cancelled" | "uncertain")
	) && observed["termination_confirmed"] == true
}

/// Run one operation to its end and return what the Runner observed. The
/// caller fetches outputs before [`acknowledge`] releases them. An operation
/// this gives up on after creating it is cancelled and, once it ends,
/// acknowledged, so the Runner does not keep its record and files.
async fn run(
	port: &mut dyn OneShotPort,
	original: &Original,
	request: &OperationRequest<'_>,
) -> Result<Value> {
	let observed = port
		.request("POST", "/v1/operations", Some(request.body()))
		.await?;
	let result = drive(port, original, request, observed).await;
	if result.is_err() {
		abandon(port, request.operation, request.digest).await;
	}
	result
}

/// Stage the original, start the operation and wait for its end.
async fn drive(
	port: &mut dyn OneShotPort,
	original: &Original,
	request: &OperationRequest<'_>,
	mut observed: Value,
) -> Result<Value> {
	let path = format!("/v1/operations/{}", request.operation);
	if observed["status"] == "awaiting_files" {
		let mut offset = 0_u64;
		while offset < original.size {
			let bytes = port.read_part(offset).await?;
			if bytes.is_empty() {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			port.request(
				"POST",
				&format!("{path}/inputs/{}?offset={offset}", request.file),
				Some(json!({"data":STANDARD.encode(&bytes)})),
			)
			.await?;
			offset += bytes.len() as u64;
		}
		observed = port.request("POST", &format!("{path}/start"), None).await?;
	}
	// The Runner stops the operation at its time. Past that, sandbox start-up
	// and a margin for collecting output, an unsettled operation is not waited on.
	let deadline = tokio::time::Instant::now()
		+ std::time::Duration::from_secs(
			request.seconds + rules::BUDGET_MARGIN_SECONDS * 4 + rules::DOCUMENT_START_SECONDS,
		);
	let mut pause = std::time::Duration::from_millis(250);
	while !terminal(&observed) {
		if observed["status"] == "absent" {
			return Err(Error::Conflict(
				"RUNTIME_UNAVAILABLE: the Runner lost the operation".into(),
			));
		}
		if tokio::time::Instant::now() >= deadline {
			return Err(Error::Conflict(
				"RUNTIME_UNAVAILABLE: the Runner did not settle the operation after its time"
					.into(),
			));
		}
		tokio::time::sleep(pause).await;
		pause = (pause * 2).min(std::time::Duration::from_secs(2));
		observed = port.request("GET", &path, None).await?;
	}
	Ok(observed)
}

/// Cancel an operation given up on and acknowledge it once it ends. The
/// Runner acknowledges only an ended operation, so a short wait follows the
/// cancel; one that has not ended by then stays for the Runner's own cleanup.
async fn abandon(port: &mut dyn OutputTransfer, operation: Uuid, digest: &str) {
	let path = format!("/v1/operations/{operation}");
	// A Runner that does not take the cancel is not asked again here.
	let Ok(mut observed) = port.request("POST", &format!("{path}/cancel"), None).await else {
		tracing::warn!(%operation, "a one-shot Runner operation given up on could not be cancelled");
		return;
	};
	let mut pause = std::time::Duration::from_millis(250);
	for _ in 0..ABANDON_POLLS {
		if terminal(&observed) {
			acknowledge(port, operation, digest).await;
			return;
		}
		tokio::time::sleep(pause).await;
		pause = (pause * 2).min(std::time::Duration::from_secs(2));
		observed = port
			.request("GET", &path, None)
			.await
			.unwrap_or(Value::Null);
	}
	tracing::warn!(%operation, "a cancelled one-shot Runner operation did not end in time to be acknowledged");
}

/// How often [`abandon`] looks for the end of a cancelled operation: about
/// ten seconds in all.
const ABANDON_POLLS: usize = 8;

/// A terminal operation that did not complete: the Runner, not the document,
/// ended it (a killed or timed-out sandbox, a cancel, a lost outcome). The
/// document reads as unreadable only from a completed operation's summary, so
/// this is an error the caller retries.
fn ended_without_completing(observed: &Value) -> Error {
	Error::Conflict(format!(
		"RUNTIME_UNAVAILABLE: the Runner operation ended {}",
		observed["status"].as_str().unwrap_or("without a status")
	))
}

/// Release a terminal operation's record and files on the Runner.
async fn acknowledge(port: &mut dyn OutputTransfer, operation: Uuid, digest: &str) {
	if let Err(error) = port
		.request(
			"POST",
			&format!("/v1/operations/{operation}/ack"),
			Some(json!({"digest":digest})),
		)
		.await
	{
		tracing::warn!(%operation, %error, "a one-shot Runner operation stays unacknowledged");
	}
}

/// A fresh operation, area and staged file identity for each attempt; the
/// Runner removes the operation once its result was collected.
fn one_shot_request<'a>(
	original: &'a Original,
	code: &'a str,
	seconds: u64,
	work_units: u64,
	outputs: &'a [&'a str],
	digest: &'a str,
) -> OperationRequest<'a> {
	OperationRequest {
		operation: Uuid::new_v4(),
		area: Uuid::new_v4(),
		digest,
		code,
		seconds,
		file: Uuid::new_v4(),
		size: original.size,
		file_digest: &original.digest,
		outputs,
		work_units,
		release_on_ack: true,
	}
}

/// Count the pages, slides or sheets of `original` with a short operation,
/// so the extraction can be given 30 s for each (#1168 decision 6).
pub async fn count(port: &mut dyn OneShotPort, original: &Original) -> Result<Counted> {
	let (code, seconds) = rules::count_command();
	let digest = aidash_domain::registry::rules::digest(&json!(["count", original.digest]));
	let request = one_shot_request(original, &code, seconds, 0, &[], &digest);
	let observed = run(port, original, &request).await?;
	acknowledge(port, request.operation, &digest).await;
	if observed["status"] != "completed" {
		return Err(ended_without_completing(&observed));
	}
	let summary = rules::summary::<CountSummary>(&observed);
	Ok(match summary {
		Some(CountSummary {
			units: Some(units),
			state,
		}) if state == "counted" => Counted::Units(units),
		Some(CountSummary { state, .. }) if rules::state_supported(&state) => {
			Counted::Settled(state)
		}
		_ => Counted::Settled("extraction_failed".into()),
	})
}

/// A finished extraction left on the Runner, its text not yet fetched.
#[derive(Debug, Clone)]
pub struct Held {
	operation: Uuid,
	digest: String,
	text: Option<OutputFile>,
	pub extracted: Extracted,
}

impl Held {
	fn settled(state: String) -> Self {
		Self {
			operation: Uuid::nil(),
			digest: String::new(),
			text: None,
			extracted: Extracted {
				summary: Summary {
					state,
					..Summary::default()
				},
				text: false,
				bookmarks: Vec::new(),
				bookmarks_omitted: None,
			},
		}
	}
	/// The size of the extracted text, if the extraction wrote any.
	pub fn text_bytes(&self) -> Option<u64> {
		self.text.as_ref().map(|file| file.size)
	}
}

/// Count and extract `original` on the Runner and leave its text there, so
/// the caller can decide what to do before streaming it with [`stream_text`].
/// Call [`release`] once done. A completed extraction whose summary says the
/// document could not be read settles with `extraction_failed`; an operation
/// the Runner ended without completing is an error, tried again later.
pub async fn extract_held(
	shot: &OneShot<'_>,
	source: &mut dyn OriginalSource,
	original: &Original,
) -> Result<Held> {
	let mut port = Transport {
		transport: shot.transport,
		tenant: shot.tenant,
		source,
		sink: None,
	};
	let units = match count(&mut port, original).await? {
		Counted::Units(units) => units,
		Counted::Settled(state) => return Ok(Held::settled(state)),
	};
	let (code, seconds) = rules::extraction_command(units);
	let digest = aidash_domain::registry::rules::digest(&json!([
		"extract/once",
		shot.tenant,
		original.digest
	]));
	let outputs = [rules::EXTRACTION_OUTPUT, rules::OUTLINE_OUTPUT];
	let request = one_shot_request(original, &code, seconds, units, &outputs, &digest);
	let observed = run(&mut port, original, &request).await?;
	if observed["status"] != "completed" {
		acknowledge(&mut port, request.operation, &digest).await;
		return Err(ended_without_completing(&observed));
	}
	// A completed operation without a whole summary is the document's doing:
	// the script prints one for every document it can read.
	let Some((summary, text)) = finished(&observed) else {
		acknowledge(&mut port, request.operation, &digest).await;
		return Ok(Held::settled("extraction_failed".into()));
	};
	let (bookmarks, bookmarks_omitted) =
		match bookmarks(&mut port, request.operation, &observed, &summary).await {
			Ok(found) => found,
			Err(error) => {
				acknowledge(&mut port, request.operation, &digest).await;
				return Err(error);
			}
		};
	Ok(Held {
		operation: request.operation,
		digest,
		extracted: Extracted {
			summary,
			text: text.is_some(),
			bookmarks,
			bookmarks_omitted,
		},
		text,
	})
}

/// Stream a held extraction's text into `sink`, part by part.
pub async fn stream_text(shot: &OneShot<'_>, held: &Held, sink: &mut dyn OutputSink) -> Result<()> {
	let Some(file) = &held.text else {
		return Ok(());
	};
	let mut empty = Empty;
	let mut port = Transport {
		transport: shot.transport,
		tenant: shot.tenant,
		source: &mut empty,
		sink: Some(sink),
	};
	fetch_output(&mut port, held.operation, file).await
}

/// Remove a held extraction from the Runner.
pub async fn release(shot: &OneShot<'_>, held: &Held) {
	if held.operation.is_nil() {
		return;
	}
	let mut empty = Empty;
	let mut port = Transport {
		transport: shot.transport,
		tenant: shot.tenant,
		source: &mut empty,
		sink: None,
	};
	acknowledge(&mut port, held.operation, &held.digest).await;
}

struct Empty;

#[async_trait]
impl OriginalSource for Empty {
	async fn read_part(&mut self, _: u64) -> Result<Vec<u8>> {
		Ok(Vec::new())
	}
}

/// Extract `original` on the Runner now and stream its text into `sink`.
/// Reference Documents use this (#1168 decision 7); an extraction that fails
/// is refused with `EXTRACTION_FAILED`.
pub async fn extract_once(
	shot: &OneShot<'_>,
	source: &mut dyn OriginalSource,
	original: &Original,
	sink: &mut dyn OutputSink,
) -> Result<Extracted> {
	let held = extract_held(shot, source, original).await?;
	let streamed = stream_text(shot, &held, sink).await;
	release(shot, &held).await;
	streamed?;
	if held.extracted.summary.state == "extraction_failed" {
		return Err(Error::Conflict("EXTRACTION_FAILED".into()));
	}
	Ok(held.extracted)
}

/// Read one document location on the Runner. Image requests stream the PNG
/// into `sink`. Text-only requests return a bounded excerpt in the summary.
pub async fn render_once(
	shot: &OneShot<'_>,
	source: &mut dyn OriginalSource,
	original: &Original,
	target: &rules::PageTarget,
	sink: &mut dyn OutputSink,
) -> Result<RenderSummary> {
	if target.page == 0 {
		return Err(Error::Invalid(
			"PAGE_OUT_OF_RANGE: pages are counted from 1".into(),
		));
	}
	let code = rules::render_command(target);
	let digest = aidash_domain::registry::rules::digest(&json!([
		"render/once",
		shot.tenant,
		original.digest,
		target
	]));
	let outputs: &[&str] = if target.text_only {
		&[]
	} else {
		&[rules::PAGE_IMAGE_OUTPUT]
	};
	// One page: its 30 s and the start allowance.
	let request = one_shot_request(
		original,
		&code,
		rules::document_seconds(1),
		1,
		outputs,
		&digest,
	);
	let mut port = Transport {
		transport: shot.transport,
		tenant: shot.tenant,
		source,
		sink: Some(sink),
	};
	let observed = run(&mut port, original, &request).await?;
	let result = async {
		if observed["status"] != "completed" {
            if observed["deadline_expired"] == true {
                return Err(page_timeout());
            }
            let cause = &observed["error"];
            let code = cause["code"].as_str().unwrap_or("UNKNOWN");
            let diagnostic = cause["message"].as_str().unwrap_or("No Runner diagnostic");
            let detail: String = format!("{code:.64}: {diagnostic:.512}").chars()
                .map(|c| if c.is_control() { ' ' } else { c }).collect();
            return Err(Error::Conflict(format!("PAGE_IMAGE_FAILED: {detail}")));
        }
        let summary = rules::summary::<RenderSummary>(&observed)
            .ok_or_else(|| Error::Conflict("PAGE_IMAGE_FAILED".into()))?;
		match summary.state.as_str() {
			"sheets" if target.visual.list_sheets => return Ok(summary),
            "text" if target.text_only => return Ok(summary),
            "ready" if !target.text_only => {}
            "visible_sheet_required" => return Err(Error::Invalid("VISIBLE_SHEET_REQUIRED: select a visible worksheet by name".into())),
            "hidden_slide" => return Err(Error::Invalid(format!("HIDDEN_SLIDE: skipped slide {} of {}; use visual.include_hidden only when explicitly requested", target.page, summary.page_count.unwrap_or(0)))),
            "invalid_selector" | "invalid_cell_range" => return Err(Error::Invalid(format!("Invalid document selection: {}", summary.state))),
            "page_out_of_range" => {
				return Err(Error::Invalid(format!(
					"PAGE_OUT_OF_RANGE: the document has {} pages",
					summary.page_count.unwrap_or(0)
				)));
			}
			"unsupported" => {
				return Err(Error::Invalid(
					"PAGE_IMAGE_UNSUPPORTED: select a PDF, DOCX, PPTX or XLSX document".into(),
				));
			}
			"revisions_unavailable" => return Err(Error::Invalid("The document could not be displayed with revisions applied".into())),
            "office_timeout" => return Err(Error::Invalid("OFFICE_TIMEOUT: exporting the document exceeded 90 s".into())),
			"page_timeout" => return Err(page_timeout()),
            _ => return Err(Error::Conflict("PAGE_IMAGE_FAILED".into())),
		}
		let file = rules::output_file(&observed, rules::PAGE_IMAGE_OUTPUT)
			.ok_or_else(|| Error::Conflict("PAGE_IMAGE_FAILED".into()))?;
		fetch_output(&mut port, request.operation, &file).await?;
		Ok(summary)
	}
	.await;
	acknowledge(&mut port, request.operation, &digest).await;
	result
}

/// An [`OutputSink`] that keeps the bytes in memory, for small output the
/// caller uses at once, such as a page image.
#[derive(Debug, Default)]
pub struct Collected {
	pub bytes: Vec<u8>,
	pub digest: Option<String>,
}

#[async_trait]
impl OutputSink for Collected {
	async fn begin(&mut self, size: u64) -> Result<()> {
		self.bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0).min(64 << 20));
		Ok(())
	}
	async fn write(&mut self, bytes: &[u8]) -> Result<()> {
		self.bytes.extend_from_slice(bytes);
		Ok(())
	}
	async fn finish(&mut self, digest: &str) -> Result<()> {
		use sha2::Digest as _;
		if format!("{:x}", sha2::Sha256::digest(&self.bytes)) != digest {
			return Err(Error::Conflict("EXTRACTION_OUTPUT_CHANGED".into()));
		}
		self.digest = Some(digest.to_owned());
		Ok(())
	}
}

fn page_timeout() -> Error {
	Error::Invalid("PAGE_TIMEOUT: the page took longer than 30 s to draw".into())
}

#[cfg(test)]
mod tests;
