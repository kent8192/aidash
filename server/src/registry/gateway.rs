//! The Runner supplies proxy credentials to a Script, not an API session.
//! Serve only its fixed internal SDK origin here. Other streams, including
//! CONNECT, pass through unchanged to the metered Egress adapter.
use super::*;
use aidash_integrations::egress::{GatewaySettings, serve_with_scopes};
use app::egress::EgressScopes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request as ProxyRequest, Response, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
	convert::Infallible,
	net::{Ipv4Addr, SocketAddr},
	sync::Arc,
	time::Duration,
};
use tokio::{
	io::{AsyncWriteExt, copy_bidirectional},
	net::{TcpListener, TcpStream},
	sync::watch,
};

const HOST: &str = "api.aidash.internal";
const WAIT: Duration = Duration::from_secs(10);

fn token(headers: &HeaderMap) -> Result<String> {
	let mut values = headers.get_all(header::PROXY_AUTHORIZATION).iter();
	let (scheme, value) = values
		.next()
		.and_then(|h| h.to_str().ok())
		.filter(|v| v.len() <= 1024)
		.and_then(|v| v.split_once(' '))
		.ok_or(Error::Unauthorized)?;
	if values.next().is_some() {
		return Err(Error::Unauthorized);
	}
	let raw = if scheme.eq_ignore_ascii_case("basic") {
		let bytes = STANDARD.decode(value).map_err(|_| Error::Unauthorized)?;
		std::str::from_utf8(&bytes)
			.ok()
			.and_then(|s| s.strip_prefix("aidash:"))
			.ok_or(Error::Unauthorized)?
			.to_owned()
	} else if scheme.eq_ignore_ascii_case("bearer") {
		value.to_owned()
	} else {
		return Err(Error::Unauthorized);
	};
	// Runner routing metadata cannot confer authority. The signed payload
	// identifies the Workspace and operation checked by the HTTP adapter.
	if let Some(payload) = raw
		.strip_prefix("aidash-script-v1.workspace.")
		.and_then(|s| s.split_once('.'))
		.map(|(_, s)| s)
	{
		return Ok(format!("script.v1.{payload}"));
	}
	if !raw.starts_with("script.v1.") {
		return Err(Error::Unauthorized);
	}
	Ok(raw)
}

async fn request(
	store: Store,
	request: ProxyRequest<Incoming>,
	settings: &GatewaySettings,
) -> Result<Reply> {
	let (head, body) = request.into_parts();
	if head.uri.scheme_str() != Some("http")
		|| head.uri.authority().is_none_or(|s| s.as_str() != HOST)
		|| head.uri.query().is_some()
	{
		return Err(denied());
	}
	let path = head.uri.path();
	let parts = path.split('/').collect::<Vec<_>>();
	let ["", "api", "workspaces", ws, tail @ ..] = parts.as_slice() else {
		return Err(denied());
	};
	let ws: WorkspaceId = ws.parse()?;
	if settings
		.workspace_groups
		.get(&ws)
		.map_or("shared", String::as_str)
		!= settings.group.as_deref().unwrap_or("shared")
	{
		return Err(denied());
	}
	sdk::effect(head.method.as_str(), tail)?;
	let token = token(&head.headers)?;
	let mut headers = HeaderMap::new();
	let mut auth =
		HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| Error::Unauthorized)?;
	auth.set_sensitive(true);
	headers.insert(header::AUTHORIZATION, auth);
	let body = tokio::time::timeout(
		Duration::from_secs(60),
		Limited::new(body, 8 * 1024 * 1024).collect(),
	)
	.await
	.map_err(|_| invalid("SDK body timeout"))?
	.map_err(|_| invalid("invalid SDK request"))?
	.to_bytes();
	let request = Request {
		method: head.method.to_string(),
		path: path.into(),
		headers,
		body,
		query: Default::default(),
	};
	try_isolated_root(move |outside| {
		Box::pin(async move { crate::http::dispatch(&store, outside, &request).await })
	})
	.await
	.map_err(|_| Error::Unavailable("Gateway draining".into()))?
}

