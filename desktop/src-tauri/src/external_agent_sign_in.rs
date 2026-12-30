//! One-use loopback relay for External Agent OAuth sign-in (ADR 0187).
//! The isolated ACP Pod owns PKCE and tokens; this module validates the vendor
//! authorization URL, listens on the matching local loopback port (IPv4 and IPv6
//! for `localhost`), opens the user's real OS browser, and relays only the
//! single-use callback URL back to Aidash.

use reqwest::Url;
use std::{
	collections::HashMap,
	io::ErrorKind,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
	sync::watch,
	time::Instant,
};
use zeroize::Zeroizing;

const LIFETIME: Duration = Duration::from_secs(300);
const CANCELLED: &str = "External Agent sign-in was cancelled.";
const TIMED_OUT: &str = "External Agent sign-in timed out. Please try again.";
const PORT_IN_USE: &str = "PORT_IN_USE";
const FORBIDDEN_CALLBACK_KEYS: [&str; 4] = ["access_token", "refresh_token", "id_token", "token"];

struct VendorRule {
	origin: &'static str,
	paths: &'static [&'static str],
	callback_paths: &'static [&'static str],
}

fn vendor_rules(harness: &str) -> Option<&'static [VendorRule]> {
	match harness {
		"codex" => Some(&[VendorRule {
			origin: "https://auth.openai.com",
			paths: &["/oauth/authorize"],
			callback_paths: &["/auth/callback"],
		}]),
		"antigravity" => Some(&[VendorRule {
			origin: "https://accounts.google.com",
			paths: &["/o/oauth2/auth", "/o/oauth2/v2/auth"],
			callback_paths: &["/auth/callback", "/oauth2callback"],
		}]),
		"claude_code" => Some(&[
			VendorRule {
				origin: "https://claude.com",
				paths: &["/cai/oauth/authorize"],
				callback_paths: &["/callback"],
			},
			VendorRule {
				origin: "https://claude.ai",
				paths: &["/oauth/authorize"],
				callback_paths: &["/callback"],
			},
		]),
		_ => None,
	}
}

