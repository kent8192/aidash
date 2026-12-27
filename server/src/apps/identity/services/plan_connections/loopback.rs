//! One-shot loopback listeners for Plan Connections (ADR 0201). The captured
//! URL stays here. Only the callback browser receives the redemption secret.
use super::{Owner, PlanAuthorization, callback_state, hex_digest, oidc};
use crate::database::native::Pool;
use aidash_application::{
	OutsideTx, TaskGroup,
	task_group::{IsolatedHandle, spawn_isolated_root},
};
use aidash_domain::plan_connections::{CALLBACK_PATH, LOOPBACK_HOST, PASTE_PORT};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{
	Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, SemaphorePermit,
};
use tokio::time::Instant;
use uuid::Uuid;

static SOCKETS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(64)));
// A capture retains at most 8 KiB. At capacity the browser can still paste.
static CAPTURES: Semaphore = Semaphore::const_new(256);
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(200);
const RECHECK: Duration = Duration::from_secs(2);

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
	pub session: Uuid,
	pub tenant: String,
	pub subject: String,
	pub provider: String,
}

impl Key {
	pub(super) async fn check_pending(
		self,
		outside: &mut aidash_application::OutsideTx,
		pool: Pool,
		id: String,
	) -> crate::Result<bool> {
		PlanAuthorization::is_pending(
			outside,
			&pool,
			id,
			self.session,
			self.tenant,
			self.subject,
			self.provider,
		)
		.await
	}
}

struct Capture {
	url: String,
	receipt_hash: String,
	_permit: SemaphorePermit<'static>,
}

struct Entry {
	id: String,
	deadline: Instant,
	captured: Option<Capture>,
	/// Aborts the listener when the entry goes.
	_task: IsolatedHandle<()>,
}

static LISTENERS: LazyLock<Mutex<HashMap<Key, Entry>>> = LazyLock::new(Default::default);

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
	value
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Serialize reservation through installation with the owner's disconnect
/// transaction. Different sessions of the owner share that cancellation.
pub(crate) async fn lock_owner(owner: &Owner) -> OwnedMutexGuard<()> {
	type Locks = HashMap<(String, String), Weak<AsyncMutex<()>>>;
	static LOCKS: LazyLock<Mutex<Locks>> = LazyLock::new(Default::default);
	let mutex = {
		let mut locks = lock(&LOCKS);
		locks.retain(|_, value| value.strong_count() > 0);
		let entry = locks
			.entry((owner.tenant.clone(), owner.subject.clone()))
			.or_default();
		entry.upgrade().unwrap_or_else(|| {
			let mutex = Arc::new(AsyncMutex::new(()));
			*entry = Arc::downgrade(&mutex);
			mutex
		})
	};
	mutex.lock_owned().await
}

/// Retire exactly the state hashes returned by the committed deletion.
pub(crate) fn disconnect(deleted: &HashSet<String>) {
	lock(&LISTENERS).retain(|_, entry| !deleted.contains(&entry.id));
}

/// The socket and its permit stay together even while the database is busy.
pub(super) struct Bound {
	listener: TcpListener,
	port: u16,
	_permit: OwnedSemaphorePermit,
}

async fn bind_on(sockets: Arc<Semaphore>, port: u16) -> Option<Bound> {
	let permit = sockets.try_acquire_owned().ok()?;
	let listener = TcpListener::bind((LOOPBACK_HOST, port)).await.ok()?;
	let port = listener.local_addr().ok()?.port();
	Some(Bound {
		listener,
		port,
		_permit: permit,
	})
}

pub(super) async fn bind(desktop: Option<u16>) -> (u16, Option<Bound>) {
	if let Some(port) = desktop {
		return (port, None);
	}
	redirect(bind_on(SOCKETS.clone(), 0).await)
}

fn redirect(bound: Option<Bound>) -> (u16, Option<Bound>) {
	(bound.as_ref().map_or(PASTE_PORT, |b| b.port), bound)
}

