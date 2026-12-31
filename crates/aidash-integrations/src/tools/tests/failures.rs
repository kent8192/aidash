//! How a failed tool call is told apart: not delivered, refused with a cause, or of unknown
//! outcome. The Registry and Agent Plugin transports share these rules.
use super::*;
use aidash_application::ports::tools::ListFailure;
use aidash_domain::{
	ForbiddenReason,
	agent_plugin::ConnectionCause,
	oauth_connections::{CONNECTION_REQUIRED, CONNECTION_SCOPE, CONNECTION_UNAVAILABLE},
};
use std::time::Duration;

const ENDPOINT: &str = "https://mcp.example/tools";

/// A response whose body arrives in these chunks; `None` is a connection lost on the way.
fn response(chunks: &[Option<&'static str>]) -> reqwest::Response {
	let chunks: Vec<std::io::Result<&'static str>> = chunks
		.iter()
		.map(|chunk| chunk.ok_or_else(|| std::io::ErrorKind::ConnectionReset.into()))
		.collect();
	let body = reqwest::Body::wrap_stream(futures_util::stream::iter(chunks));
	reqwest::Response::from(axum::http::Response::new(body))
}

/// `Retry-After` may be a date. One already past asks for no wait; an unreadable one gives no
/// advice.
#[test]
fn retry_advice_may_be_a_date() {
	let advice = |value: &str| {
		let mut headers = reqwest::header::HeaderMap::new();
		headers.insert(reqwest::header::RETRY_AFTER, value.parse().unwrap());
		tool_retry_after(&headers)
	};
	assert_eq!(
		advice("Fri, 31 Dec 1999 23:59:59 GMT"),
		Some(Duration::ZERO)
	);
	let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc2822();
	let wait = advice(&later).unwrap();
	assert!(
		(Duration::from_secs(3000)..=Duration::from_secs(3600)).contains(&wait),
		"{wait:?}"
	);
	assert_eq!(advice("after lunch"), None);
}

/// Nothing was asked of the tool yet, so an outage during the setup may be tried again.
#[rstest::rstest]
#[case::listing_timeout(
	Error::from(ListFailure::ListingTimeout),
	"timeout: MCP tool listing exceeded 15 seconds"
)]
#[case::upstream(
	Error::upstream(Service::Mcp, "list tools", "connection closed"),
	"connection closed"
)]
#[case::internal(Error::Internal("session store broke".into()), "session store broke")]
#[case::unavailable(Error::Unavailable("no session slot".into()), "no session slot")]
fn an_outage_before_the_call_is_not_delivered(#[case] error: Error, #[case] expected: &str) {
	let failure = tool_setup_failure(error, false).unwrap_err();
	assert!(
		matches!(&failure, Error::ToolNotDelivered { message, retry_after: None } if message == expected),
		"{failure:?}"
	);
}

#[test]
fn a_refusal_before_the_call_is_not_an_outage() {
	let refused = Error::ForbiddenBecause(ForbiddenReason::NotGranted);
	assert_eq!(
		tool_setup_failure(refused, false).unwrap(),
		tool_policy_refusal()
	);
	let invalid = tool_setup_failure(Error::Invalid("bad header".into()), false).unwrap_err();
	assert!(
		matches!(&invalid, Error::Invalid(message) if message == "bad header"),
		"{invalid:?}"
	);
}

/// An answer over the limit proves that the call ended only when its readable start names this
/// request and a result. A broken transfer proves nothing.
#[rstest::rstest]
#[case::own_result(
	&[Some(r#"{"jsonrpc":"2.0","extra":1,"id":"a","result":{"text":"#), Some(r#""xxxxxxxxxxxxxxxxxxxx"}}"#)],
	mcp_unreadable()
)]
#[case::another_result(
	&[Some(r#"{"jsonrpc":"2.0","extra":1,"id":"b","result":{"text":"#), Some(r#""xxxxxxxxxxxxxxxxxxxx"}}"#)],
	"MCP answer could not be read".to_owned()
)]
#[case::not_an_object(&[Some("[1, 2")], "MCP answer could not be read".to_owned())]
#[case::lost(&[Some(r#"{"jsonrpc""#), None], "MCP answer was lost after send".to_owned())]
#[tokio::test]
async fn an_unreadable_json_answer_says_what_is_known(
	#[case] chunks: &[Option<&'static str>],
	#[case] expected: String,
) {
	let outcome = mcp_json_body(response(chunks), Some(&json!("a")), 64).await;
	assert_eq!(outcome, Err(expected));
}

