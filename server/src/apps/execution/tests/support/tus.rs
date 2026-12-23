/// Uploads `bytes` through tus 1.0 (ADR 0168), in parts of at most 8 MiB,
/// and returns the upload id.
pub(crate) async fn tus_upload(
	client: &reinhardt::test::APIClient,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
) -> String {
	use base64::Engine as _;
	let encode = |value: &str| base64::engine::general_purpose::STANDARD.encode(value);
	let created = client
		.request(http::Method::POST, "/api/uploads")
		.header("Tus-Resumable", "1.0.0")
		.header("Upload-Length", bytes.len().to_string())
		.header(
			"Upload-Metadata",
			format!(
				"filename {},filetype {},sha256 {}",
				encode(filename),
				encode(media_type),
				encode(&aidash_server::capabilities::objects::digest(bytes))
			),
		)
		.send()
		.await
		.unwrap();
	assert_eq!(
		created.status_code(),
		201,
		"{}",
		String::from_utf8_lossy(created.body())
	);
	let location = created.header("Location").unwrap().to_owned();
	let mut offset = 0;
	for part in bytes.chunks(8 * 1024 * 1024) {
		let sent = client
			.request(http::Method::PATCH, &location)
			.header("Tus-Resumable", "1.0.0")
			.header("Upload-Offset", offset.to_string())
			.header("Content-Type", "application/offset+octet-stream")
			.body(bytes::Bytes::copy_from_slice(part))
			.send()
			.await
			.unwrap();
		assert_eq!(
			sent.status_code(),
			204,
			"{}",
			String::from_utf8_lossy(sent.body())
		);
		offset += part.len();
	}
	location.strip_prefix("/api/uploads/").unwrap().to_owned()
}
