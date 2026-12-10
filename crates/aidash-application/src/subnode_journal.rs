//! Retry contract shared by transaction owners that append to a Subnode stream.
pub const MAX_ATTEMPTS: usize = 5;
pub const SEQUENCE_CONFLICT: &str = "A concurrent Subnode Journal append committed";

pub fn is_conflict(error: &crate::Error) -> bool {
	matches!(error, crate::Error::ToolRetry { message, .. } if message == SEQUENCE_CONFLICT)
}

pub(crate) async fn retry<T, F: Future<Output = crate::Result<T>>>(
	mut operation: impl FnMut() -> F,
) -> crate::Result<T> {
	for attempt in 1..=MAX_ATTEMPTS {
		let result = operation().await;
		if attempt == MAX_ATTEMPTS || !result.as_ref().is_err_and(is_conflict) {
			return result;
		}
	}
	unreachable!()
}
