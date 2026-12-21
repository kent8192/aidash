//! Lightweight, reopenable media handle carried in `ModelRequest` (ADR 0228).
//!
//! Replaces raw `Vec<u8>` and full base64 `String` payloads inside inference
//! requests so worker heap usage is decoupled from media file size.
use super::{MediaKey, ModelMedia, ThreadAttachmentSelection};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Exact byte length of the standard base64 encoding of `raw_bytes`, with
/// overflow protection across the entire `u64` range.
pub fn encoded_base64_len(raw_bytes: u64) -> Option<u64> {
	let full_groups = raw_bytes / 3;
	let remainder = raw_bytes % 3;
	let groups = full_groups.checked_add(u64::from(remainder > 0))?;
	groups.checked_mul(4)
}

/// Validates a lowercase 64-character hexadecimal SHA-256 digest.
pub fn valid_sha256_hex(digest: &str) -> bool {
	digest.len() == 64
		&& digest
			.bytes()
			.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Rendition selected for model delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaRendition {
	Original,
	Wav,
}

/// Immutable storage identity and integrity guarantee class for a media object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
	/// Content-addressed `BlobStore` object in the Tenant scope.
	///
	/// Direct one-pass streaming is allowed ONLY when `immutable_verified` is
	/// `true`, meaning the backing store guarantees immutable object identity,
	/// Tenant isolation, exact length, and verified SHA-256 on read (ADR 0228).
	BlobStore {
		selection: ModelMedia,
		#[serde(default)]
		immutable_verified: bool,
	},
	/// Mutable Scratch Space file on the Execution Pod.
	/// MUST copy to the disk-backed worker spool and verify exact byte length
	/// and SHA-256 before any byte leaves the node.
	ScratchSpace { scratch_path: String },
	/// Legacy DB-inline Thread Attachment (`channel_attachments.content`).
	/// MUST copy to the disk-backed worker spool and verify before egress.
	LegacyInlineAttachment {
		attachment_id: Uuid,
		message_id: Uuid,
	},
	/// Transcoded audio rendition (e.g. WAV derived from compressed audio).
	/// MUST copy to the disk-backed worker spool and verify before egress.
	TranscodedAudio {
		selection: ThreadAttachmentSelection,
		source_media_type: String,
	},
	/// Attachment fetched from a remote Home node over federation.
	/// MUST copy to the disk-backed worker spool and verify before egress.
	RemoteAttachment {
		selection: ThreadAttachmentSelection,
	},
}

/// Lightweight, reopenable media reference carried inside `ModelRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MediaHandle {
	/// Declared MIME type (e.g. `image/png`, `audio/mpeg`, `audio/wav`).
	pub media_type: String,
	/// Exact decoded byte length.
	pub size_bytes: u64,
	/// Verified lowercase hex SHA-256 digest of the decoded bytes.
	pub sha256: String,
	/// Storage identity used to reopen the stream (including on retries).
	pub source: MediaSource,
	/// Original bytes or transcoded rendition.
	pub rendition: MediaRendition,
	/// History anchor in the Run's projected context, when anchored.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub anchor: Option<MediaKey>,
}

impl MediaHandle {
	/// Returns `"image"` or `"audio"` for supported model media types.
	pub fn modality(&self) -> Result<&'static str> {
		crate::provider::ContentPart::modality_for_media_type(&self.media_type)
	}

	pub fn is_image(&self) -> bool {
		self.modality().ok() == Some("image")
	}

	pub fn is_audio(&self) -> bool {
		self.modality().ok() == Some("audio")
	}

	/// Format string used for route approval and wire framing
	/// (MIME type for images, short format such as `"wav"`/`"mp3"` for audio).
	pub fn route_format(&self) -> Option<&'static str> {
		crate::provider::ContentPart::format_for_media_type(&self.media_type).ok()
	}

	/// Exact length of the standard base64 payload emitted on the wire.
	pub fn encoded_base64_len(&self) -> Option<u64> {
		encoded_base64_len(self.size_bytes)
	}

	/// Whether ADR 0228 requires copying to the disk-backed worker spool and
	/// verifying exact byte length and SHA-256 BEFORE sending any byte upstream.
	pub fn requires_pre_egress_spool(&self) -> bool {
		!matches!(
			self.source,
			MediaSource::BlobStore {
				immutable_verified: true,
				..
			}
		)
	}

	/// Structural validation of handle metadata without reading full media bytes.
	pub fn validate_metadata(&self) -> Result<()> {
		crate::provider::ContentPart::modality_for_media_type(&self.media_type)?;
		if !valid_sha256_hex(&self.sha256) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		if self.encoded_base64_len().is_none() {
			return Err(Error::Invalid("media base64 length overflows u64".into()));
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::media::PageImageSelection;

	#[test]
	fn encoded_base64_len_handles_remainders_and_overflow() {
		assert_eq!(encoded_base64_len(0), Some(0));
		assert_eq!(encoded_base64_len(1), Some(4));
		assert_eq!(encoded_base64_len(2), Some(4));
		assert_eq!(encoded_base64_len(3), Some(4));
		assert_eq!(encoded_base64_len(4), Some(8));
		assert_eq!(encoded_base64_len(65_536), Some(87_384));
		assert_eq!(encoded_base64_len(u64::MAX), None);
		assert_eq!(
			encoded_base64_len((u64::MAX / 4) * 3),
			Some((u64::MAX / 4) * 4)
		);
		assert_eq!(encoded_base64_len((u64::MAX / 4) * 3 + 1), None);
	}

	#[test]
	fn only_verified_immutable_blob_store_skips_pre_egress_spool() {
		let selection = ModelMedia::PageImage(PageImageSelection {
			visual: None,
			thread_attachment: None,
			page_image: "a".repeat(64),
			page: 1,
			source_path: "doc.pdf".into(),
			source_digest: "b".repeat(64),
			drive_entry: None,
			reference_document: None,
		});
		let handle = |source| MediaHandle {
			media_type: "image/png".into(),
			size_bytes: 128,
			sha256: "a".repeat(64),
			source,
			rendition: MediaRendition::Original,
			anchor: None,
		};
		assert!(
			!handle(MediaSource::BlobStore {
				selection: selection.clone(),
				immutable_verified: true,
			})
			.requires_pre_egress_spool()
		);
		assert!(
			handle(MediaSource::BlobStore {
				selection,
				immutable_verified: false,
			})
			.requires_pre_egress_spool()
		);
		assert!(
			handle(MediaSource::ScratchSpace {
				scratch_path: "a.png".into(),
			})
			.requires_pre_egress_spool()
		);
		assert!(
			handle(MediaSource::LegacyInlineAttachment {
				attachment_id: Uuid::nil(),
				message_id: Uuid::nil(),
			})
			.requires_pre_egress_spool()
		);
		assert!(
			handle(MediaSource::TranscodedAudio {
				selection: ThreadAttachmentSelection {
					attachment_id: Uuid::nil(),
					message_id: Uuid::nil(),
					expected_digest: "a".repeat(64),
					wav: true,
				},
				source_media_type: "audio/mpeg".into(),
			})
			.requires_pre_egress_spool()
		);
		assert!(
			handle(MediaSource::RemoteAttachment {
				selection: ThreadAttachmentSelection {
					attachment_id: Uuid::nil(),
					message_id: Uuid::nil(),
					expected_digest: "a".repeat(64),
					wav: false,
				},
			})
			.requires_pre_egress_spool()
		);
	}
}
