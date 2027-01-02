//! Aidash's internal ACP control API as one job sees it (ADR 0279). The token
//! names the job's Operation, so every path is relative to that job.

use std::{
	env,
	error::Error,
	fs,
	io::{self, BufRead, Read, Write},
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};

use aidash_acp::process::Harness;
use aidash_runner_protocol::job::{
	ACP_ADAPTER_HEADER, LocalAuthBundleUpload, OAuthCredentialUpload,
};
use futures_util::stream;
use reqwest::{
	Body, Certificate, Client, Identity, Method, RequestBuilder, Response, StatusCode, Url,
	header::{CONTENT_TYPE, RETRY_AFTER},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::{sync::mpsc, task::spawn_blocking};
use tokio_util::bytes::Bytes;

use super::archive::{self, Kept};

const MAX_ERROR_BODY_BYTES: usize = 4096;
/// Chunks of an archive that wait between the disk and the network.
const WAITING_CHUNKS: usize = 8;

/// Why Aidash gave no usable answer.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
	#[error("Aidash refused with {status}")]
	Refused {
		status: StatusCode,
		retry_after: Option<Duration>,
		/// From a body `{"error": "<code>"}`. The rest of a body stays out of logs.
		code: Option<String>,
	},
	#[error("Aidash did not answer")]
	Unanswered(#[source] reqwest::Error),
	#[error("Aidash sent an answer that cannot be read")]
	Unreadable(#[source] serde_json::Error),
	#[error("invalid URL from Aidash")]
	Url,
	#[error("could not read or write the Pod's files: {0}")]
	Local(#[from] io::Error),
}

impl Failure {
	/// Whether the same request may succeed a moment later.
	fn passes(&self) -> bool {
		match self {
			Self::Refused { status, .. } => {
				status.is_server_error()
					|| matches!(
						*status,
						StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
					)
			}
			Self::Unanswered(error) => !error.is_builder() && !error.is_redirect(),
			Self::Unreadable(_) | Self::Url | Self::Local(_) => false,
		}
	}

	/// The answer to a request that repeating cannot help.
	pub(crate) fn refusal(&self) -> Option<StatusCode> {
		match self {
			Self::Refused { status, .. } if !self.passes() => Some(*status),
			_ => None,
		}
	}
}

/// How long to wait for an answer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience {
	deadline: Instant,
	attempt: Duration,
	outage: Duration,
}

impl Patience {
	/// Try again until `deadline`, giving each attempt at most `attempt`.
	pub(crate) fn until(deadline: Instant, attempt: Duration) -> Self {
		Self {
			deadline,
			attempt,
			outage: Duration::MAX,
		}
	}

	/// Stop once attempts have failed for this long.
	pub(crate) fn outage(self, outage: Duration) -> Self {
		Self { outage, ..self }
	}

	/// Try once.
	pub(crate) fn once(attempt: Duration) -> Self {
		Self::until(Instant::now() + attempt, attempt).outage(Duration::ZERO)
	}

	/// Repeat `attempt`, which gets its time limit, while its failure passes.
	async fn persist<T>(
		self,
		attempt: impl AsyncFn(Duration) -> Result<T, Failure>,
	) -> Result<T, Failure> {
		let mut last = self.deadline;
		for failures in 0_u32.. {
			let left = self.deadline.saturating_duration_since(Instant::now());
			let limit = left.min(self.attempt).max(Duration::from_millis(1));
			let failure = match attempt(limit).await {
				Ok(answer) => return Ok(answer),
				Err(failure) => failure,
			};
			let now = Instant::now();
			if failures == 0
				&& let Some(end) = now.checked_add(self.outage)
			{
				last = last.min(end);
			}
			let left = last.saturating_duration_since(now);
			if left.is_zero() || !failure.passes() {
				return Err(failure);
			}
			let pause = match failure {
				Failure::Refused {
					retry_after: Some(pause),
					..
				} => pause.clamp(Duration::from_millis(200), Duration::from_secs(10)),
				_ => Duration::from_millis(200 << failures.min(5)).min(Duration::from_secs(5)),
			};
			tokio::time::sleep(pause.min(left)).await;
		}
		unreachable!("the loop ends with an answer or a failure")
	}
}

pub(crate) struct ControlClient {
	http: Client,
	/// The job's own URL, ending in a slash.
	job: Url,
	token: String,
	pub(crate) adapter: Option<String>,
}

impl ControlClient {
	pub(crate) fn from_env() -> Result<Self, Box<dyn Error>> {
		let url =
			env::var("AIDASH_ACP_CONTROL_URL").map_err(|_| "AIDASH_ACP_CONTROL_URL is required")?;
		let token = if env::var("AIDASH_ACP_CONTROL_TOKEN_STDIN").as_deref() == Ok("1")
			|| (env::var_os("AIDASH_ACP_CONTROL_TOKEN").is_none()
				&& env::var_os("AIDASH_ACP_CONTROL_TOKEN_FILE").is_none())
		{
			let mut line = String::new();
			io::stdin().lock().take(4097).read_line(&mut line)?;
			if line.trim().len() > 4096 {
				return Err("invalid control token".into());
			}
			line
		} else if let Some(path) = env::var_os("AIDASH_ACP_CONTROL_TOKEN_FILE") {
			fs::read_to_string(path)?
		} else {
			env::var("AIDASH_ACP_CONTROL_TOKEN")?
		};
		// Reach Aidash directly, never through the vendors' CONNECT proxy. A call
		// may run for as long as the turn, so only a dead peer ends it early.
		let mut http = Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.connect_timeout(Duration::from_secs(15))
			.tcp_keepalive(Duration::from_secs(30))
			.tcp_keepalive_interval(Duration::from_secs(10))
			.tcp_keepalive_retries(3);
		if let Ok(path) = env::var("AIDASH_ACP_CONTROL_CA_FILE") {
			http = http.add_root_certificate(Certificate::from_pem(&fs::read(path)?)?);
		}
		if let (Ok(certificate), Ok(key)) = (
			env::var("AIDASH_ACP_CONTROL_CERT_FILE"),
			env::var("AIDASH_ACP_CONTROL_KEY_FILE"),
		) {
			let mut pem = fs::read(certificate)?;
			pem.push(b'\n');
			pem.extend_from_slice(&fs::read(key)?);
			http = http.identity(Identity::from_pem(&pem)?);
		}
		Self::new(http.build()?, &url, token.trim())
	}

	fn new(http: Client, job: &str, token: &str) -> Result<Self, Box<dyn Error>> {
		if token.is_empty() {
			return Err("empty ACP control token".into());
		}
		Ok(Self {
			http,
			job: format!("{}/", job.trim_end_matches('/')).parse()?,
			token: token.to_owned(),
			adapter: None,
		})
	}

	/// A request to a path of the job, or to a URL that Aidash handed out. The
	/// token goes to Aidash alone.
	fn request(&self, method: Method, target: &str) -> Result<RequestBuilder, Failure> {
		let url = self.job.join(target).map_err(|_| Failure::Url)?;
		let own = url.origin() == self.job.origin();
		let mut request = self.http.request(method, url);
		if target == "manifest"
			&& let Some(adapter) = &self.adapter
		{
			request = request.header(ACP_ADAPTER_HEADER, adapter);
		}
		Ok(if own {
			request.bearer_auth(&self.token)
		} else {
			request
		})
	}

	/// The JSON at a path, or `None` if there is none yet.
	pub(crate) async fn get<T: DeserializeOwned>(
		&self,
		path: &str,
		patience: Patience,
	) -> Result<Option<T>, Failure> {
		let body = patience
			.persist(async |limit| {
				let request = self.request(Method::GET, path)?.timeout(limit);
				let response = accepted(request.send().await).await?;
				let empty = response.status() == StatusCode::NO_CONTENT;
				let body = response.bytes().await.map_err(unanswered)?;
				Ok((!empty).then_some(body))
			})
			.await?;
		body.map(|body| serde_json::from_slice(&body).map_err(Failure::Unreadable))
			.transpose()
	}

	pub(crate) fn operation_id(&self) -> Option<String> {
		self.job
			.path_segments()?
			.rfind(|segment| !segment.is_empty())
			.map(str::to_owned)
	}

	pub(crate) async fn upload_credential(
		&self,
		credential: &OAuthCredentialUpload,
		patience: Patience,
	) -> Result<(), Failure> {
		patience
			.persist(async |limit| {
				let request = self
					.request(Method::PUT, "auth/credential")?
					.json(credential)
					.timeout(limit);
				accepted(request.send().await).await.map(drop)
			})
			.await
	}

	pub(crate) async fn upload_auth_bundle(
		&self,
		bundle: &LocalAuthBundleUpload,
		patience: Patience,
	) -> Result<(), Failure> {
		patience
			.persist(async |limit| {
				let request = self
					.request(Method::PUT, "auth/bundle")?
					.json(bundle)
					.timeout(limit);
				accepted(request.send().await).await.map(drop)
			})
			.await
	}

	/// Send JSON to a path and return the body of the answer.
	pub(crate) async fn post(
		&self,
		path: &str,
		json: String,
		patience: Patience,
	) -> Result<Bytes, Failure> {
		let json = Bytes::from(json);
		patience
			.persist(async |limit| {
				let request = self
					.request(Method::POST, path)?
					.header(CONTENT_TYPE, "application/json")
					.body(json.clone())
					.timeout(limit);
				let response = accepted(request.send().await).await?;
				response.bytes().await.map_err(unanswered)
			})
			.await
	}

	/// Fill the empty directory `root` from the archive at `url`. `false` means
	/// that Aidash has none yet.
	pub(crate) async fn restore(
		&self,
		url: &str,
		root: &Path,
		kept: Kept,
		patience: Patience,
	) -> Result<bool, Failure> {
		patience
			.persist(async |limit| {
				let request = self.request(Method::GET, url)?.timeout(limit);
				let mut response = match accepted(request.send().await).await {
					Err(Failure::Refused { status, .. }) if status == StatusCode::NOT_FOUND => {
						return Ok(false);
					}
					response => response?,
				};
				if response.status() == StatusCode::NO_CONTENT {
					return Ok(false);
				}
				let (sender, chunks) = mpsc::channel(WAITING_CHUNKS);
				let incoming = Incoming {
					chunks,
					rest: Bytes::new(),
				};
				let to = root.to_owned();
				let unpacking = spawn_blocking(move || archive::unpack(&to, kept, incoming));
				let received = loop {
					let chunk = match response.chunk().await {
						Ok(Some(chunk)) => chunk,
						Ok(None) => break Ok(()),
						Err(error) => break Err(unanswered(error)),
					};
					// An archive may end, or be refused, before its last byte.
					if sender.send(chunk).await.is_err() {
						break Ok(());
					}
				};
				drop(sender);
				let unpacked = unpacking.await.map_err(io::Error::from)?;
				if let Err(failure) = received.and(unpacked.map_err(Failure::Local)) {
					// The next attempt needs an empty directory again.
					archive::empty(root)?;
					return Err(failure);
				}
				Ok(true)
			})
			.await
	}

	/// Send an archive of `root`, without the paths in `skip`, to `url`.
	pub(crate) async fn save(
		&self,
		url: &str,
		root: &Path,
		kept: Kept,
		skip: &[PathBuf],
		sessions: Option<(&Path, Harness)>,
		patience: Patience,
	) -> Result<(), Failure> {
		patience
			.persist(async |limit| {
				let request = self.request(Method::PUT, url)?;
				let (chunks, mut packed) = mpsc::channel(WAITING_CHUNKS);
				let failed = Arc::new(Mutex::new(None));
				let failure = Arc::clone(&failed);
				let (root, skip) = (root.to_owned(), skip.to_owned());
				let sessions = sessions.map(|(dir, harness)| (dir.to_owned(), harness));
				spawn_blocking(move || {
					let mut outgoing = Outgoing(chunks);
					if let Err(error) = archive::pack(
						&root,
						kept,
						&skip,
						sessions
							.as_ref()
							.map(|(dir, harness)| (dir.as_path(), *harness)),
						&mut outgoing,
					) {
						*failure.lock().expect("packing failure") = Some(error);
						// Aidash must not take the part it got for the whole.
						let cut = io::ErrorKind::UnexpectedEof.into();
						let _ = outgoing.0.blocking_send(Err(cut));
					}
				});
				let body = Body::wrap_stream(stream::poll_fn(move |cx| packed.poll_recv(cx)));
				let sent = request
					.header(CONTENT_TYPE, "application/gzip")
					.body(body)
					.timeout(limit)
					.send()
					.await;
				let failed = failed.lock().expect("packing failure").take();
				match (sent, failed) {
					(Err(_), Some(error)) if error.kind() != io::ErrorKind::BrokenPipe => {
						Err(Failure::Local(error))
					}
					(sent, _) => accepted(sent).await.map(drop),
				}
			})
			.await
	}
}

/// The URL may carry a signature, which belongs in no log.
fn unanswered(error: reqwest::Error) -> Failure {
	Failure::Unanswered(error.without_url())
}

async fn accepted(sent: reqwest::Result<Response>) -> Result<Response, Failure> {
	let response = sent.map_err(unanswered)?;
	if response.status().is_success() {
		return Ok(response);
	}
	let seconds = response.headers().get(RETRY_AFTER);
	let seconds = seconds.and_then(|value| value.to_str().ok()?.trim().parse().ok());
	Err(Failure::Refused {
		status: response.status(),
		retry_after: seconds.map(Duration::from_secs),
		code: error_code(response).await,
	})
}

async fn error_code(mut response: Response) -> Option<String> {
	let mut body = Vec::new();
	while let Some(chunk) = response.chunk().await.ok()? {
		body.extend_from_slice(&chunk);
		if body.len() > MAX_ERROR_BODY_BYTES {
			return None;
		}
	}
	let body: Value = serde_json::from_slice(&body).ok()?;
	body["code"]
		.as_str()
		.or_else(|| body["error"].as_str())
		.map(str::to_owned)
}

/// Reads on a blocking thread what an async task receives.
struct Incoming {
	chunks: mpsc::Receiver<Bytes>,
	rest: Bytes,
}

impl Read for Incoming {
	fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
		while self.rest.is_empty() {
			match self.chunks.blocking_recv() {
				Some(chunk) => self.rest = chunk,
				None => return Ok(0),
			}
		}
		let length = buffer.len().min(self.rest.len());
		buffer[..length].copy_from_slice(&self.rest.split_to(length));
		Ok(length)
	}
}

/// Hands what a blocking thread writes to a request's body.
struct Outgoing(mpsc::Sender<io::Result<Bytes>>);

impl Write for Outgoing {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		self.0
			.blocking_send(Ok(Bytes::copy_from_slice(bytes)))
			.map_err(|_| io::ErrorKind::BrokenPipe)?;
		Ok(bytes.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpListener,
	};

	use super::*;

	/// Serve one connection with each of `answers` and return the requests. An
	/// empty answer drops the connection.
	async fn serve(answers: Vec<Vec<u8>>) -> (ControlClient, Arc<Mutex<Vec<String>>>) {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let job = format!("http://{}/jobs/op1", listener.local_addr().unwrap());
		let requests = Arc::new(Mutex::new(Vec::new()));
		let seen = Arc::clone(&requests);
		tokio::spawn(async move {
			for answer in answers {
				let (mut stream, _) = listener.accept().await.unwrap();
				let mut request = vec![0; 4096];
				let length = stream.read(&mut request).await.unwrap();
				let request = String::from_utf8_lossy(&request[..length]).into_owned();
				seen.lock().unwrap().push(request);
				stream.write_all(&answer).await.unwrap();
			}
		});
		let client = ControlClient::new(Client::new(), &job, "test-token").unwrap();
		(client, requests)
	}

	fn answer(status: &str, body: &[u8]) -> Vec<u8> {
		announce(status, body.len(), body)
	}

	/// An answer whose head announces `length` bytes.
	fn announce(status: &str, length: usize, body: &[u8]) -> Vec<u8> {
		let head =
			format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n");
		[head.as_bytes(), body].concat()
	}

	fn patience(seconds: u64) -> Patience {
		let limit = Duration::from_secs(seconds);
		Patience::until(Instant::now() + limit, limit)
	}

	#[tokio::test]
	async fn a_request_outlasts_an_outage() {
		let (client, requests) = serve(vec![
			answer("503 Service Unavailable", b"busy"),
			answer("500 Internal Server Error", b""),
			Vec::new(),
			answer("200 OK", b"saved"),
		])
		.await;
		let saved = client.post("complete", "{}".to_owned(), patience(10)).await;
		assert_eq!(&*saved.unwrap(), b"saved");
		let requests = requests.lock().unwrap();
		assert_eq!(requests.len(), 4);
		for request in &*requests {
			let request = request.to_ascii_lowercase();
			assert!(request.starts_with("post /jobs/op1/complete http/1.1\r\n"));
			assert!(request.contains("authorization: bearer test-token\r\n"));
			assert!(request.ends_with("\r\n\r\n{}"));
		}
	}

	#[tokio::test]
	async fn a_refusal_is_final_and_reveals_only_its_code() {
		for (body, code) in [
			(br#"{"error":"NOT_ACTIVE"}"#.to_vec(), Some("NOT_ACTIVE")),
			(b"not json".to_vec(), None),
			(vec![b' '; MAX_ERROR_BODY_BYTES + 1], None),
		] {
			let (client, requests) =
				serve(vec![answer("409 Conflict", &body), answer("200 OK", b"")]).await;
			let refused = client.post("complete", String::new(), patience(5)).await;
			let failure = refused.unwrap_err();
			assert_eq!(failure.refusal(), Some(StatusCode::CONFLICT));
			assert!(
				matches!(&failure, Failure::Refused { code: got, .. } if got.as_deref() == code)
			);
			assert_eq!(failure.to_string(), "Aidash refused with 409 Conflict");
			assert_eq!(requests.lock().unwrap().len(), 1);
		}
	}

	#[tokio::test]
	async fn retries_end_with_the_deadline_or_the_tolerated_outage() {
		let half = Duration::from_millis(500);
		let long = Duration::from_secs(60);
		for (patience, most) in [
			(Patience::until(Instant::now() + half, long), 5),
			(Patience::until(Instant::now() + long, long).outage(half), 5),
			(Patience::once(long), 1),
		] {
			let (client, requests) = serve(vec![Vec::new(); 10]).await;
			let started = Instant::now();
			let failure = client.get::<Value>("manifest", patience).await.unwrap_err();
			assert!(matches!(failure, Failure::Unanswered(_)), "{failure}");
			assert!(failure.refusal().is_none());
			assert!(started.elapsed() < Duration::from_secs(5));
			assert!((1..=most).contains(&requests.lock().unwrap().len()));
		}
	}

	#[tokio::test]
	async fn an_archive_cut_short_is_fetched_again() {
		let from = tempfile::tempdir().unwrap();
		for name in ["first", "second"] {
			fs::write(from.path().join(name), name.repeat(5_000)).unwrap();
		}
		let mut whole = Vec::new();
		archive::pack(from.path(), archive::WORK, &[], None, &mut whole).unwrap();
		let half = &whole[..whole.len() / 2];
		let (client, requests) = serve(vec![
			announce("200 OK", whole.len(), half),
			answer("200 OK", &whole),
		])
		.await;
		let to = tempfile::tempdir().unwrap();
		let restored = client
			.restore("work", to.path(), archive::WORK, patience(10))
			.await;
		assert!(restored.unwrap());
		assert_eq!(requests.lock().unwrap().len(), 2);
		let second = fs::read_to_string(to.path().join("second")).unwrap();
		assert_eq!(second, "second".repeat(5_000));
		assert_eq!(fs::read_dir(to.path()).unwrap().count(), 2);
	}

	#[tokio::test]
	async fn a_missing_archive_is_no_failure_and_a_broken_one_is() {
		let to = tempfile::tempdir().unwrap();
		for (status, restored) in [("204 No Content", false), ("404 Not Found", false)] {
			let (client, _) = serve(vec![answer(status, b"")]).await;
			let found = client
				.restore("session", to.path(), archive::SESSION, patience(5))
				.await;
			assert_eq!(found.unwrap(), restored, "{status}");
		}
		let (client, requests) = serve(vec![answer("200 OK", b"not an archive"); 2]).await;
		let broken = client
			.restore("session", to.path(), archive::SESSION, patience(5))
			.await;
		assert!(matches!(broken, Err(Failure::Local(_))));
		assert_eq!(requests.lock().unwrap().len(), 1);
	}

	#[tokio::test]
	async fn a_directory_that_cannot_be_packed_never_arrives_as_a_whole_archive() {
		let from = tempfile::tempdir().unwrap();
		let noise = fs::File::open("/dev/urandom").unwrap();
		let mut first = fs::File::create(from.path().join("first")).unwrap();
		io::copy(&mut noise.take(1 << 20), &mut first).unwrap();
		let large = fs::File::create(from.path().join("too large")).unwrap();
		large.set_len(300 << 20).unwrap();

		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let job = format!("http://{}/jobs/op1", listener.local_addr().unwrap());
		let receiving = tokio::spawn(async move {
			let mut request = Vec::new();
			let (mut stream, _) = listener.accept().await.unwrap();
			stream.read_to_end(&mut request).await.unwrap();
			request
		});
		let client = ControlClient::new(Client::new(), &job, "test-token").unwrap();
		let saved = client
			.save(
				"session",
				from.path(),
				archive::SESSION,
				&[],
				None,
				patience(5),
			)
			.await;
		assert!(matches!(saved, Err(Failure::Local(_))), "{saved:?}");
		let request = receiving.await.unwrap();
		assert!(request.len() > 512 << 10, "{}", request.len());
		// The end of a chunked body is an empty chunk.
		assert!(!request.ends_with(b"\r\n0\r\n\r\n"));
	}

	#[tokio::test]
	async fn only_aidash_gets_the_token() {
		let (elsewhere, requests) = serve(vec![answer("204 No Content", b"")]).await;
		let (aidash, _) = serve(Vec::new()).await;
		let url = elsewhere.job.join("/bucket/work?signature=x").unwrap();
		let to = tempfile::tempdir().unwrap();
		let found = aidash
			.restore(url.as_str(), to.path(), archive::WORK, patience(5))
			.await;
		assert!(!found.unwrap());
		let request = requests.lock().unwrap()[0].to_ascii_lowercase();
		assert!(request.starts_with("get /bucket/work?signature=x http/1.1\r\n"));
		assert!(!request.contains("authorization"));
	}
}
