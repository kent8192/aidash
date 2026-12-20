use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Metadata disclosed with a visible Thread message; attachment bytes are never included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ThreadAttachment {
	pub id: Uuid,
	pub filename: String,
	pub media_type: String,
	pub size_bytes: i64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub width: Option<i32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub height: Option<i32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub duration_ms: Option<i64>,
	/// The Image Description its writer gave an image, if any (#622).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AttachmentRecord {
	pub message_id: Uuid,
	pub attachment: ThreadAttachment,
	pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct MessageAttachment {
	pub message_id: Uuid,
	pub attachment: ThreadAttachment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Selection {
	pub file_id: Uuid,
	pub expected_digest: String,
}

/// A file reference can additionally name a creator-owned Subnode Area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelFileSelection {
	pub file_id: Uuid,
	pub expected_digest: String,
	/// Saved as `workspace_id` in a Run's `pending` before #1008.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		alias = "workspace_id"
	)]
	pub thread_id: Option<Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub area_id: Option<Uuid>,
}

/// An input selected for the Run's model. A file selection keeps its stored shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ModelMedia {
	File(ModelFileSelection),
	ScratchImage(ScratchImageSelection),
	DriveFile(DriveFileSelection),
	ThreadAttachment(ThreadAttachmentSelection),
	PageImage(PageImageSelection),
}

/// An image selected with file_read, keyed by its digest and source location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PageImageSelection {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub visual: Option<crate::capabilities::extraction::VisualOptions>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub thread_attachment: Option<ThreadAttachmentSelection>,
	/// SHA-256 of the PNG.
	pub page_image: String,
	pub page: u32,
	/// The path of the document the page belongs to, as the Agent sees it.
	pub source_path: String,
	/// SHA-256 of the document the page was drawn from.
	pub source_digest: String,
	/// The Drive entry the page was drawn from; none for a Reference file.
	/// The inference that uses the page checks the source is still readable.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub drive_entry: Option<Uuid>,
	/// The Agent version whose Reference Documents the page was drawn from.
	/// Only Runs of that version may use it (#1168 decision 15).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reference_document: Option<ReferenceDocumentSource>,
}

/// Match a recorded [`PageImageSelection::source_path`] against a required
/// evidence source selector (ADR 0211).
///
/// Exact equality always matches, preserving node-qualified
/// `"Drive <node>:<path>"` selectors and non-Drive paths. When `required` does
/// not start with `"Drive "` and `recorded` has the `"Drive <node>:<path>"`
/// format (with a single non-empty `<node>` containing no `/`, `:`, or
/// whitespace), compare the path portions with leading and trailing `/` trimmed.
pub fn matches_page_image_source(recorded: &str, required: &str) -> bool {
	if recorded == required {
		return true;
	}
	if required.starts_with("Drive ") {
		return false;
	}
	let Some(rest) = recorded.strip_prefix("Drive ") else {
		return false;
	};
	let Some((node, path)) = rest.split_once(':') else {
		return false;
	};
	if node.is_empty() || node.contains(['/', ':']) || node.chars().any(char::is_whitespace) {
		return false;
	}
	let normalized_recorded = path.trim_matches('/');
	let normalized_required = required.trim_matches('/');
	!normalized_recorded.is_empty() && normalized_recorded == normalized_required
}

impl PageImageSelection {
	/// Return whether this selection's `source_path` satisfies `required`.
	pub fn matches_source(&self, required: &str) -> bool {
		matches_page_image_source(&self.source_path, required)
	}

	/// Return whether two page image selections refer to the same original page.
	pub fn same_page(&self, other: &Self) -> bool {
		self.source_path == other.source_path
			&& self.source_digest == other.source_digest
			&& self.page == other.page
			&& self.page_image == other.page_image
			&& self.drive_entry == other.drive_entry
			&& self.thread_attachment == other.thread_attachment
			&& self.reference_document == other.reference_document
	}
}

