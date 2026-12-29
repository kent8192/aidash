//! Direct internal HTTP/mTLS control mode for trusted ACP Pods (ADR 0279).
//!
//! Instead of being driven over `kubectl exec` by the Runner, `aidash-acp control`
//! connects directly to Aidash's internal ACP control endpoint using its
//! short-lived, single-Operation bearer token:
//! 1. Fetches the admitted job manifest and unpacks `/profile`, `/session`, and
//!    `/work` inputs onto Pod-local `emptyDir` mounts.
//! 2. Streams captured ACP history events durably to Aidash and resolves
//!    bidirectional `session/request_permission` requests and sign-in callbacks.
//! 3. Uploads changed `/work` outputs, updated `/session` archives, and
//!    authorized `/profile` bundles back to Aidash before committing turn
//!    completion.

use std::{
	env,
	error::Error,
	fs,
	net::SocketAddr,
	os::unix::fs::DirBuilderExt,
	path::{Path, PathBuf},
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

use aidash_acp::{
	CancellationToken, PermissionBroker, PermissionDecision, PermissionQuery,
	process::{self, Harness, Job, JobOutcome, JobRequest, Mounts, Reply},
};
use aidash_runner_protocol::job::{File as Material, Manifest};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{archive, files, sign_in};

const PROFILE_ARCHIVE_MAX_BYTES: u64 = 128 << 20;
const SESSION_ARCHIVE_MAX_BYTES: u64 = 256 << 20;
const MAX_ERROR_BODY_BYTES: usize = 4096;
const TOLERATED_PROMPT_PROFILE_CONFLICTS: &[&str] =
	&["PROFILE_GENERATION_STALE", "PROFILE_CHECKOUT_LEASE_HELD"];
const PERMISSION_RESERVE: Duration = Duration::from_secs(30);
/// Combined budget for startup fetches (manifest, profile, session) and all
/// workspace input downloads together, counted from job start (`started_at`)
/// so slow inputs cannot starve the agent timeout or post-job uploads.
const STARTUP_STAGING_BUDGET: Duration = Duration::from_secs(300);
/// Upper bound for the initial manifest fetch inside `STARTUP_STAGING_BUDGET`.
const MANIFEST_FETCH_BUDGET: Duration = Duration::from_secs(120);
/// Grace window for post-job uploads (session, profile, outputs) and final
/// `/complete` commit inside the Runner Pod's `activeDeadlineSeconds`
/// (`timeout + 450`) and token/lease lifetime (`timeout + 540`).
const FINISH_UPLOAD_GRACE: Duration = Duration::from_secs(120);
/// Time reserved inside `finish_deadline` so earlier uploads cannot consume
/// the whole window and starve the final `/complete` commit.
const COMPLETE_RESERVE: Duration = Duration::from_secs(30);
/// Time kept for each session or profile write-back still to come, so slow
/// output uploads cannot use it up.
const WRITE_BACK_RESERVE: Duration = Duration::from_secs(15);
/// `STARTUP_STAGING_BUDGET` (300 s) + `FINISH_UPLOAD_GRACE` (120 s), leaving
/// 30 s termination slack inside the Runner Pod's `activeDeadlineSeconds`
/// (`timeout + 450`).
const POD_DEADLINE_MARGIN_SECONDS: u64 = 420;

/// Compute the deadline for post-job uploads and `/complete` without shortening
/// retries when the agent itself used up `timeout_seconds`, while staying
/// inside the Pod's `activeDeadlineSeconds` (`timeout + 450`).
fn compute_finish_deadline(now: Instant, started_at: Instant, timeout_seconds: u64) -> Instant {
	let grace_deadline = now + FINISH_UPLOAD_GRACE;
	let pod_deadline = started_at
		+ Duration::from_secs(timeout_seconds.saturating_add(POD_DEADLINE_MARGIN_SECONDS));
	grace_deadline.min(pod_deadline)
}

/// Reserve a slice at the end of `finish_deadline` for `/complete`.
fn upload_deadline_for_finish(finish_deadline: Instant, now: Instant) -> Instant {
	let remaining = finish_deadline.saturating_duration_since(now);
	let reserve = COMPLETE_RESERVE.min(remaining / 2);
	finish_deadline - reserve
}

/// The deadline of an upload that `later` write-backs still follow.
fn deadline_before_write_backs(upload_deadline: Instant, now: Instant, later: u32) -> Instant {
	let remaining = upload_deadline.saturating_duration_since(now);
	upload_deadline - (WRITE_BACK_RESERVE * later).min(remaining / 2)
}

/// Extract only allowlisted profile conflict codes returned by `Error::Conflict`
/// (`{"error": "<code>"}`), without exposing raw body text or credentials.
fn tolerated_prompt_profile_conflict(body: &[u8]) -> Option<&'static str> {
	let parsed: Value = serde_json::from_slice(body).ok()?;
	let code = parsed.get("error")?.as_str()?;
	TOLERATED_PROMPT_PROFILE_CONFLICTS
		.iter()
		.copied()
		.find(|allowed| *allowed == code)
}

async fn read_bounded_body(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
	let mut out = Vec::new();
	while let Some(chunk) = response.chunk().await.ok()? {
		if out.len().saturating_add(chunk.len()) > limit {
			return None;
		}
		out.extend_from_slice(&chunk);
	}
	Some(out)
}

#[derive(Deserialize)]
struct ControlManifest {
	job: Job,
	#[serde(default)]
	files: Vec<Material>,
	#[serde(default)]
	has_profile: bool,
	#[serde(default)]
	has_session: bool,
	#[serde(default)]
	profile_writable: bool,
	#[serde(default)]
	session_writable: bool,
}

#[derive(Deserialize)]
struct PermissionReply {
	answer: String,
}

#[derive(Deserialize)]
struct CallbackReply {
	callback_url: Option<String>,
}

#[derive(Serialize)]
struct CompletePayload<'a> {
	reply: &'a Reply,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	artifacts: Vec<Material>,
	artifacts_state: &'static str,
	/// The write-backs (`session`, `profile`) that did not reach Aidash. The
	/// answer and its files still count.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	write_back_failed: Vec<&'static str>,
	exit_code: i64,
}

