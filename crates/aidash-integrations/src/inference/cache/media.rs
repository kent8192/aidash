//! Establish the required boundary from the previous authenticated request
//! and this dispatch's authorization decisions. Never derive it from how
//! much of the current payload happens to match.
use super::{CacheProbe, Key, ModelRequest, Previous, Seal, Snapshot, Stream, Value};
use aidash_domain::provider::{
	ContentPart,
	cache::{MediaBoundaries, MediaBoundary, MediaState},
};

#[derive(Default)]
pub(super) struct Media {
	pub cut: Option<Seal>,
	pub matched: Option<Seal>,
	points: Option<Box<MediaBoundaries>>,
	// Exact omission labels exist only for this encoding.
	labels: Vec<Option<String>>,
	next: usize,
}

impl Media {
	pub fn plan(key: &Key, probe: &CacheProbe, request: &ModelRequest) -> Self {
		let mut media = Self::default();
		if request.media_anchors.is_empty() {
			if let Previous::Known(previous) = &probe.previous
				&& probe.media_epoch > previous.snapshot.media_epoch
			{
				media.cut = first(&previous.snapshot);
			}
			return media;
		}
		let mut points = Box::<MediaBoundaries>::default();
		if request.media_anchors.len() > points.len() {
			return media;
		}
		for (slot, (anchor, range)) in points.iter_mut().zip(&request.media_anchors) {
			let Some(part) = request
				.content_parts
				.get(range.clone())
				.and_then(|v| v.last())
			else {
				return Self::default();
			};
			let mut id = Stream::new(key, b"media-anchor");
			id.feed(&anchor.seq.to_be_bytes());
			id.feed(&(anchor.index as u64).to_be_bytes());
			let (state, label) = if let ContentPart::Text(text) = part {
				let state = if probe.omissions.unsupported.contains(anchor) {
					MediaState::Unsupported
				} else {
					MediaState::Unavailable
				};
				(
					state,
					Some(aidash_domain::projection::native::media_text(text)),
				)
			} else {
				(MediaState::Visible, None)
			};
			media.labels.push(label);
			*slot = Some(MediaBoundary {
				anchor: id.seal().digest,
				state,
				before: None,
			});
		}
		if let Previous::Known(previous) = &probe.previous {
			let old = &previous.snapshot;
			media.cut = if probe.media_epoch > old.media_epoch {
				first(old)
			} else {
				changed(old, &points)
			};
		}
		media.points = Some(points);
		media
	}

	/// Chat and Responses use content arrays. Plan tool results can carry
	/// the same parts directly in function_call_output.output.
	pub fn observe(&mut self, item: &Value, history: &Stream) {
		if self.points.is_none() {
			return;
		}
		let field = if item.get("type").and_then(Value::as_str) == Some("function_call_output") {
			"output"
		} else {
			"content"
		};
		let Some(parts) = item.get(field).and_then(Value::as_array) else {
			return;
		};
		let mut grouped = false;
		for part in parts {
			let binary = matches!(
				part.get("type").and_then(Value::as_str),
				Some("image_url" | "input_image" | "input_audio" | "audio")
			);
			let expected = self.labels.get(self.next);
			if !binary
				&& !matches!(expected,Some(Some(text)) if part.get("text").and_then(Value::as_str)==Some(text.as_str()))
			{
				continue;
			}
			if binary && !matches!(expected, Some(None)) {
				self.points = None;
				return;
			}
			if !grouped
				&& let Some(point) = self.points.as_mut().and_then(|p| p[self.next].as_mut())
			{
				point.before = Some(history.seal());
			}
			grouped = true;
			self.next += 1;
		}
	}

	pub fn finish(&mut self) -> Option<Box<MediaBoundaries>> {
		if self.next == self.labels.len() {
			self.points.take()
		} else {
			None
		}
	}
}

fn first(old: &Snapshot) -> Option<Seal> {
	old.media.as_ref()?.first()?.as_ref()?.before.clone()
}

fn changed(old: &Snapshot, current: &MediaBoundaries) -> Option<Seal> {
	for (before, now) in old.media.as_ref()?.iter().zip(current) {
		let Some(before) = before else { break };
		let now = now.as_ref()?;
		if before.anchor != now.anchor {
			return None;
		}
		if before.state != now.state {
			return before.before.clone();
		}
	}
	// An unavailable page appended beyond the old history cannot relax it.
	Some(old.history.clone())
}