async fn api(store: Store, socket: TcpStream, settings: Arc<GatewaySettings>) {
	let service = service_fn(move |req| {
		let (store, settings) = (store.clone(), settings.clone());
		async move {
			let reply = Box::pin(request(store, req, &settings))
				.await
				.unwrap_or_else(|err| {
					let response = err.http_response();
					Reply {
						status: response.status,
						headers: response.headers,
						body: response.body,
					}
				});
			let mut response = Response::new(Full::<Bytes>::new(reply.body));
			*response.status_mut() = reply.status;
			*response.headers_mut() = reply.headers;
			response
				.headers_mut()
				.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
			Ok::<_, Infallible>(response)
		}
	});
	let _ = hyper::server::conn::http1::Builder::new()
		.timer(TokioTimer::new())
		.header_read_timeout(WAIT)
		.keep_alive(false)
		.serve_connection(TokioIo::new(socket), service)
		.await;
}

/// Peek at the request target without consuming bytes belonging to Egress.
/// A fragmented request can only reach the SDK after an exact prefix match.
async fn sdk_origin(socket: &TcpStream) -> std::io::Result<bool> {
	const PREFIXES: [&[u8]; 3] = [
		b"GET http://api.aidash.internal/",
		b"POST http://api.aidash.internal/",
		b"PATCH http://api.aidash.internal/",
	];
	let mut buf = [0u8; 40];
	loop {
		let count = socket.peek(&mut buf).await?;
		if count == 0 {
			return Ok(false);
		}
		let prefix = &buf[..count];
		if PREFIXES.iter().any(|p| prefix.starts_with(p)) {
			return Ok(true);
		}
		if !PREFIXES.iter().any(|p| p.starts_with(prefix)) {
			return Ok(false);
		}
		tokio::time::sleep(Duration::from_millis(5)).await;
	}
}

async fn relay(
	store: Store,
	mut socket: TcpStream,
	adapter: SocketAddr,
	settings: Arc<GatewaySettings>,
) {
	match tokio::time::timeout(WAIT, sdk_origin(&socket)).await {
		Ok(Ok(true)) => api(store, socket, settings).await,
		Ok(Ok(false)) => {
			if let Ok(mut other) = TcpStream::connect(adapter).await {
				let _ = copy_bidirectional(&mut socket, &mut other).await;
			}
		}
		_ => {}
	}
}

/// Every one of 1,024 Slots can hold several connections at once.
const MAX_CONNECTIONS: usize = 4096;

/// Say that the gateway is full. A socket that just closes looks like a broken network.
async fn refuse(mut socket: TcpStream) {
	const FULL: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 2\r\n\
		content-length: 0\r\nconnection: close\r\n\r\n";
	let _ = tokio::time::timeout(WAIT, socket.write_all(FULL)).await;
}

pub(crate) async fn serve_gateway(
	store: Store,
	listener: TcpListener,
	mut stopping: watch::Receiver<bool>,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
) -> Result<()> {
	let downstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
	let adapter = downstream.local_addr()?;
	let service = serve_with_scopes(downstream, scopes, settings.clone(), stopping.clone());
	tokio::pin!(service);
	let settings = Arc::new(settings);
	let mut connections = tokio::task::JoinSet::new();
	loop {
		tokio::select! {
			biased;
			ended=&mut service=>return ended.map_err(Into::into),
			_=stopping.changed()=>break,
			Some(_)=connections.join_next()=>{},
			incoming=listener.accept()=>{
				let (socket,_)=incoming?;
				if connections.len()<MAX_CONNECTIONS{
					connections.spawn(relay(store.clone(),socket,adapter,settings.clone()));
				}else{
					tracing::warn!(MAX_CONNECTIONS,"Egress gateway is full");
					connections.spawn(refuse(socket));
				}
			}
		}
	}
	let (result, _) = tokio::join!(
		service,
		tokio::time::timeout(WAIT, async {
			while connections.join_next().await.is_some() {}
		})
	);
	result.map_err(Into::into)
}
