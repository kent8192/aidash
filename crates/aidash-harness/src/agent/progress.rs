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
pub struct ProgressBuffer {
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
	/// Active scoped drain supervisor for the in-flight storage append. Sealed
	/// synchronously by [`ProgressBuffer::close`] under this mutex so no append
	/// admitted after refusal can reach storage or leave a nested DB task alive.
	active_append: Option<aidash_application::task_group::DrainSupervisor>,
	/// Optional one-shot test barrier fired at the start of the append child
	/// task before checking closure or calling the writer.
	before_append_barrier: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl ProgressBuffer {
	/// `started` is when the provider call began; first-delta latency counts from it.
	#[cfg(test)]
	pub(super) fn new(started: Instant) -> Self {
		Self::withholding_text(started, false)
	}

	/// Text a call produces for someone other than the Run's reader, such as
	/// an MCP sampling reply, is not streamed.
	pub fn withholding_text(started: Instant, withhold_text: bool) -> Self {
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
	pub fn finish(&self) {
		self.pending().finished = true;
		self.wake.notify_one();
	}

	/// Arm a one-shot barrier inside the append child task between taking a
	/// batch in [`Self::flush_with`] and invoking the writer (tests only).
	#[doc(hidden)]
	pub fn pause_before_append_once(&self, entered: Arc<Notify>, release: Arc<Notify>) {
		self.pending().before_append_barrier = Some((entered, release));
	}

	/// The Run may no longer publish this attempt's output. Drops what is
	/// pending and every later offer, and synchronously cancels/seals any
	/// active append supervisor so no pending or nested DB write survives.
	pub fn close(&self) {
		let active = {
			let mut pending = self.pending();
			pending.closed = true;
			pending.items = Vec::new();
			pending.bytes = 0;
			pending.active_append.take()
		};
		if let Some(supervisor) = active {
			supervisor.request_cancel_all();
		}
		self.closed.notify_waiters();
		self.wake.notify_waiters();
	}

	/// Store withheld progress in one pass after `finish` when inference
	/// completed and its sources still hold. A failed or timed-out append ends
	/// progress for this attempt; inference continues.
	pub(super) async fn flush(
		&self,
		store: &dyn ExecutionStore,
		run: &Run,
		token: Uuid,
		attempt: InferenceAttemptId,
	) {
		let items = {
			let mut pending = self.pending();
			if pending.closed {
				return;
			}
			pending.bytes = 0;
			std::mem::take(&mut pending.items)
		};
		let batch = bounded(items);
		if batch.is_empty() || self.pending().closed {
			return;
		}
		let appended = tokio::time::timeout(
			APPEND_TIMEOUT,
			store.append_inference_progress(run, token, attempt, &batch),
		)
		.await
		.unwrap_or_else(|_| {
			Err(aidash_application::Error::Unavailable(
				"progress append timed out".into(),
			))
		});
		if let Err(error) = appended {
			tracing::warn!(run_id = %run.id, %attempt, %error, "inference progress append failed; progress display stops for this attempt");
			self.close();
		}
	}

	/// Store pending progress every `FLUSH_INTERVAL`, or sooner once
	/// `FLUSH_BYTES` are pending, until the remainder after `finish` is stored
	/// or `close` cancels the attempt. Runs each storage append in an isolated
	/// `TaskGroup` child so refusal aborts and physically joins a blocked
	/// append before returning (ADR 0234).
	pub async fn flush_with(
		self: &Arc<Self>,
		outside: &mut aidash_application::OutsideTx,
		run_id: Uuid,
		attempt: InferenceAttemptId,
		writer: Arc<dyn aidash_application::ports::execution::InferenceProgressWriter>,
		task_scope: Option<Arc<dyn aidash_application::ports::execution::worker::TaskScope>>,
	) {
		enum AppendRace {
			Closed,
			Appended(Result<()>),
		}
		struct CancelAppendOnDrop(Option<aidash_application::task_group::DrainSupervisor>);
		impl Drop for CancelAppendOnDrop {
			fn drop(&mut self) {
				if let Some(supervisor) = self.0.take() {
					supervisor.request_cancel_all();
				}
			}
		}

		let clear_active =
			|this: &Self, expected: &aidash_application::task_group::DrainSupervisor| {
				let mut pending = this.pending();
				if pending
					.active_append
					.as_ref()
					.is_some_and(|current| current.same_instance(expected))
				{
					pending.active_append = None;
				}
			};

		let mut first = true;
		loop {
			if first {
				first = false;
			} else {
				let wake = self.wake.notified();
				tokio::pin!(wake);
				wake.as_mut().enable();
				if self.pending().closed {
					return;
				}
				let _ = tokio::time::timeout(FLUSH_INTERVAL, &mut wake).await;
				if self.pending().closed {
					return;
				}
			}
			let (items, finished, barrier) = {
				let mut pending = self.pending();
				if pending.closed {
					return;
				}
				pending.bytes = 0;
				let items = std::mem::take(&mut pending.items);
				let barrier = if items.is_empty() {
					None
				} else {
					pending.before_append_barrier.take()
				};
				(items, pending.finished, barrier)
			};
			let batch = bounded(items);
			let appended = if batch.is_empty() {
				if self.pending().closed {
					return;
				}
				Ok(())
			} else {
				// Linearize batch admission with `close()` under the buffer
				// mutex. A `close()` before registration exits here without
				// spawning; a `close()` after registration synchronously seals
				// and cancels `append_sup`, preventing or aborting both the
				// append child and any nested DB task (e.g. `try_isolated_root_scoped`)
				// before `flush_with` returns while leaving the Run supervisor open.
				let append_sup = aidash_application::task_group::DrainSupervisor::new(1);
				{
					let mut pending = self.pending();
					if pending.closed {
						return;
					}
					pending.active_append = Some(append_sup.clone());
				}
				let mut cancel_guard = CancelAppendOnDrop(Some(append_sup.clone()));
				let mut watch_context = aidash_application::task_group::ChildContext::new();
				if let Some(supervisor) = aidash_application::task_group::current_drain_supervisor()
				{
					watch_context = watch_context.abort_under(supervisor);
				}
				let append_context = aidash_application::task_group::ChildContext::new()
					.abort_under(append_sup.clone());
				let mut race: aidash_application::TaskGroup<AppendRace> =
					aidash_application::TaskGroup::new();
				let watch_buf = Arc::clone(self);
				if race
					.try_spawn_with_context(outside, watch_context, async move {
						let closed = watch_buf.closed.notified();
						tokio::pin!(closed);
						closed.as_mut().enable();
						if watch_buf.pending().closed {
							return AppendRace::Closed;
						}
						closed.await;
						AppendRace::Closed
					})
					.is_err()
				{
					append_sup.abort_and_drain().await;
					cancel_guard.0 = None;
					clear_active(self, &append_sup);
					return;
				}
				let append_buf = Arc::clone(self);
				let append_writer = Arc::clone(&writer);
				let append_scope = task_scope.clone();
				if race
					.try_spawn_with_context(outside, append_context, async move {
						if let Some((entered, release)) = barrier {
							entered.notify_one();
							release.notified().await;
						}
						if append_buf.pending().closed {
							return AppendRace::Closed;
						}
						let work = async move {
							tokio::time::timeout(APPEND_TIMEOUT, append_writer.append(&batch))
								.await
								.unwrap_or_else(|_| {
									Err(aidash_application::Error::Unavailable(
										"progress append timed out".into(),
									))
								})
						};
						let result = match append_scope {
							Some(scope) => {
								aidash_application::ports::execution::worker::run_in_task_scope(
									scope, work,
								)
								.await
							}
							None => work.await,
						};
						AppendRace::Appended(result)
					})
					.is_err()
				{
					race.abort_and_join().await;
					append_sup.abort_and_drain().await;
					cancel_guard.0 = None;
					clear_active(self, &append_sup);
					return;
				}
				let outcome = race.join_first_unless_draining().await;
				// Await physical disposal of the append child and any nested
				// isolated DB tasks before clearing or returning.
				append_sup.abort_and_drain().await;
				cancel_guard.0 = None;
				clear_active(self, &append_sup);
				match outcome {
					None => return,
					Some(winner) => match winner.value {
						AppendRace::Closed => return,
						AppendRace::Appended(result) => result,
					},
				}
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
