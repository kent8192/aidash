use super::*;
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn an_origin_outside_the_committed_grant_is_denied_before_dns_resolution() {
	let policy = FetchPolicy {
		origins: vec!["https://not-resolvable.invalid".into()],
		output_bytes: 128,
	};
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				OutboundHttp
					.fetch(
						outside,
						"https://not-resolvable.invalid/",
						&json!(["https://example.com"]),
						&policy,
					)
					.await
			},
		))
		.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
}

#[rstest]
#[tokio::test]
async fn a_private_dns_answer_is_denied_before_any_http_channel_is_created() {
	let policy = FetchPolicy {
		origins: vec!["https://127.0.0.1".into()],
		output_bytes: 128,
	};
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				OutboundHttp
					.fetch(
						outside,
						"https://127.0.0.1/",
						&json!(["https://127.0.0.1"]),
						&policy,
					)
					.await
			},
		))
		.await;
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
}

#[rstest]
#[tokio::test]
async fn rejected_url_credentials_do_not_enter_transport_error_text() {
	let policy = FetchPolicy {
		origins: vec!["https://example.com".into()],
		output_bytes: 128,
	};
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				OutboundHttp
					.fetch(
						outside,
						"https://user:sentinel@example.com/",
						&json!(["https://example.com"]),
						&policy,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(matches!(
		error,
		Error::Domain(aidash_domain::Error::Invalid(_))
	));
	assert!(!error.to_string().contains("sentinel"));
}
