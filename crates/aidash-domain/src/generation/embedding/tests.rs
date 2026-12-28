use super::*;
use rstest::rstest;

#[rstest]
#[case(usize::MAX)]
#[case(i64::MAX as usize)]
fn unrepresentable_reservations_are_rejected(#[case] bytes: usize) {
	assert!(
		matches!(reservation_amount(bytes), Err(Error::Invalid(message)) if message == "embedding input reservation overflow")
	);
}
