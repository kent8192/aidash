use super::*;
use aidash_domain::media::{MediaRendition, ModelMedia, ThreadAttachmentSelection};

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
