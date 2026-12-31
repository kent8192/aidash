//! Reading a server-sent event stream whose events are JSON objects.
use super::broken;
use crate::{Error, Result};
use aidash_domain::provider::ModelResponse;
use serde_json::Value;

/// The whole stream may carry this many times the assembled limit, since each
/// small delta comes in an envelope of its own.
const STREAM_ENVELOPE_FACTOR: usize = 128;

/// Assembles one response from the events of a provider.
pub(super) trait Assemble {
	fn event(&mut self, event: &Value) -> Result<()>;
	/// Whether the provider said that nothing follows. An API without such an
	/// event ends its stream instead.
	fn done(&self) -> bool {
		false
	}
	fn finish(self) -> Result<ModelResponse>;
}

/// Read events until the provider is done. Every event resets the stall timer,
/// including those that only say that the model is still at work.
pub(super) async fn read(
	mut response: reqwest::Response,
	mut reply: impl Assemble,
	stall: std::time::Duration,
) -> Result<ModelResponse> {
	if !matches!(
		crate::inference::stream::media_type(&response),
		crate::inference::stream::MediaType::EventStream
	) {
		return Err(broken("provider answered without an event stream"));
	}
	let mut lines = Lines::new(super::MAX_RESPONSE_BYTES);
	let mut last_event = tokio::time::Instant::now();
	while !reply.done() {
		let chunk = tokio::time::timeout_at(last_event + stall, response.chunk())
			.await
			.map_err(|_| Error::InferenceStalled)?
			.map_err(crate::http_error)?;
		let Some(chunk) = chunk else {
			break;
		};
		if lines.push(&chunk, &mut reply)? {
			last_event = tokio::time::Instant::now();
		}
	}
	reply.finish()
}

/// Splits the bytes of a stream into events, which may cross its chunks.
pub(super) struct Lines {
	/// Bounds one line and one event.
	limit: usize,
	line: Vec<u8>,
	/// The previous line ended in CR, so a leading LF completes that CRLF.
	pending_cr: bool,
	at_start: bool,
	data: Vec<u8>,
	received: usize,
}

impl Lines {
	pub(super) fn new(limit: usize) -> Self {
		Self {
			limit,
			line: Vec::new(),
			pending_cr: false,
			at_start: true,
			data: Vec::new(),
			received: 0,
		}
	}

	/// Whether the chunk completed an event.
	pub(super) fn push(&mut self, mut chunk: &[u8], reply: &mut impl Assemble) -> Result<bool> {
		let stream_limit = self.limit.saturating_mul(STREAM_ENVELOPE_FACTOR);
		self.received = self.received.saturating_add(chunk.len());
		if self.received > stream_limit {
			return Err(broken(format!(
				"response stream exceeds {stream_limit} bytes"
			)));
		}
		let mut live = false;
		while !chunk.is_empty() && !reply.done() {
			if std::mem::take(&mut self.pending_cr) && chunk[0] == b'\n' {
				chunk = &chunk[1..];
				continue;
			}
			let end = chunk.iter().position(|byte| matches!(byte, b'\n' | b'\r'));
			let part = &chunk[..end.unwrap_or(chunk.len())];
			self.fits(self.line.len(), part.len())?;
			self.line.extend_from_slice(part);
			let Some(end) = end else {
				break;
			};
			self.pending_cr = chunk[end] == b'\r';
			chunk = &chunk[end + 1..];
			let line = std::mem::take(&mut self.line);
			live |= self.line(&line, reply)?;
		}
		Ok(live)
	}

	fn fits(&self, held: usize, more: usize) -> Result<()> {
		if more > self.limit.saturating_sub(held) {
			return Err(broken(format!("response exceeds {} bytes", self.limit)));
		}
		Ok(())
	}

	fn line(&mut self, mut line: &[u8], reply: &mut impl Assemble) -> Result<bool> {
		if std::mem::take(&mut self.at_start) {
			line = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line);
		}
		if line.is_empty() {
			let data = std::mem::take(&mut self.data);
			if data.is_empty() {
				return Ok(false);
			}
			let event = serde_json::from_slice(&data)
				.map_err(|error| broken(format!("invalid response JSON: {error}")))?;
			reply.event(&event)?;
			return Ok(true);
		}
		// The `event` field repeats the `type` of the JSON.
		if let Some(value) = line.strip_prefix(b"data:") {
			let value = value.strip_prefix(b" ").unwrap_or(value);
			self.fits(self.data.len(), value.len() + 1)?;
			if !self.data.is_empty() {
				self.data.push(b'\n');
			}
			self.data.extend_from_slice(value);
		}
		Ok(false)
	}
}
