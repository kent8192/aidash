//! Durable provenance of page images actually delivered in accepted model requests (ADR 0211).

use crate::{
	media::{ModelMedia, PageImageSelection},
	projection::native::NativeMessage,
	provider::{ModelContext, ModelRequest},
};

/// Extract the exact page images actually carried as real image content parts
/// keyed by `media_anchors` in a finalized `ModelRequest`.
///
/// Text-only omissions, unanchored images, non-page media, and entries absent
/// from the projected `NativeContext` history are excluded.
pub fn delivered_page_images(request: &ModelRequest) -> Vec<PageImageSelection> {
	let ModelContext::Native(native) = &request.context else {
		return Vec::new();
	};
	let mut consumed = vec![false; request.content_parts.len()];
	let mut delivered = Vec::new();
	for message in &native.history {
		let media = match message {
			NativeMessage::Tool { media, .. } | NativeMessage::Data { media, .. } => {
				media.as_slice()
			}
			_ => &[],
		};
		for anchored in media {
			let Some(range) = request.media_anchors.get(&anchored.key) else {
				continue;
			};
			let Some(slots) = consumed.get_mut(range.clone()) else {
				continue;
			};
			let mut has_image = false;
			for (offset, taken) in slots.iter_mut().enumerate() {
				if !*taken {
					*taken = true;
					if request.content_parts[range.start + offset].is_image() {
						has_image = true;
					}
				}
			}
			if has_image && let ModelMedia::PageImage(page) = &anchored.reference.selection {
				record_latest(&mut delivered, page);
			}
		}
	}
	delivered
}

impl super::Context {
	/// Keep delivery evidence for the Run's lifetime. A Task may
	/// still require a page after replay or compaction removed its anchor.
	/// Only the selection metadata is retained, in last-delivery order.
	pub fn record_accepted_page_images(&mut self, delivered: &[PageImageSelection]) {
		for page in delivered {
			record_latest(&mut self.accepted_page_images, page);
		}
	}

	/// Selections still pending after a stale response. A later read of the same
	/// file version is a new anchor, independent of any earlier omission.
	pub fn pending_media(
		&self,
		deferred: &[ModelMedia],
		selected: &[ModelMedia],
	) -> Vec<ModelMedia> {
		let mut pending = Vec::new();
		for selection in deferred.iter().chain(selected) {
			let key = self.history.iter().rev().find_map(|entry| {
				if let super::ContextEvent::Tool {
					media: Some(reference),
					..
				} = &entry.event && reference.selection.same_source(selection)
				{
					Some(crate::media::MediaKey {
						seq: entry.seq,
						index: 0,
					})
				} else {
					None
				}
			});
			if key.is_none_or(|key| self.media_replay.retains(key)) && !pending.contains(selection)
			{
				pending.push(selection.clone());
			}
		}
		pending
	}
}

fn record_latest(target: &mut Vec<PageImageSelection>, item: &PageImageSelection) {
	target.retain(|prior| prior != item);
	target.push(item.clone());
}
