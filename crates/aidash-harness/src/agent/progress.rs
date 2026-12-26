//! Display-only Inference Progress of one attempt. Offers never block or fail
//! the provider call; stored batches stay within the per-item bound.
//! Closing Extraction request capture streams text-only wire bytes directly to
//! the disk-backed worker spool (ADR 0246) — zero RAM retention of up to 16 MiB
//! per slot, auto-deleted on completion, abort, expiry, or drop.
use aidash_application::{
	Result,
	ports::{
		InferenceProgressSink, RequestCaptureSink, cache::CacheProbe, execution::ExecutionStore,
	},
	worker_budget::{CapturedSpoolRequest, SpoolCapture, WorkerSpool},
};
use aidash_domain::{
	Run,
	memory::closing::MAX_WIRE_REQUEST_BYTES,
	model::WireApi,
	provider::progress::{
		FLUSH_BYTES, FLUSH_INTERVAL, InferenceAttemptId, InferenceProgress, MAX_PENDING_BYTES,
		MAX_PROGRESS_ITEM_BYTES,
	},
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::{sync::Notify, time::Instant};
use uuid::Uuid;

/// Bounds one display-only append, so a blocked progress write cannot hold an
/// already completed provider response past the worker lease.
pub(super) const APPEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Room for the storage encoding's formatting around one serialized item.
const STORAGE_SLACK: usize = 64;
/// Escaped text bytes per stored item, leaving room for the item's JSON envelope.
const TEXT_BUDGET: usize = MAX_PROGRESS_ITEM_BYTES - 2 * STORAGE_SLACK;

struct SpoolCaptureState {
	spool: Arc<WorkerSpool>,
	tenant: String,
	captured: Mutex<Option<CapturedSpoolRequest>>,
}

struct ActiveSpoolCapture {
	provider: String,
	wire: WireApi,
	session: Option<String>,
	writer: SpoolCapture,
	slot: Arc<SpoolCaptureState>,
}

impl RequestCaptureSink for ActiveSpoolCapture {
	fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
		self.writer.write_chunk(bytes)
	}

	fn finish(self: Box<Self>) -> Result<()> {
		let file = self.writer.finish()?;
		*self
			.slot
			.captured
			.lock()
			.unwrap_or_else(PoisonError::into_inner) = Some(CapturedSpoolRequest {
			provider: self.provider,
			wire: self.wire,
			session: self.session,
			captured_at: std::time::Instant::now(),
			file,
		});
		Ok(())
	}

	fn abort(self: Box<Self>) {
		// Dropping `self.writer` unlinks the temp file and releases spool capacity.
		drop(self);
	}
}

/// Coalesces offered progress until the flusher stores it.
pub(super) struct ProgressBuffer {
	started: Instant,
	/// Text that is not the Run's answer, such as an MCP sampling reply, is
	/// not displayed; tool-call assembly progress still is.
	withhold_text: bool,
	pending: Mutex<Pending>,
	capture: Option<Arc<SpoolCaptureState>>,
	pub(super) cache: Option<CacheProbe>,
	wake: Notify,
	closed: Notify,
}

#[derive(Default)]
struct Pending {
	items: Vec<InferenceProgress>,
	bytes: usize,
	offered: bool,
	finished: bool,
	closed: bool,
}

impl ProgressBuffer {
	/// `started` is when the provider call began; first-delta latency counts from it.
	#[cfg(test)]
	pub(super) fn new(started: Instant) -> Self {
		Self::withholding_text(started, false)
	}

	/// Text a call produces for someone other than the Run's reader, such as
	/// an MCP sampling reply, is not streamed.
	pub(super) fn withholding_text(started: Instant, withhold_text: bool) -> Self {
		Self {
			started,
			withhold_text,
			pending: Mutex::new(Pending::default()),
			capture: None,
			cache: None,
			wake: Notify::new(),
			closed: Notify::new(),
		}
	}

	/// Enable zero-RAM disk-backed Closing Extraction capture when opted in.
	/// Spool exhaustion or a disabled spool silently skips capture so ordinary
	/// inference never fails (ADR 0246).
	pub(super) fn with_spool_capture(
		mut self,
		capture: bool,
		spool: Arc<WorkerSpool>,
		tenant: String,
	) -> Self {
		self.capture = capture.then(|| {
			Arc::new(SpoolCaptureState {
				spool,
				tenant,
				captured: Mutex::new(None),
			})
		});
		self
	}