/// Called under the reservation lock only after the replacement commits.
pub(super) fn install<F>(
	outside: &mut OutsideTx,
	key: Key,
	id: String,
	bound: Option<Bound>,
	deadline: Instant,
	origin: String,
	check: impl Fn(Key, String) -> F + Send + Sync + 'static,
) -> bool
where
	F: Future<Output = crate::Result<bool>> + Send + 'static,
{
	let mut map = lock(&LISTENERS);
	map.remove(&key);
	let Some(bound) = bound else {
		return false;
	};
	if Instant::now() >= deadline {
		return false;
	}
	let task_key = key.clone();
	let task_id = id.clone();
	let task = spawn_isolated_root(outside, move |child| {
		Box::pin(run(
			child, bound, task_key, task_id, deadline, origin, check,
		))
	});
	map.insert(
		key,
		Entry {
			id,
			deadline,
			captured: None,
			_task: task,
		},
	);
	true
}

/// Only row consumption retires the capture. A failed transaction leaves the
/// receipt usable, and concurrent requests must win the same database lock.
pub(super) fn captured(key: &Key, id: &str, receipt: &str) -> Option<String> {
	let map = lock(&LISTENERS);
	let entry = map.get(key)?;
	if entry.id != id || Instant::now() >= entry.deadline || receipt.len() != 64 {
		return None;
	}
	let capture = entry.captured.as_ref()?;
	(hex_digest(receipt) == capture.receipt_hash).then(|| capture.url.clone())
}

pub(super) fn close(key: &Key, id: &str) {
	let mut map = lock(&LISTENERS);
	if map.get(key).is_some_and(|entry| entry.id == id) {
		map.remove(key);
	}
}

async fn run<F>(
	outside: &mut OutsideTx,
	bound: Bound,
	key: Key,
	id: String,
	deadline: Instant,
	origin: String,
	check: impl Fn(Key, String) -> F + Send + Sync + 'static,
) where
	F: Future<Output = crate::Result<bool>> + Send + 'static,
{
	let check = Arc::new(check);
	let retired_check = Arc::clone(&check);
	let retired_key = key.clone();
	let retired_id = id.clone();
	// Another replica can replace, consume or cancel this attempt. Watch the
	// committed row even during a slow request and after releasing the socket.
	let retired = async move {
		loop {
			tokio::time::sleep(RECHECK).await;
			if let Ok(false) = retired_check(retired_key.clone(), retired_id.clone()).await {
				return;
			}
		}
	};
	let receive_key = key.clone();
	let receive_id = id.clone();
	let receive = async move {
		loop {
			match bound.listener.accept().await {
				Ok((mut stream, _)) => {
					let target =
						tokio::time::timeout(READ_TIMEOUT, request_target(&mut stream, bound.port))
							.await
							.ok()
							.flatten();
					let url = target
						.map(|target| format!("http://{LOOPBACK_HOST}:{}{target}", bound.port));
					if let Some(url) = url.filter(|url| ours(url, &receive_id)) {
						// Never acknowledge a callback on the strength of a previous check.
						match check(receive_key.clone(), receive_id.clone()).await {
							Ok(true) => (),
							Ok(false) => {
								let _ = respond(&mut stream, "410 Gone", NOT_OURS_PAGE, "").await;
								return;
							}
							Err(_) => {
								let _ =
									respond(&mut stream, "503 Service Unavailable", PASTE_PAGE, "")
										.await;
								return;
							}
						}
						let Ok(permit) = CAPTURES.try_acquire() else {
							let _ = respond(&mut stream, "200 OK", PASTE_PAGE, "").await;
							return;
						};
						let receipt = oidc::random_secret();
						let page =
							capture_page(&receive_key, &receive_id, url, &receipt, &origin, permit);
						if let Some((body, nonce)) = page {
							let _ = respond(&mut stream, "200 OK", &body, &nonce).await;
						}
						break;
					}
					let _ = respond(&mut stream, "404 Not Found", NOT_OURS_PAGE, "").await;
				}
				Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
			}
		}
		// Keep watching a retained URL without holding its socket permit.
		drop(bound);
		std::future::pending::<()>().await;
	};
	let mut group = TaskGroup::new();
	group.spawn(outside, async move {
		tokio::time::sleep_until(deadline).await;
	});
	group.spawn(outside, retired);
	group.spawn(outside, receive);
	let _ = group.join_first().await;
	close(&key, &id);
}

