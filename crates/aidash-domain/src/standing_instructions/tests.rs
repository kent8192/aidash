use super::*;

#[test]
fn rejects_a_text_one_byte_too_long() {
	assert!(validate_standing_text(&"a".repeat(MAX_STANDING_INSTRUCTIONS_BYTES + 1)).is_err());
}

#[test]
fn rejects_nul() {
	assert!(validate_standing_text("a\0b").is_err());
}
