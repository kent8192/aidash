use super::*;
use rstest::{fixture, rstest};

#[fixture]
fn upload() -> Upload {
	Upload {
		idempotency_key: Uuid::from_u128(1),
		name: "reference.txt".into(),
		media_type: "text/plain".into(),
		size: 7,
		digest: "a".repeat(64),
	}
}

#[rstest]
#[case::zero("size")]
#[case::path("path")]
#[case::control("control")]
#[case::uppercase_digest("digest")]
#[case::unsupported_media("media")]
fn invalid_originals_are_rejected_as_invalid_uploads(mut upload: Upload, #[case] changed: &str) {
	match changed {
		"size" => upload.size = 0,
		"path" => upload.name = "../reference.txt".into(),
		"control" => upload.name = "reference\n.txt".into(),
		"digest" => upload.digest = "A".repeat(64),
		"media" => upload.media_type = "application/octet-stream".into(),
		_ => panic!("unknown fixture"),
	}
	assert!(
		matches!(validate_upload(&upload),Err(Error::Invalid(message)) if message=="INVALID_REFERENCE_UPLOAD")
	);
}

#[rstest]
fn a_reference_file_has_no_size_cap_but_keeps_its_name_boundary(upload: Upload) {
	// A 2 GiB book is accepted: the Tenant's storage bounds it (#1168 decision 5).
	let mut input = upload;
	input.size = 2 << 30;
	input.media_type = "application/pdf".into();
	assert!(validate_upload(&input).is_ok());
	input.name = "a".repeat(255);
	assert!(validate_upload(&input).is_ok());
	input.name.push('a');
	assert!(validate_upload(&input).is_err());
}

#[fixture]
fn record(upload: Upload) -> Record {
	Record {
		id: Uuid::from_u128(2),
		tenant: "tenant".into(),
		owner: "owner".into(),
		area_id: None,
		kind: "reference".into(),
		state: "extracting".into(),
		revision: 3,
		data: json!({"input":upload,"chunks":[],"uploaded_bytes":7,"original":null,"extraction":null}),
		expires_at: None,
	}
}

#[rstest]
fn skipped_pages_are_shown_with_the_reference(mut record: Record) {
	record.data["skipped_pages"] = json!([4, 9]);
	assert_eq!(view(&record).unwrap().skipped_pages, vec![4, 9]);
}

#[rstest]
#[case::ready("ready", true)]
#[case::non_extractable("non_extractable", true)]
#[case::removed_text_limit("text_limit", false)]
#[case::removed_page_limit("page_limit", false)]
#[case::encrypted("encrypted", true)]
#[case::expanded_limit("expanded_size_limit", true)]
#[case::running("running", false)]
#[case::unknown("unknown", false)]
fn only_the_existing_parser_result_states_can_be_published(
	#[case] state: &str,
	#[case] supported: bool,
) {
	assert_eq!(extraction_state_supported(state), supported);
}

#[rstest]
fn parser_completion_preserves_the_original_and_schedules_only_a_receipt(mut record: Record) {
	let original = json!({"binding":"immutable"});
	record.data["original"] = original.clone();
	finish_extraction(&mut record, "encrypted", "runner-digest");
	assert_eq!(record.state, "ready");
	assert!(record.expires_at.is_none());
	assert_eq!(record.data["original"], original);
	assert_eq!(record.data["receipt_pending"], true);
	assert_eq!(record.data["runner_digest"], "runner-digest");
	assert_eq!(record.data["extraction_state"], "encrypted");
	assert_eq!(record.revision, 3);
}

#[rstest]
fn a_lost_extraction_starts_anew_until_its_last_attempt(mut record: Record) {
	let mut operations = std::collections::BTreeSet::new();
	for attempt in 2..=3 {
		record.data["instance"] = json!("runner");
		record.data["document_job"] = json!({"operation_id":"old"});
		record.data["dispatch_pending"] = json!(true);
		lose_extraction(&mut record, true);
		assert_eq!(record.state, "extracting");
		assert_eq!(view(&record).unwrap().extraction_attempt, Some(attempt));
		assert!(record.data["instance"].is_null() && record.data["document_job"].is_null());
		assert_eq!(record.data["dispatch_pending"], false);
		assert!(operations.insert(record.data["operation_id"].as_str().unwrap().to_owned()));
	}
	lose_extraction(&mut record, true);
	assert_eq!(record.state, "failed");
	let shown = view(&record).unwrap();
	assert_eq!(shown.extraction_state.as_deref(), Some("runtime_lost"));
	assert_eq!(shown.extraction_attempt, None);
}