	/// Take the captured disk-backed request, discarding it if past the 15-minute TTL.
	pub(super) fn take_captured_request(&self) -> Option<CapturedSpoolRequest> {
		let captured = self
			.capture
			.as_ref()?
			.captured
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take()?;
		if captured.is_expired(std::time::Instant::now()) {
			// Drop immediately unlinks the expired spool file.
			drop(captured);
			return None;
		}
		Some(captured)
	}

	#[cfg(test)]
	pub(super) fn take_request(&self) -> Option<aidash_domain::memory::closing::WireRequest> {
		self.take_captured_request().and_then(|captured| {
			captured
				.into_wire_request(std::time::Instant::now())
				.ok()
				.flatten()
		})
	}

	fn pending(&self) -> MutexGuard<'_, Pending> {
		self.pending.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The provider call returned; the flusher stores the remainder and stops.
	pub(super) fn finish(&self) {
		self.pending().finished = true;
		self.wake.notify_one();
	}

	/// The Run may no longer publish this attempt's output. Drops what is
	/// pending and every later offer, so the flusher stores nothing more.
	pub(super) fn close(&self) {
		let mut pending = self.pending();
		pending.closed = true;
		pending.items = Vec::new();
		pending.bytes = 0;
		drop(pending);
		self.closed.notify_waiters();
		self.wake.notify_one();
	}

	/// Store pending progress every `FLUSH_INTERVAL`, or sooner once
	/// `FLUSH_BYTES` are pending, until the remainder after `finish` is stored.
	/// Called only after `finish`, it stores withheld progress in one pass.
	/// A failed or timed-out append ends progress for this attempt; inference
	/// continues.
	pub(super) async fn flush(
		&self,
		store: &dyn ExecutionStore,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
	) {
		struct StoreWriter<'a> {
			store: &'a dyn ExecutionStore,
			run: &'a Run,
			token: Uuid,
			attempt: InferenceAttemptId,
		}
		#[async_trait::async_trait]
		impl aidash_application::ports::execution::InferenceProgressWriter for StoreWriter<'_> {
			async fn append(&self, batch: &[InferenceProgress]) -> aidash_application::Result<()> {
				self.store
					.append_inference_progress(self.run, self.token, self.attempt, batch)
					.await
			}
		}
		let writer = StoreWriter {
			store,
			run,
			token,
			attempt,
		};
		self.flush_with(run.id, attempt, &writer).await;
	}

	/// Owned-writer variant of [`Self::flush`] used by the isolated progress
	/// flusher task in `advance_step` (ADR 0234).
	pub(super) async fn flush_with(
		&self,
		run_id: Uuid,
		attempt: InferenceAttemptId,
		writer: &dyn aidash_application::ports::execution::InferenceProgressWriter,
	) {
		let mut first = true;
		loop {
			if first {
				first = false;
			} else {
				let _ = tokio::time::timeout(FLUSH_INTERVAL, self.wake.notified()).await;
			}
			let (items, finished) = {
				let mut pending = self.pending();
				pending.bytes = 0;
				(std::mem::take(&mut pending.items), pending.finished)
			};
			let batch = bounded(items);
			// Refusal may race with taking and bounding this batch. Subscribe
			// before checking to also cancel an append waiting for storage.
			let closed = self.closed.notified();
			if self.pending().closed {
				return;
			}
			let appended = if batch.is_empty() {
				Ok(())
			} else {
				tokio::select! {
					biased;
					_ = closed => return,
					result = tokio::time::timeout(APPEND_TIMEOUT, writer.append(&batch)) => result,
				}
				.unwrap_or_else(|_| {
					Err(aidash_application::Error::Unavailable(
						"progress append timed out".into(),
					))
				})
			};
			if let Err(error) = appended {
				tracing::warn!(run_id = %run_id, %attempt, %error, "inference progress append failed; progress display stops for this attempt");
				self.close();
				return;
			}
			if finished {
				return;
			}
		}
	}
}

impl InferenceProgressSink for ProgressBuffer {
	fn begin_request_capture(
		&self,
		wire: WireApi,
		provider: &str,
		session: Option<&str>,
		content_length: u64,
	) -> Option<Box<dyn RequestCaptureSink>> {
		let state = self.capture.as_ref()?;
		// Clear any prior attempt's capture so a retry replaces it cleanly.
		state
			.captured
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take();
		if content_length > MAX_WIRE_REQUEST_BYTES as u64 {
			return None;
		}
		let writer = match SpoolCapture::open(&state.spool, &state.tenant, content_length) {
			Ok(writer) => writer,
			Err(error) => {
				// Spool exhaustion or disabled spool never fails ordinary inference.
				tracing::debug!(%error, "closing extraction spool unavailable; will fall back to journal");
				return None;
			}
		};
		Some(Box::new(ActiveSpoolCapture {
			provider: provider.into(),
			wire,
			session: session.map(str::to_owned),
			writer,
			slot: state.clone(),
		}))
	}

