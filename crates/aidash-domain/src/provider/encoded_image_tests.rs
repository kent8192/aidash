use super::*;

fn png(len: usize) -> Vec<u8> {
	let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
	bytes.extend((0..len.saturating_sub(bytes.len())).map(|index| (index % 251) as u8));
	bytes
}

#[test]
fn an_image_read_in_parts_sends_what_its_whole_bytes_would() {
	// Arrange: parts smaller than the signature, then larger ones.
	let bytes = png(10_000);
	let whole = ContentPart::from_media("image/png", bytes.clone()).unwrap();
	let mut builder = EncodedImageBuilder::new("image/png").unwrap();
	// Act
	for part in std::iter::once(&bytes[..3])
		.chain(std::iter::once(&bytes[3..5]))
		.chain(bytes[5..].chunks(4093))
	{
		builder.push(part).unwrap();
	}
	let encoded = builder.finish().unwrap();
	// Assert: the same request part, projection frame and request digest.
	assert_eq!(encoded.openrouter(), whole.openrouter());
	assert_eq!(encoded.part_frame(), whole.part_frame());
	let ContentPart::EncodedImage { size, sha256, .. } = &encoded else {
		panic!("{encoded:?}");
	};
	assert_eq!(*size, bytes.len());
	assert_eq!(
		*sha256,
		format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes))
	);
}

#[test]
fn a_part_that_does_not_match_its_type_is_refused_as_it_is_read() {
	let mut builder = EncodedImageBuilder::new("image/png").unwrap();
	let refused = builder.push(b"GIF89a-not-a-png");
	assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
	// A file shorter than the longest signature is checked when it ends.
	let mut short = EncodedImageBuilder::new("image/gif").unwrap();
	short.push(b"GIF89a").unwrap();
	assert!(short.finish().is_ok());
	let mut empty = EncodedImageBuilder::new("image/png").unwrap();
	empty.push(b"").unwrap();
	assert!(empty.finish().is_err());
	assert!(EncodedImageBuilder::new("audio/wav").is_err());
}
