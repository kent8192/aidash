//! Credential-free Web requests with destination admission on every hop.
use crate::{Error, Result, keyless::PublicDns, research::admit_public_http_url};
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use std::{collections::BTreeSet, future::Future, sync::Arc};

/// The most redirects one Web request follows, as reqwest's default policy.
/// A public server could otherwise redirect forever and hold the Tenant's
/// Web request slot while no response body is ever charged.
pub const MAX_REDIRECTS: usize = 10;

/// The caller streams the final body under the Run's storage and usage policy.
pub async fn send<F>(
	method: &str,
	url: &str,
	body: Option<String>,
	mut record_sent: impl FnMut(u64, u64) -> F,
) -> Result<Response>
where
	F: Future<Output = Result<()>>,
{
	let mut method = Method::from_bytes(method.as_bytes())
		.map_err(|_| Error::Invalid("invalid Web request method".into()))?;
	let mut url = Url::parse(url).map_err(|_| Error::Invalid("invalid Web request URL".into()))?;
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
		admit_public_http_url(&url, false).map_err(|_| {
			Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified)
		})?;
		url.set_fragment(None);
		if !visited.insert((method.as_str().to_owned(), url.as_str().to_owned())) {
			return Err(Error::Invalid("Web request redirect loop".into()));
		}
		let mut request = client.request(method.clone(), url.clone());
		if let Some(body) = &body {
			request = request.body(body.clone());
		}
		let response = request.send().await.map_err(crate::keyless::send_error)?;
		if let Some(body) = &body {
			let total = sent.checked_add(body.len() as u64).ok_or(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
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
			return Ok(response);
		}
		let Some(location) = response.headers().get(header::LOCATION) else {
			return Ok(response);
		};
		if visited.len() > MAX_REDIRECTS {
			return Err(Error::Invalid(
				"Web request followed too many redirects".into(),
			));
		}
		let next = location
			.to_str()
			.ok()
			.and_then(|location| url.join(location).ok())
			.ok_or_else(|| Error::Invalid("invalid Web request redirect".into()))?;
		// RFC 9110 permits rewriting POST on 301/302 and defines 303 as
		// retrieval. Preserve all other methods and their bodies.
		if (status == StatusCode::SEE_OTHER && method != Method::HEAD)
			|| (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
				&& method == Method::POST)
		{
			method = Method::GET;
			body = None;
		}
		if next.origin() != url.origin()
			&& (body.is_some()
				|| aidash_domain::tool::preinstalled::web_request_effect(method.as_str())
					!= aidash_domain::tool::ToolEffect::ReadOnly)
		{
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
		url = next;
	}
}
