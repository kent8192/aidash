use super::*;
use reinhardt::http::ExceptionHandler;
use rstest::{fixture, rstest};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Payload {
	name: String,
}

#[fixture]
fn request(
	#[default("{}")] body: &'static str,
	#[default(Some("application/json"))] content_type: Option<&str>,
) -> Request {
	let mut headers = http::HeaderMap::new();
	if let Some(content_type) = content_type {
		headers.insert(http::header::CONTENT_TYPE, content_type.parse().unwrap());
	}
	Request::builder()
		.method(http::Method::POST)
		.uri("/fixture")
		.headers(headers)
		.body(bytes::Bytes::from_static(body.as_bytes()))
		.build()
		.unwrap()
}

#[rstest]
#[case::syntax("{", Some("application/json"), 400)]
#[case::eof("", Some("application/json"), 400)]
#[case::missing_field("{}", Some("application/json"), 422)]
#[case::wrong_type(r#"{"name":7}"#, Some("application/json"), 422)]
#[case::unknown_field(r#"{"name":"private","owner":"spoof"}"#, Some("application/json"), 422)]
#[case::no_media(r#"{"name":"private"}"#, None, 415)]
#[case::plain_text(r#"{"name":"private"}"#, Some("text/plain"), 415)]
#[case::substring(r#"{"name":"private"}"#, Some("text/application/json"), 415)]
#[tokio::test]
async fn json_rejections_keep_status_and_safe_envelope(
	#[case] _body: &'static str,
	#[case] _media: Option<&str>,
	#[case] status: u16,
	#[with(_body, _media)] request: Request,
	context: ParamContext,
) {
	// Arrange
	// Act
	let error = super::extract::<Payload>(&request, &context, true)
		.await
		.unwrap_err();
	assert_eq!(error.context().unwrap().raw_value, None);
	let response = crate::http::ApiErrors
		.handle_exception(&request, error.into())
		.await;
	// Assert
	assert_eq!(response.status.as_u16(), status);
	assert_eq!(
		serde_json::from_slice::<serde_json::Value>(&response.body).unwrap(),
		json!({"error":"invalid JSON request"})
	);
}

#[fixture]
fn context() -> ParamContext {
	ParamContext::new()
}
