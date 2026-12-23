use super::*;
use rstest::rstest;

fn cursor() -> SearchCursor {
	SearchCursor {
		query: "q".into(),
		node: "team".into(),
		path: "books/b.txt".into(),
		line: 12,
	}
}

#[test]
fn a_cursor_round_trips_for_the_same_query_only() {
	let encoded = cursor().encode();
	assert_eq!(SearchCursor::decode(&encoded, "q").unwrap(), cursor());
	assert!(matches!(
		SearchCursor::decode(&encoded, "other"),
		Err(Error::ToolRefused(_))
	));
	assert!(matches!(
		SearchCursor::decode("%%%", "q"),
		Err(Error::ToolRefused(_))
	));
}

#[rstest]
#[case::earlier_node("alpha", "zzz.txt", true)]
#[case::earlier_path("team", "books/a.txt", true)]
#[case::same_file("team", "books/b.txt", false)]
#[case::later_path("team", "books/c.txt", false)]
#[case::later_node("zeta", "a.txt", false)]
fn a_cursor_passes_only_files_before_it(
	#[case] node: &str,
	#[case] path: &str,
	#[case] passed: bool,
) {
	assert_eq!(cursor().passed(node, path), passed);
}

#[rstest]
#[case::markdown("text/markdown", false)]
#[case::makefile("application/octet-stream", false)]
#[case::pdf("application/pdf", true)]
#[case::image("image/png", true)]
#[case::workbook(
	"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
	true
)]
fn only_media_that_never_hold_text_are_skipped_unread(#[case] media: &str, #[case] binary: bool) {
	assert_eq!(binary_media(media), binary);
}

#[tokio::test]
async fn a_line_longer_than_the_bound_is_never_held_whole() {
	let mut text = b"short\n".to_vec();
	text.extend(std::iter::repeat_n(b'x', SEARCH_LINE_BYTES + 1));
	text.extend(b"\nafter\n");
	let mut reader = tokio::io::BufReader::with_capacity(1024, text.as_slice());
	let mut line = Vec::new();
	assert!(matches!(
		bounded_line(&mut reader, &mut line).await.unwrap(),
		Line::Read(6)
	));
	assert_eq!(line, b"short\n");
	assert!(matches!(
		bounded_line(&mut reader, &mut line).await.unwrap(),
		Line::TooLong
	));
	assert!(line.len() <= SEARCH_LINE_BYTES);
}

#[tokio::test]
async fn the_last_line_needs_no_line_break() {
	let mut reader = tokio::io::BufReader::new(b"one\ntwo".as_slice());
	let mut line = Vec::new();
	assert!(matches!(
		bounded_line(&mut reader, &mut line).await.unwrap(),
		Line::Read(4)
	));
	assert!(matches!(
		bounded_line(&mut reader, &mut line).await.unwrap(),
		Line::Read(3)
	));
	assert_eq!(line, b"two");
	assert!(matches!(
		bounded_line(&mut reader, &mut line).await.unwrap(),
		Line::End
	));
}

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

#[rstest]
#[case::hidden(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
	"not_found"
)]
#[case::missing(Error::NotFound("Drive file not found".into()), "not_found")]
#[case::grant(
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::DriveAccessDenied),
	"drive_access_refused"
)]
#[case::scratch(Error::ScratchAccessDenied("revoked"), "scratch_access_denied")]
#[case::raised(
	because(aidash_domain::drive::refusal::DriveReason::CursorStale),
	"stale_cursor"
)]
// Words are quoted, never read back into a code.
#[case::words(Error::Conflict("STALE_CURSOR".into()), "drive_conflict")]
#[case::pattern(Error::Invalid("regex parse error".into()), "drive_invalid_input")]
#[case::state(Error::Conflict("Drive version exhausted".into()), "drive_conflict")]
fn a_drive_error_is_a_typed_receipt(#[case] error: Error, #[case] code: &str) {
	let receipt = refused("run:1:0", &error).expect("a refusal");
	assert_eq!(receipt["operation_id"], "run:1:0");
	assert_eq!(receipt["error"]["code"], code, "{receipt}");
	let result = ReceiptRefusal::result(&receipt).expect("a named refusal");
	let result = serde_json::to_value(result).unwrap();
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
fn a_failure_that_is_no_refusal_has_no_receipt() {
	assert!(refused("run:1:0", &Error::Unavailable("down".into())).is_none());
}

#[rstest]
#[case::failed(
	json!({"status":"failed","job_id":Uuid::nil(),"error":"forbidden","error_code":"forbidden"}),
	"drive_publication_forbidden"
)]
#[case::conflict(
	json!({"status":"conflict","paths":["a.txt"]}),
	"drive_publication_conflict"
)]
fn a_publication_without_a_version_is_failed(#[case] stored: Value, #[case] code: &str) {
	let receipt = publication(stored.clone());
	assert_eq!(receipt["status"], stored["status"]);
	let result = ReceiptRefusal::result(&receipt).expect("a named refusal");
	let result = serde_json::to_value(result).unwrap();
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(result["error"]["code"], code, "{result}");
}

#[rstest]
#[case::published(json!({"status":"published","version":{"version":1}}))]
#[case::pending(json!({"status":"pending","job_id":Uuid::nil()}))]
fn a_publication_under_way_or_done_is_left_as_it_is(#[case] stored: Value) {
	assert_eq!(publication(stored.clone()), stored);
}
