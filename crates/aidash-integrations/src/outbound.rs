//! Approved outbound HTTP pins every DNS answer and verifies each redirect before I/O.
use crate::{Error, Result};
use aidash_domain::capabilities::outbound::{permitted_origin, public_ip};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration as StdDuration};
/// The Workspace's permitted HTTPS origins and response byte cap.
pub struct FetchPolicy {
	pub origins: Vec<String>,
	pub output_bytes: u64,
}

pub struct OutboundHttp;
impl OutboundHttp {
	pub async fn fetch(
		&self,
		outside: &mut aidash_application::OutsideTx,
		url: &str,
		targets: &Value,
		policy: &FetchPolicy,
	) -> Result<(u16, Vec<u8>, String)> {
		let mut url = url.to_owned();
		for _ in 0..5 {
			let (parsed, origin) = permitted_origin(&url, &policy.origins)?;
			if !targets
				.as_array()
				.is_some_and(|a| a.contains(&json!(origin)))
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let host = parsed
				.host_str()
				.ok_or(Error::Invalid("the fetched URL has no host".into()))?;
			let addresses: Vec<SocketAddr> = outside
				.exclusive(async || tokio::net::lookup_host((host, 443)).await)
				.await
				.map_err(|error| Error::Port(Box::new(error)))?
				.collect();
			if addresses.is_empty()
				|| addresses.len() > 32
				|| addresses.iter().any(|a| !public_ip(a.ip()))
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			let client = reqwest::Client::builder()
				.no_proxy()
				.user_agent(crate::USER_AGENT)
				.redirect(reqwest::redirect::Policy::none())
				.timeout(StdDuration::from_secs(10))
				.resolve_to_addrs(host, &addresses)
				.build()
				.map_err(crate::http_error)?;
			let outcome = outside
				.exclusive(async || {
					let response = client
						.get(parsed)
						.header("Accept", "text/plain, application/json;q=0.9, */*;q=0.1")
						.send()
						.await
						.map_err(crate::http_error)?;
					if response.status().is_redirection() {
						let next = response
							.headers()
							.get(reqwest::header::LOCATION)
							.and_then(|h| h.to_str().ok())
							.ok_or_else(|| Error::Invalid("INVALID_REDIRECT".into()))?;
						let next_url = response
							.url()
							.join(next)
							.map_err(|_| Error::Invalid("INVALID_REDIRECT".into()))?
							.to_string();
						return Ok::<_, Error>(Err(next_url));
					}
					let status = response.status().as_u16();
					let mut response = response;
					let mut bytes = vec![];
					while let Some(chunk) = response.chunk().await.map_err(crate::http_error)? {
						if (bytes.len() + chunk.len()) as u64 > policy.output_bytes {
							return Err(Error::Invalid("OUTBOUND_RESPONSE_LIMIT".into()));
						}
						bytes.extend_from_slice(&chunk);
					}
					Ok(Ok((status, bytes, url.clone())))
				})
				.await?;
			match outcome {
				Ok(done) => return Ok(done),
				Err(next) => url = next,
			}
		}
		Err(Error::Invalid("OUTBOUND_REDIRECT_LIMIT".into()))
	}
}
#[cfg(test)]
mod tests;