/// Compute retry delay for 503/429 responses within `deadline`, honoring a
/// numeric `Retry-After` header when present.
fn retry_delay(
	retry_after: Option<&reqwest::header::HeaderValue>,
	attempt: u32,
	deadline: Instant,
) -> Option<Duration> {
	let remaining = deadline.checked_duration_since(Instant::now())?;
	if remaining.is_zero() {
		return None;
	}
	let header_delay = retry_after
		.and_then(|v| v.to_str().ok())
		.and_then(|s| s.trim().parse::<u64>().ok())
		.map(Duration::from_secs);
	let backoff_ms = 200_u64.saturating_mul(1_u64 << attempt.min(5)).min(5_000);
	let delay = header_delay
		.unwrap_or_else(|| Duration::from_millis(backoff_ms))
		.min(Duration::from_secs(10));
	Some(delay.min(remaining))
}

fn is_retryable_status(status: StatusCode) -> bool {
	matches!(
		status,
		StatusCode::SERVICE_UNAVAILABLE
			| StatusCode::TOO_MANY_REQUESTS
			| StatusCode::BAD_GATEWAY
			| StatusCode::GATEWAY_TIMEOUT
	)
}

fn is_retryable_transport_error(error: &reqwest::Error) -> bool {
	error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

fn per_attempt_timeout(deadline: Instant, cap: Duration) -> Duration {
	deadline
		.saturating_duration_since(Instant::now())
		.min(cap)
		.max(Duration::from_millis(1))
}

struct ControlClient {
	client: Client,
	base_url: String,
	token: String,
}

impl ControlClient {
	fn from_env() -> Result<Self, Box<dyn Error>> {
		let base_url = env::var("AIDASH_ACP_CONTROL_URL")
			.map_err(|_| "AIDASH_ACP_CONTROL_URL is required")?
			.trim_end_matches('/')
			.to_owned();
		let token = if let Ok(path) = env::var("AIDASH_ACP_CONTROL_TOKEN_FILE") {
			fs::read_to_string(&path)?.trim().to_owned()
		} else {
			env::var("AIDASH_ACP_CONTROL_TOKEN")
				.map_err(
					|_| "AIDASH_ACP_CONTROL_TOKEN or AIDASH_ACP_CONTROL_TOKEN_FILE is required",
				)?
				.trim()
				.to_owned()
		};
		if token.is_empty() {
			return Err("empty ACP control token".into());
		}
		// Connect directly to Aidash's internal control endpoint; never route
		// internal control traffic through the vendor CONNECT proxy.
		let mut builder = Client::builder()
			.no_proxy()
			.connect_timeout(Duration::from_secs(15));
		if let Ok(ca_path) = env::var("AIDASH_ACP_CONTROL_CA_FILE") {
			let pem = fs::read(ca_path)?;
			builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
		}
		if let (Ok(cert_path), Ok(key_path)) = (
			env::var("AIDASH_ACP_CONTROL_CERT_FILE"),
			env::var("AIDASH_ACP_CONTROL_KEY_FILE"),
		) {
			let mut combined = fs::read(cert_path)?;
			combined.push(b'\n');
			combined.extend_from_slice(&fs::read(key_path)?);
			builder = builder.identity(reqwest::Identity::from_pem(&combined)?);
		}
		Ok(Self {
			client: builder.build()?,
			base_url,
			token,
		})
	}

	fn url(&self, suffix: &str) -> String {
		format!("{}{suffix}", self.base_url)
	}

	async fn fetch_manifest(&self, deadline: Instant) -> Result<ControlManifest, Box<dyn Error>> {
		let mut attempt: u32 = 0;
		let response = loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(30));
			match self
				.client
				.get(self.url("/manifest"))
				.bearer_auth(&self.token)
				.timeout(timeout)
				.send()
				.await
			{
				Ok(resp) => {
					let status = resp.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(resp.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					break resp;
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			}
		};
		if !response.status().is_success() {
			return Err(format!("manifest request failed with {}", response.status()).into());
		}
		Ok(response.json().await?)
	}

	async fn download_optional(
		&self,
		suffix: &str,
		max_bytes: u64,
		deadline: Instant,
	) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
		let mut attempt: u32 = 0;
		loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(120));
			let mut response = match self
				.client
				.get(self.url(suffix))
				.bearer_auth(&self.token)
				.timeout(timeout)
				.send()
				.await
			{
				Ok(resp) => {
					let status = resp.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(resp.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					resp
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			};
			if response.status() == StatusCode::NO_CONTENT
				|| response.status() == StatusCode::NOT_FOUND
			{
				return Ok(None);
			}
			if !response.status().is_success() {
				return Err(format!("download {suffix} failed with {}", response.status()).into());
			}
			let capacity = response
				.content_length()
				.filter(|len| *len <= max_bytes)
				.and_then(|len| usize::try_from(len).ok())
				.unwrap_or(0);
			let mut buf = Vec::with_capacity(capacity);
			let mut body_err = None;
			loop {
				match response.chunk().await {
					Ok(Some(chunk)) => {
						if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
							return Err(
								format!("download {suffix} exceeded {max_bytes} bytes").into()
							);
						}
						buf.extend_from_slice(&chunk);
					}
					Ok(None) => break,
					Err(err) => {
						body_err = Some(err);
						break;
					}
				}
			}
			if let Some(err) = body_err {
				if is_retryable_transport_error(&err)
					&& let Some(delay) = retry_delay(None, attempt, deadline)
				{
					attempt = attempt.saturating_add(1);
					tokio::time::sleep(delay).await;
					continue;
				}
				return Err(err.into());
			}
			return Ok(Some(buf));
		}
	}

	async fn fetch_advertised_bundle(
		&self,
		suffix: &str,
		max_bytes: u64,
		deadline: Instant,
	) -> Result<Vec<u8>, Box<dyn Error>> {
		self.download_optional(suffix, max_bytes, deadline)
			.await?
			.ok_or_else(|| {
				format!("manifest advertised {suffix}, but server returned no content").into()
			})
	}

	async fn download_input_to_workspace(
		&self,
		suffix: &str,
		work: &Path,
		input: &Material,
		deadline: Instant,
	) -> Result<(), Box<dyn Error>> {
		let mut attempt: u32 = 0;
		loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(300));
			let mut response = match self
				.client
				.get(self.url(suffix))
				.bearer_auth(&self.token)
				.timeout(timeout)
				.send()
				.await
			{
				Ok(resp) => {
					let status = resp.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(resp.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					resp
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			};
			if response.status() == StatusCode::NO_CONTENT
				|| response.status() == StatusCode::NOT_FOUND
			{
				return Err(format!("missing admitted input {}", input.id).into());
			}
			if !response.status().is_success() {
				return Err(format!("download {suffix} failed with {}", response.status()).into());
			}
			let mut writer =
				files::VerifiedInputWriter::open(work, &input.path, input.size, &input.digest)?;
			let mut body_err = None;
			loop {
				match response.chunk().await {
					Ok(Some(chunk)) => writer.write_chunk(&chunk)?,
					Ok(None) => break,
					Err(err) => {
						body_err = Some(err);
						break;
					}
				}
			}
			if let Some(err) = body_err {
				drop(writer);
				if is_retryable_transport_error(&err)
					&& let Some(delay) = retry_delay(None, attempt, deadline)
				{
					attempt = attempt.saturating_add(1);
					tokio::time::sleep(delay).await;
					continue;
				}
				return Err(err.into());
			}
			writer.finish()?;
			return Ok(());
		}
	}

	async fn upload_bytes(
		&self,
		suffix: &str,
		bytes: Vec<u8>,
		content_type: &str,
		deadline: Instant,
	) -> Result<(), Box<dyn Error>> {
		// Build the request once so `RequestBuilder::try_clone` reuses the
		// refcounted `Bytes` body without duplicating large buffers on retries.
		let request = self
			.client
			.put(self.url(suffix))
			.bearer_auth(&self.token)
			.header("content-type", content_type)
			.body(bytes);
		let mut attempt: u32 = 0;
		loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(180));
			match request
				.try_clone()
				.ok_or("in-memory upload request is not cloneable")?
				.timeout(timeout)
				.send()
				.await
			{
				Ok(response) => {
					let status = response.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(response.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					if !status.is_success() {
						return Err(format!("upload {suffix} failed with {status}").into());
					}
					return Ok(());
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			}
		}
	}

	async fn upload_profile_bytes(
		&self,
		bytes: Vec<u8>,
		read_conflict_body: bool,
		deadline: Instant,
	) -> Result<(StatusCode, Option<Vec<u8>>), Box<dyn Error>> {
		let request = self
			.client
			.put(self.url("/profile"))
			.bearer_auth(&self.token)
			.header("content-type", "application/gzip")
			.body(bytes);
		let mut attempt: u32 = 0;
		let response = loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(180));
			match request
				.try_clone()
				.ok_or("in-memory profile request is not cloneable")?
				.timeout(timeout)
				.send()
				.await
			{
				Ok(resp) => {
					let status = resp.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(resp.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					break resp;
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			}
		};
		let status = response.status();
		let body = if read_conflict_body && status == StatusCode::CONFLICT {
			read_bounded_body(response, MAX_ERROR_BODY_BYTES).await
		} else {
			None
		};
		Ok((status, body))
	}

	async fn post_json(
		&self,
		suffix: &str,
		body: &impl Serialize,
	) -> Result<StatusCode, Box<dyn Error>> {
		let response = self
			.client
			.post(self.url(suffix))
			.bearer_auth(&self.token)
			.json(body)
			.timeout(Duration::from_secs(30))
			.send()
			.await?;
		Ok(response.status())
	}

	async fn post_json_with_retry(
		&self,
		suffix: &str,
		body: &impl Serialize,
		deadline: Instant,
	) -> Result<StatusCode, Box<dyn Error>> {
		let mut attempt: u32 = 0;
		loop {
			let timeout = per_attempt_timeout(deadline, Duration::from_secs(30));
			match self
				.client
				.post(self.url(suffix))
				.bearer_auth(&self.token)
				.json(body)
				.timeout(timeout)
				.send()
				.await
			{
				Ok(response) => {
					let status = response.status();
					if is_retryable_status(status)
						&& let Some(delay) =
							retry_delay(response.headers().get("retry-after"), attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Ok(status);
				}
				Err(err) => {
					if is_retryable_transport_error(&err)
						&& let Some(delay) = retry_delay(None, attempt, deadline)
					{
						attempt = attempt.saturating_add(1);
						tokio::time::sleep(delay).await;
						continue;
					}
					return Err(err.into());
				}
			}
		}
	}

	async fn poll_callback(&self) -> Result<Option<String>, Box<dyn Error>> {
		let response = self
			.client
			.get(self.url("/auth/callback"))
			.bearer_auth(&self.token)
			.timeout(Duration::from_secs(20))
			.send()
			.await?;
		if response.status() == StatusCode::NO_CONTENT {
			return Ok(None);
		}
		if !response.status().is_success() {
			return Err(format!("callback poll failed with {}", response.status()).into());
		}
		let reply: CallbackReply = response.json().await?;
		Ok(reply.callback_url)
	}
}

