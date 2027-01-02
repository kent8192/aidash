//! Credential-free Web requests with destination admission on every hop.
use crate::{Error, Result, keyless::PublicDns, research::admit_public_http_url};
use aidash_domain::tool::outside::OutsideRefusal;
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use std::{collections::BTreeSet, future::Future, sync::Arc};

/// The most redirects one Web request follows, as reqwest's default policy.
/// A public server could otherwise redirect forever and hold the Workspace's
/// Web request slot while no response body is ever charged.
pub const MAX_REDIRECTS: usize = 10;

/// Response wrapper that keeps `&mut OutsideTx` exclusively borrowed until the
/// response body stream finishes or is dropped (ADR 0234).
///
/// ```compile_fail,E0499
/// use aidash_application::OutsideTx;
/// use aidash_integrations::web_request::{WebResponse, send};
/// async fn bad(outside: &mut OutsideTx) {
///     let response: WebResponse<'_> =
///         send(outside, "GET", "https://example.com", None, |_, _| async { Ok(()) })
///             .await
///             .unwrap();
///     outside.exclusive(async || {}).await;
///     drop(response);
/// }
/// ```
pub struct WebResponse<'a> {
	_outside: &'a mut aidash_application::OutsideTx,
	response: Response,
}

impl WebResponse<'_> {
	pub fn status(&self) -> reqwest::StatusCode {
		self.response.status()
	}

	pub fn url(&self) -> &Url {
		self.response.url()
	}

	pub fn headers(&self) -> &header::HeaderMap {
		self.response.headers()
	}

	pub async fn chunk(&mut self) -> std::result::Result<Option<bytes::Bytes>, reqwest::Error> {
		self.response.chunk().await
	}
}

fn refused(refusal: OutsideRefusal) -> Error {
	refusal.error().into()
}

