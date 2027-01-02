use crate::{DesktopState, profiles::Profile};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Clone, Serialize)]
pub struct Access {
	pub access_token: String,
	pub expires_in: u64,
}
#[derive(Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Tokens {
	pub access_token: String,
	pub refresh_token: String,
	pub expires_in: u64,
}
pub struct Cached {
	pub token: Zeroizing<String>,
	pub expires: Instant,
}
impl Cached {
	pub fn from_tokens(tokens: &Tokens) -> Self {
		Self {
			token: Zeroizing::new(tokens.access_token.clone()),
			expires: Instant::now() + Duration::from_secs(tokens.expires_in.saturating_sub(15)),
		}
	}
	pub fn access(&self) -> Access {
		Access {
			access_token: self.token.to_string(),
			expires_in: self
				.expires
				.saturating_duration_since(Instant::now())
				.as_secs(),
		}
	}
}
pub fn secret() -> String {
	format!(
		"{}{}",
		uuid::Uuid::new_v4().simple(),
		uuid::Uuid::new_v4().simple()
	)
}
pub fn client() -> Result<Client, String> {
	Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(20))
		.build()
		.map_err(|_| "Failed to initialize HTTPS transport client.".into())
}
/// Native network access is limited to these fixed authentication endpoints.
#[derive(Clone, Copy)]
pub enum Endpoint {
	Config,
	Start,
	Exchange,
	Refresh,
	Revoke,
}
impl Endpoint {
	fn path(self) -> &'static str {
		match self {
			Self::Config => "/auth/config",
			Self::Start => "/auth/desktop/start",
			Self::Exchange => "/auth/desktop/exchange",
			Self::Refresh => "/auth/desktop/refresh",
			Self::Revoke => "/auth/desktop/revoke",
		}
	}
	fn carries_refresh_credential(self) -> bool {
		matches!(self, Self::Refresh | Self::Revoke)
	}
	fn expires_credentials(self, status: reqwest::StatusCode) -> bool {
		status == reqwest::StatusCode::UNAUTHORIZED
			|| matches!(self, Self::Refresh) && status == reqwest::StatusCode::FORBIDDEN
	}
}
pub enum Failure {
	Unauthorized,
	Other(String),
}
impl Failure {
	pub fn message(self) -> String {
		match self {
			Self::Unauthorized => {
				"Your Aidash session expired or was revoked. Please sign in again.".into()
			}
			Self::Other(message) => message,
		}
	}
}
pub async fn request<T: DeserializeOwned>(
	client: &Client,
	profile: &Profile,
	endpoint: Endpoint,
	body: Option<serde_json::Value>,
) -> Result<T, Failure> {
	if endpoint.carries_refresh_credential() && !profile.protects_refresh_credentials() {
		return Err(Failure::Other(
			"Persisting desktop refresh credentials requires an HTTPS server.".into(),
		));
	}
	let url = format!("{}{}", profile.origin, endpoint.path());
	let request = match body {
		Some(body) => client.post(url).json(&body),
		None => client.get(url),
	};
	let mut response = request.send().await.map_err(|_| {
		Failure::Other(
			"Unable to reach the Aidash server. Check your network and try again.".into(),
		)
	})?;
	if endpoint.expires_credentials(response.status()) {
		return Err(Failure::Unauthorized);
	}
	if !response.status().is_success() {
		return Err(Failure::Other(format!(
			"Server rejected authentication ({}).",
			response.status().as_u16()
		)));
	}
	let mut bytes = Zeroizing::new(Vec::new());
	while let Some(chunk) = response
		.chunk()
		.await
		.map_err(|_| Failure::Other("Server response ended prematurely. Please retry.".into()))?
	{
		if bytes.len() + chunk.len() > 65536 {
			return Err(Failure::Other(
				"Authentication payload exceeded the maximum allowed size.".into(),
			));
		}
		bytes.extend_from_slice(&chunk);
	}
	// Revocation returns 204, represented to this internal caller as null.
	if bytes.is_empty() {
		bytes.extend_from_slice(b"null");
	}
	serde_json::from_slice(&bytes).map_err(|_| {
		Failure::Other(
			"Server returned an incompatible authentication format. Upgrade Aidash Server.".into(),
		)
	})
}
#[derive(Deserialize)]
pub struct Config {
	pub enabled: bool,
	pub desktop_protocol: Option<u32>,
}
#[derive(Deserialize)]
pub struct Started {
	pub authorization_url: String,
}

