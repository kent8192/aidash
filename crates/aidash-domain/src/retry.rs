//! Small accounting rule for background work without a configured limit.
/// The first execution plus five automatic retries, as for semantic retrieval.
/// Count failures only after obtaining the current claim.
pub const MAX_FAILURES: i64 = 6;
pub fn exhausted(failures: i64) -> bool {
	failures >= MAX_FAILURES
}
