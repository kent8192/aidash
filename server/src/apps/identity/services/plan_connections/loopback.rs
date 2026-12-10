//! The server's own loopback callback listener (ADR 0201, #1475). A dashboard
//! authorization without a desktop port gets a one-shot listener on
//! `127.0.0.1` at a port the OS picks. The listener only captures the callback
//! URL whose `state` belongs to its authorization; the dashboard session that
//! started it takes the URL and completes the connection, so the same-session
//! rule of ADR 0031 holds. The listener runs outside the HTTP router, so no
//! access log or trace ever sees the URL's single-use code.
use super::{callback_state, hex_digest};
use aidash_domain::plan_connections::{CALLBACK_PATH, LOOPBACK_HOST};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use uuid::Uuid;

/// Open listeners across the process. Past it, an authorization falls back
/// to a paste instead of opening another socket.
const MAX_LISTENERS: usize = 64;
/// The request line and headers of one callback; the URL itself is at most
/// 8 KiB.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// How long one connection may take to send its request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause after a failed accept, so a persistent error does not spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(200);

/// One owner's pending authorization in one dashboard session: the same key
/// under which `PlanAuthorization::reserve` keeps only the latest attempt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
	pub session: Uuid,
	pub tenant: String,
	pub subject: String,
	pub provider: String,
}

struct Entry {
	id: u64,
	captured: Arc<Mutex<Option<String>>>,
	task: AbortHandle,
}

static LISTENERS: LazyLock<Mutex<HashMap<Key, Entry>>> = LazyLock::new(Default::default);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn listeners() -> MutexGuard<'static, HashMap<Key, Entry>> {
	LISTENERS
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
	value
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A listener bound before the authorization starts, so its redirect URI
/// names the real port.
pub(crate) struct Bound {
	listener: TcpListener,
	pub port: u16,
}

/// Binds a free loopback port, or `None` when the process already holds
/// [`MAX_LISTENERS`] or the bind fails; the caller then falls back to a paste.
pub(crate) async fn bind() -> Option<Bound> {
	if listeners().len() >= MAX_LISTENERS {
		return None;
	}
	let listener = TcpListener::bind((LOOPBACK_HOST, 0)).await.ok()?;
	let port = listener.local_addr().ok()?.port();
	Some(Bound { listener, port })
}

impl Bound {
	/// Serves until the callback whose `state` hashes to `state_hash`
	/// arrives or `lifetime` ends. It replaces `key`'s earlier listener, as
	/// the new pending row replaces the earlier one.
	pub(crate) fn serve(self, key: Key, state_hash: String, lifetime: Duration) {
		let captured = Arc::new(Mutex::new(None));
		let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
		let mut map = listeners();
		let task = tokio::spawn(run(
			self,
			key.clone(),
			id,
			state_hash,
			captured.clone(),
			lifetime,
		));
		if let Some(earlier) = map.insert(
			key,
			Entry {
				id,
				captured,
				task: task.abort_handle(),
			},
		) {
			earlier.task.abort();
		}
	}
}

/// Takes the callback URL `key`'s listener received, closing the listener.
/// `None` while nothing has arrived.
pub(crate) fn take(key: &Key) -> Option<String> {
	let mut map = listeners();
	let url = lock(&map.get(key)?.captured).take()?;
	if let Some(entry) = map.remove(key) {
		entry.task.abort();
	}
	Some(url)
}

/// Closes `key`'s listener: a paste completed it, or a desktop relay
/// replaced it.
pub(crate) fn close(key: &Key) {
	if let Some(entry) = listeners().remove(key) {
		entry.task.abort();
	}
}

