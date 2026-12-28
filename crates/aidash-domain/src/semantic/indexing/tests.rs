use super::*;
use rstest::rstest;

#[rstest]
#[case::blank("  ", 32, false)]
#[case::empty("", 32, false)]
#[case::exact("abc", 3, true)]
#[case::overflow("abcd", 3, false)]
#[case::utf8("é", 1, false)]
#[case::utf8_exact("é", 2, true)]
fn indexing_text_limits_are_utf8_bytes(
	#[case] text: &str,
	#[case] max: usize,
	#[case] allowed: bool,
) {
	assert_eq!(validate_text(text, max).is_ok(), allowed);
}