/// The caller streams the final body under the Run's storage and usage policy
/// while holding `&mut OutsideTx` exclusively through [`WebResponse`].
///
/// A redirect refusal is met after at least one request was sent, so the caller turns it into
/// a receipt; an invalid method or URL is met before.
pub async fn send<'a, F>(
	outside: &'a mut aidash_application::OutsideTx,
	method: &str,
	url: &str,
	body: Option<String>,
	mut record_sent: impl FnMut(u64, u64) -> F,
) -> Result<WebResponse<'a>>
where
	F: Future<Output = Result<()>>,
{
	outside.require_disposed("web_request::send")?;
	outside.assert_current_task("web_request::send");
	let mut method = Method::from_bytes(method.as_bytes())
		.map_err(|_| refused(OutsideRefusal::WebMethodInvalid))?;
	let mut url = Url::parse(url).map_err(|_| refused(OutsideRefusal::WebUrlInvalid))?;
	let mut body = body;
	let client = Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.retry(reqwest::retry::never())
		.dns_resolver(Arc::new(PublicDns))
		.user_agent(crate::USER_AGENT)
		.build()
		.map_err(crate::http_error)?;
	let mut visited = BTreeSet::new();
	let mut sent = 0u64;
	loop {
		admit_public_http_url(&url, false)
			.map_err(|_| Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted))?;
		url.set_fragment(None);
		if !visited.insert((method.as_str().to_owned(), url.as_str().to_owned())) {
			return Err(refused(OutsideRefusal::WebRedirectLoop));
		}
		let mut request = client.request(method.clone(), url.clone());
		if let Some(body) = &body {
			request = request.body(body.clone());
		}
		let response = request.send().await.map_err(crate::keyless::send_error)?;
		if let Some(body) = &body {
			let total = sent
				.checked_add(body.len() as u64)
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			record_sent(sent, total).await?;
			sent = total;
		}
		let status = response.status();
		if !matches!(
			status,
			StatusCode::MOVED_PERMANENTLY
				| StatusCode::FOUND
				| StatusCode::SEE_OTHER
				| StatusCode::TEMPORARY_REDIRECT
				| StatusCode::PERMANENT_REDIRECT
		) {
			return Ok(WebResponse {
				_outside: outside,
				response,
			});
		}
		let Some(location) = response.headers().get(header::LOCATION) else {
			return Ok(WebResponse {
				_outside: outside,
				response,
			});
		};
		if visited.len() > MAX_REDIRECTS {
			return Err(refused(OutsideRefusal::WebTooManyRedirects));
		}
		let next = location
			.to_str()
			.ok()
			.and_then(|location| url.join(location).ok())
			.ok_or_else(|| refused(OutsideRefusal::WebRedirectInvalid))?;
		// RFC 9110 permits rewriting POST on 301/302 and defines 303 as
		// retrieval. Never replay a payload or a change at a new target,
		// even on the same origin. The original approval names one call.
		if (status == StatusCode::SEE_OTHER && method != Method::HEAD)
			|| (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
				&& method == Method::POST)
		{
			method = Method::GET;
			body = None;
		}
		if body.is_some() || !matches!(method, Method::GET | Method::HEAD) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		url = next;
	}
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
	use super::*;
	use aidash_application::OutsideTx;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	#[tokio::test]
	async fn a_redirect_cannot_repeat_an_approved_change_or_send_its_payload_elsewhere() {
		let upstream = MockServiceWorker::new();
		upstream.handle(
			rest::post("/change").respond(
				MockResponse::empty()
					.with_status(307)
					.with_header("location", "/another"),
			),
		);
		upstream.handle(rest::post("/another").respond(MockResponse::empty()));
		upstream.start().await;
		let _permit = crate::research::test_support::permit_origin_of(&upstream.url());
		let url = format!("{}/change", upstream.url());
		let result = OutsideTx::test_root(async |outside| {
			send(
				outside,
				"POST",
				&url,
				Some("payload".into()),
				|start, end| async move {
					assert_eq!((start, end), (0, 7));
					Ok(())
				},
			)
			.await
			.map(|_| ())
		})
		.await;
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
		upstream.calls_to("/change").assert_count(1);
		upstream.calls_to("/another").assert_not_called();
	}

	#[rstest::rstest]
	#[case(301)]
	#[case(302)]
	#[case(303)]
	#[tokio::test]
	async fn retrieval_after_a_post_drops_the_body_and_charges_the_original_bytes_once(
		#[case] status: u16,
	) {
		let server = MockServiceWorker::new();
		server.handle(
			rest::post("/start").respond(
				MockResponse::empty()
					.with_status(status)
					.with_header("location", "/done#top"),
			),
		);
		server.handle(
			rest::get("/done").respond(MockResponse::text("reply").with_header("x-test", "final")),
		);
		server.start().await;
		let _permit = crate::research::test_support::permit_origin_of(&server.url());
		let url = format!("{}/start", server.url());
		let mut charges = vec![];
		OutsideTx::test_root(async |outside| {
			let mut response = send(
				outside,
				"POST",
				&url,
				Some("色".to_owned()),
				|start, end| {
					charges.push((start, end));
					std::future::ready(Ok(()))
				},
			)
			.await
			.unwrap();
			assert_eq!(response.status(), StatusCode::OK);
			assert_eq!(response.headers()["x-test"], "final");
			assert_eq!(response.url().path(), "/done");
			assert!(response.url().fragment().is_none());
			let mut body = Vec::new();
			while let Some(chunk) = response.chunk().await.unwrap() {
				body.extend_from_slice(&chunk);
			}
			assert_eq!(body, b"reply");
		})
		.await;
		assert_eq!(charges, [(0, 3)]);
		server.calls_to("/start").assert_count(1);
		let done = server.calls_to("/done").last().unwrap();
		assert_eq!(done.method, "GET");
		assert!(done.body.as_deref().unwrap_or_default().is_empty());
	}

	#[tokio::test]
	async fn fragment_redirect_loop_stops_before_a_second_request() {
		let server = MockServiceWorker::new();
		server.handle(
			rest::get("/page").respond(
				MockResponse::empty()
					.with_status(302)
					.with_header("location", "#next"),
			),
		);
		server.start().await;
		let _permit = crate::research::test_support::permit_origin_of(&server.url());
		let url = format!("{}/page#first", server.url());
		let error = OutsideTx::test_root(async |outside| {
			send(outside, "GET", &url, None, |_, _| async {
				panic!("GET has no body")
			})
			.await
			.err()
			.unwrap()
		})
		.await;
		assert!(matches!(error, Error::ToolRefused(reason)
            if matches!(*reason, aidash_domain::tool::ReceiptRefusal::Outside(OutsideRefusal::WebRedirectLoop))));
		server.calls_to("/page").assert_count(1);
	}
}
