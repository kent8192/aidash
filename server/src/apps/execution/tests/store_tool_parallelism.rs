//! The Node Tool Parallelism ceiling must fit one step in the pool; Step
//! Admission decides how many steps share it (ADR 0153).
use super::{tool_parallelism, worker_pool_connections};
use crate::Error;

#[rstest::rstest]
#[case::default(None, 1, 1)]
#[case::sequential_needs_no_headroom(Some("1"), 1, 1)]
#[case::two(Some("2"), 6, 2)]
#[case::four(Some("4"), 8, 4)]
#[case::large_pool(Some("3"), 64, 3)]
fn tool_parallelism_accepts_bounded_ceilings(
	#[case] value: Option<&str>,
	#[case] pool_connections: usize,
	#[case] expected: usize,
) {
	assert_eq!(tool_parallelism(value, pool_connections).unwrap(), expected);
}

#[rstest::rstest]
#[case::zero(Some("0"), 64)]
#[case::above_maximum(Some("5"), 64)]
#[case::negative(Some("-1"), 64)]
#[case::fraction(Some("2.0"), 64)]
#[case::garbage(Some("many"), 64)]
#[case::empty(Some(""), 64)]
#[case::two_without_room_for_a_step(Some("2"), 2)]
#[case::four_without_room_for_a_step(Some("4"), 4)]
fn tool_parallelism_rejects_invalid_or_unbacked_ceilings(
	#[case] value: Option<&str>,
	#[case] pool_connections: usize,
) {
	assert!(matches!(
		tool_parallelism(value, pool_connections),
		Err(Error::Invalid(_))
	));
}

#[rstest::rstest]
#[case::sequential(1, 8)]
#[case::two(2, 9)]
#[case::four(4, 11)]
fn worker_pool_adds_a_connection_for_each_extra_batched_call(
	#[case] tool_parallelism: usize,
	#[case] expected: usize,
) {
	// A derived runtime's worker pool adds the batched calls that the
	// batching step's own connection cannot serve.
	assert_eq!(worker_pool_connections(tool_parallelism), expected);
}