struct HttpPermissions {
	control: Arc<ControlClient>,
	next: AtomicU64,
	deadline: Instant,
	wait: Duration,
}

impl HttpPermissions {
	fn new(control: Arc<ControlClient>, deadline: Instant, wait: Duration) -> Self {
		Self {
			control,
			next: AtomicU64::new(1),
			deadline,
			wait,
		}
	}

	async fn ask(&self, query: PermissionQuery) -> PermissionDecision {
		let wait = self.wait.min(
			self.deadline
				.saturating_duration_since(Instant::now())
				.saturating_sub(PERMISSION_RESERVE),
		);
		if wait.is_zero() {
			return PermissionDecision::RejectOnce;
		}
		let id = format!("p{}", self.next.fetch_add(1, Ordering::Relaxed));
		let payload = json!({
			"kind": query.kind,
			"title": query.title,
			"locations": query.locations,
			"wait_seconds": wait.as_secs(),
		});
		let ask_deadline = Instant::now() + wait;
		while Instant::now() < ask_deadline {
			let remaining = ask_deadline.saturating_duration_since(Instant::now());
			let req_timeout = remaining.min(Duration::from_secs(25)) + Duration::from_secs(5);
			let Ok(response) = self
				.control
				.client
				.post(self.control.url(&format!("/permissions/{id}")))
				.bearer_auth(&self.control.token)
				.json(&payload)
				.timeout(req_timeout)
				.send()
				.await
			else {
				return PermissionDecision::RejectOnce;
			};
			if response.status() == StatusCode::ACCEPTED {
				tokio::time::sleep(Duration::from_millis(200)).await;
				continue;
			}
			if !response.status().is_success() {
				return PermissionDecision::RejectOnce;
			}
			let Ok(reply) = response.json::<PermissionReply>().await else {
				return PermissionDecision::RejectOnce;
			};
			return if reply.answer == "allow_once" {
				PermissionDecision::AllowOnce
			} else {
				PermissionDecision::RejectOnce
			};
		}
		PermissionDecision::RejectOnce
	}
}

