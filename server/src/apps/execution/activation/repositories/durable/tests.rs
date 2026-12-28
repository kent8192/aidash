use super::*;

#[rstest::rstest]
#[case::none_used(0, Some(40))]
#[case::first_used(1, Some(1))]
#[case::second_used(2, Some(2))]
#[case::none_left(3, Some(90))]
fn the_cursor_never_passes_an_untried_candidate(
	#[case] used: usize,
	#[case] expected: Option<u128>,
) {
	let candidates = [1, 2, 3].map(|id| CandidateRef {
		id: Uuid::from_u128(id),
		revision: 0,
		updated_at: chrono::Utc::now(),
	});
	let position = resume_after(
		&candidates,
		used,
		Some(Uuid::from_u128(40)),
		Some(Uuid::from_u128(90)),
		|candidate| candidate.id,
	);
	assert_eq!(position, expected.map(Uuid::from_u128));
}
