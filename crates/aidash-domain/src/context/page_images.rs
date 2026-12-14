//! Durable provenance of page images actually delivered in accepted model requests (ADR 0211).

use crate::{
	media::{ModelMedia, PageImageSelection},
	projection::native::NativeMessage,
	provider::{ModelContext, ModelRequest},
};

/// Maximum number of distinct accepted page image deliveries retained on [`super::Context`].
pub const MAX_ACCEPTED_PAGE_IMAGES: usize = 256;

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
				push_unique_bounded(&mut delivered, page);
			}
		}
	}
	delivered
}

impl super::Context {
	/// Record page images accepted in a committed inference, deduplicating
	/// identical selections and bounding retained provenance to the newest entries.
	pub fn record_accepted_page_images(&mut self, delivered: &[PageImageSelection]) {
		for page in delivered {
			push_unique_bounded(&mut self.accepted_page_images, page);
		}
	}
}

fn push_unique_bounded(target: &mut Vec<PageImageSelection>, item: &PageImageSelection) {
	target.retain(|prior| prior != item);
	target.push(item.clone());
	if target.len() > MAX_ACCEPTED_PAGE_IMAGES {
		let excess = target.len() - MAX_ACCEPTED_PAGE_IMAGES;
		target.drain(..excess);
	}
}
