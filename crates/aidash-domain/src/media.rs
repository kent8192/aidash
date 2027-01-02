//! What a Run shows its model besides text: images, audio and drawn document pages.
//!
//! A selection names exact bytes by version and digest and never holds them. The request that
//! shows them opens them again under the authority the Run has then.
use crate::capabilities::{extraction::VisualOptions, operations::FileScope};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod handle;
pub use handle::{MediaHandle, MediaRendition, MediaSource, encoded_base64_len, valid_sha256_hex};

/// An input selected for the Run's model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelMedia {
	File(FileSelection),
	ScratchImage(ScratchImageSelection),
	PageImage(PageImageSelection),
}

/// A stored file version: an image, or audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileSelection {
	pub scope: FileScope,
	pub file_id: Uuid,
	pub version: i32,
	pub expected_digest: String,
	/// Audio converted to WAV, for a route that takes no other format.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub wav: bool,
}

/// An image in the Run's own Scratch Space. Its file can change, so the digest is checked again
/// when a request uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScratchImageSelection {
	pub scratch_path: String,
	pub expected_digest: String,
}

/// One page, slide or worksheet range of a document, drawn as an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageImageSelection {
	pub source: DocumentSource,
	pub source_digest: String,
	/// Counted from 1.
	pub page: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub visual: Option<VisualOptions>,
	/// The digest of the drawn image.
	pub page_image: String,
}

/// The file version a page was drawn from, with the path the Run knows it by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentSource {
	pub scope: FileScope,
	pub file_id: Uuid,
	pub version: i32,
	pub path: String,
}

impl std::fmt::Display for DocumentSource {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.path)
	}
}

impl ModelMedia {
	/// Whether both show the same stored bytes, whatever format they are sent in.
	pub fn same_source(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::File(left), Self::File(right)) => {
				let original = |file: &FileSelection| FileSelection {
					wav: false,
					..file.clone()
				};
				original(left) == original(right)
			}
			_ => self == other,
		}
	}

	/// Whether a model with these input modalities can be shown it at all. What a stored file
	/// holds is known only when it is opened, so its own type is checked then.
	pub fn supported_by(&self, modalities: &[String]) -> bool {
		match self {
			Self::File(_) => true,
			Self::ScratchImage(_) | Self::PageImage(_) => {
				modalities.iter().any(|item| item == "image")
			}
		}
	}
}

/// An immutable read reference plus the label and modality needed if it cannot be replayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaReference {
	pub selection: ModelMedia,
	pub name: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub audio: bool,
	/// The selection resolved to an omission notice only and takes no media capacity.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub unavailable: bool,
	/// The route format the selection resolved to, cached for batch rendition routing.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub format: Option<String>,
}

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct MediaKey {
	pub seq: u64,
	pub index: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AnchoredMedia {
	pub key: MediaKey,
	pub reference: MediaReference,
}

/// The oldest history prefix replaced to fit. A delivery deferred past this
/// boundary still has first claim on space when it is finally admitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaReplay {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub left_out_through: Option<MediaKey>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub omitted: Vec<(MediaKey, MediaOmission)>,
	#[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
	deferred: std::collections::BTreeSet<MediaKey>,
}

impl MediaReplay {
	pub fn is_empty(&self) -> bool {
		self.left_out_through.is_none() && self.omitted.is_empty()
	}

	pub fn retains(&self, key: MediaKey) -> bool {
		!self.omitted.iter().any(|(k, _)| *k == key)
			&& (self.left_out_through.is_none_or(|through| key > through)
				|| self.deferred.contains(&key))
	}

	pub fn omit_through(
		&mut self,
		through: MediaKey,
		pending: &std::collections::BTreeSet<MediaKey>,
	) {
		self.deferred
			.retain(|key| *key > through || pending.contains(key));
		self.deferred.extend(pending.iter().copied().filter(|key| {
			*key <= through && self.left_out_through.is_none_or(|previous| *key > previous)
		}));
		self.left_out_through = Some(
			self.left_out_through
				.map_or(through, |previous| previous.max(through)),
		);
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaOmission {
	TooLarge,
	Unavailable,
	Limit,
	Unsupported,
}

impl MediaReference {
	pub fn modality(&self) -> &'static str {
		if self.audio { "audio" } else { "image" }
	}

	pub fn omission(&self, reason: MediaOmission) -> crate::provider::ContentPart {
		crate::provider::ContentPart::Text(self.omission_text(reason))
	}

	pub fn omission_text(&self, reason: MediaOmission) -> String {
		let kind = self.modality();
		let name = &self.name;
		match reason {
			MediaOmission::TooLarge => format!(
				"[{name}: this {kind} could not fit in the rejected request. Do not retry this item unchanged. Try text extraction, a smaller range or lower resolution.]"
			),
			MediaOmission::Unavailable => format!(
				"[{name}: {kind} no longer available; its source was removed or your access to it ended]"
			),
			MediaOmission::Limit => {
				// A page image is reread by its page; other media by the read
				// that selected them.
				let again = if matches!(self.selection, ModelMedia::PageImage(_)) {
					"the page"
				} else {
					"it"
				};
				format!(
					"[{name}: {kind} left out of this request to fit the model's limits; read {again} again to see it]"
				)
			}
			MediaOmission::Unsupported => {
				let title = if self.audio { "Audio" } else { "Image" };
				let plural = if self.audio { "audio" } else { "images" };
				format!("[{title} omitted: the current model does not read {plural}]")
			}
		}
	}
}

/// On overflow, replace at least one quarter of resident entries at a time.
pub fn eviction_start(resident_count: usize, first_excess: usize) -> usize {
	first_excess.min(resident_count - resident_count.div_ceil(4))
}

/// Remaining capacity after admission of the new batch.
#[derive(Clone, Copy)]
pub struct MediaLimits {
	pub images: usize,
	pub bytes: usize,
}

impl MediaLimits {
	pub fn admit(&mut self, cost: Self) -> bool {
		if cost.images > self.images || cost.bytes > self.bytes {
			return false;
		}

		self.images -= cost.images;
		self.bytes -= cost.bytes;
		true
	}
}

#[cfg(test)]
mod history_tests {
	use super::*;