/// The Agent version a Reference Document belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReferenceDocumentSource {
	pub agent_id: String,
	pub agent_version: String,
}

/// A Drive image selected by its immutable entry and digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DriveFileSelection {
	pub drive_entry: Uuid,
	pub expected_digest: String,
}

/// An immutable attachment selected under the Run's current message authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadAttachmentSelection {
	pub attachment_id: Uuid,
	pub message_id: Uuid,
	pub expected_digest: String,
	#[serde(default)]
	pub wav: bool,
}

impl ModelMedia {
	/// Scratch Space image selection degrades to metadata when the selected model
	/// cannot accept images. Other selections retain their existing behavior.
	pub fn same_source(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::ThreadAttachment(left), Self::ThreadAttachment(right)) => {
				left.attachment_id == right.attachment_id
					&& left.message_id == right.message_id
					&& left.expected_digest == right.expected_digest
			}
			_ => self == other,
		}
	}

	pub fn supported_by(&self, modalities: &[String]) -> bool {
		!matches!(
			self,
			Self::ScratchImage(_) | Self::DriveFile(_) | Self::PageImage(_)
		) || modalities.iter().any(|item| item == "image")
	}
}

/// A Scratch Space image verified by digest again when the model call uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScratchImageSelection {
	pub scratch_path: String,
	pub expected_digest: String,
}

/// Immutable metadata used to select a file for one model request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFile {
	pub file_id: Uuid,
	pub path: String,
	pub digest: String,
	pub size: u64,
	pub media_type: String,
}

