use super::*;
use crate::agent_result::AgentStatus;
use rstest::rstest;

#[rstest]
#[case(Failure::Timeout, true)]
#[case(Failure::RateLimited, true)]
#[case(Failure::NoSuchPart, false)]
#[case(Failure::Refused, false)]
fn failures_are_typed_recoverable_results(#[case] failure: Failure, #[case] retryable: bool) {
	let result = super::failure(Operation::Fetch, failure);
	assert_eq!(result["operation"], "fetch");
	assert_eq!(result["status"], "error");
	assert_eq!(result["error"]["code"], failure.code());
	assert_eq!(result["error"]["retryable"], retryable);
	assert!(result.get("data").is_none());
}

#[test]
fn only_fetch_remains() {
	assert_eq!(Operation::parse("fetch"), Some(Operation::Fetch));
	for removed in ["search", "find", "view"] {
		assert_eq!(Operation::parse(removed), None);
	}
}

#[test]
fn parts_break_at_lines_and_never_exceed_the_bound() {
	// Each line break takes two bytes once encoded.
	let text = "alpha\nbeta\ngamma\n";
	assert_eq!(parts(text, 13), ["alpha\nbeta\n", "gamma\n"]);
	assert_eq!(parts("", 8), [""]);
	let long = "é".repeat(10);
	let split = parts(&long, 5);
	assert!(split.iter().all(|part| part.len() <= 5));
	assert_eq!(split.concat(), long);
	assert_eq!(parts(text, 1024), [text]);
}

#[rstest]
#[case::backslashes("\\".repeat(100))]
#[case::quotes("\"".repeat(100))]
#[case::tabs_and_short_lines("\t\n".repeat(50))]
#[case::other_control_characters("\u{1}".repeat(30))]
#[case::mixed("a\"b\\c\té\n".repeat(20))]
fn parts_are_sized_by_their_encoded_length(#[case] text: String) {
	let max = 64;
	let split = parts(&text, max);
	assert_eq!(split.concat(), text);
	for part in &split {
		assert!(!part.is_empty());
		let encoded = serde_json::to_string(part).unwrap().len() - 2;
		assert_eq!(escaped_len(part), encoded);
		assert!(encoded <= max, "{encoded} > {max}");
	}
}

/// Every failure has a row: a code the reader cannot read back would fall to another failure
/// without a sound.
#[rstest]
#[case(
	Failure::InvalidInput,
	AgentStatus::Rejected,
	"page_invalid_input",
	"The request needs an http(s) url and, optionally, a part of 1 or more."
)]
#[case(
	Failure::NoSuchPart,
	AgentStatus::Failed,
	"page_no_such_part",
	"The page has fewer parts than the one asked for."
)]
#[case(
	Failure::NonPublicDestination,
	AgentStatus::Rejected,
	"page_non_public_destination",
	"The destination is not a public Web address."
)]
#[case(
	Failure::ProviderAuth,
	AgentStatus::Failed,
	"page_provider_auth",
	"The page refused the request."
)]
#[case(
	Failure::RateLimited,
	AgentStatus::Failed,
	"page_rate_limited",
	"The site's rate limit was reached."
)]
#[case(
	Failure::ProviderUnavailable,
	AgentStatus::Failed,
	"page_provider_unavailable",
	"The site is temporarily unavailable."
)]
#[case(
	Failure::ProviderRequestRejected,
	AgentStatus::Failed,
	"page_provider_request_rejected",
	"The site rejected the request."
)]
#[case(
	Failure::ProviderResponseInvalid,
	AgentStatus::Failed,
	"page_provider_response_invalid",
	"The site returned an invalid response."
)]
#[case(
	Failure::ResponseTooLarge,
	AgentStatus::Failed,
	"page_response_too_large",
	"The response exceeded the configured size limit."
)]
#[case(
	Failure::UnsupportedMedia,
	AgentStatus::Failed,
	"page_unsupported_media",
	"The page has an unsupported media type."
)]
#[case(
	Failure::ExtractionFailed,
	AgentStatus::Failed,
	"page_extraction_failed",
	"No readable text could be extracted from the page."
)]
#[case(
	Failure::EncryptedDocument,
	AgentStatus::Failed,
	"page_encrypted_document",
	"The document opens only with a password."
)]
#[case(
	Failure::ExtractionNotPermitted,
	AgentStatus::Failed,
	"page_extraction_not_permitted",
	"The document's permissions forbid extracting its text."
)]
#[case(
	Failure::CrossHostRedirect,
	AgentStatus::Failed,
	"page_cross_host_redirect",
	"The page redirected to another host."
)]
#[case(
	Failure::InsecureRedirect,
	AgentStatus::Failed,
	"page_insecure_redirect",
	"The page redirected from https to an unencrypted address."
)]
#[case(
	Failure::Timeout,
	AgentStatus::Failed,
	"page_timeout",
	"The deadline expired before the page answered."
)]
#[case(
	Failure::TransportError,
	AgentStatus::Failed,
	"page_transport_error",
	"The connection to the site failed."
)]
#[case(
	Failure::ResponseStreamError,
	AgentStatus::Failed,
	"page_response_stream_error",
	"The response was interrupted."
)]
#[case(
	Failure::Refused,
	AgentStatus::Rejected,
	"page_refused",
	"The call was not carried out and nothing was sent."
)]
fn an_unread_page_is_named_by_its_failure(
	#[case] failure: Failure,
	#[case] status: AgentStatus,
	#[case] code: &str,
	#[case] message: &str,
) {
	// Act
	let read = super::result(super::failure(Operation::Fetch, failure));

	// Assert
	assert_eq!(read.status(), status);
	let explanation = read.explanation().unwrap();
	assert_eq!(explanation.code().as_str(), code);
	assert_eq!(explanation.message().as_str(), message);
}

#[test]
fn a_page_that_was_read_is_done() {
	let receipt = envelope(Operation::Fetch, "ok", json!({"content":"text"}), false);
	assert_eq!(
		super::result(receipt.clone()),
		AgentResult::Done { data: receipt }
	);
}