#[rstest::rstest]
#[case::result(
	"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"a\",\"result\":{}}",
	true
)]
#[case::two_event_names(
	"event: message\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"a\",\"result\":{}}",
	false
)]
#[case::foreign_field("junk\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"a\",\"result\":{}}", false)]
#[case::other_event(
	"event: ping\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"a\",\"result\":{}}",
	false
)]
fn only_a_plain_message_event_carries_a_final_result(#[case] event: &str, #[case] last: bool) {
	let id = json!("a");
	assert_eq!(
		mcp_sse_signal(event.as_bytes(), Some(&id)),
		Some((id.clone(), last))
	);
	// Without a request to answer, only a result names one.
	assert_eq!(
		mcp_sse_signal(event.as_bytes(), None),
		last.then_some((id, true))
	);
}

/// The rest of an oversized event counts only once its blank line arrived, in any line ending and
/// across chunks, with nothing but data and comments before it.
#[rstest::rstest]
#[case::crlf("rest\r\n\r\n", &[], true)]
#[case::later_chunks("rest", &[Some("\ndata: more\n"), Some(": note\n"), Some("\n")], true)]
#[case::another_field("rest\nevent: ping\n\n", &[], false)]
#[case::never_ended("rest\n", &[Some("data: more\n")], false)]
#[case::lost("rest\n", &[None], false)]
#[tokio::test]
async fn an_oversized_event_is_final_only_when_it_ends(
	#[case] first: &str,
	#[case] rest: &[Option<&'static str>],
	#[case] complete: bool,
) {
	let mut response = response(rest);
	assert_eq!(
		mcp_sse_complete(&mut response, first.as_bytes()).await,
		complete
	);
}

/// A forced refresh may find the Connection gone. Before the call was sent the caller learns what
/// to repair; afterwards its outcome is unknown, so it must not read as safe to repeat.
#[test]
fn a_failed_refresh_is_repairable_only_before_the_send() {
	let resource = || ENDPOINT.to_owned();
	let progress = auth::CallProgress::default();
	for code in [
		Error::Invalid(CONNECTION_REQUIRED.into()),
		Error::Unavailable(CONNECTION_REQUIRED.into()),
	] {
		let error = progress.source_error(code, ENDPOINT);
		assert!(
			matches!(&error, Error::Connection(cause) if *cause == ConnectionCause::ConnectionRequired { resource: resource() }),
			"{error:?}"
		);
	}
	let scope = progress.source_error(Error::Invalid(CONNECTION_SCOPE.into()), ENDPOINT);
	assert!(
		matches!(&scope, Error::Connection(cause) if *cause == ConnectionCause::ConnectionScopeInsufficient { resource: resource(), scope: None }),
		"{scope:?}"
	);
	let outage = progress.source_error(Error::Invalid(CONNECTION_UNAVAILABLE.into()), ENDPOINT);
	let receipt = auth::error_value(&outage).unwrap();
	assert_eq!(receipt["error"], CONNECTION_UNAVAILABLE);
	assert_eq!(receipt["resource"], ENDPOINT);
	assert_eq!(receipt["status"], "refused");
	let other = progress.source_error(Error::Invalid("bad header".into()), ENDPOINT);
	assert!(
		matches!(&other, Error::Invalid(message) if message == "bad header"),
		"{other:?}"
	);

	progress.sent();
	let after = progress.source_error(Error::Invalid(CONNECTION_REQUIRED.into()), ENDPOINT);
	assert!(matches!(after, Error::Upstream(_)), "{after:?}");
}

/// A rejected pasted secret is said to the model; a refusal with its own receipt elsewhere is not
/// repeated here.
#[test]
fn only_secret_and_store_refusals_become_receipts_here() {
	let rejected: Error = OutsideRefusal::SecretRejected.error().into();
	let receipt = auth::error_value(&rejected).unwrap();
	assert_eq!(receipt["error"], aidash_domain::workspace_secrets::REJECTED);
	assert_eq!(receipt["status"], "refused");
	for error in [
		Error::Unauthorized,
		OutsideRefusal::UrlInvalid.error().into(),
	] {
		assert_eq!(auth::error_value(&error), None, "{error:?}");
	}
}

/// The SDK keeps the original error, so a copy must keep the kind and words the caller acts on.
#[test]
fn a_repeated_error_keeps_its_kind() {
	for error in [
		Error::from(ListFailure::ListingTooLarge),
		Error::Connection(ConnectionCause::ConnectionRequired {
			resource: ENDPOINT.into(),
		}),
		Error::Invalid("bad header".into()),
		OutsideRefusal::SecretRejected.error().into(),
	] {
		let copy = auth::repeat(&error).unwrap();
		assert_eq!(
			std::mem::discriminant(&copy),
			std::mem::discriminant(&error)
		);
		assert_eq!(copy.to_string(), error.to_string());
	}
	assert!(auth::repeat(&Error::Unauthorized).is_none());
}

#[test]
fn a_pasted_secret_reaches_only_the_host_it_was_made_for() {
	let secret = value_secret("canary");
	auth::validate(Some(&secret), "http://127.0.0.1:8080/mcp").unwrap();
	assert!(matches!(
		auth::validate(Some(&secret), ENDPOINT),
		Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	));
}
