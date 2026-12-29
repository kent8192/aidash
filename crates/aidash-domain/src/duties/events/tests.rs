use super::*;
use rstest::rstest;

#[rstest]
#[case(b"{\"ref\":\"main\"}".as_slice(), serde_json::json!({"ref":"main"}))]
#[case(b"build passed".as_slice(), serde_json::json!("build passed"))]
#[case(b"".as_slice(), Value::Null)]
fn a_body_is_json_or_text(#[case] body: &[u8], #[case] expected: Value) {
	assert_eq!(payload_of(body).unwrap(), expected);
}

#[rstest]
fn a_body_past_the_limit_or_not_utf8_is_refused() {
	assert!(payload_of(&vec![b'a'; MAX_EVENT_BYTES + 1]).is_err());
	assert!(payload_of(&[0xff, 0xfe]).is_err());
}

#[rstest]
#[case(" ".to_owned(), false)]
#[case("a\0b".to_owned(), false)]
#[case("é".repeat(128), true)]
#[case("é".repeat(129), false)]
fn the_delivery_key_fits_the_index(#[case] key: String, #[case] valid: bool) {
	let event = EventInput {
		external_event_key: key,
		payload: Value::Null,
	};
	assert_eq!(event.validate().is_ok(), valid);
}
