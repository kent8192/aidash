//! Bounded decoding at external HTTP trust boundaries.
use crate::{Error, Result};
use aidash_application::upstream::Service;
use serde::de::DeserializeOwned;

/// Only broker-owned failure codes on a BYOK call become non-retryable mint errors.
pub(crate) fn capability_failure(status: u16, body: Option<&serde_json::Value>) -> Option<Error> {
	if !matches!(status, 401 | 403) {
		return None;
	}
	let code = body?.pointer("/error/code")?.as_str()?;
	if !matches!(
		code,
		"capability_invalid_signature"
			| "capability_unknown_kid"
			| "capability_expired"
			| "capability_audience"
			| "capability_tenant"
			| "capability_workspace"
			| "capability_credential"
			| "capability_operation"
			| "capability_model"
			| "capability_claim_violation"
	) {
		return None;
	}
	Some(Error::Invalid(format!(
		"Credential Broker rejected Capability Token ({code})"
	)))
}
/// The longest `Retry-After` a provider can ask for that is honoured.
const LONGEST_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// A 429 whose limit does not lift by waiting, such as a spent prepaid balance.
/// It is a plain rejection, never a Throttle (#1403).
fn quota_exhausted(body: &serde_json::Value) -> bool {
	["/error/code", "/error/type"].iter().any(|pointer| {
		body.pointer(pointer)
			.and_then(serde_json::Value::as_str)
			.is_some_and(|code| {
				matches!(
					code,
					"insufficient_quota" | "billing_hard_limit_reached" | "billing_not_active"
				)
			})
	})
}

/// Google answers a key that it does not know, or that has expired, like a malformed request.
fn unknown_key(status: u16, body: Option<&serde_json::Value>) -> bool {
	status == 400
		&& body
			.and_then(|body| body.pointer("/error/details")?.as_array())
			.is_some_and(|details| {
				details
					.iter()
					.any(|detail| detail["reason"] == "API_KEY_INVALID")
			})
}

/// The provider says it is overloaded, in the body or by Anthropic's 529.
fn overloaded(status: u16, body: Option<&serde_json::Value>) -> bool {
	status == 529
		|| (status == 429 || status >= 500)
			&& body.is_some_and(|body| {
				["/error/type", "/error/code"].iter().any(|pointer| {
					body.pointer(pointer)
						.and_then(serde_json::Value::as_str)
						.is_some_and(|code| matches!(code, "overloaded_error" | "overloaded"))
				})
			})
}

/// A Throttle (#1403): the provider answered that it cannot take the request
/// now. That is 429, 503 with `Retry-After`, or an overloaded answer; other 5xx
/// answers, 408 and transport errors stay failures.
pub(crate) fn throttle(
	status: u16,
	retry_after: Option<std::time::Duration>,
	body: Option<&serde_json::Value>,
) -> Option<Error> {
	let throttled = (status == 429 && !body.is_some_and(quota_exhausted))
		|| (status == 503 && retry_after.is_some())
		|| overloaded(status, body);
	throttled.then(|| {
		let detail = body
			.and_then(|body| body.pointer("/error/message"))
			.and_then(serde_json::Value::as_str)
			.unwrap_or_default();
		Error::Port(Box::new(aidash_application::recovery::ProviderThrottle {
			status,
			retry_after: retry_after
				.filter(|delay| !delay.is_zero())
				.map(|delay| delay.min(LONGEST_RETRY_AFTER)),
			reason: crate::inference::safe_upstream_reason(detail),
		}))
	})
}

/// HTTP retry advice for a status handled by the shared Provider outage gate.
fn provider_backoff(status: u16, retry_after: Option<std::time::Duration>) -> Option<Error> {
	if matches!(status, 502 | 504)
		&& let Some(delay) = retry_after
	{
		let minimum = chrono::Duration::from_std(delay)
			.unwrap_or(chrono::Duration::days(2))
			.min(chrono::Duration::days(2));
		return Some(Error::Port(Box::new(
			aidash_application::recovery::ProviderBackoff { status, minimum },
		)));
	}
	None
}

/// Classifies a non-2xx reply whose headers may carry `Retry-After`. The body is
/// read first so a spent quota is not a Throttle.
pub(crate) async fn provider_rejection(response: reqwest::Response, byok: bool) -> Error {
	let status = response.status().as_u16();
	let retry_after = crate::tools::tool_retry_after(response.headers());
	let body = json::<serde_json::Value>(response, 16_384).await.ok();
	rejection_after(status, retry_after, body.as_ref(), byok)
}

/// Classifies a decoded non-2xx reply without exposing the upstream body.
pub(crate) fn rejection(status: u16, body: Option<&serde_json::Value>, byok: bool) -> Error {
	rejection_after(status, None, body, byok)
}