	fn cache_probe(&self) -> Option<&CacheProbe> {
		self.cache.as_ref()
	}

	fn offer_request(
		&self,
		wire: WireApi,
		provider: &str,
		body: &serde_json::Value,
		session: Option<&str>,
	) {
		use aidash_domain::memory::closing::WireRequest;
		let Some(state) = &self.capture else {
			return;
		};
		// Clear any prior attempt's capture (including when the retry carries media).
		state
			.captured
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take();
		if !WireRequest::text_only(body) {
			return;
		}
		let Ok(serialized) = serde_json::to_vec(body) else {
			return;
		};
		if serialized.len() > MAX_WIRE_REQUEST_BYTES {
			return;
		}
		let Ok(mut writer) =
			SpoolCapture::open(&state.spool, &state.tenant, serialized.len() as u64)
		else {
			return;
		};
		if writer.write_chunk(&serialized).is_err() {
			return;
		}
		let Ok(file) = writer.finish() else {
			return;
		};
		*state
			.captured
			.lock()
			.unwrap_or_else(PoisonError::into_inner) = Some(CapturedSpoolRequest {
			provider: provider.into(),
			wire,
			session: session.map(str::to_owned),
			captured_at: std::time::Instant::now(),
			file,
		});
	}

	fn offer(&self, progress: InferenceProgress) {
		if self.withhold_text && matches!(progress, InferenceProgress::Text { .. }) {
			return;
		}
		let mut pending = self.pending();
		if pending.closed {
			return;
		}
		if !std::mem::replace(&mut pending.offered, true) {
			metrics::histogram!("aidash_inference_first_delta_seconds")
				.record(self.started.elapsed().as_secs_f64());
		}
		let weight = progress.weight();
		if pending.bytes.saturating_add(weight) > MAX_PENDING_BYTES {
			metrics::counter!("aidash_inference_progress_coalesced_total").increment(1);
			return;
		}
		let Pending { items, bytes, .. } = &mut *pending;
		let mut merged = false;
		if let Some(last) = items.last_mut() {
			let before = last.weight();
			if last.absorb(&progress) {
				*bytes = *bytes - before + last.weight();
				merged = true;
			}
		}
		if !merged {
			items.push(progress);
			*bytes += weight;
		}
		if *bytes >= FLUSH_BYTES {
			self.wake.notify_one();
		}
	}
}

/// Split text so each stored item serializes within `MAX_PROGRESS_ITEM_BYTES`;
/// status that cannot fit is dropped and counted like other lost progress.
fn bounded(items: Vec<InferenceProgress>) -> Vec<InferenceProgress> {
	let mut batch = Vec::with_capacity(items.len());
	for item in items {
		match item {
			InferenceProgress::Text { text } => split_text(text, &mut batch),
			item => {
				if serde_json::to_vec(&item)
					.is_ok_and(|encoded| encoded.len() + STORAGE_SLACK <= MAX_PROGRESS_ITEM_BYTES)
				{
					batch.push(item);
				} else {
					metrics::counter!("aidash_inference_progress_coalesced_total").increment(1);
				}
			}
		}
	}
	batch
}

fn split_text(text: String, batch: &mut Vec<InferenceProgress>) {
	if text.is_empty() {
		return;
	}
	let mut cuts = Vec::new();
	let mut size = 0;
	for (index, character) in text.char_indices() {
		let width = escaped_len(character);
		if size + width > TEXT_BUDGET {
			cuts.push(index);
			size = 0;
		}
		size += width;
	}
	if cuts.is_empty() {
		batch.push(InferenceProgress::Text { text });
		return;
	}
	let mut start = 0;
	for cut in cuts.into_iter().chain(std::iter::once(text.len())) {
		batch.push(InferenceProgress::Text {
			text: text[start..cut].to_owned(),
		});
		start = cut;
	}
}

/// Bytes of `character` inside a JSON string.
fn escaped_len(character: char) -> usize {
	match character {
		'"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
		'\0'..='\u{1f}' => 6,
		character => character.len_utf8(),
	}
}

#[cfg(test)]
mod tests;
