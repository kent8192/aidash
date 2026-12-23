use super::*;
use aidash_domain::media::{MediaRendition, ThreadAttachmentSelection};

fn handle(sha256: &str, media_type: &str, stored: bool) -> ContentPart {
	let selection = ThreadAttachmentSelection {
		attachment_id: Uuid::nil(),
		message_id: Uuid::nil(),
		expected_digest: sha256.into(),
		wav: false,
	};
	ContentPart::Handle(Box::new(MediaHandle {
		media_type: media_type.into(),
		size_bytes: 8,
		sha256: sha256.into(),
		source: if stored {
			MediaSource::BlobStore {
				selection: ModelMedia::ThreadAttachment(selection),
				immutable_verified: true,
			}
		} else {
			MediaSource::TranscodedAudio {
				selection,
				source_media_type: "audio/mpeg".into(),
			}
		},
		rendition: MediaRendition::Original,
		anchor: None,
	}))
}

#[test]
fn a_digest_is_checked_once_for_each_media_type_it_is_sent_as() {
	let parts = [
		ContentPart::Text("a label".into()),
		handle("a", "image/png", true),
		handle("a", "image/gif", true),
		handle("b", "image/png", true),
		handle("c", "audio/wav", false),
	];
	let mut checked = CheckedMedia::default();
	assert_eq!(checked.unchecked(&parts).len(), 3);
	checked.checked.insert(("a".into(), "image/png".into()));
	let left: Vec<_> = checked
		.unchecked(&parts)
		.into_iter()
		.map(|handle| (handle.sha256, handle.media_type))
		.collect();
	assert_eq!(
		left,
		[
			("a".to_owned(), "image/gif".to_owned()),
			("b".into(), "image/png".into())
		]
	);
}

#[test]
fn media_the_model_is_not_shown_is_checked_too() {
	let withheld = missing(attachment());
	let batch = HumanMediaBatch {
		references: Vec::new(),
		parts: vec![handle("b", "image/png", true)],
		withheld,
		through_seq: None,
		has_more: false,
	};
	let mut checked = CheckedMedia::default();
	let digests = |checked: &CheckedMedia| -> Vec<_> {
		let left = checked.unchecked_batch(&batch).into_iter();
		left.map(|handle| handle.sha256).collect()
	};
	assert_eq!(digests(&checked), ["b", "a"]);
	checked.checked.insert(("a".into(), "image/png".into()));
	assert_eq!(digests(&checked), ["b"]);
}

fn missing(selection: ModelMedia) -> Vec<MediaHandle> {
	vec![MediaHandle {
		media_type: "image/png".into(),
		size_bytes: 8,
		sha256: "a".into(),
		source: MediaSource::BlobStore {
			selection,
			immutable_verified: true,
		},
		rendition: MediaRendition::Original,
		anchor: None,
	}]
}

fn attachment() -> ModelMedia {
	ModelMedia::ThreadAttachment(ThreadAttachmentSelection {
		attachment_id: Uuid::nil(),
		message_id: Uuid::nil(),
		expected_digest: "a".into(),
		wav: false,
	})
}

#[test]
fn a_selected_attachment_without_bytes_is_lost_only_after_the_last_round() {
	let mut checked = CheckedMedia::selected();
	for _ in 1..MISSING_ROUNDS {
		checked.count_missing(missing(attachment())).unwrap();
		assert!(checked.lost().is_empty());
	}
	checked.count_missing(missing(attachment())).unwrap();
	assert_eq!(checked.lost(), HashSet::from(["a".to_owned()]));
}

#[test]
fn a_message_whose_attachment_has_no_bytes_is_refused() {
	let mut checked = CheckedMedia::default();
	for _ in 1..MISSING_ROUNDS {
		checked.count_missing(missing(attachment())).unwrap();
	}
	assert!(matches!(
		checked.count_missing(missing(attachment())),
		Err(Error::NotFound(_))
	));
}