fn capture_page(
	key: &Key,
	id: &str,
	url: String,
	receipt: &str,
	origin: &str,
	permit: SemaphorePermit<'static>,
) -> Option<(String, String)> {
	let mut map = lock(&LISTENERS);
	let entry = map.get_mut(key)?;
	if entry.id != id || Instant::now() >= entry.deadline {
		return None;
	}
	entry.captured = Some(Capture {
		url,
		receipt_hash: hex_digest(receipt),
		_permit: permit,
	});
	drop(map);
	let nonce = oidc::random_secret();
	let origin = serde_json::to_string(origin).ok()?.replace('<', "\\u003c");
	let message = serde_json::json!({"type":"aidash.plan","attempt_id":id,"receipt":receipt});
	let page = format!(
		r#"{RECEIVED_PAGE}<script nonce="{nonce}">window.opener?.postMessage({message},{origin});</script>"#
	);
	Some((page, nonce))
}

/// Whether `url` is this listener's callback: the callback path and a single
/// `state` that hashes to the authorization's. The full URL is still parsed
/// strictly against the stored redirect URI when the dashboard completes it.
fn ours(url: &str, state_hash: &str) -> bool {
	reqwest::Url::parse(url).is_ok_and(|parsed| parsed.path() == CALLBACK_PATH)
		&& callback_state(url).is_ok_and(|state| hex_digest(&state) == state_hash)
}

/// The target of a `GET` request line, read up to the end of the headers.
async fn request_target(stream: &mut TcpStream, port: u16) -> Option<String> {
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
	let expected = format!("{LOOPBACK_HOST}:{port}");
	let mut hosts = std::str::from_utf8(&buffer)
		.ok()?
		.lines()
		.skip(1)
		.take_while(|line| !line.is_empty())
		.filter_map(|line| line.split_once(':'))
		.filter(|(key, _)| key.eq_ignore_ascii_case("host"));
	if hosts.next()?.1.trim() != expected || hosts.next().is_some() {
		return None;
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

async fn respond(
	stream: &mut TcpStream,
	status: &str,
	body: &str,
	nonce: &str,
) -> std::io::Result<()> {
	let script = if nonce.is_empty() {
		String::new()
	} else {
		format!("script-src 'nonce-{nonce}'; ")
	};
	let response = format!(
		"HTTP/1.1 {status}\r\n\
		 Content-Type: text/html; charset=utf-8\r\n\
		 Content-Length: {}\r\n\
		 Cache-Control: no-store\r\n\
		 Referrer-Policy: no-referrer\r\n\
		 X-Content-Type-Options: nosniff\r\n\
		 Content-Security-Policy: default-src 'none'; {script}base-uri 'none'; frame-ancestors 'none'; form-action 'none'\r\n\
		 Connection: close\r\n\r\n{body}",
		body.len()
	);
	stream.write_all(response.as_bytes()).await?;
	stream.shutdown().await
}

const RECEIVED_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Aidash</title><h1>Aidash</h1>
<p>Aidash に戻ってください。自動で完了しない場合は、このページのアドレスを接続を開始した画面に貼り付けてください。共有しないでください。</p>
<p>Return to Aidash. If the connection does not complete, paste this address into the tab where you started. Do not share it.</p>"#;

const PASTE_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Aidash</title>
<p>接続を開始した Aidash の画面にこのアドレスを貼り付けてください。共有しないでください。</p>
<p>Paste this address into the Aidash tab where you started. Do not share it.</p>"#;

const NOT_OURS_PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>Aidash</title>
<p>この接続待ちの認可ではありません。Aidash から接続をやり直してください。</p>
<p>This is not the pending authorization. Start the connection again from Aidash.</p>"#;

#[cfg(test)]
mod tests;
