//! Streaming HTTP inference request serializer with incremental base64,
//! single-source `Content-Length`, pre-egress integrity checks, upload stall
//! separation, and disk-backed request capture (ADR 0246).
use crate::{Error, Result};
use aidash_application::ports::RequestCaptureSink;
use aidash_domain::media::MediaHandle;
use aidash_domain::provider::{
	ContentPart,
	wire::{WireBody, WireSegment},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::stream;
use sha2::{Digest as _, Sha256};
use std::{
	collections::BTreeMap,
	io,
	sync::{Arc, Mutex, PoisonError},
	time::Duration,
};
use tokio::{io::AsyncReadExt, time::Instant};

/// Opened verified media stream held alive for the duration of HTTP upload.
pub struct OpenedMedia {
	pub reader: aidash_application::ports::blob_store::BlobReader,
	pub size_bytes: u64,
	pub sha256: String,
	/// Keeps any disk-backed spool file alive and its capacity reserved until dropped.
	pub _guard: Option<Box<dyn Send + Sync>>,
}

/// Reopens [`MediaHandle`]s at HTTP dispatch and on retry after rechecking authority (ADR 0246).
#[async_trait::async_trait]
pub trait MediaOpener: Send + Sync {
	/// Recheck current execution authority for `handle` on initial send, 401 retry,
	/// history replay, and worker restart.
	async fn recheck_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
	) -> Result<()>;

	/// Open a stream for `handle`. When `handle.requires_pre_egress_spool()` is true,
	/// implementations MUST copy to the disk-backed worker spool and verify exact
	/// byte length and SHA-256 BEFORE returning (zero bytes sent upstream on corruption).
	async fn open(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handle: &MediaHandle,
	) -> Result<OpenedMedia>;

	/// Open every handle of one request before any byte is sent. An
	/// implementation that spools reserves the request's whole spool need at
	/// once before opening any file (#1957 H8), so a request never waits for
	/// spool while holding part of it.
	async fn open_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		handles: &[&MediaHandle],
	) -> Result<Vec<OpenedMedia>> {
		let mut opened = Vec::with_capacity(handles.len());
		for handle in handles {
			opened.push(self.open(outside, handle).await?);
		}
		Ok(opened)
	}
}

/// Fixed read chunk size (64 KiB). Intentionally NOT a multiple of 3 (65536 % 3 == 1)
/// so incremental base64 carry logic is exercised uniformly across arbitrary chunks.
pub(crate) const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Stateful standard base64 encoder preserving 3-byte alignment across arbitrary
/// chunk sizes without emitting intermediate `=` padding.
pub(crate) struct IncrementalBase64 {
	carry: [u8; 3],
	carry_len: usize,
	raw_bytes: u64,
	b64_bytes: u64,
}

impl IncrementalBase64 {
	pub(crate) fn new() -> Self {
		Self {
			carry: [0; 3],
			carry_len: 0,
			raw_bytes: 0,
			b64_bytes: 0,
		}
	}

	pub(crate) fn push(&mut self, mut chunk: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
		if chunk.is_empty() {
			return Ok(());
		}
		self.raw_bytes = self
			.raw_bytes
			.checked_add(chunk.len() as u64)
			.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "media byte overflow"))?;
		if self.carry_len > 0 {
			let take = (3 - self.carry_len).min(chunk.len());
			self.carry[self.carry_len..self.carry_len + take].copy_from_slice(&chunk[..take]);
			self.carry_len += take;
			chunk = &chunk[take..];
			if self.carry_len == 3 {
				let mut encoded = [0u8; 4];
				STANDARD
					.encode_slice(self.carry, &mut encoded)
					.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
				out.extend_from_slice(&encoded);
				self.b64_bytes = self.b64_bytes.saturating_add(4);
				self.carry_len = 0;
			}
		}
		let full = (chunk.len() / 3) * 3;
		if full > 0 {
			let start = out.len();
			let encoded_len = (full / 3) * 4;
			out.resize(start + encoded_len, 0);
			let written = STANDARD
				.encode_slice(&chunk[..full], &mut out[start..start + encoded_len])
				.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
			debug_assert_eq!(written, encoded_len);
			self.b64_bytes = self.b64_bytes.saturating_add(written as u64);
		}
		let remainder = &chunk[full..];
		if !remainder.is_empty() {
			self.carry[..remainder.len()].copy_from_slice(remainder);
			self.carry_len = remainder.len();
		}
		Ok(())
	}

	pub(crate) fn finish(mut self, out: &mut Vec<u8>) -> io::Result<(u64, u64)> {
		if self.carry_len > 0 {
			let mut encoded = [0u8; 4];
			let written = STANDARD
				.encode_slice(&self.carry[..self.carry_len], &mut encoded)
				.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
			out.extend_from_slice(&encoded[..written]);
			self.b64_bytes = self.b64_bytes.saturating_add(written as u64);
			self.carry_len = 0;
		}
		Ok((self.raw_bytes, self.b64_bytes))
	}
}