/// The selection with which this Run's own `workspace_read` put Thread
/// Attachment `attachment` into its inference, if its history still shows one
/// for `digest`. Only such an attachment may be an image query (#622 decision
/// 4). A selection refused for lack of headroom was recorded as an error and
/// does not count; one a compaction removed must be selected again.
pub fn selected_attachment(
	history: &[crate::context::HistoryEntry],
	attachment: Uuid,
	digest: &str,
) -> Option<ThreadAttachmentSelection> {
	history.iter().rev().find_map(|entry| {
		let crate::context::ContextEvent::Tool { call, result, .. } = &entry.event else {
			return None;
		};
		if !crate::tool::thread_tools::is(&call.name, "thread_read")
			|| call.arguments["kind"] != "attachment"
			|| call.arguments["representation"] != "model_input"
			|| result["status"] != "completed"
		{
			return None;
		}
		let selection: ThreadAttachmentSelection =
			serde_json::from_value(result["selection"].clone()).ok()?;
		(selection.attachment_id == attachment
			&& selection.expected_digest == digest
			&& call.arguments["id"] == attachment.to_string())
		.then_some(selection)
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn a_page_image_round_trips_as_itself_and_needs_image_modality() {
		let page = ModelMedia::PageImage(PageImageSelection {
			visual: None,
			thread_attachment: None,
			page_image: "a".repeat(64),
			page: 12,
			source_path: "references/book.pdf".into(),
			source_digest: "b".repeat(64),
			drive_entry: None,
			reference_document: None,
		});
		let stored = serde_json::to_value(&page).unwrap();
		assert_eq!(serde_json::from_value::<ModelMedia>(stored).unwrap(), page);
		assert!(!page.supported_by(&["text".into()]));
		assert!(page.supported_by(&["image".into()]));
	}
	#[test]
	fn scratch_image_needs_image_modality() {
		let image = ModelMedia::ScratchImage(ScratchImageSelection {
			scratch_path: "shared/image.png".into(),
			expected_digest: "digest".into(),
		});
		assert!(!image.supported_by(&["text".into()]));
		assert!(image.supported_by(&["text".into(), "image".into()]));
	}

	#[test]
	fn matches_page_image_source_handles_exact_drive_prefix_and_rejects_malformed_or_unrelated() {
		let plain = "bench1818/books/2oku-to-10oku.pdf";
		let qualified = "Drive lucid-summit-is03dnoy:bench1818/books/2oku-to-10oku.pdf";
		let selection = PageImageSelection {
			visual: None,
			thread_attachment: None,
			page_image: "a".repeat(64),
			page: 1,
			source_path: qualified.into(),
			source_digest: "b".repeat(64),
			drive_entry: Some(Uuid::nil()),
			reference_document: None,
		};

		// Exact and valid Drive prefix matches (with slash trimming only for plain required paths).
		for (recorded, required) in [
			(plain, plain),
			(qualified, qualified),
			(qualified, plain),
			("Drive node-a:/folder/doc.pdf", "folder/doc.pdf"),
			("Drive node-a:folder/doc.pdf/", "/folder/doc.pdf"),
			("Drive node-a:dir/a:b.pdf", "dir/a:b.pdf"),
			("Drive node-a:dir/a:b.pdf", "Drive node-a:dir/a:b.pdf"),
		] {
			assert!(
				matches_page_image_source(recorded, required),
				"expected {recorded:?} to match {required:?}"
			);
		}
		assert!(selection.matches_source(plain));
		assert!(selection.matches_source(qualified));

		// Mismatches, node-qualified mismatches, non-Drive slash drift, and malformed prefixes.
		for (recorded, required) in [
			(
				qualified,
				"Drive other-node-12345678:bench1818/books/2oku-to-10oku.pdf",
			),
			(
				"Drive node-a:folder/doc.pdf",
				"Drive node-a:/folder/doc.pdf",
			),
			(qualified, "bench1818/books/other.pdf"),
			("Drive node-a:prefix/folder/doc.pdf", "folder/doc.pdf"),
			("Drive :folder/doc.pdf", "folder/doc.pdf"),
			("Drive a/b:folder/doc.pdf", "folder/doc.pdf"),
			("Drive   :folder/doc.pdf", "folder/doc.pdf"),
			("Drive node a:folder/doc.pdf", "folder/doc.pdf"),
			("Drive node-a folder/doc.pdf", "folder/doc.pdf"),
			("drive node-a:folder/doc.pdf", "folder/doc.pdf"),
			("Other node-a:folder/doc.pdf", "folder/doc.pdf"),
			("Drive node-a:", ""),
			("Drive node-a:/", "/"),
			("Drive node-a:", "/"),
			("folder/doc.pdf", "/folder/doc.pdf"),
			("Drive node-a:b:folder/doc.pdf", "folder/doc.pdf"),
			(qualified, "Drive :bench1818/books/2oku-to-10oku.pdf"),
		] {
			assert!(
				!matches_page_image_source(recorded, required),
				"expected {recorded:?} NOT to match {required:?}"
			);
		}
		assert!(!selection.matches_source("Drive node-b:bench1818/books/2oku-to-10oku.pdf"));
		assert!(!selection.matches_source("bench1818/books/other.pdf"));
	}

	#[test]
	fn same_page_enforces_all_canonical_page_identity_fields() {
		let base = PageImageSelection {
			visual: None,
			thread_attachment: None,
			page_image: "a".repeat(64),
			page: 1,
			source_path: "Drive node-a:bench1818/books/2oku-to-10oku.pdf".into(),
			source_digest: "b".repeat(64),
			drive_entry: Some(Uuid::from_u128(1)),
			reference_document: None,
		};
		assert!(base.same_page(&base.clone()));

		let mut diff_node = base.clone();
		diff_node.source_path = "Drive node-b:bench1818/books/2oku-to-10oku.pdf".into();
		assert!(!base.same_page(&diff_node));

		let mut diff_entry = base.clone();
		diff_entry.drive_entry = Some(Uuid::from_u128(2));
		assert!(!base.same_page(&diff_entry));

		let mut diff_source_digest = base.clone();
		diff_source_digest.source_digest = "c".repeat(64);
		assert!(!base.same_page(&diff_source_digest));

		let mut diff_page_image = base.clone();
		diff_page_image.page_image = "d".repeat(64);
		assert!(!base.same_page(&diff_page_image));

		let mut diff_page = base.clone();
		diff_page.page = 2;
		assert!(!base.same_page(&diff_page));

		let mut diff_ref = base.clone();
		diff_ref.reference_document = Some(ReferenceDocumentSource {
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
		});
		assert!(!base.same_page(&diff_ref));
	}

	fn tool(
		arguments: serde_json::Value,
		result: serde_json::Value,
	) -> crate::context::HistoryEntry {
		crate::context::HistoryEntry {
			seq: 1,
			event: crate::context::ContextEvent::Tool {
				media: None,
				call: crate::provider::ToolCall {
					id: "c".into(),
					name: "workspace_read".into(),
					arguments,
				},
				result,
			},
		}
	}

	#[test]
	fn only_a_completed_selection_of_the_same_bytes_counts_as_seen() {
		// Arrange
		let attachment = Uuid::from_u128(7);
		let message = Uuid::from_u128(8);
		let input =
			serde_json::json!({"kind":"attachment","id":attachment,"representation":"model_input"});
		let selected = serde_json::json!({"status":"completed","metadata":{"id":attachment},
			"selection":{"attachment_id":attachment,"message_id":message,"expected_digest":"d1","wav":false}});
		let metadata_only = serde_json::json!({"kind":"attachment","id":attachment});
		let refused =
			serde_json::json!({"status":"error","error":"model media input exceeds count limit"});

		// Act
		let seen = selected_attachment(&[tool(input.clone(), selected.clone())], attachment, "d1");
		let other_bytes =
			selected_attachment(&[tool(input.clone(), selected.clone())], attachment, "d2");
		let read_only = selected_attachment(
			&[tool(metadata_only, json_completed(attachment))],
			attachment,
			"d1",
		);
		let failed = selected_attachment(&[tool(input, refused)], attachment, "d1");

		// Assert
		assert_eq!(seen.map(|s| s.message_id), Some(message));
		assert!(other_bytes.is_none());
		assert!(read_only.is_none());
		assert!(failed.is_none());
	}

	fn json_completed(attachment: Uuid) -> serde_json::Value {
		serde_json::json!({"status":"completed","metadata":{"id":attachment}})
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
	#[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
	deferred: std::collections::BTreeSet<MediaKey>,
}

impl MediaReplay {
	pub fn is_empty(&self) -> bool {
		self.left_out_through.is_none()
	}

	pub fn retains(&self, key: MediaKey) -> bool {
		self.left_out_through.is_none_or(|through| key > through) || self.deferred.contains(&key)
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

#[derive(Clone, Copy)]
pub enum MediaOmission {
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
	pub tokens: usize,
	pub images: usize,
	pub bytes: usize,
}

impl MediaLimits {
	pub fn admit(&mut self, cost: Self) -> bool {
		if cost.tokens > self.tokens || cost.images > self.images || cost.bytes > self.bytes {
			return false;
		}
		self.tokens -= cost.tokens;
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
			selection: ModelMedia::PageImage(
				serde_json::from_value(serde_json::json!({
					"page_image": "image-digest",
					"page": 12,
					"source_path": "books/x.pdf",
					"source_digest": "pdf-digest",
				}))
				.unwrap(),
			),
			name: "Page 12 of books/x.pdf".into(),
			audio: false,
		};
		let scratch = MediaReference {
			selection: ModelMedia::ScratchImage(ScratchImageSelection {
				scratch_path: "plots/a.png".into(),
				expected_digest: "digest".into(),
			}),
			name: "plots/a.png".into(),
			audio: false,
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
			tokens: 10,
			images: 1,
			bytes: 100,
		};
		for capacity in [
			MediaLimits {
				tokens: 70,
				images: 100,
				bytes: 10_000,
			},
			MediaLimits {
				tokens: 1000,
				images: 7,
				bytes: 10_000,
			},
			MediaLimits {
				tokens: 1000,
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