async fn run(
	bound: Bound,
	key: Key,
	id: u64,
	state_hash: String,
	captured: Arc<Mutex<Option<String>>>,
	lifetime: Duration,
) {
	let deadline = tokio::time::Instant::now() + lifetime;
	let Bound { listener, port } = bound;
	let _ = tokio::time::timeout_at(deadline, async {
		loop {
			match listener.accept().await {
				Ok((stream, _)) => {
					if let Some(url) = answer(stream, port, &state_hash).await {
						*lock(&captured) = Some(url);
						return;
					}
				}
				Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
			}
		}
	})
	.await;
	drop(listener);
	// A captured URL waits for the dashboard until the authorization expires.
	tokio::time::sleep_until(deadline).await;
	let mut map = listeners();
	if map.get(&key).is_some_and(|entry| entry.id == id) {
		map.remove(&key);
	}
}

/// Answers one connection. Returns the callback URL when it names this
/// listener's authorization; anything else gets an error page and the
/// listener keeps waiting.
async fn answer(mut stream: TcpStream, port: u16, state_hash: &str) -> Option<String> {
	let target = tokio::time::timeout(READ_TIMEOUT, request_target(&mut stream))
		.await
		.ok()
		.flatten();
	let url = target
		.map(|target| format!("http://{LOOPBACK_HOST}:{port}{target}"))
		.filter(|url| ours(url, state_hash));
	let (status, body) = if url.is_some() {
		("200 OK", RECEIVED_PAGE)
	} else {
		("404 Not Found", NOT_OURS_PAGE)
	};
	let _ = respond(&mut stream, status, body).await;
	url
}

/// Whether `url` is this listener's callback: the callback path and a single
/// `state` that hashes to the authorization's. The full URL is still parsed
/// strictly against the stored redirect URI when the dashboard completes it.
fn ours(url: &str, state_hash: &str) -> bool {
	reqwest::Url::parse(url).is_ok_and(|parsed| parsed.path() == CALLBACK_PATH)
		&& callback_state(url).is_ok_and(|state| hex_digest(&state) == state_hash)
}

/// The target of a `GET` request line, read up to the end of the headers.
async fn request_target(stream: &mut TcpStream) -> Option<String> {
	let mut buffer = Vec::with_capacity(1024);
	let mut chunk = [0u8; 1024];
	while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
		if buffer.len() >= MAX_REQUEST_BYTES {
			return None;
		}
		let read = stream.read(&mut chunk).await.ok()?;
		if read == 0 {
			return None;
		}
		buffer.extend_from_slice(&chunk[..read]);
	}
	parse_request_line(&buffer)
}

fn parse_request_line(request: &[u8]) -> Option<String> {
	let line = request.split(|byte| *byte == b'\n').next()?;
	let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
	let mut parts = line.split(' ');
	match (parts.next(), parts.next(), parts.next(), parts.next()) {
		(Some("GET"), Some(target), Some(version), None)
			if target.starts_with('/') && version.starts_with("HTTP/1.") =>
		{
			Some(target.to_owned())
		}
		_ => None,
	}
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
	let response = format!(
		"HTTP/1.1 {status}\r\n\
		 Content-Type: text/html; charset=utf-8\r\n\
		 Content-Length: {}\r\n\
		 Cache-Control: no-store\r\n\
		 Referrer-Policy: no-referrer\r\n\
		 X-Content-Type-Options: nosniff\r\n\
		 Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
		 Connection: close\r\n\r\n{body}",
		body.len()
	);
	stream.write_all(response.as_bytes()).await?;
	stream.shutdown().await
}

const RECEIVED_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Aidash</title><style>body{font-family:system-ui,sans-serif;margin:4rem auto;max-width:32rem;line-height:1.6}</style>\
</head><body><h1>Aidash</h1>\
<p>ChatGPT の認可を受け取りました。このタブを閉じて Aidash に戻ってください。</p>\
<p>Authorization received. Close this tab and return to Aidash.</p></body></html>";

const NOT_OURS_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Aidash</title><style>body{font-family:system-ui,sans-serif;margin:4rem auto;max-width:32rem;line-height:1.6}</style>\
</head><body><h1>Aidash</h1>\
<p>この接続待ちの認可ではありません。Aidash から接続をやり直してください。</p>\
<p>This is not the pending authorization. Start the connection again from Aidash.</p></body></html>";

#[cfg(test)]
mod tests;
