//! Retry contract shared by transaction owners that append to a Subnode stream.
pub const MAX_ATTEMPTS: usize = 5;
pub const SEQUENCE_CONFLICT: &str = "A concurrent Subnode Journal append committed";

pub fn is_conflict(error: &crate::Error) -> bool {
	matches!(error, crate::Error::ToolRetry { message, .. } if message == SEQUENCE_CONFLICT)
}
