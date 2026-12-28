use super::*;
use chrono::TimeZone;
use rstest::rstest;

fn evidence(title: &str, content: &str) -> EvidenceInput {
	EvidenceInput {
		title: title.into(),
		content: content.into(),
	}
}

#[rstest]
#[case(16_384, true)]
#[case(16_385, false)]
fn notes_preserve_the_byte_limit(#[case] bytes: usize, #[case] allowed: bool) {
	assert_eq!(
		validate("low", "open", &"a".repeat(bytes), &[]).is_ok(),
		allowed
	);
	assert!(validate("low", "open", &"あ".repeat(5_462), &[]).is_err());
}

#[rstest]
#[case(65_536, true)]
#[case(65_537, false)]
fn copied_payloads_preserve_the_aggregate_byte_limit(#[case] bytes: usize, #[case] allowed: bool) {
	let evidence = vec![
		evidence("first", &"a".repeat(32_768)),
		evidence("second", &"a".repeat(bytes - 32_768)),
	];
	assert_eq!(
		validate("low", "open", "Report", &evidence).is_ok(),
		allowed
	);
}
