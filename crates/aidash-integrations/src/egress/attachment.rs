//! The internal self-hosted hop and the server's streaming upstream transport.
use super::*;
use aidash_capability::workspace_secret::Attach;
use std::path::PathBuf;

pub const SERVER_NAME: &str = "server.workload.aidash.internal";
pub const PREFIX: &str = "/v1/attach/";

#[derive(Clone, Debug)]
pub struct ServerAddress {
	pub directory: PathBuf,
	pub connect_host: Option<String>,
	pub port: u16,
}

impl Default for ServerAddress {
	fn default() -> Self {
		Self {
			directory: crate::workload_certificate::directory(),
			connect_host: std::env::var("AIDASH_SECRET_ATTACHER_HOST").ok(),
			port: 8444,
		}
	}
}

pub(super) struct Hop {
	pub client: reqwest::Client,
	pub target: Url,
	pub proof: hyper::header::HeaderValue,
	pub server: bool,
}

pub(super) enum Attacher<'a> {
	Broker(&'a aidash_application::workspace_secrets::SecretRoute),
	Server {
		address: &'a ServerAddress,
		path: String,
		proof: &'a str,
	},
}

impl Attacher<'_> {
	pub(super) async fn hop(
		self,
		client: &reqwest::Client,
		service: &Url,
		base: &str,
	) -> Result<Hop, Refusal> {
		let unavailable = Refusal {
			status: StatusCode::SERVICE_UNAVAILABLE,
			code: "broker_unavailable",
		};
		match self {
			Self::Broker(route) => {
				let base = Url::parse(base).map_err(|_| Refusal::FORBIDDEN)?;
				let target = broker_url(route, service, &base).map_err(|_| Refusal {
					status: StatusCode::BAD_REQUEST,
					code: "invalid_egress_path",
				})?;
				let proof = sensitive(route.token.expose_secret()).map_err(|_| unavailable)?;
				Ok(Hop {
					client: client.clone(),
					target,
					proof,
					server: false,
				})
			}
			Self::Server {
				address,
				path,
				proof,
			} => {
				let client = crate::workload_certificate::http_client(
					&address.directory,
					SERVER_NAME,
					address.port,
					address.connect_host.as_deref(),
				)
				.await
				.map_err(|_| unavailable)?;
				let mut target = Url::parse(&format!("https://{SERVER_NAME}:{}", address.port))
					.map_err(|_| unavailable)?;
				target.set_path(&format!("{PREFIX}{path}"));
				target.set_query(service.query());
				let proof = sensitive(proof).map_err(|_| unavailable)?;
				Ok(Hop {
					client,
					target,
					proof,
					server: true,
				})
			}
		}
	}
}

pub(super) fn sensitive(
	value: &str,
) -> Result<hyper::header::HeaderValue, hyper::header::InvalidHeaderValue> {
	let mut header = hyper::header::HeaderValue::from_str(value)?;
	header.set_sensitive(true);
	Ok(header)
}

/// Only the server creates this value, after checking the service owner and destination.
pub struct AuthorizedCall {
	pub target: Url,
	pub expires_at: chrono::DateTime<chrono::Utc>,
	pub destination: aidash_domain::keyless::Destination,
	pub attach: Attach,
	pub value: secrecy::SecretString,
}

pub type StreamBody = UnsyncBoxBody<Bytes, BoxError>;
pub fn refused(status: StatusCode, code: &'static str) -> Response<StreamBody> {
	Response::builder()
		.status(status)
		.header(BROKER_ERROR, code)
		.body(
			Full::new(Bytes::new())
				.map_err(|never| match never {})
				.boxed_unsync(),
		)
		.unwrap()
}

#[derive(Clone)]
pub struct Forwarder(Clients);
impl Forwarder {
	/// Sends requests to External services.
	pub fn new() -> crate::Result<Self> {
		Clients::new(IDLE, |client| client).map(Self)
	}
	/// Sends the model requests of External Agents, whose answers can take
	/// minutes to begin.
	pub fn for_models() -> crate::Result<Self> {
		Clients::new(agents::SILENCE, |client| client).map(Self)
	}
	#[cfg(feature = "test-support")]
	pub fn with_test_upstreams(upstreams: &super::TestUpstreams) -> crate::Result<Self> {
		Ok(Self(upstreams.upstreams()?.services))
	}
	pub async fn send(
		&self,
		request: Request<hyper::body::Incoming>,
		call: AuthorizedCall,
	) -> Response<StreamBody> {
		if !aidash_domain::workspace_secrets::header_valid(call.attach.header()) {
			return refused(StatusCode::FORBIDDEN, "secret_destination_refused");
		}
		let Some(client) = self.0.reaching(call.destination) else {
			return refused(StatusCode::FORBIDDEN, "secret_destination_refused");
		};
		// Include uploads and streamed responses in the original admission's
		// lifetime even when the gateway loses its connection to the server.
		let remaining = (call.expires_at - chrono::Utc::now())
			.to_std()
			.unwrap_or_default();
		if remaining.is_zero() {
			return refused(StatusCode::FORBIDDEN, "secret_destination_refused");
		}
		let (head, body) = request.into_parts();
		let mut upstream = client.request(head.method, call.target).timeout(remaining);
		let headers = filtered(&head.headers, call.attach.header());
		upstream = upstream.headers(headers);
		upstream = match &call.attach {
			Attach::Bearer => upstream.bearer_auth(call.value.expose_secret()),
			Attach::Basic { username } => {
				upstream.basic_auth(username, Some(call.value.expose_secret()))
			}
			Attach::Header { name } => {
				let Ok(value) = sensitive(call.value.expose_secret()) else {
					return refused(StatusCode::FAILED_DEPENDENCY, "secret_unavailable");
				};
				upstream.header(name, value)
			}
		};
		let Ok(upstream) = upstream
			.body(reqwest::Body::wrap_stream(body.into_data_stream()))
			.send()
			.await
		else {
			return refused(StatusCode::BAD_GATEWAY, "upstream_unreachable");
		};
		let status = upstream.status();
		let headers = filtered(upstream.headers(), call.attach.header());
		let frames = upstream
			.bytes_stream()
			.map_ok(Frame::data)
			.map_err(|e| -> BoxError { Box::new(e) });
		let mut response = Response::new(http_body_util::StreamBody::new(frames).boxed_unsync());
		*response.status_mut() = status;
		*response.headers_mut() = headers;
		response
	}
}

pub(super) fn filtered(headers: &hyper::HeaderMap, attach: &str) -> hyper::HeaderMap {
	let connection = headers
		.get_all("connection")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|v| v.split(','))
		.map(|v| v.trim().to_ascii_lowercase())
		.collect::<Vec<_>>();
	let mut result = hyper::HeaderMap::new();
	for (name, value) in headers {
		let lower = name.as_str();
		if forwarded_header(lower, &connection) && !lower.eq_ignore_ascii_case(attach) {
			result.append(name.clone(), value.clone());
		}
	}
	result
}
