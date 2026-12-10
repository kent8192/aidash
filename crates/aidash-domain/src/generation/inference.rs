//! Complete usage reported by a provider.
use crate::provider::ModelResponse;

pub fn complete_reported_usage(response: &ModelResponse) -> Option<i64> {
	response
		.input_tokens
		.checked_add(response.output_tokens)
		.and_then(|tokens| i64::try_from(tokens).ok())
		.filter(|_| response.usage_complete)
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case::complete(8, 2, true, Some(10))]
	#[case::incomplete(8, 2, false, None)]
	#[case::empty(0, 0, true, Some(0))]
	#[case::input_only(8, 0, true, Some(8))]
	#[case::output_only(0, 2, true, Some(2))]
	#[case::maximum(i64::MAX as u64, 0, true, Some(i64::MAX))]
	#[case::database_overflow(i64::MAX as u64, 1, true, None)]
	#[case::unsigned_overflow(u64::MAX, 1, true, None)]
	fn remote_reports_keep_complete_database_sized_usage(
		#[case] input_tokens: u64,
		#[case] output_tokens: u64,
		#[case] usage_complete: bool,
		#[case] expected: Option<i64>,
	) {
		let response = ModelResponse {
			input_tokens,
			output_tokens,
			usage_complete,
			..Default::default()
		};
		assert_eq!(complete_reported_usage(&response), expected);
	}
}