impl PermissionBroker for HttpPermissions {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + '_>> {
		Box::pin(self.ask(query))
	}
}

fn dir_from_env(name: &str, default: &str) -> PathBuf {
	env::var_os(name)
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(default))
}

fn parse_proxy() -> Result<Option<SocketAddr>, Box<dyn Error>> {
	env::var_os("AIDASH_ACP_HTTPS_PROXY")
		.map(|value| {
			value
				.to_str()
				.and_then(|value| value.strip_prefix("http://"))
				.and_then(|address| address.parse::<SocketAddr>().ok())
				.filter(|address| address.port() != 0)
				.ok_or("invalid ACP HTTPS proxy".into())
		})
		.transpose()
}

/// Relative directories under `$HOME` where each harness stores session
/// history separately from OAuth/account credential files (ADR 0279).
/// Credentials (`.claude/.credentials.json`, `.claude.json`, `.codex/auth.json`,
/// `.gemini/oauth_creds.json`) are intentionally excluded.
fn home_session_dirs(harness: Harness) -> &'static [&'static str] {
	match harness {
		Harness::ClaudeCode => &[
			".claude/projects",
			".claude/todos",
			".claude/plans",
			".claude/session-env",
		],
		Harness::Codex => &[".codex/sessions", ".codex/archived_sessions"],
		Harness::Antigravity => &[
			".gemini/antigravity/conversations",
			".gemini/antigravity/brain",
		],
	}
}

/// Copy a regular-file directory tree without following symlinks.
fn copy_tree_no_symlink(src: &Path, dst: &Path) -> Result<(), Box<dyn Error>> {
	let meta = fs::symlink_metadata(src)?;
	if meta.file_type().is_symlink() {
		return Ok(());
	}
	if meta.is_dir() {
		fs::DirBuilder::new()
			.mode(0o700)
			.recursive(true)
			.create(dst)?;
		for entry in fs::read_dir(src)? {
			let entry = entry?;
			copy_tree_no_symlink(&entry.path(), &dst.join(entry.file_name()))?;
		}
	} else if meta.is_file() {
		if let Some(parent) = dst.parent() {
			fs::DirBuilder::new()
				.mode(0o700)
				.recursive(true)
				.create(parent)?;
		}
		fs::copy(src, dst)?;
	}
	Ok(())
}

/// Remove harness session directories from `/profile` before packing the
/// credential bundle so session history (up to 256 MiB) is persisted only
/// in `/session` and never bloats `/profile` (128 MiB limit) (ADR 0279).
fn remove_home_sessions(harness: Harness, profile_dir: &Path) -> Result<(), Box<dyn Error>> {
	for rel in home_session_dirs(harness) {
		let target = profile_dir.join(rel);
		match fs::symlink_metadata(&target) {
			Ok(meta) if meta.file_type().is_dir() => fs::remove_dir_all(&target)?,
			Ok(_) => fs::remove_file(&target)?,
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
			Err(err) => return Err(err.into()),
		}
	}
	Ok(())
}

fn restore_home_sessions(
	harness: Harness,
	session_dir: &Path,
	profile_dir: &Path,
) -> Result<(), Box<dyn Error>> {
	let home_root = session_dir.join("home");
	for rel in home_session_dirs(harness) {
		let src = home_root.join(rel);
		if src.try_exists()? {
			copy_tree_no_symlink(&src, &profile_dir.join(rel))?;
		}
	}
	Ok(())
}

fn stage_home_sessions(
	harness: Harness,
	profile_dir: &Path,
	session_dir: &Path,
) -> Result<(), Box<dyn Error>> {
	let home_root = session_dir.join("home");
	for rel in home_session_dirs(harness) {
		let src = profile_dir.join(rel);
		if src.try_exists()? {
			let dst = home_root.join(rel);
			if dst.try_exists()? {
				let _ = fs::remove_dir_all(&dst);
			}
			copy_tree_no_symlink(&src, &dst)?;
		}
	}
	Ok(())
}

