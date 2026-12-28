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