	#[test]
	fn omission_text_explains_the_cause_at_the_page() {
		let page = MediaReference {
			selection: ModelMedia::PageImage(fixtures::page_image(
				"books/x.pdf",
				12,
				"pdf-digest",
				"image-digest",
			)),
			name: "Page 12 of books/x.pdf".into(),
			audio: false,
			unavailable: false,
			format: None,
		};
		let scratch = MediaReference {
			selection: ModelMedia::ScratchImage(ScratchImageSelection {
				scratch_path: "plots/a.png".into(),
				expected_digest: "digest".into(),
			}),
			name: "plots/a.png".into(),
			audio: false,
			unavailable: false,
			format: None,
		};
		assert_eq!(
			scratch.omission_text(MediaOmission::Limit),
			"[plots/a.png: image left out of this request to fit the model's limits; read it again to see it]"
		);
		assert_eq!(
			page.omission_text(MediaOmission::Unavailable),
			"[Page 12 of books/x.pdf: image no longer available; its source was removed or your access to it ended]"
		);
		assert_eq!(
			page.omission_text(MediaOmission::Limit),
			"[Page 12 of books/x.pdf: image left out of this request to fit the model's limits; read the page again to see it]"
		);
		assert_eq!(
			page.omission_text(MediaOmission::Unsupported),
			"[Image omitted: the current model does not read images]"
		);
	}

	#[test]
	fn deferred_delivery_survives_an_eviction_past_its_anchor() {
		let key = |seq| MediaKey { seq, index: 0 };
		let mut replay = MediaReplay::default();
		replay.omit_through(key(4), &[key(2)].into());
		let mut replay: MediaReplay =
			serde_json::from_value(serde_json::to_value(replay).unwrap()).unwrap();
		assert!(!replay.retains(key(1)));
		assert!(replay.retains(key(2)));
		assert!(!replay.retains(key(3)));
		assert!(replay.retains(key(5)));
		replay.omit_through(key(2), &Default::default());
		assert!(!replay.retains(key(2)));
		assert_eq!(replay.left_out_through, Some(key(4)));
	}

	#[test]
	fn limits_evict_an_oldest_suffix_and_advance_in_chunks() {
		let cost = MediaLimits {
			images: 1,
			bytes: 100,
		};
		for capacity in [
			MediaLimits {
				images: 7,
				bytes: 10_000,
			},
			MediaLimits {
				images: 100,
				bytes: 700,
			},
		] {
			let mut limits = capacity;
			let mut newest_first = (1..=8).rev();
			let first_excess = newest_first.position(|_| !limits.admit(cost)).unwrap();
			assert_eq!(first_excess, 7);
			let through = (1..=8).rev().nth(eviction_start(8, first_excess)).unwrap();
			assert_eq!(through, 2);
			assert_eq!(
				(1..=8).filter(|seq| *seq > through).collect::<Vec<_>>(),
				[3, 4, 5, 6, 7, 8]
			);
		}
	}
}

#[cfg(test)]
pub(crate) mod fixtures {
	use super::*;

	/// Page `page` of the document at `path`, whose bytes and drawing have the given digests.
	pub(crate) fn page_image(
		path: &str,
		page: u32,
		source_digest: &str,
		page_image: &str,
	) -> PageImageSelection {
		PageImageSelection {
			source: DocumentSource {
				scope: FileScope::WorkspaceFiles,
				file_id: Uuid::from_u128(7),
				version: 1,
				path: path.into(),
			},
			source_digest: source_digest.into(),
			page,
			visual: None,
			page_image: page_image.into(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn audio(wav: bool) -> ModelMedia {
		ModelMedia::File(FileSelection {
			scope: FileScope::Artifacts,
			file_id: Uuid::from_u128(7),
			version: 2,
			expected_digest: "d".repeat(64),
			wav,
		})
	}

	#[test]
	fn a_drawn_page_and_a_scratch_image_need_a_model_that_reads_images() {
		let page = ModelMedia::PageImage(fixtures::page_image("book.pdf", 12, "b", "a"));
		let scratch = ModelMedia::ScratchImage(ScratchImageSelection {
			scratch_path: "plots/image.png".into(),
			expected_digest: "digest".into(),
		});
		for media in [page, scratch] {
			let stored = serde_json::to_value(&media).unwrap();
			assert_eq!(serde_json::from_value::<ModelMedia>(stored).unwrap(), media);
			assert!(!media.supported_by(&["text".into()]));
			assert!(media.supported_by(&["text".into(), "image".into()]));
		}
	}

	#[test]
	fn a_file_sent_as_wav_is_still_the_same_source_and_another_version_is_not() {
		assert!(audio(false).same_source(&audio(true)));
		let ModelMedia::File(file) = audio(false) else {
			unreachable!()
		};
		let newer = ModelMedia::File(FileSelection { version: 3, ..file });
		assert!(!audio(false).same_source(&newer));
	}
}