/// Drive one ACP job end-to-end against Aidash's internal ACP control API.
pub(crate) async fn run() -> Result<(), Box<dyn Error>> {
	let control = Arc::new(ControlClient::from_env()?);
	let adapters = dir_from_env(
		"AIDASH_ACP_ADAPTERS_DIR",
		"/opt/aidash/adapters/node_modules/.bin",
	);
	let profile = dir_from_env("AIDASH_ACP_PROFILE_DIR", "/profile");
	let session = dir_from_env("AIDASH_ACP_SESSION_DIR", "/session");
	let work = dir_from_env("AIDASH_ACP_WORK_DIR", "/work");
	let proxy = parse_proxy()?;

	for dir in [&profile, &session, &work] {
		if !dir.try_exists()? {
			fs::DirBuilder::new()
				.mode(0o700)
				.recursive(true)
				.create(dir)?;
		}
	}

	let started_at = Instant::now();
	let staging_deadline = started_at + STARTUP_STAGING_BUDGET;
	let manifest_deadline = staging_deadline.min(started_at + MANIFEST_FETCH_BUDGET);
	let manifest = control.fetch_manifest(manifest_deadline).await?;
	if manifest.has_profile {
		let bytes = control
			.fetch_advertised_bundle("/profile", PROFILE_ARCHIVE_MAX_BYTES, staging_deadline)
			.await?;
		archive::unpack_directory(&profile, &bytes, PROFILE_ARCHIVE_MAX_BYTES)?;
	}
	if manifest.has_session {
		let bytes = control
			.fetch_advertised_bundle("/session", SESSION_ARCHIVE_MAX_BYTES, staging_deadline)
			.await?;
		archive::unpack_directory(&session, &bytes, SESSION_ARCHIVE_MAX_BYTES)?;
		restore_home_sessions(manifest.job.harness, &session, &profile)?;
	}
	for input in &manifest.files {
		control
			.download_input_to_workspace(
				&format!("/inputs/{}", input.id),
				&work,
				input,
				staging_deadline,
			)
			.await?;
	}

	let is_auth = matches!(manifest.job.request, JobRequest::Authenticate);
	let is_prompt = matches!(manifest.job.request, JobRequest::Prompt { .. });
	let timeout_seconds = manifest.job.timeout_seconds;
	// Start the agent and permission deadline after downloads finish, matching
	// the pre-Round-47 behavior.
	let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
	let permission_wait = manifest.job.permission_wait();
	let cancel = CancellationToken::new();

	let challenge_dir = is_auth.then(|| env::temp_dir().join("acp-control-sign-in"));
	let challenge_file = challenge_dir.as_ref().map(|dir| dir.join("challenge.json"));
	if let Some(dir) = &challenge_dir {
		let _ = fs::remove_dir_all(dir);
		fs::DirBuilder::new()
			.mode(0o700)
			.recursive(true)
			.create(dir)?;
	}

	// Background sign-in challenge publisher and callback relayer.
	let auth_task = challenge_dir.clone().map(|dir| {
		let control = Arc::clone(&control);
		let cancel = cancel.clone();
		tokio::spawn(async move {
			let mut published = false;
			let mut delivered = false;
			loop {
				if cancel.is_cancelled() {
					break;
				}
				if !published {
					if let Some(challenge) = sign_in::load(&dir)
						&& control
							.post_json("/auth/challenge", &challenge.public)
							.await
							.is_ok_and(|s| s.is_success())
					{
						published = true;
					}
					tokio::time::sleep(Duration::from_millis(200)).await;
					continue;
				}
				if delivered {
					if control
						.post_json("/auth/callback/ack", &json!({ "delivered": true }))
						.await
						.is_ok_and(|s| s.is_success())
					{
						break;
					}
					tokio::time::sleep(Duration::from_millis(250)).await;
					continue;
				}
				let callback = control.poll_callback().await.map_err(|_| ());
				match callback {
					Ok(Some(url)) => {
						if let Some(challenge) = sign_in::load(&dir)
							&& let Some(request) = sign_in::validate(&challenge, &url)
						{
							match tokio::time::timeout(
								Duration::from_secs(12),
								sign_in::deliver(&challenge.public, request),
							)
							.await
							{
								Ok(Ok(())) => {
									delivered = true;
									continue;
								}
								Ok(Err(_)) | Err(_) => {
									tokio::time::sleep(Duration::from_millis(250)).await;
								}
							}
						} else {
							tokio::time::sleep(Duration::from_millis(250)).await;
						}
					}
					Ok(None) => tokio::time::sleep(Duration::from_millis(250)).await,
					Err(()) => tokio::time::sleep(Duration::from_millis(500)).await,
				}
			}
		})
	});

	// Background history streamer: keep each batch until Aidash acknowledges it
	// with a 2xx response so transient 503/network errors never drop records.
	let (history_tx, mut history_rx) = mpsc::unbounded_channel::<Value>();
	let history_control = Arc::clone(&control);
	let history_task = tokio::spawn(async move {
		while let Some(first) = history_rx.recv().await {
			let mut batch = vec![first];
			while batch.len() < 32 {
				match history_rx.try_recv() {
					Ok(next) => batch.push(next),
					Err(_) => break,
				}
			}
			let payload = json!({ "records": batch });
			let mut attempt: u32 = 0;
			loop {
				// Drop the non-Send `Box<dyn Error>` before the retry sleep below.
				let status = history_control.post_json("/history", &payload).await.ok();
				match status {
					Some(status) if status.is_success() => break,
					Some(status)
						if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS =>
					{
						return Err(format!("history batch rejected with {status}"));
					}
					Some(_) | None => {
						attempt = attempt.saturating_add(1);
						if attempt >= 12 {
							return Err("history batch acknowledgement timed out".to_owned());
						}
						let backoff_ms = 200_u64.saturating_mul(1_u64 << attempt.min(5));
						tokio::time::sleep(Duration::from_millis(backoff_ms.min(5_000))).await;
					}
				}
			}
		}
		Ok::<(), String>(())
	});

	let permissions = is_prompt.then(|| {
		Arc::new(HttpPermissions::new(
			Arc::clone(&control),
			deadline,
			permission_wait,
		)) as Arc<dyn PermissionBroker>
	});

	let mounts = Mounts {
		adapters: &adapters,
		profile: &profile,
		work: &work,
		session: Some(&session),
		authentication_challenge_file: challenge_file.as_deref(),
		proxy,
	};

	let harness = manifest.job.harness;
	let tx_for_callback = history_tx.clone();
	let job_future = process::run_with_permissions(
		mounts,
		manifest.job,
		cancel.clone(),
		move |record| {
			if let Ok(value) = serde_json::to_value(record) {
				let _ = tx_for_callback.send(value);
			}
		},
		permissions,
	);

	#[cfg(unix)]
	let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
	let stopped = async {
		#[cfg(unix)]
		tokio::select! {
			_ = tokio::signal::ctrl_c() => {},
			_ = terminate.recv() => {},
		}
		#[cfg(not(unix))]
		let _ = tokio::signal::ctrl_c().await;
	};
	tokio::pin!(job_future);
	let reply = tokio::select! {
		result = &mut job_future => result?,
		() = stopped => {
			cancel.cancel();
			job_future.await?
		}
	};

	drop(history_tx);
	match tokio::time::timeout(Duration::from_secs(30), history_task).await {
		Ok(Ok(Ok(()))) => {}
		Ok(Ok(Err(reason))) => {
			return Err(format!("history flush failed before completion: {reason}").into());
		}
		Ok(Err(join_err)) => {
			return Err(format!("history task failed before completion: {join_err}").into());
		}
		Err(_) => {
			return Err("history flush timed out before completion".into());
		}
	}
	if let Some(task) = auth_task {
		cancel.cancel();
		task.abort();
	}
	if let Some(dir) = &challenge_dir {
		let _ = fs::remove_dir_all(dir);
	}

	// Use a dedicated post-job finish deadline so a job that consumed all of
	// `timeout_seconds` still retries uploads and `/complete` within the Pod
	// grace window, reserving time at the end so uploads never starve `/complete`.
	let now = Instant::now();
	let finish_deadline = compute_finish_deadline(now, started_at, timeout_seconds);
	let upload_deadline = upload_deadline_for_finish(finish_deadline, now);
	let authenticated = matches!(reply.outcome, JobOutcome::Authenticated);
	let writes_session = manifest.session_writable && !is_auth;
	let writes_profile = (manifest.profile_writable || authenticated)
		&& !matches!(reply.outcome, JobOutcome::Failed { .. });
	let (artifacts, artifacts_state) = if is_prompt {
		let deadline = deadline_before_write_backs(
			upload_deadline,
			now,
			u32::from(writes_session) + u32::from(writes_profile),
		);
		upload_changed_outputs(&control, &work, &manifest.files, &reply, deadline).await
	} else {
		(Vec::new(), "absent")
	};

	// A finished prompt keeps its answer and files when a write-back fails, so
	// `/complete` is always reached and names what was lost.
	let mut write_back_failed = Vec::new();
	if writes_session {
		let deadline =
			deadline_before_write_backs(upload_deadline, Instant::now(), u32::from(writes_profile));
		if let Err(error) =
			write_back_session(&control, harness, &profile, &session, deadline).await
		{
			eprintln!("session write-back failed: {error}");
			write_back_failed.push("session");
		}
	}
	if writes_profile
		&& let Err(error) =
			write_back_profile(&control, harness, &profile, is_auth, upload_deadline).await
	{
		// A sign-in exists to save the profile, so it fails with it.
		if is_auth {
			return Err(error);
		}
		eprintln!("profile write-back failed: {error}");
		write_back_failed.push("profile");
	}

	let complete = CompletePayload {
		reply: &reply,
		artifacts,
		artifacts_state,
		write_back_failed,
		exit_code: 0,
	};
	let status = control
		.post_json_with_retry("/complete", &complete, finish_deadline)
		.await?;
	if !status.is_success() {
		return Err(format!("complete commit failed with {status}").into());
	}
	Ok(())
}

