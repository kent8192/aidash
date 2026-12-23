use super::*;

#[tokio::test]
async fn a_drive_image_is_encoded_as_it_is_read() {
	// Arrange: an image larger than one read.
	let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
	bytes.extend((0..200_000_u32).map(|index| (index % 253) as u8));
	// Act
	let part = encode_image("image/png", std::io::Cursor::new(bytes.clone()))
		.await
		.unwrap();
	// Assert: the request part the whole bytes make, and a refused signature.
	let aidash_domain::provider::ContentPart::EncodedImage { base64, size, .. } = &part else {
		panic!("{part:?}");
	};
	use base64::Engine as _;
	assert_eq!(*size, bytes.len());
	assert_eq!(
		*base64,
		base64::engine::general_purpose::STANDARD.encode(&bytes)
	);
	assert!(
		encode_image(
			"image/png",
			std::io::Cursor::new(b"GIF89a-0123456".to_vec())
		)
		.await
		.is_err()
	);
}