/// [`rejection`] with the `Retry-After` the reply carried, if any.
pub(crate) fn rejection_after(
	status: u16,
	retry_after: Option<std::time::Duration>,
	body: Option<&serde_json::Value>,
	byok: bool,
) -> Error {
	if byok && let Some(error) = capability_failure(status, body) {
		return error;
	}
	// A Broker transport failure does not prove that the provider rejected
	// the request. Leave its usage unknown and never initiate size recovery.
	if byok
		&& matches!(status, 408 | 500..=599)
		&& body.is_some_and(|body| {
			body["error"]["class"] == "uncertain_failure"
				|| body["error"]["code"] == "uncertain_failure"
		}) {
		return Error::upstream(
			Service::ModelProvider,
			"call model provider",
			"Credential Broker could not confirm the provider outcome",
		);
	}
	if let Some(error) = throttle(status, retry_after, body) {
		return error;
	}
	if let Some(error) = provider_backoff(status, retry_after) {
		return error;
	}
	let detail = body
		.and_then(|body| body.pointer("/error/message"))
		.and_then(serde_json::Value::as_str)
		.unwrap_or_default();
	Error::ProviderRejected {
		status: if unknown_key(status, body) {
			401
		} else {
			status
		},
		reason: crate::inference::safe_upstream_reason(detail),
	}
}

pub async fn json<T: DeserializeOwned>(response: reqwest::Response, limit: usize) -> Result<T> {
	serde_json::from_slice(&bytes(response, limit).await?).map_err(|error| {
		Error::upstream(
			Service::Web,
			"read response",
			format!("invalid response JSON: {error}"),
		)
	})
}

pub(crate) async fn bytes(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
	within(response, limit).await?.map_err(|Oversized| {
		Error::upstream(
			Service::Web,
			"read response",
			format!("response exceeds {limit} bytes"),
		)
	})
}

/// A body that declared or crossed the caller's limit. Unlike a failed
/// transfer, the provider did answer, so a caller may treat it as a broken
/// response contract rather than an outage.
pub(crate) struct Oversized;

/// The body, or `Oversized` once it declares or crosses `limit`. A failed
/// transfer stays an error.
pub(crate) async fn within(
	mut response: reqwest::Response,
	limit: usize,
) -> Result<std::result::Result<Vec<u8>, Oversized>> {
	if response
		.content_length()
		.is_some_and(|length| length > limit as u64)
	{
		return Ok(Err(Oversized));
	}
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(crate::http_error)? {
		if chunk.len() > limit.saturating_sub(bytes.len()) {
			return Ok(Err(Oversized));
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(Ok(bytes))
}

#[cfg(test)]
mod tests {
	#[test]
	fn only_fixed_broker_codes_and_statuses_are_non_retryable_configuration_errors() {
		for reason in [
			"invalid_signature",
			"unknown_kid",
			"expired",
			"audience",
			"tenant",
			"workspace",
			"credential",
			"operation",
			"model",
			"claim_violation",
		] {
			let body = serde_json::json!({"error":{"code":format!("capability_{reason}"),"message":"canary-key"}});
			for status in [401, 403] {
				let error = super::capability_failure(status, Some(&body)).unwrap();
				assert!(matches!(error, aidash_application::Error::Invalid(_)));
				assert!(!error.to_string().contains("canary-key"));
			}
			assert!(super::capability_failure(500, Some(&body)).is_none());
		}
		assert!(
			super::capability_failure(
				401,
				Some(&serde_json::json!({"error":{"code":"capability_canary-key"}}))
			)
			.is_none()
		);
		assert!(
			super::capability_failure(
				401,
				Some(&serde_json::json!({"error":{"message":"upstream unauthorized"}}))
			)
			.is_none()
		);
	}

	#[test]
	fn only_a_refusal_that_waiting_cures_is_a_throttle() {
		use serde_json::json;
		let seconds = Some(std::time::Duration::from_secs(7));
		let throttled = |status, retry_after, body: serde_json::Value| {
			super::throttle(status, retry_after, Some(&body)).map(|error| match error {
				crate::Error::Port(source) => source
					.downcast::<aidash_application::recovery::ProviderThrottle>()
					.map(|throttle| (throttle.status, throttle.retry_after))
					.ok(),
				_ => None,
			})
		};
		assert_eq!(
			throttled(429, seconds, json!({})),
			Some(Some((429, seconds)))
		);
		assert_eq!(throttled(429, None, json!({})), Some(Some((429, None))));
		assert_eq!(
			throttled(503, seconds, json!({})),
			Some(Some((503, seconds)))
		);
		assert_eq!(throttled(529, None, json!({})), Some(Some((529, None))));
		assert_eq!(
			throttled(
				500,
				None,
				json!({"error":{"type":"overloaded_error","message":"x"}})
			),
			Some(Some((500, None)))
		);
		// Waiting does not lift a spent quota, an unstated 503 or other failures.
		assert!(throttled(429, seconds, json!({"error":{"code":"insufficient_quota"}})).is_none());
		assert!(throttled(503, None, json!({})).is_none());
		assert!(throttled(500, None, json!({})).is_none());
		assert!(throttled(408, seconds, json!({})).is_none());
		assert!(throttled(502, seconds, json!({})).is_none());
	}
}