async fn write_back_session(
	control: &ControlClient,
	harness: Harness,
	profile: &Path,
	session: &Path,
	deadline: Instant,
) -> Result<(), Box<dyn Error>> {
	stage_home_sessions(harness, profile, session)?;
	let packed = archive::pack_directory(session, SESSION_ARCHIVE_MAX_BYTES)?;
	control
		.upload_bytes("/session", packed, "application/gzip", deadline)
		.await
}

async fn write_back_profile(
	control: &ControlClient,
	harness: Harness,
	profile: &Path,
	is_auth: bool,
	deadline: Instant,
) -> Result<(), Box<dyn Error>> {
	remove_home_sessions(harness, profile)?;
	let packed = archive::pack_directory(profile, PROFILE_ARCHIVE_MAX_BYTES)?;
	let (status, conflict_body) = control
		.upload_profile_bytes(packed, !is_auth, deadline)
		.await?;
	if !is_auth
		&& status == StatusCode::CONFLICT
		&& let Some(code) = conflict_body
			.as_deref()
			.and_then(tolerated_prompt_profile_conflict)
	{
		// A newer credential generation or checkout lease superseded this
		// prompt job while it ran; keep the newer credentials and still
		// commit the job outputs.
		eprintln!("ignoring stale profile write-back conflict on prompt job: {code}");
	} else if !status.is_success() {
		return Err(format!("upload /profile failed with {status}").into());
	}
	Ok(())
}

