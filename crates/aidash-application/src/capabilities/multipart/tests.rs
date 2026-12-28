use super::*;

fn encoded(value: &str) -> String {
	STANDARD.encode(value)
}

const DIGEST: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

#[test]
fn metadata_decodes_utf8_names_and_defaults_the_media_type() {
	// Arrange: a Japanese book title, as the 37-book run uploads them.
	let header = format!(
		"filename {},sha256 {},relativePath {}",
		encoded("ビジネス書.pdf"),
		encoded(DIGEST),
		encoded("books/ビジネス書.pdf")
	);
	// Act
	let parsed = metadata(&header).unwrap();
	// Assert
	assert_eq!(
		parsed,
		Metadata {
			filename: "ビジネス書.pdf".into(),
			media_type: "application/octet-stream".into(),
			sha256: DIGEST.into(),
		}
	);
}

#[test]
fn metadata_keeps_a_declared_media_type() {
	let header = format!(
		"filename {}, filetype {}, sha256 {}",
		encoded("a.pdf"),
		encoded("application/pdf"),
		encoded(DIGEST)
	);
	assert_eq!(metadata(&header).unwrap().media_type, "application/pdf");
}

#[test]
fn metadata_refuses_missing_or_malformed_fields() {
	let cases = [
		format!("sha256 {}", encoded(DIGEST)),
		format!("filename {}", encoded("a.txt")),
		format!(
			"filename {},sha256 {}",
			encoded("../a.txt"),
			encoded(DIGEST)
		),
		format!(
			"filename {},sha256 {}",
			encoded("a.txt"),
			encoded(&DIGEST.to_uppercase())
		),
		format!("filename {},sha256 not-base64!", encoded("a.txt")),
		format!(
			"filename {},filename {},sha256 {}",
			encoded("a.txt"),
			encoded("b.txt"),
			encoded(DIGEST)
		),
		format!(
			"filename {},filetype {},sha256 {}",
			encoded("a.txt"),
			encoded("text"),
			encoded(DIGEST)
		),
	];
	for header in cases {
		assert!(
			matches!(metadata(&header), Err(Error::Invalid(code)) if code.starts_with("UPLOAD_METADATA")),
			"{header}"
		);
	}
}

#[test]
fn append_accepts_only_the_server_offset_and_never_passes_the_length() {
	assert_eq!(append(0, 10, 0, 4), Ok(4));
	assert_eq!(append(4, 10, 4, 6), Ok(10));
	assert_eq!(append(4, 10, 4, 0), Ok(4));
	assert_eq!(
		append(4, 10, 0, 4),
		Err(AppendRefusal::OffsetMismatch { expected: 4 })
	);
	assert_eq!(
		append(4, 10, 4, 7),
		Err(AppendRefusal::PastLength { length: 10 })
	);
	assert_eq!(
		append(u64::MAX, u64::MAX, u64::MAX, 1),
		Err(AppendRefusal::PastLength { length: u64::MAX })
	);
}

#[test]
fn parts_must_cover_the_length_once_in_order() {
	let span = |offset, size| Span { offset, size };
	assert!(contiguous(&[], 0));
	assert!(contiguous(&[span(0, 3), span(3, 4)], 7));
	assert!(!contiguous(&[span(0, 3), span(4, 3)], 7));
	assert!(!contiguous(&[span(0, 3), span(2, 5)], 7));
	assert!(!contiguous(&[span(0, 3)], 7));
	assert!(!contiguous(&[span(0, 0), span(0, 7)], 7));
}

struct Collect(Vec<u8>);

#[async_trait]
impl Assembly for Collect {
	type Part = Vec<u8>;
	async fn copy(&mut self, part: Vec<u8>) -> Result<u64> {
		self.0.extend_from_slice(&part);
		Ok(part.len() as u64)
	}
}

#[tokio::test]
async fn assembly_copies_parts_in_order_and_refuses_a_changed_part() {
	let span = |offset, size| Span { offset, size };
	let mut sink = Collect(Vec::new());
	assemble(
		&mut sink,
		vec![(span(0, 3), b"abc".to_vec()), (span(3, 2), b"de".to_vec())],
	)
	.await
	.unwrap();
	assert_eq!(sink.0, b"abcde");

	let mut sink = Collect(Vec::new());
	let changed = assemble(&mut sink, vec![(span(0, 3), b"ab".to_vec())]).await;
	assert!(matches!(changed, Err(Error::Conflict(code)) if code == "UPLOAD_PART_UNAVAILABLE"));

	let mut sink = Collect(Vec::new());
	let gap = assemble(
		&mut sink,
		vec![(span(0, 3), b"abc".to_vec()), (span(4, 1), b"e".to_vec())],
	)
	.await;
	assert!(matches!(gap, Err(Error::Conflict(code)) if code == "UPLOAD_PART_UNAVAILABLE"));
	assert!(
		sink.0.is_empty(),
		"a gap is refused before any byte is copied"
	);
}