fn bounded(value: &str, max: usize) -> bool {
	!value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn unique_query(url: &Url) -> Option<HashMap<String, String>> {
	let mut params = HashMap::new();
	for (key, value) in url.query_pairs() {
		if key.chars().any(char::is_control) || value.chars().any(char::is_control) {
			return None;
		}
		if params
			.insert(key.into_owned(), value.into_owned())
			.is_some()
		{
			return None;
		}
	}
	Some(params)
}

struct Authorization {
	url: Url,
	callback_host: String,
	callback_port: u16,
	callback_path: String,
	state: String,
}

impl Authorization {
	fn parse(harness: &str, value: &str) -> Result<Self, String> {
		let invalid = || "Malformed External Agent authorization URL.".to_string();
		let rules = vendor_rules(harness).ok_or_else(invalid)?;
		if !bounded(value, 8192) {
			return Err(invalid());
		}
		let url = Url::parse(value).map_err(|_| invalid())?;
		if url.scheme() != "https"
			|| !url.username().is_empty()
			|| url.password().is_some()
			|| url.fragment().is_some()
		{
			return Err(invalid());
		}
		let origin = url.origin().ascii_serialization();
		let rule = rules
			.iter()
			.find(|rule| rule.origin == origin && rule.paths.contains(&url.path()))
			.ok_or_else(invalid)?;
		let params = unique_query(&url).ok_or_else(invalid)?;
		if params.get("response_type").map(String::as_str) != Some("code") {
			return Err(invalid());
		}
		let state = params
			.get("state")
			.filter(|v| bounded(v, 512))
			.ok_or_else(invalid)?
			.clone();
		let redirect_raw = params
			.get("redirect_uri")
			.filter(|v| bounded(v, 1024))
			.ok_or_else(invalid)?;
		let redirect = Url::parse(redirect_raw).map_err(|_| invalid())?;
		let callback_host = redirect.host_str().ok_or_else(invalid)?;
		let callback_port = redirect.port().filter(|&p| p >= 1024).ok_or_else(invalid)?;
		if redirect.scheme() != "http"
			|| !redirect.username().is_empty()
			|| redirect.password().is_some()
			|| redirect.query().is_some()
			|| redirect.fragment().is_some()
			|| !matches!(callback_host, "localhost" | "127.0.0.1")
			|| !rule.callback_paths.contains(&redirect.path())
		{
			return Err(invalid());
		}
		Ok(Self {
			url,
			callback_host: callback_host.to_owned(),
			callback_port,
			callback_path: redirect.path().to_owned(),
			state,
		})
	}

	fn expected_host_header(&self) -> String {
		format!("{}:{}", self.callback_host, self.callback_port)
	}

	fn callback(&self, request: &str) -> Option<String> {
		let mut lines = request.split("\r\n");
		let mut first = lines.next()?.split_whitespace();
		if first.next()? != "GET" {
			return None;
		}
		let target = first.next()?;
		let prefix = format!("{}?", self.callback_path);
		if !target.starts_with(&prefix) || first.next()? != "HTTP/1.1" || first.next().is_some() {
			return None;
		}
		let expected_host = self.expected_host_header();
		let hosts = lines
			.take_while(|line| !line.is_empty())
			.filter_map(|line| line.split_once(':'))
			.filter(|(key, _)| key.eq_ignore_ascii_case("host"))
			.map(|(_, value)| value.trim())
			.collect::<Vec<_>>();
		if hosts != [expected_host.as_str()] {
			return None;
		}
		let full = format!("http://{expected_host}{target}");
		let url = Url::parse(&full).ok()?;
		if url.fragment().is_some() || url.path() != self.callback_path {
			return None;
		}
		let params = unique_query(&url)?;
		if params
			.keys()
			.any(|key| FORBIDDEN_CALLBACK_KEYS.contains(&key.to_ascii_lowercase().as_str()))
		{
			return None;
		}
		if params.get("state") != Some(&self.state) {
			return None;
		}
		match (params.get("code"), params.get("error")) {
			(Some(code), None) if bounded(code, 4096) => {}
			(None, Some(error)) if bounded(error, 256) => {}
			_ => return None,
		}
		Some(full)
	}
}

#[derive(Clone, Default)]
pub struct Relay {
	entries: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
}

impl Relay {
	pub async fn prepare(
		&self,
		id: &str,
		harness: &str,
		authorization_url: &str,
	) -> Result<Waiting, String> {
		let authorization = Authorization::parse(harness, authorization_url)?;
		let ipv4 = TcpListener::bind(("127.0.0.1", authorization.callback_port))
			.await
			.map_err(|error| {
				if error.kind() == ErrorKind::AddrInUse {
					PORT_IN_USE.to_string()
				} else {
					"Failed to start local callback listener for External Agent sign-in."
						.to_string()
				}
			})?;
		let ipv6 = if authorization.callback_host == "localhost" {
			// Bind IPv6 loopback too because browsers often resolve localhost to ::1.
			TcpListener::bind(("::1", authorization.callback_port))
				.await
				.ok()
		} else {
			None
		};
		let (cancel_tx, cancel_rx) = watch::channel(false);
		{
			let mut entries = self.entries.lock().unwrap();
			if entries.len() >= 4 && !entries.contains_key(id) {
				return Err(
					"An External Agent sign-in is already in progress. Cancel it first.".into(),
				);
			}
			if let Some(previous) = entries.insert(id.to_owned(), cancel_tx) {
				previous.send_replace(true);
			}
		}
		Ok(Waiting {
			relay: self.clone(),
			id: id.to_owned(),
			ipv4,
			ipv6,
			authorization,
			deadline: Instant::now() + LIFETIME,
			cancel: cancel_rx,
		})
	}

	pub fn cancel(&self, id: &str) {
		if let Some(tx) = self.entries.lock().unwrap().remove(id) {
			tx.send_replace(true);
		}
	}

	pub fn cancel_all(&self) {
		for (_, tx) in self.entries.lock().unwrap().drain() {
			tx.send_replace(true);
		}
	}
}

pub struct Waiting {
	relay: Relay,
	id: String,
	ipv4: TcpListener,
	ipv6: Option<TcpListener>,
	authorization: Authorization,
	deadline: Instant,
	cancel: watch::Receiver<bool>,
}

impl Drop for Waiting {
	fn drop(&mut self) {
		self.relay.cancel(&self.id);
	}
}

impl Waiting {
	pub fn authorization_url(&self) -> &Url {
		&self.authorization.url
	}

	pub async fn receive(mut self) -> Result<String, String> {
		if Instant::now() >= self.deadline {
			return Err(TIMED_OUT.into());
		}
		if *self.cancel.borrow() {
			return Err(CANCELLED.into());
		}
		let result = tokio::select! {
			biased;
			_ = self.cancel.changed() => Err(CANCELLED.into()),
			result = tokio::time::timeout_at(
				self.deadline,
				receive(&self.ipv4, self.ipv6.as_ref(), &self.authorization),
			) => result.map_err(|_| TIMED_OUT.to_string())?,
		};
		if *self.cancel.borrow() {
			return Err(CANCELLED.into());
		}
		result
	}
}

async fn accept_any(
	ipv4: &TcpListener,
	ipv6: Option<&TcpListener>,
) -> Result<tokio::net::TcpStream, String> {
	match ipv6 {
		Some(v6) => tokio::select! {
			result = ipv4.accept() => result.map(|(socket, _)| socket),
			result = v6.accept() => result.map(|(socket, _)| socket),
		},
		None => ipv4.accept().await.map(|(socket, _)| socket),
	}
	.map_err(|_| "Failed to receive External Agent sign-in callback.".to_string())
}

async fn receive(
	ipv4: &TcpListener,
	ipv6: Option<&TcpListener>,
	authorization: &Authorization,
) -> Result<String, String> {
	loop {
		let mut socket = accept_any(ipv4, ipv6).await?;
		let exchange = async {
			let mut data = Zeroizing::new(Vec::new());
			let mut chunk = [0; 1024];
			loop {
				let count = socket.read(&mut chunk).await.ok()?;
				if count == 0 || data.len() + count > 8192 {
					return None;
				}
				data.extend_from_slice(&chunk[..count]);
				if data.windows(4).any(|value| value == b"\r\n\r\n") {
					break;
				}
			}
			let callback = std::str::from_utf8(&data)
				.ok()
				.and_then(|request| authorization.callback(request));
			let (status, body) = if callback.is_some() {
				("200 OK", "Sign-in received. Return to Aidash Desktop.")
			} else {
				("400 Bad Request", "Invalid External Agent callback.")
			};
			let response = format!(
				"HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
				body.len()
			);
			let _ = socket.write_all(response.as_bytes()).await;
			callback
		};
		if let Ok(Some(callback)) = tokio::time::timeout(Duration::from_secs(5), exchange).await {
			return Ok(callback);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	async fn free_port() -> u16 {
		TcpListener::bind("127.0.0.1:0")
			.await
			.unwrap()
			.local_addr()
			.unwrap()
			.port()
	}

	async fn send_http(port: u16, target: &str, host: &str) -> String {
		let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
			.await
			.unwrap();
		socket
			.write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
			.await
			.unwrap();
		let mut response = String::new();
		socket.read_to_string(&mut response).await.unwrap();
		response
	}

	#[tokio::test]
	async fn relays_single_use_callbacks_for_google_openai_and_claude() {
		for (harness, url_prefix, host, path) in [
			(
				"antigravity",
				"https://accounts.google.com/o/oauth2/auth",
				"localhost",
				"/auth/callback",
			),
			(
				"codex",
				"https://auth.openai.com/oauth/authorize",
				"127.0.0.1",
				"/auth/callback",
			),
			(
				"claude_code",
				"https://claude.com/cai/oauth/authorize",
				"localhost",
				"/callback",
			),
		] {
			let port = free_port().await;
			let redirect = format!("http://{host}:{port}{path}");
			let auth_url = Url::parse_with_params(
				url_prefix,
				[
					("response_type", "code"),
					("state", "expected-state"),
					("redirect_uri", redirect.as_str()),
				],
			)
			.unwrap()
			.to_string();
			let relay = Relay::default();
			let waiting = relay.prepare("req-1", harness, &auth_url).await.unwrap();
			let host_header = format!("{host}:{port}");
			let (callback, response) = tokio::join!(waiting.receive(), async {
				assert!(
					send_http(port, &format!("{path}?code=bad&state=wrong"), &host_header)
						.await
						.starts_with("HTTP/1.1 400")
				);
				assert!(
					send_http(
						port,
						&format!("{path}?code=ok&state=expected-state&access_token=bad"),
						&host_header
					)
					.await
					.starts_with("HTTP/1.1 400")
				);
				assert!(
					send_http(
						port,
						&format!("{path}?code=ok&state=expected-state"),
						"attacker.example"
					)
					.await
					.starts_with("HTTP/1.1 400")
				);
				send_http(
					port,
					&format!("{path}?code=one-use&state=expected-state"),
					&host_header,
				)
				.await
			});
			assert_eq!(
				callback.unwrap(),
				format!("{redirect}?code=one-use&state=expected-state")
			);
			assert!(response.starts_with("HTTP/1.1 200 OK"));
		}
	}

	#[tokio::test]
	async fn reports_port_in_use_when_local_port_is_occupied() {
		let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let port = occupied.local_addr().unwrap().port();
		let auth_url = format!(
			"https://auth.openai.com/oauth/authorize?response_type=code&state=s&redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fauth%2Fcallback"
		);
		let relay = Relay::default();
		assert_eq!(
			relay
				.prepare("req-busy", "codex", &auth_url)
				.await
				.err()
				.as_deref(),
			Some(PORT_IN_USE)
		);
	}

	#[tokio::test]
	async fn rejects_untrusted_authorization_origins() {
		let relay = Relay::default();
		assert!(
			relay
				.prepare(
					"req-bad",
					"antigravity",
					"https://evil.example/o/oauth2/auth?response_type=code&state=s&redirect_uri=http%3A%2F%2Flocalhost%3A40000%2Fauth%2Fcallback"
				)
				.await
				.is_err()
		);
	}
}