async fn upload_changed_outputs(
	control: &ControlClient,
	work: &Path,
	inputs: &[Material],
	reply: &Reply,
	deadline: Instant,
) -> (Vec<Material>, &'static str) {
	let answered = matches!(
		reply.outcome,
		JobOutcome::Stopped { reason } if reason != aidash_acp::StopReason::Cancelled
	);
	let observed: Manifest = match files::scan_dir(work) {
		Ok(manifest) => manifest,
		Err(_) => return (Vec::new(), "not_collected"),
	};
	let changed: Vec<Material> = observed
		.files()
		.iter()
		.filter(|entry| {
			!inputs
				.iter()
				.any(|input| input.path == entry.path && input.digest == entry.digest)
		})
		.cloned()
		.collect();
	if changed.is_empty() {
		return (Vec::new(), "absent");
	}
	if !answered {
		return (Vec::new(), "not_collected");
	}
	let mut uploaded = Vec::with_capacity(changed.len());
	const SINGLE_OUTPUT_UPLOAD_MAX_BYTES: u64 = 64 << 20;
	const OUTPUT_CHUNK_BYTES: usize = 16 << 20;
	for entry in changed {
		if entry.size <= SINGLE_OUTPUT_UPLOAD_MAX_BYTES {
			let Ok(bytes) = files::read_verified(work, &entry.path, entry.size, &entry.digest)
			else {
				return (Vec::new(), "not_collected");
			};
			if control
				.upload_bytes(
					&format!("/outputs/{}", entry.id),
					bytes,
					"application/octet-stream",
					deadline,
				)
				.await
				.is_err()
			{
				return (Vec::new(), "not_collected");
			}
		} else {
			use sha2::{Digest as _, Sha256};
			use std::io::Read as _;
			let full_path = work.join(&entry.path);
			let Ok(link_meta) = fs::symlink_metadata(&full_path) else {
				return (Vec::new(), "not_collected");
			};
			if !aidash_runner_protocol::job::valid_path(&entry.path)
				|| !link_meta.file_type().is_file()
				|| link_meta.len() != entry.size
			{
				return (Vec::new(), "not_collected");
			}
			let Ok(mut file) = fs::File::open(&full_path) else {
				return (Vec::new(), "not_collected");
			};
			let Ok(meta) = file.metadata() else {
				return (Vec::new(), "not_collected");
			};
			if !meta.is_file() || meta.len() != entry.size {
				return (Vec::new(), "not_collected");
			}
			let mut buf = vec![0u8; OUTPUT_CHUNK_BYTES];
			let mut hasher = Sha256::new();
			let mut offset = 0u64;
			loop {
				let Ok(n) = file.read(&mut buf) else {
					return (Vec::new(), "not_collected");
				};
				if n == 0 {
					break;
				}
				hasher.update(&buf[..n]);
				if control
					.upload_bytes(
						&format!("/outputs/{}/chunks/{offset}", entry.id),
						buf[..n].to_vec(),
						"application/octet-stream",
						deadline,
					)
					.await
					.is_err()
				{
					return (Vec::new(), "not_collected");
				}
				offset += n as u64;
			}
			let actual_digest: String = hasher
				.finalize()
				.iter()
				.map(|byte| format!("{byte:02x}"))
				.collect();
			if offset != entry.size || actual_digest != entry.digest {
				return (Vec::new(), "not_collected");
			}
			let commit = json!({ "size": entry.size, "digest": entry.digest });
			let commit_path = format!("/outputs/{}/commit", entry.id);
			let status = match control
				.post_json_with_retry(&commit_path, &commit, deadline)
				.await
			{
				Ok(status) => status,
				Err(_) => return (Vec::new(), "not_collected"),
			};
			if !status.is_success() {
				return (Vec::new(), "not_collected");
			}
		}
		uploaded.push(entry);
	}
	(uploaded, "collected")
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpListener,
	};

	#[test]
	fn tolerated_prompt_profile_conflict_allows_only_stale_or_lease_held_codes() {
		assert_eq!(
			tolerated_prompt_profile_conflict(br#"{"error":"PROFILE_GENERATION_STALE"}"#),
			Some("PROFILE_GENERATION_STALE")
		);
		assert_eq!(
			tolerated_prompt_profile_conflict(br#"{"error":"PROFILE_CHECKOUT_LEASE_HELD"}"#),
			Some("PROFILE_CHECKOUT_LEASE_HELD")
		);
		assert_eq!(
			tolerated_prompt_profile_conflict(br#"{"error":"PROFILE_GENERATION_MISMATCH"}"#),
			None
		);
		assert_eq!(
			tolerated_prompt_profile_conflict(br#"{"code":"PROFILE_GENERATION_STALE"}"#),
			None
		);
		assert_eq!(tolerated_prompt_profile_conflict(b"not-json"), None);
		assert_eq!(tolerated_prompt_profile_conflict(b""), None);
	}

	async fn serve_once(status: &'static str, body: Vec<u8>) -> String {
		serve_sequence(vec![(status, body)]).await
	}

	#[tokio::test]
	async fn upload_profile_bytes_reads_bounded_conflict_body() {
		let base = serve_once(
			"409 Conflict",
			br#"{"error":"PROFILE_GENERATION_STALE"}"#.to_vec(),
		)
		.await;
		let client = ControlClient {
			client: Client::new(),
			base_url: base,
			token: "test-token".into(),
		};
		let (status, body) = client
			.upload_profile_bytes(
				b"gz".to_vec(),
				true,
				Instant::now() + Duration::from_secs(5),
			)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::CONFLICT);
		assert_eq!(
			body.as_deref().and_then(tolerated_prompt_profile_conflict),
			Some("PROFILE_GENERATION_STALE")
		);

		let mismatch_base = serve_once(
			"409 Conflict",
			br#"{"error":"PROFILE_GENERATION_MISMATCH"}"#.to_vec(),
		)
		.await;
		let mismatch_client = ControlClient {
			client: Client::new(),
			base_url: mismatch_base,
			token: "test-token".into(),
		};
		let (status, body) = mismatch_client
			.upload_profile_bytes(
				b"gz".to_vec(),
				true,
				Instant::now() + Duration::from_secs(5),
			)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::CONFLICT);
		assert_eq!(
			body.as_deref().and_then(tolerated_prompt_profile_conflict),
			None
		);

		let oversized_base = serve_once("409 Conflict", vec![b'x'; MAX_ERROR_BODY_BYTES + 1]).await;
		let oversized_client = ControlClient {
			client: Client::new(),
			base_url: oversized_base,
			token: "test-token".into(),
		};
		let (status, body) = oversized_client
			.upload_profile_bytes(
				b"gz".to_vec(),
				true,
				Instant::now() + Duration::from_secs(5),
			)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::CONFLICT);
		assert!(body.is_none());
	}

	async fn serve_sequence(responses: Vec<(&'static str, Vec<u8>)>) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move {
			for (status, body) in responses {
				let (mut stream, _) = listener.accept().await.unwrap();
				let mut buf = [0u8; 4096];
				let _ = stream.read(&mut buf).await;
				let header = format!(
					"HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
					body.len()
				);
				let _ = stream.write_all(header.as_bytes()).await;
				let _ = stream.write_all(&body).await;
			}
		});
		format!("http://{addr}")
	}

	#[tokio::test]
	async fn session_and_profile_transfers_retry_503_then_succeed() {
		let deadline = Instant::now() + Duration::from_secs(5);

		let dl_base = serve_sequence(vec![
			("503 Service Unavailable", b"busy".to_vec()),
			("200 OK", b"bundle-bytes".to_vec()),
		])
		.await;
		let dl_client = ControlClient {
			client: Client::new(),
			base_url: dl_base,
			token: "test-token".into(),
		};
		let downloaded = dl_client
			.download_optional("/session", 1024, deadline)
			.await
			.unwrap();
		assert_eq!(downloaded.as_deref(), Some(b"bundle-bytes".as_slice()));

		let ul_base = serve_sequence(vec![
			("503 Service Unavailable", b"busy".to_vec()),
			("200 OK", b"{}".to_vec()),
		])
		.await;
		let ul_client = ControlClient {
			client: Client::new(),
			base_url: ul_base,
			token: "test-token".into(),
		};
		ul_client
			.upload_bytes(
				"/session",
				b"session-gz".to_vec(),
				"application/gzip",
				deadline,
			)
			.await
			.unwrap();

		let prof_base = serve_sequence(vec![
			("503 Service Unavailable", b"busy".to_vec()),
			("200 OK", b"{\"saved\":true}".to_vec()),
		])
		.await;
		let prof_client = ControlClient {
			client: Client::new(),
			base_url: prof_base,
			token: "test-token".into(),
		};
		let (status, _) = prof_client
			.upload_profile_bytes(b"profile-gz".to_vec(), true, deadline)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::OK);
	}

	#[tokio::test]
	async fn upload_after_job_deadline_still_retries_503() {
		// Simulate a 10s job that started 12s ago (its job deadline already passed).
		let started_at = Instant::now() - Duration::from_secs(12);
		let finish_deadline = compute_finish_deadline(Instant::now(), started_at, 10);
		assert!(finish_deadline > Instant::now());
		assert!(
			finish_deadline <= started_at + Duration::from_secs(10 + POD_DEADLINE_MARGIN_SECONDS)
		);

		let base = serve_sequence(vec![
			("503 Service Unavailable", b"busy".to_vec()),
			("200 OK", b"{}".to_vec()),
		])
		.await;
		let client = ControlClient {
			client: Client::new(),
			base_url: base,
			token: "test-token".into(),
		};
		client
			.upload_bytes(
				"/session",
				b"late-session-gz".to_vec(),
				"application/gzip",
				finish_deadline,
			)
			.await
			.unwrap();
	}

	async fn serve_steps(steps: Vec<Option<(&'static str, Vec<u8>)>>) -> (String, Arc<AtomicU64>) {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let hits = Arc::new(AtomicU64::new(0));
		let server_hits = hits.clone();
		tokio::spawn(async move {
			for step in steps {
				let Ok((mut stream, _)) = listener.accept().await else {
					break;
				};
				server_hits.fetch_add(1, Ordering::AcqRel);
				let mut buf = [0u8; 4096];
				let _ = stream.read(&mut buf).await;
				let Some((status, body)) = step else {
					// Drop the connection before sending any HTTP response.
					drop(stream);
					continue;
				};
				let header = format!(
					"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
					body.len()
				);
				let _ = stream.write_all(header.as_bytes()).await;
				let _ = stream.write_all(&body).await;
			}
		});
		(format!("http://{addr}"), hits)
	}

	#[test]
	fn outputs_leave_time_for_the_write_backs_that_follow() {
		let now = Instant::now();
		let left = |total, later| {
			deadline_before_write_backs(now + Duration::from_secs(total), now, later)
				.duration_since(now)
				.as_secs()
		};
		assert_eq!(left(90, 2), 60);
		assert_eq!(left(90, 1), 75);
		assert_eq!(left(90, 0), 90);
		assert_eq!(left(20, 2), 10);
		assert_eq!(left(0, 2), 0);
	}

	#[test]
	fn upload_deadline_reserves_slice_for_complete() {
		let now = Instant::now();
		let full = now + Duration::from_secs(120);
		assert_eq!(
			upload_deadline_for_finish(full, now).duration_since(now),
			Duration::from_secs(90)
		);
		let tight = now + Duration::from_secs(20);
		assert_eq!(
			upload_deadline_for_finish(tight, now).duration_since(now),
			Duration::from_secs(10)
		);
	}

	#[tokio::test]
	async fn complete_retries_503_and_dropped_connection_and_succeeds() {
		let (base, hits) = serve_steps(vec![
			Some(("503 Service Unavailable", b"busy".to_vec())),
			None,
			Some(("200 OK", br#"{"committed":true}"#.to_vec())),
		])
		.await;
		let client = ControlClient {
			client: Client::new(),
			base_url: base,
			token: "test-token".into(),
		};
		let status = client
			.post_json_with_retry(
				"/complete",
				&json!({ "reply": {}, "artifacts_state": "absent", "exit_code": 0 }),
				Instant::now() + Duration::from_secs(5),
			)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::OK);
		assert_eq!(hits.load(Ordering::Acquire), 3);
	}

	#[tokio::test]
	async fn complete_stops_at_deadline_and_does_not_retry_4xx() {
		let (base_4xx, hits_4xx) = serve_steps(vec![
			Some(("400 Bad Request", b"bad".to_vec())),
			Some(("200 OK", br#"{"committed":true}"#.to_vec())),
		])
		.await;
		let client_4xx = ControlClient {
			client: Client::new(),
			base_url: base_4xx,
			token: "test-token".into(),
		};
		let status = client_4xx
			.post_json_with_retry(
				"/complete",
				&json!({ "reply": {}, "artifacts_state": "absent", "exit_code": 0 }),
				Instant::now() + Duration::from_secs(5),
			)
			.await
			.unwrap();
		assert_eq!(status, StatusCode::BAD_REQUEST);
		assert_eq!(hits_4xx.load(Ordering::Acquire), 1);

		let (base_drop, hits_drop) = serve_steps(vec![None; 10]).await;
		let client_drop = ControlClient {
			client: Client::new(),
			base_url: base_drop,
			token: "test-token".into(),
		};
		let started = Instant::now();
		let res = client_drop
			.post_json_with_retry(
				"/complete",
				&json!({ "reply": {}, "artifacts_state": "absent", "exit_code": 0 }),
				started + Duration::from_millis(500),
			)
			.await;
		assert!(res.is_err());
		assert!(started.elapsed() < Duration::from_secs(2));
		assert!(hits_drop.load(Ordering::Acquire) >= 1);
	}

	#[tokio::test]
	async fn advertised_session_or_profile_missing_fails_explicitly() {
		for (suffix, status) in [
			("/session", "204 No Content"),
			("/profile", "404 Not Found"),
		] {
			let (base, hits) = serve_steps(vec![Some((status, Vec::new()))]).await;
			let client = ControlClient {
				client: Client::new(),
				base_url: base,
				token: "test-token".into(),
			};
			let err = client
				.fetch_advertised_bundle(
					suffix,
					SESSION_ARCHIVE_MAX_BYTES,
					Instant::now() + Duration::from_secs(5),
				)
				.await
				.expect_err("missing advertised bundle must fail");
			assert!(
				err.to_string().contains(suffix),
				"unexpected error for {suffix}: {err}"
			);
			assert_eq!(hits.load(Ordering::Acquire), 1);
		}
	}

	#[test]
	fn slow_staging_preserves_agent_and_finish_budgets_inside_pod_deadline() {
		let started_at = Instant::now();
		let runner_pod_margin = Duration::from_secs(450);
		for (timeout_seconds, staging_elapsed) in [(600, 200), (600, 300), (10, 300)] {
			assert!(Duration::from_secs(staging_elapsed) <= STARTUP_STAGING_BUDGET);
			let agent_end = started_at + Duration::from_secs(staging_elapsed + timeout_seconds);
			let finish_deadline = compute_finish_deadline(agent_end, started_at, timeout_seconds);
			assert_eq!(
				finish_deadline.duration_since(agent_end),
				FINISH_UPLOAD_GRACE,
				"timeout={timeout_seconds} staging={staging_elapsed}"
			);
			let runner_deadline =
				started_at + Duration::from_secs(timeout_seconds) + runner_pod_margin;
			assert!(
				runner_deadline.duration_since(finish_deadline) >= Duration::from_secs(30),
				"timeout={timeout_seconds} staging={staging_elapsed}"
			);
		}
	}
}