/// Shared upload progress tracker separating upload stall timeouts from
/// response-header deadlines and total request deadlines.
struct UploadState {
	last_activity: Instant,
	finished_at: Option<Instant>,
	stalled: bool,
}

#[derive(Clone)]
pub(crate) struct UploadProgress(Arc<Mutex<UploadState>>);

impl UploadProgress {
	fn new() -> Self {
		Self(Arc::new(Mutex::new(UploadState {
			last_activity: Instant::now(),
			finished_at: None,
			stalled: false,
		})))
	}

	fn tick(&self) {
		let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		state.last_activity = Instant::now();
	}

	fn mark_finished(&self) {
		let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let now = Instant::now();
		state.last_activity = now;
		state.finished_at.get_or_insert(now);
	}

	fn mark_stalled(&self) {
		let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		state.stalled = true;
	}

	fn status(&self) -> (Instant, Option<Instant>, bool) {
		let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		(state.last_activity, state.finished_at, state.stalled)
	}
}

/// Prepared media sources opened (and, when required, spooled + verified) before
/// any byte of the HTTP request leaves the process.
pub(crate) struct PreparedMedia {
	opened: BTreeMap<usize, OpenedMedia>,
	inline: BTreeMap<usize, ContentPart>,
}

/// Recheck execution authority and open every referenced media slot before
/// opening the outbound HTTP stream.
///
/// Mutable Scratch Space, transcoded audio and unverified BlobStore objects are copied to the
/// disk-backed worker spool and SHA-256-verified inside `opener.open(...)`
/// before returning, guaranteeing 0 bytes leave the worker on corruption.
pub(crate) async fn prepare_media(
	outside: &mut aidash_application::OutsideTx,
	wire_body: &WireBody,
	parts: &[ContentPart],
	opener: Option<&dyn MediaOpener>,
) -> Result<PreparedMedia> {
	let mut opened = BTreeMap::new();
	let mut inline = BTreeMap::new();
	let mut handles = Vec::new();
	for segment in &wire_body.segments {
		let WireSegment::MediaBase64 { index } = segment else {
			continue;
		};
		if inline.contains_key(index) || handles.iter().any(|(slot, _)| slot == index) {
			continue;
		}
		let part = parts
			.get(*index)
			.ok_or_else(|| Error::Invalid("missing media part for wire slot".into()))?;
		match part {
			ContentPart::Handle(handle) => {
				handle.validate_metadata()?;
				let opener = opener.ok_or_else(|| {
					Error::Invalid(
						"streaming media handle requires a configured MediaOpener".into(),
					)
				})?;
				// Always recheck current execution authority on initial send,
				// 401 refresh retry, history replay, and worker restart.
				opener.recheck_authority(outside, handle).await?;
				handles.push((*index, &**handle));
			}
			ContentPart::Image { .. }
			| ContentPart::Audio { .. }
			| ContentPart::EncodedImage { .. } => {
				inline.insert(*index, part.clone());
			}
			ContentPart::Text(_) => {
				return Err(Error::Invalid("wire media slot points to text".into()));
			}
		}
	}
	if !handles.is_empty() {
		let opener = opener.ok_or_else(|| {
			Error::Invalid("streaming media handle requires a configured MediaOpener".into())
		})?;
		// One batch, so the request's spool is reserved whole (#1957 H8).
		let batch: Vec<_> = handles.iter().map(|(_, handle)| *handle).collect();
		let streams = opener.open_batch(outside, &batch).await?;
		if streams.len() != handles.len() {
			return Err(Error::Invalid(
				"media opener returned a partial batch".into(),
			));
		}
		for ((index, handle), stream) in handles.into_iter().zip(streams) {
			if stream.size_bytes != handle.size_bytes || stream.sha256 != handle.sha256 {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			opened.insert(index, stream);
		}
	}
	Ok(PreparedMedia { opened, inline })
}

/// Optional request capture guard ensuring `abort()` runs on early drop.
struct CaptureGuard(Option<Box<dyn RequestCaptureSink>>);

impl CaptureGuard {
	fn write(&mut self, bytes: &[u8]) {
		if let Some(sink) = self.0.as_mut()
			&& let Err(error) = sink.write_chunk(bytes)
		{
			tracing::debug!(%error, "request capture aborted");
			if let Some(sink) = self.0.take() {
				sink.abort();
			}
		}
	}

	fn finish(&mut self) {
		if let Some(sink) = self.0.take()
			&& let Err(error) = sink.finish()
		{
			tracing::debug!(%error, "request capture finish failed");
		}
	}
}

impl Drop for CaptureGuard {
	fn drop(&mut self) {
		if let Some(sink) = self.0.take() {
			sink.abort();
		}
	}
}

struct ActiveMediaStream {
	reader: aidash_application::ports::blob_store::BlobReader,
	expected_size: u64,
	expected_sha256: String,
	read_bytes: u64,
	hasher: Sha256,
	encoder: Option<IncrementalBase64>,
	_guard: Option<Box<dyn Send + Sync>>,
}

struct StreamState {
	segments: std::vec::IntoIter<WireSegment>,
	media: PreparedMedia,
	active: Option<ActiveMediaStream>,
	capture: CaptureGuard,
	expected_content_length: u64,
	emitted_bytes: u64,
	upload_stall: Duration,
	progress: UploadProgress,
	buffer: Vec<u8>,
}

impl StreamState {
	/// Finish the request capture and start the response-header
	/// deadline as soon as the last validated frame is produced. Hyper's HTTP/1
	/// writer stops polling once `Content-Length` bytes are written, so the
	/// terminal `None` poll may never come.
	fn finish_if_last(&mut self) {
		if self.active.is_none()
			&& self.emitted_bytes == self.expected_content_length
			&& self
				.segments
				.as_slice()
				.iter()
				.all(|segment| matches!(segment, WireSegment::Bytes(bytes) if bytes.is_empty()))
		{
			self.capture.finish();
			self.progress.mark_finished();
		}
	}
}

/// Build a streaming `reqwest::Body` and exact `Content-Length` from `wire_body`.
pub(crate) fn build_streaming_body(
	wire_body: WireBody,
	expected_content_length: u64,
	media: PreparedMedia,
	capture: Option<Box<dyn RequestCaptureSink>>,
	upload_stall: Duration,
) -> (reqwest::Body, UploadProgress) {
	let progress = UploadProgress::new();
	let is_text_only = wire_body.is_text_only();
	let state = StreamState {
		segments: wire_body.segments.into_iter(),
		media,
		active: None,
		capture: CaptureGuard(if is_text_only { capture } else { None }),
		expected_content_length,
		emitted_bytes: 0,
		upload_stall,
		progress: progress.clone(),
		buffer: vec![0u8; STREAM_CHUNK_BYTES],
	};

	let body_stream = stream::try_unfold(state, |mut state| async move {
		loop {
			if let Some(active) = state.active.as_mut() {
				let read =
					tokio::time::timeout(state.upload_stall, active.reader.read(&mut state.buffer))
						.await
						.map_err(|_| {
							state.progress.mark_stalled();
							io::Error::new(io::ErrorKind::TimedOut, "request upload stalled")
						})?;
				let n = read?;
				if n == 0 {
					if active.read_bytes != active.expected_size {
						return Err(io::Error::new(
							io::ErrorKind::UnexpectedEof,
							"OBJECT_INTEGRITY: short media read",
						));
					}
					let actual_sha = format!("{:x}", active.hasher.clone().finalize());
					if actual_sha != active.expected_sha256 {
						return Err(io::Error::new(
							io::ErrorKind::InvalidData,
							"OBJECT_INTEGRITY: media sha256 mismatch",
						));
					}
					let mut out = Vec::with_capacity(4);
					if let Some(encoder) = active.encoder.take() {
						encoder.finish(&mut out)?;
					}
					// Drop the reader and spool guard immediately when this media part finishes.
					state.active = None;
					if !out.is_empty() {
						state.emitted_bytes = state
							.emitted_bytes
							.checked_add(out.len() as u64)
							.ok_or_else(|| {
								io::Error::new(io::ErrorKind::InvalidData, "upload length overflow")
							})?;
						state.progress.tick();
						state.finish_if_last();
						return Ok(Some((Bytes::from(out), state)));
					}
					continue;
				}
				active.read_bytes = active
					.read_bytes
					.checked_add(n as u64)
					.filter(|&count| count <= active.expected_size)
					.ok_or_else(|| {
						io::Error::new(
							io::ErrorKind::InvalidData,
							"OBJECT_INTEGRITY: media grew past expected length",
						)
					})?;
				active.hasher.update(&state.buffer[..n]);
				let mut out = Vec::with_capacity((n / 3 + 2) * 4);
				if let Some(encoder) = active.encoder.as_mut() {
					encoder.push(&state.buffer[..n], &mut out)?;
				}
				if !out.is_empty() {
					state.emitted_bytes = state
						.emitted_bytes
						.checked_add(out.len() as u64)
						.ok_or_else(|| {
							io::Error::new(io::ErrorKind::InvalidData, "upload length overflow")
						})?;
					state.progress.tick();
					return Ok(Some((Bytes::from(out), state)));
				}
				continue;
			}

			let Some(segment) = state.segments.next() else {
				if state.emitted_bytes != state.expected_content_length {
					return Err(io::Error::new(
						io::ErrorKind::InvalidData,
						"OBJECT_INTEGRITY: emitted request body length differs from Content-Length",
					));
				}
				state.capture.finish();
				state.progress.mark_finished();
				return Ok(None);
			};

			match segment {
				WireSegment::Bytes(bytes) => {
					if bytes.is_empty() {
						continue;
					}
					state.capture.write(&bytes);
					state.emitted_bytes = state
						.emitted_bytes
						.checked_add(bytes.len() as u64)
						.ok_or_else(|| {
							io::Error::new(io::ErrorKind::InvalidData, "upload length overflow")
						})?;
					state.progress.tick();
					state.finish_if_last();
					return Ok(Some((Bytes::from(bytes), state)));
				}
				WireSegment::MediaBase64 { index } => {
					if let Some(opened) = state.media.opened.remove(&index) {
						state.active = Some(ActiveMediaStream {
							reader: opened.reader,
							expected_size: opened.size_bytes,
							expected_sha256: opened.sha256,
							read_bytes: 0,
							hasher: Sha256::new(),
							encoder: Some(IncrementalBase64::new()),
							_guard: opened._guard,
						});
						continue;
					}
					let Some(part) = state.media.inline.remove(&index) else {
						return Err(io::Error::new(
							io::ErrorKind::NotFound,
							"missing prepared media stream",
						));
					};
					match part {
						ContentPart::Image { bytes, .. } | ContentPart::Audio { bytes, .. } => {
							let sha256 = format!("{:x}", Sha256::digest(&bytes));
							let size = bytes.len() as u64;
							state.active = Some(ActiveMediaStream {
								reader: Box::pin(std::io::Cursor::new(bytes)),
								expected_size: size,
								expected_sha256: sha256,
								read_bytes: 0,
								hasher: Sha256::new(),
								encoder: Some(IncrementalBase64::new()),
								_guard: None,
							});
							continue;
						}
						ContentPart::EncodedImage { base64, .. } => {
							let raw = base64.into_bytes();
							state.emitted_bytes = state
								.emitted_bytes
								.checked_add(raw.len() as u64)
								.ok_or_else(|| {
									io::Error::new(
										io::ErrorKind::InvalidData,
										"upload length overflow",
									)
								})?;
							state.progress.tick();
							state.finish_if_last();
							return Ok(Some((Bytes::from(raw), state)));
						}
						ContentPart::Handle(_) | ContentPart::Text(_) => {
							return Err(io::Error::new(
								io::ErrorKind::InvalidData,
								"invalid inline media slot",
							));
						}
					}
				}
			}
		}
	});
	(reqwest::Body::wrap_stream(body_stream), progress)
}

/// Execute `call.send()` with separated upload progress/stall timeout and
/// response-header timeout (while the outer `deadline` bounds the whole call).
pub(crate) async fn send_with_timeouts(
	call: reqwest::RequestBuilder,
	progress: UploadProgress,
	streaming: bool,
	upload_stall: Duration,
	header_timeout: Duration,
) -> Result<reqwest::Response> {
	if !streaming {
		return call.send().await.map_err(crate::keyless::send_error);
	}
	let send_fut = call.send();
	tokio::pin!(send_fut);
	let mut tick = tokio::time::interval(
		Duration::from_millis(200)
			.min(upload_stall / 2)
			.max(Duration::from_millis(10)),
	);
	tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	loop {
		tokio::select! {
			biased;
			result = &mut send_fut => {
				return result.map_err(|error| {
					let (_, _, stalled) = progress.status();
					if stalled {
						Error::InferenceStalled
					} else {
						crate::keyless::send_error(error)
					}
				});
			}
			_ = tick.tick() => {
				let (last_activity, finished_at, stalled) = progress.status();
				if stalled {
					return Err(Error::InferenceStalled);
				}
				match finished_at {
					None => {
						if last_activity.elapsed() >= upload_stall {
							return Err(Error::InferenceStalled);
						}
					}
					Some(finished) => {
						if finished.elapsed() >= header_timeout {
							return Err(Error::InferenceStalled);
						}
					}
				}
			}
		}
	}
}

/// Attach `Content-Type: application/json`, exact `Content-Length`, and streaming body.
pub(crate) fn apply_streaming_body(
	call: reqwest::RequestBuilder,
	content_length: u64,
	body: reqwest::Body,
) -> reqwest::RequestBuilder {
	call.header(reqwest::header::CONTENT_TYPE, "application/json")
		.header(reqwest::header::CONTENT_LENGTH, content_length)
		.body(body)
}

#[cfg(test)]
mod tests {
	use super::*;

	use async_trait::async_trait;
	use futures_util::StreamExt;
	use http_body_util::BodyExt;
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct ChunkedOpener {
		bytes: Vec<u8>,
		sha256: String,
		rechecks: AtomicUsize,
		opens: AtomicUsize,
		chunk_size: usize,
	}

	#[async_trait]
	impl MediaOpener for ChunkedOpener {
		async fn recheck_authority(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			_handle: &aidash_domain::media::MediaHandle,
		) -> Result<()> {
			self.rechecks.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}

		async fn open(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			handle: &aidash_domain::media::MediaHandle,
		) -> Result<OpenedMedia> {
			self.opens.fetch_add(1, Ordering::SeqCst);
			if handle.requires_pre_egress_spool() {
				let actual_sha = format!("{:x}", Sha256::digest(&self.bytes));
				if self.bytes.len() as u64 != handle.size_bytes || actual_sha != handle.sha256 {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
			}
			let chunks: Vec<std::result::Result<Bytes, io::Error>> = self
				.bytes
				.chunks(self.chunk_size)
				.map(|c| Ok(Bytes::copy_from_slice(c)))
				.collect();
			let reader = Box::pin(tokio_util::io::StreamReader::new(stream::iter(chunks)));
			Ok(OpenedMedia {
				reader,
				size_bytes: self.bytes.len() as u64,
				sha256: self.sha256.clone(),
				_guard: None,
			})
		}
	}

	#[test]
	fn incremental_base64_matches_standard_across_arbitrary_chunk_sizes() {
		for len in [0, 1, 2, 3, 4, 5, 65_535, 65_536, 65_537, 131_072 + 2] {
			let data: Vec<u8> = (0..len).map(|i| (i * 37 % 256) as u8).collect();
			let expected = STANDARD.encode(&data);
			for step in [1, 2, 3, 5, 7, 4093, STREAM_CHUNK_BYTES] {
				if len > 1000 && step < 4093 {
					continue;
				}
				let mut enc = IncrementalBase64::new();
				let mut out = Vec::new();
				for chunk in data.chunks(step) {
					enc.push(chunk, &mut out).unwrap();
				}
				let (raw, b64) = enc.finish(&mut out).unwrap();
				assert_eq!(raw, len as u64);
				assert_eq!(b64, expected.len() as u64);
				assert_eq!(
					String::from_utf8(out).unwrap(),
					expected,
					"len={len} step={step}"
				);
			}
		}
	}

	#[tokio::test]
	async fn corrupted_mutable_source_fails_before_any_byte_is_emitted() {
		let good = b"\x89PNG\r\n\x1a\n123456".to_vec();
		let expected_sha = format!("{:x}", Sha256::digest(&good));
		let mut corrupted = good.clone();
		corrupted[10] ^= 0xff;
		let handle = aidash_domain::media::MediaHandle {
			media_type: "image/png".into(),
			size_bytes: good.len() as u64,
			sha256: expected_sha,
			source: aidash_domain::media::MediaSource::ScratchSpace {
				scratch_path: "chart.png".into(),
			},
			rendition: aidash_domain::media::MediaRendition::Original,
			anchor: None,
		};
		let opener = ChunkedOpener {
			bytes: corrupted,
			sha256: format!("{:x}", Sha256::digest(&good)),
			rechecks: AtomicUsize::new(0),
			opens: AtomicUsize::new(0),
			chunk_size: 4,
		};
		let wire = WireBody {
			segments: vec![
				WireSegment::Bytes(br#"{"url":"data:image/png;base64,"#.to_vec()),
				WireSegment::MediaBase64 { index: 0 },
				WireSegment::Bytes(br#""}"#.to_vec()),
			],
		};
		let err = aidash_application::OutsideTx::test_root(async |outside| {
			prepare_media(
				outside,
				&wire,
				&[ContentPart::Handle(Box::new(handle))],
				Some(&opener),
			)
			.await
		})
		.await
		.err()
		.unwrap();
		assert!(matches!(err, Error::Conflict(ref c) if c == "OBJECT_INTEGRITY"));
	}

	/// #1957 H8: a request reserves its whole spool need before opening any
	/// file. One that cannot fit fails at once holding nothing; requests that
	/// each fit take turns, and every reservation returns when they finish.
	#[tokio::test]
	async fn a_request_spools_its_media_whole_or_not_at_all() {
		use aidash_application::worker_budget::{SpoolReservation, WorkerSpool};
		struct SpoolOpener(Arc<WorkerSpool>);
		#[async_trait]
		impl MediaOpener for SpoolOpener {
			async fn recheck_authority(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				_: &aidash_domain::media::MediaHandle,
			) -> aidash_application::Result<()> {
				Ok(())
			}
			async fn open(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				_: &aidash_domain::media::MediaHandle,
			) -> aidash_application::Result<OpenedMedia> {
				unreachable!("requests open media in one batch")
			}
			async fn open_batch(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				handles: &[&aidash_domain::media::MediaHandle],
			) -> aidash_application::Result<Vec<OpenedMedia>> {
				let total = handles.iter().map(|handle| handle.size_bytes).sum();
				let mut reservation: SpoolReservation =
					self.0.reserve("workspace", total, "request_media").await?;
				let mut opened = Vec::new();
				for handle in handles {
					let file = reservation.file(handle.size_bytes, "blob_verify")?;
					opened.push(OpenedMedia {
						reader: Box::pin(std::io::Cursor::new(png(handle.size_bytes as usize))),
						size_bytes: handle.size_bytes,
						sha256: handle.sha256.clone(),
						_guard: Some(Box::new(file)),
					});
				}
				Ok(opened)
			}
		}
		fn png(len: usize) -> Vec<u8> {
			let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
			bytes.resize(len, 7);
			bytes
		}
		fn request(count: usize) -> (WireBody, Vec<ContentPart>) {
			let bytes = png(60);
			let sha = format!("{:x}", Sha256::digest(&bytes));
			let handle = aidash_domain::media::MediaHandle {
				media_type: "image/png".into(),
				size_bytes: 60,
				sha256: sha.clone(),
				source: aidash_domain::media::MediaSource::BlobStore {
					selection: aidash_domain::media::ModelMedia::PageImage(
						aidash_domain::media::PageImageSelection {
							visual: None,
							page_image: sha.clone(),
							page: 1,
							source_digest: sha,
							source: aidash_domain::media::DocumentSource {
scope: aidash_domain::capabilities::operations::FileScope::WorkspaceFiles,
file_id: uuid::Uuid::from_u128(7), version: 1,
								path: "doc.pdf".into(),
							},
						},
					),
					// Unverified, so it must be spooled before egress.
					immutable_verified: false,
				},
				rendition: aidash_domain::media::MediaRendition::Original,
				anchor: None,
			};
			let parts = vec![ContentPart::Handle(Box::new(handle)); count];
			let segments = (0..count)
				.map(|index| WireSegment::MediaBase64 { index })
				.collect();
			(WireBody { segments }, parts)
		}
		let dir = std::env::temp_dir().join(format!("aidash-batch-spool-{}", uuid::Uuid::new_v4()));
		std::fs::create_dir_all(&dir).unwrap();
		let spool = WorkerSpool::new(dir.clone(), 128).unwrap();
		let opener = SpoolOpener(spool.clone());
		// 3 × 60 bytes never fits: refused at once, nothing held.
		let (wire, parts) = request(3);
		let refused = tokio::time::timeout(
			Duration::from_secs(1),
			aidash_application::OutsideTx::test_root(async |outside| {
				prepare_media(outside, &wire, &parts, Some(&opener)).await
			}),
		)
		.await
		.expect("an oversized request must not wait");
		assert!(refused.is_err());
		assert_eq!(spool.snapshot().used_bytes, 0);
		// 2 × 60 fits; a second request waits for it instead of deadlocking.
		let (wire, parts) = request(2);
		let first = aidash_application::OutsideTx::test_root(async |outside| {
			prepare_media(outside, &wire, &parts, Some(&opener)).await
		})
		.await
		.unwrap();
		assert_eq!(spool.snapshot().used_bytes, 120);
		let (wire_b, parts_b) = request(1);
		let opener_b = SpoolOpener(spool.clone());
		let second = tokio::spawn(async move {
			aidash_application::OutsideTx::test_root(async |outside| {
				prepare_media(outside, &wire_b, &parts_b, Some(&opener_b)).await
			})
			.await
			.map(drop)
		});
		tokio::task::yield_now().await;
		assert!(!second.is_finished());
		drop(first);
		tokio::time::timeout(Duration::from_secs(5), second)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(spool.snapshot().used_bytes, 0);
		let _ = std::fs::remove_dir_all(dir);
	}

	/// Hyper's HTTP/1 writer stops polling once `Content-Length` bytes are out,
	/// so the capture and the header deadline must start on the last frame,
	/// not on a terminal poll that may never come.
	#[tokio::test]
	async fn the_last_validated_frame_finishes_capture_without_a_terminal_poll() {
		#[derive(Clone, Default)]
		struct Sink(Arc<std::sync::Mutex<(Vec<u8>, bool, bool)>>);
		impl RequestCaptureSink for Sink {
			fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
				self.0.lock().unwrap().0.extend_from_slice(bytes);
				Ok(())
			}
			fn finish(self: Box<Self>) -> Result<()> {
				self.0.lock().unwrap().1 = true;
				Ok(())
			}
			fn abort(self: Box<Self>) {
				self.0.lock().unwrap().2 = true;
			}
		}
		let sink = Sink::default();
		let wire = WireBody {
			segments: vec![
				WireSegment::Bytes(br#"{"messages":["#.to_vec()),
				WireSegment::Bytes(br#""hello"]}"#.to_vec()),
			],
		};
		let expected_len = wire.content_length(&[]).unwrap();
		let prepared = aidash_application::OutsideTx::test_root(async |outside| {
			prepare_media(outside, &wire, &[], None).await
		})
		.await
		.unwrap();
		let (mut body, progress) = build_streaming_body(
			wire,
			expected_len,
			prepared,
			Some(Box::new(sink.clone())),
			Duration::from_secs(5),
		);
		let mut sent = Vec::new();
		while (sent.len() as u64) < expected_len {
			let frame = body.frame().await.unwrap().unwrap();
			sent.extend_from_slice(frame.data_ref().unwrap());
		}
		// No further poll, as Hyper does after the declared length.
		assert!(progress.status().1.is_some(), "header deadline not armed");
		let (captured, finished, aborted) = sink.0.lock().unwrap().clone();
		assert!(finished && !aborted);
		assert_eq!(captured, sent);
		drop(body);
		assert!(
			!sink.0.lock().unwrap().2,
			"dropping a finished body must not abort"
		);
	}

	#[tokio::test]
	async fn streaming_body_emits_exact_content_length_with_64k_non_multiple_of_3_chunks() {
		let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
		data.extend((0..STREAM_CHUNK_BYTES * 2 + 1).map(|i| (i % 251) as u8));
		let sha = format!("{:x}", Sha256::digest(&data));
		let handle = aidash_domain::media::MediaHandle {
			media_type: "image/png".into(),
			size_bytes: data.len() as u64,
			sha256: sha.clone(),
			source: aidash_domain::media::MediaSource::BlobStore {
				selection: aidash_domain::media::ModelMedia::PageImage(
					aidash_domain::media::PageImageSelection {
						visual: None,
						page_image: sha.clone(),
						page: 1,
						source_digest: sha.clone(),
						source: aidash_domain::media::DocumentSource {
							scope:
								aidash_domain::capabilities::operations::FileScope::WorkspaceFiles,
							file_id: uuid::Uuid::from_u128(7),
							version: 1,
							path: "doc.pdf".into(),
						},
					},
				),
				immutable_verified: true,
			},
			rendition: aidash_domain::media::MediaRendition::Original,
			anchor: None,
		};
		let parts = vec![ContentPart::Handle(Box::new(handle))];
		let wire = WireBody {
			segments: vec![
				WireSegment::Bytes(br#"{"url":"data:image/png;base64,"#.to_vec()),
				WireSegment::MediaBase64 { index: 0 },
				WireSegment::Bytes(br#""}"#.to_vec()),
			],
		};
		let expected_len = wire.content_length(&parts).unwrap();
		let opener = ChunkedOpener {
			bytes: data.clone(),
			sha256: sha,
			rechecks: AtomicUsize::new(0),
			opens: AtomicUsize::new(0),
			chunk_size: STREAM_CHUNK_BYTES,
		};
		let prepared = aidash_application::OutsideTx::test_root(async |outside| {
			prepare_media(outside, &wire, &parts, Some(&opener)).await
		})
		.await
		.unwrap();
		let (body, _progress) =
			build_streaming_body(wire, expected_len, prepared, None, Duration::from_secs(5));
		let collected = body.collect().await.unwrap().to_bytes();
		assert_eq!(collected.len() as u64, expected_len);
		let expected_json = format!(
			r#"{{"url":"data:image/png;base64,{}"}}"#,
			STANDARD.encode(&data)
		);
		assert_eq!(collected.as_ref(), expected_json.as_bytes());
		assert_eq!(opener.rechecks.load(Ordering::SeqCst), 1);
		assert_eq!(opener.opens.load(Ordering::SeqCst), 1);
		let _ = stream::empty::<Bytes>().next().await;
	}

	#[tokio::test]
	async fn corrupted_scratch_sends_zero_http_requests_and_401_retry_reopens_handles() {
		use std::sync::atomic::AtomicBool;
		use tokio::io::AsyncWriteExt;

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let hits = Arc::new(AtomicUsize::new(0));
		let received_bodies = Arc::new(Mutex::new(Vec::<(Option<u64>, Vec<u8>)>::new()));
		let server_hits = hits.clone();
		let server_bodies = received_bodies.clone();
		let return_401_once = Arc::new(AtomicBool::new(true));
		let server_401 = return_401_once.clone();

		let server = tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let mut buf = Vec::new();
				let mut tmp = [0u8; 4096];
				let mut header_end = None;
				let mut content_len = None::<usize>;
				loop {
					let n = socket.read(&mut tmp).await.unwrap_or(0);
					if n == 0 {
						break;
					}
					buf.extend_from_slice(&tmp[..n]);
					if header_end.is_none()
						&& let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
					{
						header_end = Some(pos + 4);
						let header = String::from_utf8_lossy(&buf[..pos]);
						for line in header.lines() {
							if let Some(val) =
								line.to_ascii_lowercase().strip_prefix("content-length:")
							{
								content_len = val.trim().parse::<usize>().ok();
							}
						}
					}
					if let Some(end) = header_end {
						let expected = content_len.unwrap_or(0);
						if buf.len() >= end + expected {
							let body = buf[end..end + expected].to_vec();
							server_hits.fetch_add(1, Ordering::SeqCst);
							server_bodies
								.lock()
								.unwrap()
								.push((content_len.map(|n| n as u64), body));
							break;
						}
					}
				}
				let reply = if server_401.swap(false, Ordering::SeqCst) {
					"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"invalid_api_key\"}}     "
				} else {
					let sse = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
					let resp = format!(
						"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
						sse.len()
					);
					let _ = socket.write_all(resp.as_bytes()).await;
					continue;
				};
				let _ = socket.write_all(reply.as_bytes()).await;
			}
		});

		let good = b"\x89PNG\r\n\x1a\n1234567890".to_vec();
		let sha = format!("{:x}", Sha256::digest(&good));
		let mut corrupted = good.clone();
		corrupted[10] ^= 0xff;
		let scratch_handle = aidash_domain::media::MediaHandle {
			media_type: "image/png".into(),
			size_bytes: good.len() as u64,
			sha256: sha.clone(),
			source: aidash_domain::media::MediaSource::ScratchSpace {
				scratch_path: "corrupt.png".into(),
			},
			rendition: aidash_domain::media::MediaRendition::Original,
			anchor: None,
		};
		let bad_opener = Arc::new(ChunkedOpener {
			bytes: corrupted,
			sha256: sha.clone(),
			rechecks: AtomicUsize::new(0),
			opens: AtomicUsize::new(0),
			chunk_size: 4,
		});

		struct StaticPlanAccess {
			endpoint: String,
		}
		#[async_trait]
		impl aidash_application::provider_access::ProviderAccess for StaticPlanAccess {
			async fn resolve(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				_context: &aidash_application::provider_access::Context,
				_endpoint: &str,
				_source: &aidash_application::provider_access::Source,
			) -> Result<aidash_application::provider_access::Access> {
				Ok(aidash_application::provider_access::Access {
					endpoint: self.endpoint.clone(),
					bearer: secrecy::SecretString::from("tok"),
					keyless: None,
				})
			}
			async fn check(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				_context: &aidash_application::provider_access::Context,
				_endpoint: &str,
				_source: &aidash_application::provider_access::Source,
			) -> Result<()> {
				Ok(())
			}
			async fn plan_rejected(
				&self,
				_outside: &mut aidash_application::OutsideTx,
				_context: &aidash_application::provider_access::Context,
				_disposition: aidash_domain::plan_connections::Disposition,
			) -> Result<bool> {
				Ok(true)
			}
		}

		let config: aidash_domain::model::ModelConfig = serde_json::from_value(serde_json::json!({
			"provider": "chatgpt",
			"plan_connection": "chatgpt",
			"model_id": "gpt-6.3-astra",
			"endpoint": "https://api.openai.com/v1",
			"context_window": 128000,
			"modalities": ["text", "image"],
			"cost": {}
		}))
		.unwrap();
		let provider = crate::inference::responses::ResponsesProvider {
			clients: crate::keyless::Clients::new(
				reqwest::Client::new(),
				Duration::from_secs(10),
				Duration::from_secs(5),
			)
			.unwrap(),
			config: config.clone(),
			access: Arc::new(StaticPlanAccess {
				endpoint: format!("http://{addr}"),
			}),
			context: crate::inference::tests::run_context(
				uuid::Uuid::new_v4().into(),
				"gpt-6.3-astra",
			),
			cache_salt: None,
			media_opener: Some(bad_opener.clone()),
		};
		let req = aidash_domain::provider::ModelRequest {
			input_format: aidash_domain::provider::InputFormat::Responses,
			instructions: "hi".into(),
			content_parts: vec![ContentPart::Handle(Box::new(scratch_handle))],
			..Default::default()
		};
		// 1) Corrupted Scratch source sends 0 bytes upstream.
		let err =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					aidash_application::ports::ModelProvider::infer(
						&provider,
						outside,
						req,
						&aidash_application::ports::NoProgress,
					)
					.await
				},
			))
			.await
			.unwrap_err();
		assert!(matches!(err, Error::Conflict(ref c) if c == "OBJECT_INTEGRITY"));
		assert_eq!(hits.load(Ordering::SeqCst), 0);

		// 2) Valid handle on 401 retry rechecks authority and reopens twice with identical bytes.
		let good_handle = aidash_domain::media::MediaHandle {
			media_type: "image/png".into(),
			size_bytes: good.len() as u64,
			sha256: sha.clone(),
			source: aidash_domain::media::MediaSource::ScratchSpace {
				scratch_path: "good.png".into(),
			},
			rendition: aidash_domain::media::MediaRendition::Original,
			anchor: None,
		};
		let good_opener = Arc::new(ChunkedOpener {
			bytes: good,
			sha256: sha,
			rechecks: AtomicUsize::new(0),
			opens: AtomicUsize::new(0),
			chunk_size: 3,
		});
		let retry_provider = crate::inference::responses::ResponsesProvider {
			clients: crate::keyless::Clients::new(
				reqwest::Client::new(),
				Duration::from_secs(10),
				Duration::from_secs(5),
			)
			.unwrap(),
			config,
			access: Arc::new(StaticPlanAccess {
				endpoint: format!("http://{addr}"),
			}),
			context: crate::inference::tests::run_context(
				uuid::Uuid::new_v4().into(),
				"gpt-6.3-astra",
			),
			cache_salt: None,
			media_opener: Some(good_opener.clone()),
		};
		let req = aidash_domain::provider::ModelRequest {
			input_format: aidash_domain::provider::InputFormat::Responses,
			instructions: "hi".into(),
			content_parts: vec![ContentPart::Handle(Box::new(good_handle))],
			..Default::default()
		};
		let resp =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					aidash_application::ports::ModelProvider::infer(
						&retry_provider,
						outside,
						req,
						&aidash_application::ports::NoProgress,
					)
					.await
				},
			))
			.await
			.unwrap();
		assert_eq!(resp.text, "ok");
		assert_eq!(good_opener.rechecks.load(Ordering::SeqCst), 2);
		assert_eq!(good_opener.opens.load(Ordering::SeqCst), 2);
		let bodies = received_bodies.lock().unwrap();
		assert_eq!(bodies.len(), 2);
		assert_eq!(bodies[0].0, Some(bodies[0].1.len() as u64));
		assert_eq!(bodies[1].0, Some(bodies[1].1.len() as u64));
		assert_eq!(bodies[0].1, bodies[1].1);
		server.abort();
	}
}
