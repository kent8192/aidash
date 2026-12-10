use super::*;
use rstest::rstest;

#[rstest]
#[case(0, 1024)]
#[case(6, 1030)]
fn input_bytes_include_the_existing_allowance(#[case] bytes: usize, #[case] expected: i64) {
	assert_eq!(reservation_amount(bytes).unwrap(), expected);
}

#[rstest]
#[case(usize::MAX)]
#[case(i64::MAX as usize)]
fn unrepresentable_reservations_are_rejected(#[case] bytes: usize) {
	assert!(
		matches!(reservation_amount(bytes), Err(Error::Invalid(message)) if message == "embedding input reservation overflow")
	);
}

#[rstest]
fn largest_representable_reservation_does_not_wrap() {
	let bytes = (i64::MAX as usize).saturating_sub(1024);
	assert_eq!(reservation_amount(bytes).unwrap(), bytes as i64 + 1024);
}