#[rstest]
fn a_lost_extraction_fails_at_once_while_nothing_can_be_sent(mut record: Record) {
	lose_extraction(&mut record, false);
	assert_eq!(record.state, "failed");
	assert_eq!(record.data["extraction_state"], "runtime_lost");
}

#[rstest]
fn receipt_pages_advance_over_failed_rows_and_wrap_at_the_end() {
	let page = vec![
		(Uuid::from_u128(1), json!({})),
		(Uuid::from_u128(2), json!({})),
	];
	assert_eq!(next_receipt_cursor(&page), Uuid::from_u128(2));
	assert_eq!(next_receipt_cursor(&[]), Uuid::nil());
}

#[rstest]
fn the_reference_view_keeps_original_and_extraction_metadata_nullable(record: Record) {
	let value = view(&record).unwrap();
	assert_eq!(value.reference_id, record.id);
	assert_eq!(value.revision, 3);
	assert_eq!(value.uploaded_bytes, 7);
	assert!(value.original.is_none());
	assert!(value.extraction.is_none());
	assert!(value.extraction_state.is_none());
}

#[test]
fn content_decides_how_a_file_is_read_whatever_its_declared_type() {
	assert_eq!(readability(b"# plan\n"), Readability::Text);
	assert_eq!(readability("東京の資料".as_bytes()), Readability::Text);
	assert_eq!(readability(b"%PDF-1.7"), Readability::Parser);
	assert_eq!(readability(b"PK\x03\x04"), Readability::Parser);
	assert_eq!(readability(b"PKCE flow notes"), Readability::Text);
	assert_eq!(
		readability(&[0x93, 0xfa, 0x96, 0x7b]),
		Readability::Unsupported
	);
	assert_eq!(readability(b"text\0with nul"), Readability::Unsupported);
	assert_eq!(sniffed_media_type(b"%PDF-1.7"), "application/pdf");
	// A part that cuts a character in two still reads as text once the rest
	// arrives, unless the file really ends there.
	let text = "東京の資料".as_bytes();
	let mut whole = ReadabilityCheck::default();
	assert_eq!(whole.feed(&text[..4]), None);
	assert_eq!(whole.feed(&text[4..]), None);
	assert_eq!(whole.finish(), Readability::Text);
	let mut cut = ReadabilityCheck::default();
	assert_eq!(cut.feed(&text[..4]), None);
	assert_eq!(cut.finish(), Readability::Unsupported);
	let mut invalid = ReadabilityCheck::default();
	assert_eq!(
		invalid.feed(&[0x93, 0xfa, 0x96, 0x7b]),
		Some(Readability::Unsupported)
	);
	assert_eq!(sniffed_media_type(b"# plan"), "text/plain");
}

#[test]
fn a_text_file_counts_its_original_and_a_parsed_file_its_extraction() {
	let text = json!({"plain_text":true,"original":{"size":10},"extraction":null});
	let parsed = json!({"original":{"size":10},"extraction":{"size":3}});
	let unreadable = json!({"original":{"size":10},"extraction":null});
	assert_eq!(text_bytes(&text), 10);
	assert_eq!(text_bytes(&parsed), 3);
	assert_eq!(text_bytes(&unreadable), 0);
}

#[rstest]
#[case::text(&[b"\xe6\x9d\xb1".as_slice(), b"\xe4\xba\xac\n".as_slice()], Readability::Text)]
#[case::pdf(&[b"%PDF-1.7".as_slice(), b"\0binary".as_slice()], Readability::Parser)]
#[case::workbook(&[b"PK\x03\x04".as_slice(), b"\0".as_slice()], Readability::Parser)]
#[case::nul(&[b"text".as_slice(), b"\0".as_slice()], Readability::Unsupported)]
#[case::invalid(&[b"\xff".as_slice()], Readability::Unsupported)]
#[case::cut_at_end(&[b"ok\xe6\x9d".as_slice()], Readability::Unsupported)]
fn readability_is_decided_from_parts_as_from_the_whole(
	#[case] parts: &[&[u8]],
	#[case] expected: Readability,
) {
	let mut check = ReadabilityCheck::default();
	for part in parts {
		if check.feed(part).is_some() {
			break;
		}
	}
	assert_eq!(check.finish(), expected);
	assert_eq!(readability(&parts.concat()), expected);
}