pub fn authorization_url(value: &str, profile: &Profile) -> Result<Url, String> {
	let url = Url::parse(value).map_err(|_| "Malformed sign-in URL.")?;
	let pairs = url.query_pairs().collect::<Vec<_>>();
	if url.origin().ascii_serialization() != profile.origin
		|| url.path() != "/auth/desktop/authorize"
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.fragment().is_some()
		|| pairs.len() != 1
		|| pairs[0].0 != "request"
		|| uuid::Uuid::parse_str(&pairs[0].1).is_err()
	{
		return Err("Sign-in URL doesn't match this server's origin. Connect using the server's configured public URL.".into());
	}
	Ok(url)
}
fn callback(request: &str, address: &str, expected_state: &str) -> Option<String> {
	let mut lines = request.split("\r\n");
	let mut first = lines.next()?.split_whitespace();
	if first.next()? != "GET" {
		return None;
	}
	let path = first.next()?;
	if first.next()? != "HTTP/1.1" || first.next().is_some() || !path.starts_with("/callback?") {
		return None;
	}
	let hosts = lines
		.filter_map(|line| line.split_once(':'))
		.filter(|(name, _)| name.eq_ignore_ascii_case("host"))
		.map(|(_, v)| v.trim())
		.collect::<Vec<_>>();
	if hosts != [address] {
		return None;
	}
	let url = Url::parse(&format!("http://{address}{path}")).ok()?;
	let pairs = url.query_pairs().collect::<Vec<_>>();
	if pairs.len() != 2
		|| pairs
			.iter()
			.filter(|(k, v)| k == "state" && v == expected_state)
			.count() != 1
	{
		return None;
	}
	let code = pairs.iter().find(|(k, _)| k == "code")?.1.as_ref();
	if !(43..=128).contains(&code.len())
		|| !code
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
	{
		return None;
	}
	Some(code.to_string())
}
pub async fn receive(
	listener: TcpListener,
	state: &DesktopState,
	generation: u64,
	expected_state: &str,
) -> Result<String, String> {
	let address = listener
		.local_addr()
		.map_err(|_| "Unable to determine local callback address.")?
		.to_string();
	let listen = async {
		loop {
			state.current(generation)?;
			let (mut socket, _) = listener
				.accept()
				.await
				.map_err(|_| "Failed to receive sign-in completion from browser.")?;
			let exchange = async {
				let mut data = Zeroizing::new(Vec::new());
				let mut chunk = [0; 1024];
				loop {
					let n = socket
						.read(&mut chunk)
						.await
						.map_err(|_| "Unable to read browser callback parameters.")?;
					if n == 0 || data.len() + n > 8192 {
						return Ok::<_, String>(None);
					}
					data.extend_from_slice(&chunk[..n]);
					if data.windows(4).any(|w| w == b"\r\n\r\n") {
						break;
					}
				}
				let code = std::str::from_utf8(&data)
					.ok()
					.and_then(|request| callback(request, &address, expected_state));
				let (status, body) = if code.is_some() {
					("200 OK", "Sign-in received. Return to Aidash Desktop.")
				} else {
					("400 Bad Request", "Invalid sign-in callback.")
				};
				let response = format!(
					"HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
					body.len()
				);
				socket
					.write_all(response.as_bytes())
					.await
					.map_err(|_| "Failed to send confirmation response to browser.")?;
				Ok(code)
			};
			if let Ok(Ok(Some(code))) = tokio::time::timeout(Duration::from_secs(5), exchange).await
			{
				return Ok(code);
			}
		}
	};
	let cancelled = state.cancel.notified();
	tokio::pin!(cancelled);
	cancelled.as_mut().enable();
	state.current(generation)?;
	tokio::select! {
		result = tokio::time::timeout(Duration::from_secs(300),listen) => result.map_err(|_| "Browser sign-in timed out. Please try again.".to_string())?,
		_ = cancelled => Err("Sign-in cancelled because the active server changed.".into()),
	}
}
pub fn challenge(verifier: &str) -> String {
	URL_SAFE_NO_PAD.encode(Sha256::digest(verifier))
}
#[cfg(test)]
mod tests {
	use super::*;
	#[rstest::rstest]
	#[case(Endpoint::Refresh, 401, true)]
	#[case(Endpoint::Refresh, 403, true)]
	#[case(Endpoint::Refresh, 500, false)]
	#[case(Endpoint::Refresh, 503, false)]
	#[case(Endpoint::Exchange, 403, false)]
	#[test]
	fn refresh_denials_expire_credentials_but_outages_remain_retryable(
		#[case] endpoint: Endpoint,
		#[case] status: u16,
		#[case] expired: bool,
	) {
		let status = reqwest::StatusCode::from_u16(status).unwrap();
		assert_eq!(endpoint.expires_credentials(status), expired);
	}
	#[rstest::rstest]
	#[case("http://localhost:9", Endpoint::Refresh)]
	#[case("http://localhost:9", Endpoint::Revoke)]
	#[case("http://127.0.0.1:9", Endpoint::Refresh)]
	#[case("http://127.0.0.1:9", Endpoint::Revoke)]
	#[tokio::test]
	async fn plaintext_endpoints_never_receive_refresh_credentials(
		#[case] origin: &str,
		#[case] endpoint: Endpoint,
	) {
		let profile = Profile {
			id: uuid::Uuid::new_v4().to_string(),
			name: "Plaintext impostor".into(),
			origin: origin.into(),
		};
		let failure = request::<serde_json::Value>(
			&client().unwrap(),
			&profile,
			endpoint,
			Some(serde_json::json!({
				"refresh_token":"aidash_refresh_current",
				"next_token":"aidash_refresh_pending"
			})),
		)
		.await
		.expect_err("plaintext refresh credentials must be rejected before I/O");
		assert!(
			matches!(failure, Failure::Other(message) if message == "Persisting desktop refresh credentials requires an HTTPS server.")
		);
	}
	#[test]
	fn interactive_login_endpoints_remain_available_over_plaintext() {
		for endpoint in [Endpoint::Config, Endpoint::Start, Endpoint::Exchange] {
			assert!(!endpoint.carries_refresh_credential());
		}
	}
	#[test]
	fn callback_is_bound_to_state_host_and_single_values() {
		let code = "a".repeat(64);
		let valid = format!(
			"GET /callback?code={code}&state=expected HTTP/1.1\r\nHost: 127.0.0.1:3210\r\n\r\n"
		);
		assert_eq!(callback(&valid, "127.0.0.1:3210", "expected"), Some(code));
		assert!(callback(&valid, "127.0.0.1:3210", "other").is_none());
		assert!(callback(&valid, "127.0.0.1:3211", "expected").is_none());
		assert!(
			callback(
				&valid.replace("&state=", "&code=duplicate&state="),
				"127.0.0.1:3210",
				"expected"
			)
			.is_none()
		);
	}
	#[test]
	fn opener_cannot_launch_arbitrary_urls() {
		let profile = Profile {
			id: "test".into(),
			name: "test".into(),
			origin: "https://aidash.example".into(),
		};
		let path = format!("/auth/desktop/authorize?request={}", uuid::Uuid::new_v4());
		assert!(authorization_url(&format!("https://aidash.example{path}"), &profile).is_ok());
		assert!(authorization_url(&format!("https://evil.example{path}"), &profile).is_err());
		assert!(authorization_url("file:///tmp/test", &profile).is_err());
	}
}
