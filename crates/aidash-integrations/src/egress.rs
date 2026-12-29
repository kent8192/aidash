//! Internal HTTP streaming adapter. The dashboard framework buffers incoming
//! bodies, so this listener uses Hyper directly; it has no public API routes.
use aidash_application::egress::{
	Admission, Direction, EgressScopes, ExternalAdmission, Meter, RequestTimes, ScopeSettings,
	ServiceRefusal,
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{Request, Response, StatusCode, body::Frame, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use secrecy::ExposeSecret;
use sha2::{Digest, Sha256};
use std::{
	convert::Infallible,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::watch};
use url::Url;

pub mod attachment;
mod dispatch;
mod revocations;
use dispatch::live_scope;
pub use dispatch::{
	ExternalAgentAuthority, ExternalAgentGatewayAdmission, ServiceArguments, ServiceDispatch,
	ServiceRequest, UploadChunk,
};
use revocations::Revocation;
pub use revocations::Revocations;
type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, BoxError>;
const IDLE: Duration = Duration::from_secs(30);
const BROKER_ERROR: &str = "x-aidash-broker-error";
const SECRET_CALL: &str = "x-aidash-secret-call";
/// Body bytes are debited in batches. Each debit is a PostgreSQL transaction
/// that rechecks the operation and locks its budget rows and request record,
/// so debiting every chunk held a stream to a few dozen KB/s (#683). At 1 MiB a
/// 1 GiB budget takes at most 1,024 debits per direction, while a stream can
/// exceed its budget by at most one batch plus one chunk before the debit that
/// reaches the limit stops it.
pub const BATCH_BYTES: u64 = 1024 * 1024;
/// How long a failed or interrupted stream may take to debit its remainder.
const FLUSH_GRACE: Duration = Duration::from_secs(5);
/// How long a finished request keeps trying to settle its last debit and its
/// record in the background, which outlasts a storage stall of about a minute.
/// A record that is still not settled when this runs out, or when the process
/// stops, keeps status 0: its outcome is unknown.
const SETTLE_BUDGET: Duration = Duration::from_secs(60);
/// One settling attempt. Longer than the database pool's 10 s acquire timeout,
/// so that a stalled attempt reports the pool's error instead of this timeout.
const SETTLE_ATTEMPT: Duration = Duration::from_secs(15);
const SETTLE_MAX_DELAY: Duration = Duration::from_secs(15);
/// How long a response waits for its request record to be written before it ends
/// anyway. The write goes on in a task of its own, so a stalled store never holds
/// a client and a client that disconnects never loses the record.
const RECORD_WAIT: Duration = Duration::from_secs(1);
/// The record's error when the final debit ran out of retries: the bytes it held
/// are not in the request's counts or the budgets.
const DEBIT_ABANDONED: &str = "egress_debit_abandoned";
/// The record's error for a body that stopped before its end, unless something
/// said why: a client that went away, or a response cut short.
const STREAM_INTERRUPTED: &str = "stream_interrupted";
/// How often counts of connections that ended before they held a Host
/// connection limit are written (#845).
const TALLY_INTERVAL: Duration = Duration::from_secs(60);
/// How much of a request body may be discarded after the answer, and for how
/// long. These bytes never leave the gateway, so they are not charged.
const LINGER_BYTES: u64 = 8 * 1024 * 1024;
const LINGER_TIME: Duration = Duration::from_secs(5);

fn millis(elapsed: Duration) -> u64 {
	elapsed.as_millis().min(u64::MAX as u128) as u64
}

fn failure(status: StatusCode, code: &'static str) -> Response<Body> {
	Response::builder()
		.status(status)
		.header("content-type", "application/json")
		.header("cache-control", "no-store")
		.body(
			Full::new(Bytes::from(format!("{{\"error\":\"{code}\"}}")))
				.map_err(|never| match never {})
				.boxed_unsync(),
		)
		.unwrap()
}
/// Refuses a request before its record exists, so that the count is all that
/// is left of it.
fn refuse(status: StatusCode, code: &'static str) -> Response<Body> {
	metrics::counter!("aidash_egress_refused_total", "reason" => code).increment(1);
	failure(status, code)
}

/// An error and its sources on one line. Reqwest's own message only says that
/// a request failed; the reason is further down.
fn causes(error: &dyn std::error::Error) -> String {
	let mut text = error.to_string();
	let mut source = error.source();
	while let Some(next) = source {
		text.push_str(": ");
		text.push_str(&next.to_string());
		source = next.source();
	}
	text
}

/// What a request carried, taken back out of an error's text. Something too short
/// to hold a credential is left alone: an empty or one-letter path would
/// replace every matching letter and hide the very cause being logged.
fn without(text: String, carried: &str, placeholder: &str) -> String {
	const SHORTEST: usize = 4;
	if carried.len() < SHORTEST {
		return text;
	}
	text.replace(carried, placeholder)
}

/// External URLs can contain credentials; never keep them in a log line.
fn upstream_cause(error: reqwest::Error) -> String {
	causes(&error.without_url())
}

/// A request's name in logs. The token, path, query and header values stay out.
pub(crate) struct Label {
	pub(crate) service: String,
	pub(crate) method: String,
}

fn settle_failure(stage: &'static str, outcome: &'static str) {
	metrics::counter!("aidash_egress_settle_failures_total", "stage" => stage, "outcome" => outcome)
		.increment(1);
}

/// The time left to settle one request, and the wait between its attempts.
pub(crate) struct Settling {
	give_up: tokio::time::Instant,
	delay: Duration,
}
impl Settling {
	pub(crate) fn new() -> Self {
		Self {
			give_up: tokio::time::Instant::now() + SETTLE_BUDGET,
			delay: Duration::from_secs(1),
		}
	}

	/// Waits for the next attempt, or returns false when the time is up.
	async fn wait(&mut self) -> bool {
		let left = self
			.give_up
			.saturating_duration_since(tokio::time::Instant::now());
		if left.is_zero() {
			return false;
		}
		tokio::time::sleep(self.delay.min(left)).await;
		self.delay = (self.delay * 2).min(SETTLE_MAX_DELAY);
		true
	}
}

/// How settling one debit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
	Charged,
	/// A decision. The bytes are committed (see [`Meter::charge`]).
	Refused(Refusal),
	/// The store stayed unavailable until the retry budget ran out, so the bytes
	/// are not charged.
	Abandoned,
}

/// Charges bytes that have already crossed the gateway. A refusal has committed
/// them (see [`Meter::charge`]) and is returned; anything else has not, so it is
/// tried again.
pub(crate) async fn charge_settling(
	meter: &dyn Meter,
	label: &Label,
	direction: Direction,
	bytes: u64,
	cumulative: u64,
	settling: &mut Settling,
) -> Settled {
	let bytes = bytes.min(usize::MAX as u64) as usize;
	loop {
		let cause = match tokio::time::timeout(
			SETTLE_ATTEMPT,
			meter.charge_cumulative(direction, bytes, cumulative),
		)
		.await
		{
			Ok(Ok(())) => return Settled::Charged,
			Ok(Err(error)) => {
				let refusal = Refusal::of(&error);
				if !refusal.temporary() {
					return Settled::Refused(refusal);
				}
				error.to_string()
			}
			Err(_) => "attempt timed out".to_owned(),
		};
		if !settling.wait().await {
			settle_failure("debit", "abandoned");
			tracing::error!(
				service = %label.service,
				method = %label.method,
				bytes,
				%cause,
				"Egress debit abandoned; these bytes are not charged"
			);
			return Settled::Abandoned;
		}
		settle_failure("debit", "retried");
		tracing::debug!(service = %label.service, %cause, "Egress debit failed; retrying");
	}
}

pub(crate) async fn record_settling(
	meter: &dyn Meter,
	label: &Label,
	status: u16,
	times: RequestTimes,
	error: Option<&str>,
	settling: &mut Settling,
) {
	loop {
		let cause =
			match tokio::time::timeout(SETTLE_ATTEMPT, meter.finish(status, times, error)).await {
				Ok(Ok(())) => return,
				Ok(Err(error)) => error.to_string(),
				Err(_) => "attempt timed out".to_owned(),
			};
		if !settling.wait().await {
			settle_failure("record", "abandoned");
			tracing::error!(
				service = %label.service,
				method = %label.method,
				status,
				%cause,
				"Egress request record abandoned; it keeps status 0"
			);
			return;
		}
		settle_failure("record", "retried");
		tracing::debug!(service = %label.service, %cause, "Egress record failed; retrying");
	}
}

fn upstream_failed(label: &Label, cause: &str) {
	tracing::warn!(
		service = %label.service,
		method = %label.method,
		%cause,
		"Egress upstream failed"
	);
}

fn reconnect(resource: &str) -> Response<Body> {
	let body = serde_json::json!({"error":"connection_required","resource":resource,"hint":aidash_domain::oauth_connections::reconnect(resource)});
	Response::builder()
		.status(StatusCode::FAILED_DEPENDENCY)
		.header("content-type", "application/json")
		.header("cache-control", "no-store")
		.body(
			Full::new(Bytes::from(body.to_string()))
				.map_err(|never| match never {})
				.boxed_unsync(),
		)
		.unwrap()
}

fn broker_failure(code: &str) -> (StatusCode, &'static str) {
	match code {
		"secret_unavailable" => (StatusCode::FAILED_DEPENDENCY, "secret_unavailable"),
		"secret_destination_refused" => (StatusCode::FORBIDDEN, "secret_destination_refused"),
		"rate_limited" => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
		"upstream_unreachable" => (StatusCode::BAD_GATEWAY, "upstream_unreachable"),
		"broker_rejected" => (StatusCode::BAD_GATEWAY, "broker_rejected"),
		_ => (StatusCode::SERVICE_UNAVAILABLE, "broker_unavailable"),
	}
}
/// Whether a broker-owned error is a failure to reach the service, or of the
/// broker itself, rather than a decision about the Workspace's request.
fn broker_reports_failure(code: &str) -> bool {
	matches!(
		code,
		"upstream_unreachable" | "broker_rejected" | "broker_unavailable"
	)
}
/// The request's path under the service base's directory, appended to the broker's
/// `/v1/forward` base. The broker joins it to the signed prefix in turn.
pub fn broker_url(
	route: &aidash_application::workspace_secrets::SecretRoute,
	service: &Url,
	base: &Url,
) -> Result<Url, BoxError> {
	// The broker signs the base path's directory, so an endpoint-style base
	// such as `/invoke` forwards `invoke` exactly rather than `invoke/`.
	let prefix = aidash_application::workspace_secrets::path_directory(base.path());
	let relative = service
		.path()
		.strip_prefix(prefix)
		.ok_or_else(|| io_error("invalid_egress_path"))?;
	let mut target = route.base.as_str().trim_end_matches('/').to_owned();
	if !relative.is_empty() {
		target.push('/');
		target.push_str(relative);
	}
	if let Some(query) = service.query() {
		target.push('?');
		target.push_str(query);
	}
	Url::parse(&target).map_err(Into::into)
}
fn io_error(code: &'static str) -> BoxError {
	std::io::Error::other(code).into()
}

/// Why a debit stopped a stream. The request record and the client see the
/// same code, so an expired operation is never reported as an exhausted budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
	pub(crate) status: StatusCode,
	pub(crate) code: &'static str,
}
impl Refusal {
	const LIMIT: Self = Self {
		status: StatusCode::TOO_MANY_REQUESTS,
		code: aidash_domain::egress::LIMIT_EXCEEDED,
	};
	const EXPIRED: Self = Self {
		status: StatusCode::FORBIDDEN,
		code: aidash_domain::egress::OPERATION_EXPIRED,
	};
	const INACTIVE: Self = Self {
		status: StatusCode::FORBIDDEN,
		code: aidash_domain::egress::OPERATION_INACTIVE,
	};
	const FORBIDDEN: Self = Self {
		status: StatusCode::FORBIDDEN,
		code: "egress_forbidden",
	};
	const UNAVAILABLE: Self = Self {
		status: StatusCode::SERVICE_UNAVAILABLE,
		code: aidash_domain::egress::UNAVAILABLE,
	};

	fn of(error: &aidash_application::Error) -> Self {
		use aidash_application::egress::DebitRefusal;
		match DebitRefusal::of(error) {
			Some(DebitRefusal::Limit) => Self::LIMIT,
			Some(DebitRefusal::Expired) => Self::EXPIRED,
			Some(DebitRefusal::Inactive) => Self::INACTIVE,
			Some(DebitRefusal::ScopeBudget) => Self {
				status: StatusCode::TOO_MANY_REQUESTS,
				code: "egress_budget_exhausted",
			},
			Some(DebitRefusal::Forbidden) => Self::FORBIDDEN,
			None => Self::UNAVAILABLE,
		}
	}

	fn response(self) -> Response<Body> {
		failure(self.status, self.code)
	}

	/// Not a decision about this request: the store could not be asked.
	fn temporary(self) -> bool {
		self.code == aidash_domain::egress::UNAVAILABLE
	}
}

/// Body bytes streamed but not yet debited, per direction. A flush takes the
/// whole pending count, so every byte is debited exactly once; dropping the
/// last handle debits whatever an abandoned stream left.
struct Debits {
	meter: Arc<dyn Meter>,
	label: Arc<Label>,
	sent: AtomicU64,
	received: AtomicU64,
	/// Bytes whose debit failed without committing. They are charged again only
	/// when the last handle drops, because the stream they came from has already
	/// failed and must not wait on the store a second time.
	failed_sent: AtomicU64,
	failed_received: AtomicU64,
	/// Every request body byte handed on so far, debited or not.
	total_sent: AtomicU64,
	/// Every response body byte handed on so far, debited or not.
	handed: AtomicU64,
	/// The upload's refusal. Reqwest reports a failed request body only as a
	/// failed request, so the response path reads the real cause here.
	refused: OnceLock<Refusal>,
	/// Why the stream was cut off. The body stream owns [`Completion`], so the
	/// bridge that drops the stream on a stop sets this first; the record then
	/// names the stop instead of a client that went away. The first cause wins.
	interrupted: OnceLock<&'static str>,
}
impl Debits {
	fn new(meter: Arc<dyn Meter>, label: Label) -> Self {
		Self {
			meter,
			label: Arc::new(label),
			sent: AtomicU64::new(0),
			received: AtomicU64::new(0),
			failed_sent: AtomicU64::new(0),
			failed_received: AtomicU64::new(0),
			total_sent: AtomicU64::new(0),
			handed: AtomicU64::new(0),
			refused: OnceLock::new(),
			interrupted: OnceLock::new(),
		}
	}

	fn pending(&self, direction: Direction) -> &AtomicU64 {
		match direction {
			Direction::Sent => &self.sent,
			Direction::Received => &self.received,
		}
	}

	/// Takes every byte of `direction` that is still owed, including what a
	/// failed debit kept.
	fn take(&self, direction: Direction) -> u64 {
		let failed = match direction {
			Direction::Sent => &self.failed_sent,
			Direction::Received => &self.failed_received,
		};
		self.pending(direction).swap(0, Ordering::Relaxed) + failed.swap(0, Ordering::Relaxed)
	}

	fn keep_failed(&self, direction: Direction, bytes: u64) {
		match direction {
			Direction::Sent => &self.failed_sent,
			Direction::Received => &self.failed_received,
		}
		.fetch_add(bytes, Ordering::Relaxed);
	}

	/// Counts bytes before they are handed on, so a stream dropped while it
	/// waits to be polled again still debits them.
	fn count(&self, direction: Direction, bytes: usize) {
		self.pending(direction)
			.fetch_add(bytes as u64, Ordering::Relaxed);
		match direction {
			Direction::Sent => &self.total_sent,
			Direction::Received => &self.handed,
		}
		.fetch_add(bytes as u64, Ordering::Relaxed);
	}

	fn cumulative(&self, direction: Direction) -> u64 {
		match direction {
			Direction::Sent => &self.total_sent,
			Direction::Received => &self.handed,
		}
		.load(Ordering::Relaxed)
	}

	/// Debits the pending bytes once a whole batch has accumulated.
	async fn flush_due(
		&self,
		direction: Direction,
		deadline: tokio::time::Instant,
	) -> Result<(), Refusal> {
		if self.pending(direction).load(Ordering::Relaxed) < BATCH_BYTES {
			return Ok(());
		}
		self.flush(direction, deadline).await
	}

	async fn flush(
		&self,
		direction: Direction,
		deadline: tokio::time::Instant,
	) -> Result<(), Refusal> {
		let bytes = self.pending(direction).swap(0, Ordering::Relaxed);
		if bytes == 0 {
			return Ok(());
		}
		let amount = usize::try_from(bytes).map_err(|_| Refusal::LIMIT)?;
		match tokio::time::timeout_at(
			deadline,
			self.meter
				.charge_cumulative(direction, amount, self.cumulative(direction)),
		)
		.await
		{
			Ok(Ok(())) => Ok(()),
			Ok(Err(error)) => {
				let refusal = Refusal::of(&error);
				if refusal.temporary() {
					self.keep_failed(direction, bytes);
					settle_failure("debit", "retried");
					tracing::error!(
						service = %self.label.service,
						method = %self.label.method,
						cause = %error,
						"Egress debit failed; its bytes are kept to be charged again"
					);
				}
				Err(refusal)
			}
			Err(_) => {
				// The cancelled charge did not commit either.
				self.keep_failed(direction, bytes);
				Err(Refusal::EXPIRED)
			}
		}
	}
}
impl Drop for Debits {
	fn drop(&mut self) {
		let sent = *self.sent.get_mut() + *self.failed_sent.get_mut();
		let sent_target = *self.total_sent.get_mut();
		let received_target = *self.handed.get_mut();
		let received = *self.received.get_mut() + *self.failed_received.get_mut();
		if sent == 0 && received == 0 {
			return;
		}
		let Ok(runtime) = tokio::runtime::Handle::try_current() else {
			return;
		};
		let meter = self.meter.clone();
		let label = self.label.clone();
		runtime.spawn(async move {
			let mut settling = Settling::new();
			for (direction, bytes, cumulative) in [
				(Direction::Sent, sent, sent_target),
				(Direction::Received, received, received_target),
			] {
				if bytes > 0 {
					charge_settling(&*meter, &label, direction, bytes, cumulative, &mut settling)
						.await;
				}
			}
		});
	}
}

/// Each stream, including a partially consumed one, debits its remaining
/// bytes and then completes its audit record.
struct Completion {
	debits: Arc<Debits>,
	started: Instant,
	deadline: tokio::time::Instant,
	status: u16,
	/// The `Content-Length` the client was promised, if any.
	expected: Option<u64>,
	finished: bool,
	admission_ms: u64,
	/// How long [`Completion::settle`] took, once it has run.
	settle_ms: u64,
	monitor: tokio::task::JoinHandle<()>,
}
#[derive(Clone)]
struct Active {
	checked: watch::Receiver<Option<Refusal>>,
	revocation: Revocation,
}

async fn stopped(active: &mut Active) -> Refusal {
	// allow-same-task-mux: local event and authority monitor watches only
	tokio::select! {
		biased;
		_ = active.revocation.cancelled() => Refusal::FORBIDDEN,
		checked = active.checked.wait_for(Option::is_some) => checked.ok().and_then(|value| *value).unwrap_or(Refusal::UNAVAILABLE),
	}
}
impl Completion {
	async fn fail(
		&mut self,
		status: StatusCode,
		error: &'static str,
		message: &'static str,
	) -> Response<Body> {
		self.status = status.as_u16();
		self.finish(Some(error)).await;
		failure(status, message)
	}

	fn interrupted(&mut self, code: &'static str) {
		let _ = self.debits.interrupted.set(code);
	}
	/// Debits what both directions still hold. A stream that ended cleanly
	/// must do so within the operation deadline; a failed one gets a short
	/// grace so the bytes it did stream still count. A decision is returned in
	/// preference to a store that could not be asked.
	async fn settle(&mut self, error: Option<&str>) -> Option<Refusal> {
		let settling = tokio::time::Instant::now();
		let deadline = match error {
			None => self.deadline,
			Some(_) => self.deadline.max(tokio::time::Instant::now() + FLUSH_GRACE),
		};
		let sent = self.debits.flush(Direction::Sent, deadline).await;
		let received = self.debits.flush(Direction::Received, deadline).await;
		self.settle_ms = millis(settling.elapsed());
		let failures = [sent.err(), received.err()];
		failures
			.iter()
			.flatten()
			.find(|refusal| !refusal.temporary())
			.or(failures.iter().flatten().next())
			.copied()
	}

	/// Debits the remainder of a response that ended cleanly. Only a decision
	/// stops a response that is already on its way: when the store cannot be
	/// asked, the response ends and its bytes are charged, and its record
	/// written, in the background (#711).
	async fn settle_final(&mut self) -> Option<Refusal> {
		let ended = tokio::time::Instant::now();
		let duration_ms = millis(self.started.elapsed());
		match self.settle(None).await {
			Some(refusal) if refusal.temporary() => {
				self.settle_later(ended, duration_ms, true);
				None
			}
			refusal => refusal,
		}
	}

	/// Writes the request record in a task of its own, so that a client that
	/// disconnects cannot lose it. The response waits for the first attempt only
	/// briefly: the store may be stalled.
	async fn close(&mut self, error: Option<&str>) {
		if self.finished {
			return;
		}
		self.finished = true;
		let times = RequestTimes {
			duration_ms: millis(self.started.elapsed()),
			admission_ms: self.admission_ms,
			settle_ms: self.settle_ms,
		};
		let debits = self.debits.clone();
		let status = self.status;
		let error = error.map(str::to_owned);
		let writing = tokio::spawn(async move {
			let mut settling = Settling::new();
			record_settling(
				&*debits.meter,
				&debits.label,
				status,
				times,
				error.as_deref(),
				&mut settling,
			)
			.await;
		});
		let _ = tokio::time::timeout(RECORD_WAIT, writing).await;
	}

	/// Debits the remainder and completes the record. The stream's own failure
	/// stays the recorded outcome; a refused final debit is recorded, and
	/// returned, only for a stream that otherwise ended cleanly.
	async fn finish(&mut self, error: Option<&str>) -> Option<Refusal> {
		if self.finished {
			return None;
		}
		let refusal = match error {
			None => self.settle_final().await,
			Some(_) => self.settle(error).await,
		};
		if self.finished {
			// The final debit was left to the background.
			return None;
		}
		self.close(error.or(refusal.map(|refusal| refusal.code)))
			.await;
		refusal
	}

	/// Hands what is left to a task of its own: the debit, retried while the
	/// process lives, and then the record. `ended` is when the response ended
	/// and `complete` whether its body reached its end; hyper stops polling a
	/// body once it has written `Content-Length` bytes, so a complete response
	/// with a known length is dropped rather than finished. Complete means
	/// handed to Hyper: the client may still disconnect before it reads the
	/// rest, and a refused final debit can no longer stop it.
	fn settle_later(&mut self, ended: tokio::time::Instant, duration_ms: u64, complete: bool) {
		self.finished = true;
		let debits = self.debits.clone();
		let status = self.status;
		let admission_ms = self.admission_ms;
		let interrupted_error = self
			.debits
			.interrupted
			.get()
			.copied()
			.unwrap_or(STREAM_INTERRUPTED);
		tokio::spawn(async move {
			let mut settling = Settling::new();
			let mut refused = None;
			let mut abandoned = false;
			for direction in [Direction::Sent, Direction::Received] {
				let bytes = debits.take(direction);
				if bytes > 0 {
					match charge_settling(
						&*debits.meter,
						&debits.label,
						direction,
						bytes,
						debits.cumulative(direction),
						&mut settling,
					)
					.await
					{
						Settled::Charged => {}
						Settled::Refused(refusal) => refused = refused.or(Some(refusal)),
						Settled::Abandoned => abandoned = true,
					}
				}
			}
			// A body that did not reach its end stays interrupted; otherwise a
			// decision wins over a debit that was given up.
			let error = if !complete {
				Some(interrupted_error)
			} else if let Some(refusal) = refused {
				Some(refusal.code)
			} else if abandoned {
				Some(DEBIT_ABANDONED)
			} else {
				None
			};
			let times = RequestTimes {
				duration_ms,
				admission_ms,
				settle_ms: millis(ended.elapsed()),
			};
			record_settling(
				&*debits.meter,
				&debits.label,
				status,
				times,
				error,
				&mut settling,
			)
			.await;
		});
	}
}
impl Drop for Completion {
	fn drop(&mut self) {
		self.monitor.abort();
		if !self.finished {
			let handed = self.debits.handed.load(Ordering::Relaxed);
			let complete = self.expected.is_some_and(|expected| handed >= expected);
			self.settle_later(
				tokio::time::Instant::now(),
				millis(self.started.elapsed()),
				complete,
			);
		}
	}
}

/// Fails a socket write that makes no progress for the configured interval.
struct WriteDeadline<S> {
	inner: S,
	timeout: Duration,
	blocked: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}
impl<S> WriteDeadline<S> {
	fn new(inner: S, timeout: Duration) -> Self {
		Self {
			inner,
			timeout,
			blocked: None,
		}
	}
	fn pending(
		&mut self,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<usize>> {
		use std::future::Future;
		let timer = self
			.blocked
			.get_or_insert_with(|| Box::pin(tokio::time::sleep(self.timeout)));
		if timer.as_mut().poll(cx).is_ready() {
			std::task::Poll::Ready(Err(std::io::Error::new(
				std::io::ErrorKind::TimedOut,
				"egress_write_timeout",
			)))
		} else {
			std::task::Poll::Pending
		}
	}
}
impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WriteDeadline<S> {
	fn poll_read(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &mut tokio::io::ReadBuf<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
	}
}
impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WriteDeadline<S> {
	fn poll_write(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &[u8],
	) -> std::task::Poll<std::io::Result<usize>> {
		match std::pin::Pin::new(&mut self.inner).poll_write(cx, buf) {
			std::task::Poll::Ready(result) => {
				self.blocked = None;
				std::task::Poll::Ready(result)
			}
			std::task::Poll::Pending => self.pending(cx),
		}
	}
	fn poll_flush(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		match std::pin::Pin::new(&mut self.inner).poll_flush(cx) {
			std::task::Poll::Ready(result) => {
				self.blocked = None;
				std::task::Poll::Ready(result)
			}
			std::task::Poll::Pending => self.pending(cx).map(|result| result.map(|_| ())),
		}
	}
	fn poll_shutdown(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		match std::pin::Pin::new(&mut self.inner).poll_shutdown(cx) {
			std::task::Poll::Ready(result) => {
				self.blocked = None;
				std::task::Poll::Ready(result)
			}
			std::task::Poll::Pending => self.pending(cx).map(|result| result.map(|_| ())),
		}
	}
}

/// Marks a connection whose request carries a body the gateway may leave unread.
/// `CONNECT` is excluded because an upgraded tunnel half-closes through the same
/// socket and must keep reading what the other side sends.
#[derive(Clone, Default)]
struct UnreadBody(
	Arc<std::sync::atomic::AtomicBool>,
	Arc<std::sync::Mutex<progress::Progress>>,
);
impl UnreadBody {
	fn note<B: hyper::body::Body>(&self, request: &Request<B>) {
		let has_body =
			request.method() != hyper::Method::CONNECT && !request.body().is_end_stream();
		self.0.store(has_body, Ordering::Relaxed);
		let mut progress = self.1.lock().unwrap();
		if request.method() == hyper::Method::CONNECT {
			progress.disable();
		} else {
			progress.note(request.body().size_hint().exact(), has_body);
		}
	}
	fn read(&self, bytes: &[u8]) {
		self.1.lock().unwrap().read(bytes);
	}
	fn incomplete(&self) -> bool {
		self.1.lock().unwrap().incomplete()
	}
}

/// Closes a connection as RFC 9112 section 9.6 asks. Closing a socket with unread
/// data resets it, which can destroy the answer on its way to the client, so the
/// sending side closes first and what the client still sends is discarded up to
/// a limit. A client past the limit may see a reset instead of the answer, and
/// the limit is counted. Whether the reason survives depends on the request: one
/// refused after admission is in its request record, while one refused before it
/// exists, or for want of a connection slot, is only counted.
struct LingeringClose<S> {
	inner: S,
	unread: UnreadBody,
	bytes_left: u64,
	linger: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
	closed: bool,
	/// Told once the answer has been written and the sending side is closed.
	tunnel: Option<Arc<std::sync::Mutex<Option<Arc<proxy::TunnelPermit>>>>>,
}
impl<S> LingeringClose<S> {
	fn new(inner: S, unread: UnreadBody) -> Self {
		Self {
			inner,
			unread,
			bytes_left: LINGER_BYTES,
			linger: None,
			closed: false,
			tunnel: None,
		}
	}

	fn releasing_tunnel(
		mut self,
		tunnel: Arc<std::sync::Mutex<Option<Arc<proxy::TunnelPermit>>>>,
	) -> Self {
		self.tunnel = Some(tunnel);
		self
	}
}
impl<S: tokio::io::AsyncRead + Unpin> LingeringClose<S> {
	/// Discards until the client closes or a limit is reached.
	fn poll_discard(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
		use std::future::Future;
		use std::task::Poll;
		let timer = self
			.linger
			.get_or_insert_with(|| Box::pin(tokio::time::sleep(LINGER_TIME)));
		if timer.as_mut().poll(cx).is_ready() {
			// Count an upload cut off while its body is still incomplete.
			if self.bytes_left < LINGER_BYTES && self.unread.incomplete() {
				metrics::counter!("aidash_egress_linger_limit_total", "limit" => "time")
					.increment(1);
			}
			return Poll::Ready(());
		}
		let mut scratch = [0; 16 * 1024];
		loop {
			let mut buffer = tokio::io::ReadBuf::new(&mut scratch);
			match std::pin::Pin::new(&mut self.inner).poll_read(cx, &mut buffer) {
				Poll::Pending => return Poll::Pending,
				Poll::Ready(Err(_)) => return Poll::Ready(()),
				Poll::Ready(Ok(())) if buffer.filled().is_empty() => return Poll::Ready(()),
				Poll::Ready(Ok(())) => {
					self.unread.read(buffer.filled());
					self.bytes_left = self.bytes_left.saturating_sub(buffer.filled().len() as u64);
					if self.bytes_left == 0 {
						metrics::counter!("aidash_egress_linger_limit_total", "limit" => "bytes")
							.increment(1);
						return Poll::Ready(());
					}
				}
			}
		}
	}
}
impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for LingeringClose<S> {
	fn poll_read(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &mut tokio::io::ReadBuf<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		let before = buf.filled().len();
		let result = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
		if matches!(result, std::task::Poll::Ready(Ok(()))) {
			self.unread.read(&buf.filled()[before..]);
		}
		result
	}
}
impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite
	for LingeringClose<S>
{
	fn poll_write(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &[u8],
	) -> std::task::Poll<std::io::Result<usize>> {
		std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
	}
	fn poll_flush(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::pin::Pin::new(&mut self.inner).poll_flush(cx)
	}
	fn poll_shutdown(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		if !self.closed {
			std::task::ready!(std::pin::Pin::new(&mut self.inner).poll_shutdown(cx))?;
			self.closed = true;
		}
		if self.unread.0.load(Ordering::Relaxed) {
			if let Some(tunnel) = self.tunnel.take() {
				drop(tunnel.lock().unwrap().take());
			}
			std::task::ready!(self.poll_discard(cx));
		}
		std::task::Poll::Ready(Ok(()))
	}
}

/// Operator settings for one gateway process.
#[derive(Clone, Default)]
pub struct GatewaySettings {
	pub revocations: Revocations,
	pub attacher: attachment::ServerAddress,
	pub services: Option<Arc<dyn ServiceDispatch>>,
	pub agents: Option<Arc<dyn ExternalAgentAuthority>>,
	pub memory_limit_bytes: Option<u64>,
	/// The default group is named `shared`; absent Workspaces belong to it.
	pub group: Option<String>,
	pub workspace_groups: std::collections::HashMap<aidash_domain::WorkspaceId, String>,
}

impl GatewaySettings {
	fn accepts(&self, workspace: &aidash_domain::WorkspaceId) -> bool {
		let group = self.group.as_deref().unwrap_or("shared");
		self.workspace_groups
			.get(workspace)
			.map_or("shared", String::as_str)
			== group
	}
}

pub use resources::{RECOMMENDED_OPEN_FILES, open_file_limits};

/// Bind only on a cluster-internal interface.
/// Serve the Execution Pod proxy: Host connections, and External service
/// requests sent as plain HTTP to [`aidash_domain::egress::SERVICES_HOST`].
pub async fn serve_with_scopes(
	listener: TcpListener,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
	stopping: watch::Receiver<bool>,
) -> crate::Result<()> {
	let (client, public) = upstream_clients(|builder| builder)?;
	serve_with_clients(listener, scopes, settings, stopping, client, public).await
}

/// A test listener whose permitted-origin client trusts the local fixture CA.
#[cfg(feature = "test-support")]
pub async fn serve_with_test_client(
	listener: TcpListener,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
	stopping: watch::Receiver<bool>,
	client: reqwest::Client,
) -> crate::Result<()> {
	let public = crate::keyless::public_client(IDLE, IDLE)?;
	serve_with_clients(listener, scopes, settings, stopping, client, public).await
}

/// The gateway's two upstream clients: one for brokered and permitted
/// destinations, and one that reaches only public addresses.
fn upstream_clients(
	configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> crate::Result<(reqwest::Client, reqwest::Client)> {
	let builder = || {
		reqwest::Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.no_proxy()
			.connect_timeout(IDLE)
			.read_timeout(IDLE)
	};
	let client = configure(builder()).build().map_err(crate::http_error)?;
	let public = configure(builder().dns_resolver(Arc::new(crate::keyless::PublicDns)))
		.build()
		.map_err(crate::http_error)?;
	Ok((client, public))
}

/// Loopback stand-ins for the hosts a test gateway reaches.
#[cfg(feature = "test-support")]
#[derive(Clone, Debug, Default)]
pub struct TestUpstreams {
	/// Each host name and the loopback address that serves it. A Host
	/// connection to the name reaches the address, and an External service at
	/// `https://<name>/` connects to it, without resolving the name or applying
	/// the public-address rule. Hosts not listed are resolved and checked as in
	/// production.
	pub hosts: std::collections::HashMap<String, std::net::SocketAddr>,
	/// DER certificates the gateway trusts, besides the usual roots, when it
	/// opens its own TLS connection to an External service.
	pub roots: Vec<Vec<u8>>,
}

#[cfg(feature = "test-support")]
impl TestUpstreams {
	fn clients(&self) -> crate::Result<(reqwest::Client, reqwest::Client)> {
		let roots = self
			.roots
			.iter()
			.map(|der| reqwest::Certificate::from_der(der).map_err(crate::http_error))
			.collect::<crate::Result<Vec<_>>>()?;
		upstream_clients(|mut builder| {
			builder = builder.tls_certs_merge(roots.clone());
			for (host, address) in &self.hosts {
				builder = builder.resolve(host, *address);
			}
			builder
		})
	}
}

/// [`serve_with_scopes`] with loopback stand-ins for named hosts. The gateway
/// dials only public addresses on port 443 or 80, so its forwarding cannot be
/// reached from a test otherwise. Compiled only into `test-support` builds,
/// which no production dependency enables (ADR 0006).
#[cfg(feature = "test-support")]
pub async fn serve_with_test_upstreams(
	listener: TcpListener,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
	stopping: watch::Receiver<bool>,
	upstreams: TestUpstreams,
) -> crate::Result<()> {
	let (client, public) = upstreams.clients()?;
	let routes = upstreams
		.hosts
		.into_iter()
		.map(|(host, address)| (host.to_ascii_lowercase(), address))
		.collect();
	let tunnels = proxy::TunnelManager::new(stopping.clone()).with_routes(routes);
	serve_with_manager(
		listener, scopes, settings, stopping, client, public, tunnels,
	)
	.await
}

/// The serving loop, with the upstream clients supplied. Tests give it clients
/// that reach a local stand-in for the package registries.
async fn serve_with_clients(
	listener: TcpListener,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
	stopping: watch::Receiver<bool>,
	client: reqwest::Client,
	public: reqwest::Client,
) -> crate::Result<()> {
	let tunnels = proxy::TunnelManager::new(stopping.clone());
	serve_with_manager(
		listener, scopes, settings, stopping, client, public, tunnels,
	)
	.await
}

async fn serve_with_manager(
	listener: TcpListener,
	scopes: Arc<dyn EgressScopes>,
	settings: GatewaySettings,
	mut stopping: watch::Receiver<bool>,
	client: reqwest::Client,
	public: reqwest::Client,
	mut tunnels: proxy::TunnelManager,
) -> crate::Result<()> {
	tunnels.revocations = settings.revocations.clone();
	let mut connections = tokio::task::JoinSet::new();
	let tunnels = Arc::new(tunnels);
	let memory_limit = resources::memory_limit(settings.memory_limit_bytes);
	let settings = Arc::new(settings);
	if let Some((_, hard)) = open_file_limits()
		&& hard < RECOMMENDED_OPEN_FILES
	{
		tracing::warn!(
			hard,
			recommended = RECOMMENDED_OPEN_FILES,
			"Egress gateway open-file limit is low; raise the host's LimitNOFILE"
		);
	}
	let mut sampling = tokio::time::interval(resources::SAMPLE_INTERVAL);
	sampling.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	metrics::gauge!("aidash_egress_open_connections_total").set(0);
	metrics::gauge!("aidash_egress_waiting_connections").set(0);
	metrics::gauge!("aidash_egress_resource_shortage").set(0);
	metrics::gauge!("aidash_egress_resource_shortage_by_type", "resource" => "open_files").set(0);
	metrics::gauge!("aidash_egress_resource_shortage_by_type", "resource" => "memory").set(0);
	let mut failures = crate::accept::AcceptFailures::new("egress gateway");
	let mut tallies = tokio::time::interval(TALLY_INTERVAL);
	tallies.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
	tallies.tick().await;
	// A write is not cut short at stop: it has taken its counts already.
	let mut flushes = tokio::task::JoinSet::new();
	loop {
		if *stopping.borrow() || stopping.has_changed().is_err() {
			connections.abort_all();
			while connections.join_next().await.is_some() {}
			tunnels.drain().await;
			while flushes.join_next().await.is_some() {}
			tunnels.flush_tallies(&*scopes).await;
			return Ok(());
		}
		// allow-same-task-mux: pure egress HTTP gateway accept loop racing shutdown watch, sampling/tally intervals, and JoinSet connection completions; no DB tx, provider, or Runner work
		tokio::select! {
			_ = stopping.changed() => {},
			_ = sampling.tick() => resources::sample(&tunnels, memory_limit),
			_ = tallies.tick() => {
				let scopes = scopes.clone();
				let tunnels = tunnels.clone();
				while flushes.try_join_next().is_some() {}
				flushes.spawn(async move { tunnels.flush_tallies(&*scopes).await });
			},
			Some(_) = connections.join_next(), if !connections.is_empty() => {},
			accepted = listener.accept() => {
				let Some((socket, _)) = failures.settle(accepted, &mut stopping).await else { continue; };
				let client = client.clone(); let public = public.clone(); let scopes = scopes.clone(); let tunnels = tunnels.clone(); let settings = settings.clone();
				connections.spawn(async move {
					let connection_lease = Arc::new(std::sync::Mutex::new(None));
					let unread = UnreadBody::default();
					let noting = unread.clone();
					let lingering_tunnel = connection_lease.clone();
					let service = service_fn(move |request| {
						noting.note(&request);
						let client=client.clone(); let public=public.clone(); let scopes=scopes.clone(); let settings=settings.clone(); let tunnels=tunnels.clone(); let connection_lease=connection_lease.clone();
						async move {
							let response = if request.method() == hyper::Method::CONNECT || request.uri().scheme().is_some() {
								let connect = request.method() == hyper::Method::CONNECT;
								// An External service request never becomes a Host connection: it
								// is not counted, allowlisted or resolved as one (#738).
								let mut response = if is_services_host(&request) {
									if connect { refuse(StatusCode::BAD_REQUEST, "external_service_requires_http") } else { forward_service(request, client, public, scopes, tunnels, settings, connection_lease).await }
								} else { proxy::forward(request, scopes, tunnels, &settings, connection_lease, proxy::public_addresses).await };
								if !connect || response.status() != StatusCode::OK { response.headers_mut().insert(hyper::header::CONNECTION, hyper::header::HeaderValue::from_static("close")); }
								response
							} else if request.uri().path().starts_with(aidash_domain::external_agent::GATEWAY_PATH_PREFIX) {
								let mut response = forward_external_agent_gateway(request, client, public, settings).await;
								response.headers_mut().insert(hyper::header::CONNECTION, hyper::header::HeaderValue::from_static("close"));
								response
							} else { refuse(StatusCode::NOT_FOUND, "egress_route_not_found") };
							Ok::<_,Infallible>(response)
						}
					});
					let _ = hyper::server::conn::http1::Builder::new().timer(TokioTimer::new())
						.header_read_timeout(IDLE).max_headers(64)
						.serve_connection(TokioIo::new(LingeringClose::new(WriteDeadline::new(socket, IDLE), unread).releasing_tunnel(lingering_tunnel)), service).with_upgrades().await;
				});
			}
		}
	}
}

fn target(admission: &Admission, path: &str, query: Option<&str>) -> Result<Url, BoxError> {
	service_target(&admission.definition, path, query)
}

pub fn service_target(
	definition: &aidash_domain::egress::ExternalService,
	path: &str,
	query: Option<&str>,
) -> Result<Url, BoxError> {
	let base = Url::parse(&definition.base_url)?;
	let mut url = base.join(path.trim_start_matches('/'))?;
	if url.origin() != base.origin()
		|| !url.path().starts_with(base.path())
		|| !url.username().is_empty()
		|| url.password().is_some()
	{
		return Err(io_error("invalid_egress_path"));
	}
	if let Some(resource) = &definition.oauth_connection {
		aidash_domain::oauth_connections::validate_destination(resource, url.as_str())?;
	}
	url.set_query(query);
	url.set_fragment(None);
	Ok(url)
}

fn forwarded_header(name: &str, connection: &[String]) -> bool {
	!matches!(
		name,
		"authorization"
			| "proxy-authorization"
			| "proxy-authenticate"
			| "proxy-connection"
			| SECRET_CALL
			| BROKER_ERROR
			| aidash_domain::external_agent::GATEWAY_HEADER
			| "x-api-key"
			| "cookie"
			| "set-cookie"
			| "host" | "connection"
			| "keep-alive"
			| "transfer-encoding"
			| "te" | "trailer"
			| "upgrade"
			| "expect"
			| "origin"
			| "referer"
	) && !name.starts_with("x-forwarded-")
		&& !connection.iter().any(|v| v == name)
}

/// A proxied request whose target is the reserved External service host.
fn is_services_host(request: &Request<hyper::body::Incoming>) -> bool {
	request
		.uri()
		.host()
		.is_some_and(|host| host.eq_ignore_ascii_case(aidash_domain::egress::SERVICES_HOST))
}

/// A refusal that names why the service cannot be used and which services the
/// Scratch Space can use now (#738).
fn service_refused(refusal: &ServiceRefusal) -> Response<Body> {
	metrics::counter!("aidash_egress_refused_total", "reason" => refusal.code).increment(1);
	let body = serde_json::json!({
		"error": refusal.code,
		"available_services": refusal.available,
	});
	Response::builder()
		.status(StatusCode::FORBIDDEN)
		.header("content-type", "application/json")
		.header("cache-control", "no-store")
		.body(
			Full::new(Bytes::from(body.to_string()))
				.map_err(|never| match never {})
				.boxed_unsync(),
		)
		.unwrap()
}

/// Forwards `http://services.aidash.internal/<service>/<path>`, sent through the
/// proxy with the process's own credential, to the External service, attaching
/// its Workspace Secret on the way.
async fn forward_service(
	request: Request<hyper::body::Incoming>,
	client: reqwest::Client,
	public: reqwest::Client,
	scopes: Arc<dyn EgressScopes>,
	manager: Arc<proxy::TunnelManager>,
	settings: Arc<GatewaySettings>,
	connection_lease: Arc<std::sync::Mutex<Option<Arc<proxy::TunnelPermit>>>>,
) -> Response<Body> {
	let Some(token) = proxy::credential(request.headers()) else {
		return proxy::auth_required();
	};
	let uri = request.uri();
	if uri.scheme_str() != Some("http")
		|| uri.port_u16().is_some_and(|port| port != 80)
		|| uri.authority().is_some_and(|a| a.as_str().contains('@'))
	{
		return refuse(StatusCode::BAD_REQUEST, "invalid_egress_route");
	}
	let route = uri.path().trim_start_matches('/');
	let (service, path) = route.split_once('/').unwrap_or((route, ""));
	if token.len() > 512
		|| service.is_empty()
		|| service.len() > 100
		|| !service
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
	{
		return refuse(StatusCode::BAD_REQUEST, "invalid_egress_route");
	}
	let service = service.to_owned();
	let path = path.to_owned();
	let service = service.as_str();
	let path = path.as_str();
	let token = token.as_str();
	let query = request.uri().query().map(str::to_owned);
	let audit_path = path;
	let head = request.method() == hyper::Method::HEAD;
	let requested = ServiceRequest::new(service, path, &request);
	let admitting = tokio::time::Instant::now();
	let scope = match scopes.resolve(token).await {
		Ok(scope) => scope,
		Err(aidash_application::Error::Unauthorized) => return proxy::auth_required(),
		Err(aidash_application::Error::ForbiddenBecause(_)) => {
			return refuse(StatusCode::FORBIDDEN, "egress_forbidden");
		}
		Err(_) => return refuse(StatusCode::SERVICE_UNAVAILABLE, "egress_unavailable"),
	};
	if !settings.accepts(&scope.id.workspace_id) {
		return refuse(StatusCode::FORBIDDEN, "egress_wrong_ip_group");
	}
	let (permit, _) = match manager
		.acquire_watched(&scope, || {
			Some(manager.watch_space(scopes.clone(), &scope, token))
		})
		.await
	{
		Ok(acquired) => acquired,
		Err((status, code)) => {
			if (status, code) == proxy::FAIR_SHARE_REFUSAL {
				manager.tally(&scope, aidash_domain::egress::SERVICES_HOST, code);
			}
			return refuse(status, code);
		}
	};
	let revocation = permit.revocation.clone();
	*connection_lease.lock().unwrap() = Some(Arc::new(permit));
	let Some(dispatch) = &settings.services else {
		return refuse(StatusCode::FORBIDDEN, "egress_forbidden");
	};
	let admitted = dispatch::admit_service(&*scopes, &**dispatch, &scope, token, &requested).await;
	let admission_ms = millis(admitting.elapsed());
	let admission = match admitted {
		Ok(ExternalAdmission::Admitted(value)) => *value,
		Ok(ExternalAdmission::Reconnect { resource }) => {
			return reconnect(&resource);
		}
		Ok(ExternalAdmission::Refused(refusal)) => return service_refused(&refusal),
		Err(aidash_application::Error::Unauthorized) => return proxy::auth_required(),
		Err(aidash_application::Error::ForbiddenBecause(_)) => {
			return refuse(StatusCode::FORBIDDEN, "egress_forbidden");
		}
		Err(aidash_application::Error::Refused(message))
			if message == "egress_budget_exhausted" =>
		{
			return refuse(StatusCode::TOO_MANY_REQUESTS, "egress_budget_exhausted");
		}
		Err(aidash_application::Error::Invalid(message)) if message == "secret_unavailable" => {
			return refuse(StatusCode::FAILED_DEPENDENCY, "secret_unavailable");
		}
		// The Sandbox sees only the code; the cause stays in the server's log. Where
		// an error's text came from is not under this function's control, so what
		// the request itself carried is taken back out.
		Err(error) => {
			let cause = without(
				without(error.to_string(), token, "[token]"),
				audit_path,
				"[path]",
			);
			tracing::error!(
				service,
				method = %request.method(),
				%cause,
				"Egress admission failed"
			);
			return refuse(
				StatusCode::SERVICE_UNAVAILABLE,
				aidash_domain::egress::UNAVAILABLE,
			);
		}
	};
	let remaining = (admission.expires_at - chrono::Utc::now())
		.to_std()
		.unwrap_or_default();
	let deadline = tokio::time::Instant::now() + remaining;
	let meter = admission.meter.clone();
	let active_scope = scope.clone();
	let active_token = token.to_owned();
	let active_service = service.to_owned();
	let monitor_scopes = scopes.clone();
	let (monitor, mut active_rx) = spawn_monitor(revocation, move || {
		let (scope, token, service, scopes, meter) = (
			active_scope.clone(),
			active_token.clone(),
			active_service.clone(),
			monitor_scopes.clone(),
			meter.clone(),
		);
		async move { dispatch::check_service(&*scopes, &scope, &token, &service, &*meter).await }
	});
	let mut completion = Completion {
		debits: Arc::new(Debits::new(
			admission.meter.clone(),
			Label {
				service: service.to_owned(),
				method: request.method().to_string(),
			},
		)),
		started: Instant::now(),
		deadline,
		status: 502,
		expected: None,
		finished: false,
		monitor,
		admission_ms,
		settle_ms: 0,
	};
	if remaining.is_zero() {
		return completion
			.fail(StatusCode::FORBIDDEN, "operation_expired", "egress_expired")
			.await;
	}
	let service_url = match target(&admission, path, query.as_deref()) {
		Ok(url) => url,
		Err(_) => {
			return completion
				.fail(
					StatusCode::BAD_REQUEST,
					"invalid_path",
					"invalid_egress_path",
				)
				.await;
		}
	};
	let uses_secret =
		admission.definition.secret.is_some() || admission.definition.oauth_connection.is_some();
	if admission.service != service
		|| !admission.definition.methods.contains(&requested.method)
		|| !aidash_domain::workspace_secrets::header_valid(
			admission.definition.authentication.header(),
		) || (admission.definition.secret.is_some()
		&& admission.definition.oauth_connection.is_some())
		|| (admission.credential.is_some() && admission.route.is_some())
		|| (!uses_secret && (admission.credential.is_some() || admission.route.is_some()))
		|| admission
			.route
			.as_ref()
			.is_some_and(|route| route.workspace_id != scope.id.workspace_id)
		|| matches!(
			admission.destination,
			aidash_domain::keyless::Destination::Forbidden
		) {
		return completion
			.fail(
				StatusCode::FORBIDDEN,
				"destination_forbidden",
				"egress_forbidden",
			)
			.await;
	}
	let Some(upload) = dispatch::authorize_upload(admission.permit, &requested, &service_url)
	else {
		return completion
			.fail(
				StatusCode::FORBIDDEN,
				"egress_forbidden",
				"egress_forbidden",
			)
			.await;
	};
	let attacher = match &admission.route {
		Some(route) => Some(attachment::Attacher::Broker(route)),
		None if admission.credential.is_none() && uses_secret => {
			Some(attachment::Attacher::Server {
				address: &settings.attacher,
				path: format!("services/{}/{service}/{path}", admission.request),
				proof: token,
			})
		}
		None => None,
	};
	let hop = if let Some(attacher) = attacher {
		match attacher
			.hop(&client, &service_url, &admission.definition.base_url)
			.await
		{
			Ok(hop) => Some(hop),
			Err(refusal) => {
				return completion
					.fail(refusal.status, refusal.code, refusal.code)
					.await;
			}
		}
	} else {
		None
	};
	let brokered = hop.is_some();
	let server_hop = hop.as_ref().is_some_and(|hop| hop.server);
	let upstream_url = hop
		.as_ref()
		.map_or(service_url.clone(), |hop| hop.target.clone());
	// The broker is an in-cluster service: it resolves the External service
	// itself and applies the public-address rule there.
	let selected = if let Some(hop) = &hop {
		&hop.client
	} else {
		match admission.destination {
			aidash_domain::keyless::Destination::PublicOnly => &public,
			aidash_domain::keyless::Destination::Permitted => &client,
			aidash_domain::keyless::Destination::Forbidden => {
				return completion
					.fail(
						StatusCode::FORBIDDEN,
						"destination_forbidden",
						"egress_forbidden",
					)
					.await;
			}
		}
	};
	let mut upstream = selected
		.request(request.method().clone(), upstream_url)
		.headers(attachment::filtered(
			request.headers(),
			admission.definition.authentication.header(),
		));
	if let Some(hop) = hop {
		upstream = upstream.header(SECRET_CALL, hop.proof);
	} else if let Some(secret) = &admission.credential {
		upstream = match &admission.definition.authentication {
			aidash_domain::egress::Authentication::Bearer => {
				upstream.bearer_auth(secret.expose_secret())
			}
			aidash_domain::egress::Authentication::Header { name } => {
				let Ok(mut value) = hyper::header::HeaderValue::from_str(secret.expose_secret())
				else {
					return completion
						.fail(
							StatusCode::FAILED_DEPENDENCY,
							"secret_unavailable",
							"secret_unavailable",
						)
						.await;
				};
				value.set_sensitive(true);
				upstream.header(name, value)
			}
		};
	}
	// Secret attachment and capacity waits may have outlived the grant.
	let active = dispatch::check_service(&*scopes, &scope, token, service, &*admission.meter);
	let refusal = match tokio::time::timeout_at(deadline, active).await {
		Ok(Ok(())) => None,
		Ok(Err(error)) => Some(Refusal::of(&error)),
		Err(_) => Some(Refusal::EXPIRED),
	};
	if let Some(refusal) = refusal {
		return completion
			.fail(refusal.status, refusal.code, refusal.code)
			.await;
	}
	let debits = completion.debits.clone();
	let mut incoming = request.into_body().into_data_stream();
	let body = async_stream::try_stream! {
		let mut pending = Bytes::new();
		for segment in upload {
			let mut authorized = Vec::with_capacity(segment.bytes);
			while authorized.len() < segment.bytes {
				if pending.is_empty() {
					let frame = tokio::time::timeout_at(deadline, tokio::time::timeout(IDLE, incoming.next())).await
						.map_err(|_|io_error("operation_expired"))?.map_err(|_|io_error("egress_idle_timeout"))?;
					pending = frame.ok_or_else(|| io_error("egress_upload_interrupted"))?
						.map_err(|_|io_error("egress_upload_interrupted"))?;
				}
				let count = pending.len().min(segment.bytes - authorized.len());
				authorized.extend_from_slice(&pending.split_to(count));
			}
			if format!("{:x}", Sha256::digest(&authorized)) != segment.sha256 {
				let _ = debits.refused.set(Refusal::FORBIDDEN);
				Err(io_error("egress_forbidden"))?;
			}
			debits.count(Direction::Sent, authorized.len());
			yield Bytes::from(authorized);
			if let Err(refusal) = debits.flush_due(Direction::Sent, deadline).await {
				let _ = debits.refused.set(refusal);
				Err(io_error(refusal.code))?;
			}
		}
		if !pending.is_empty() || tokio::time::timeout_at(deadline, tokio::time::timeout(IDLE, incoming.next())).await
			.map_err(|_|io_error("operation_expired"))?.map_err(|_|io_error("egress_idle_timeout"))?.is_some() {
			let _ = debits.refused.set(Refusal::FORBIDDEN);
			Err(io_error("egress_forbidden"))?;
		}
		// The whole upload is debited before the request is complete.
		if let Err(refusal) = debits.flush(Direction::Sent, deadline).await {
			let _ = debits.refused.set(refusal);
			Err(io_error(refusal.code))?;
		}
	};
	let body = body.map_err(|error: BoxError| error);
	// allow-same-task-mux: pure egress proxy upload send racing cancellation watch; no DB tx, provider, or Runner work
	let response = match tokio::select! {
		biased;
		refusal = stopped(&mut active_rx) => {
			completion.status = refusal.status.as_u16();
			completion.interrupted(refusal.code);
			return refusal.response();
		}
		response = tokio::time::timeout_at(
		deadline,
		upstream.body(reqwest::Body::wrap_stream(body)).send(),
		) => response,
	} {
		Ok(Ok(response)) => response,
		failed => {
			// A refused upload debit fails the request; report the refusal
			// rather than an unreachable upstream.
			if let Some(refusal) = completion.debits.refused.get().copied() {
				completion.status = refusal.status.as_u16();
				completion.finish(Some(refusal.code)).await;
				return refusal.response();
			}
			let cause = match failed {
				Ok(Err(error)) => upstream_cause(error),
				_ => "the operation deadline passed".to_owned(),
			};
			upstream_failed(&completion.debits.label, &cause);
			if server_hop {
				return completion
					.fail(
						StatusCode::SERVICE_UNAVAILABLE,
						"broker_unavailable",
						"broker_unavailable",
					)
					.await;
			}
			return completion
				.fail(
					StatusCode::BAD_GATEWAY,
					"upstream_unavailable",
					"EGRESS_UNAVAILABLE",
				)
				.await;
		}
	};
	completion.status = response.status().as_u16();
	// A broker-owned error is returned as a gateway error that names the code
	// only; an upstream status the broker passes through stays as it is.
	if brokered
		&& let Some(code) = response
			.headers()
			.get(BROKER_ERROR)
			.and_then(|value| value.to_str().ok())
	{
		if server_hop
			&& code == "connection_required"
			&& let Some(resource) = &admission.definition.oauth_connection
		{
			completion.status = StatusCode::FAILED_DEPENDENCY.as_u16();
			completion.finish(Some("connection_required")).await;
			return reconnect(resource);
		}
		let (status, code) = broker_failure(code);
		if broker_reports_failure(code) {
			upstream_failed(&completion.debits.label, code);
		}
		completion.status = status.as_u16();
		completion.finish(Some(code)).await;
		return failure(status, code);
	}
	let mut headers = attachment::filtered(
		response.headers(),
		admission.definition.authentication.header(),
	);
	// A redirect is followed through the gateway, with a fresh live decision. Streaming uploads are never buffered for replay.
	if response.status().is_redirection()
		&& let Some(location) = headers.get("location")
	{
		let redirected = location
			.to_str()
			.ok()
			.and_then(|s| service_url.join(s).ok());
		let base = Url::parse(&admission.definition.base_url).expect("admitted service URL");
		let Some(redirected) = redirected.filter(|u| {
			u.origin() == base.origin()
				&& u.path().starts_with(base.path())
				&& u.username().is_empty()
				&& u.password().is_none()
		}) else {
			return completion
				.fail(
					StatusCode::BAD_GATEWAY,
					"redirect_refused",
					"egress_redirect_refused",
				)
				.await;
		};
		let relative = redirected.path().strip_prefix(base.path()).unwrap_or("");
		let prefix = format!(
			"http://{}/{service}/{relative}",
			aidash_domain::egress::SERVICES_HOST
		);
		let rewritten = format!(
			"{prefix}{}",
			redirected
				.query()
				.map(|q| format!("?{q}"))
				.unwrap_or_default()
		);
		let Ok(location) = rewritten.parse() else {
			return completion
				.fail(
					StatusCode::BAD_GATEWAY,
					"redirect_refused",
					"egress_redirect_refused",
				)
				.await;
		};
		headers.insert("location", location);
	}
	headers.insert("cache-control", "no-store".parse().unwrap());
	let status = response.status();
	// Hyper does not poll bodies for these responses. Complete their audit now,
	// rather than classifying a correctly empty response as an interruption.
	if head || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED) {
		if let Some(refusal) = completion.settle_final().await {
			completion.status = refusal.status.as_u16();
			completion.close(Some(refusal.code)).await;
			return refusal.response();
		}
		completion.close(None).await;
		let mut result = Response::new(
			Full::new(Bytes::new())
				.map_err(|never| match never {})
				.boxed_unsync(),
		);
		*result.status_mut() = status;
		*result.headers_mut() = headers;
		return result;
	}
	let mut downstream = response.bytes_stream();
	completion.expected = headers
		.get(hyper::header::CONTENT_LENGTH)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse().ok());
	let debits = completion.debits.clone();
	let bridge_debits = completion.debits.clone();
	let bridge_active = active_rx.clone();
	let output = async_stream::try_stream! {
		loop {
			// allow-same-task-mux: pure egress proxy downstream read racing cancellation watch; no DB tx, provider, or Runner work
			let checked = tokio::select! {
				biased;
				refusal = stopped(&mut active_rx) => Err(refusal),
				next = tokio::time::timeout_at(deadline,tokio::time::timeout(IDLE,downstream.next())) => Ok(next),
			};
			let next = match checked {
				Ok(next) => next,
				Err(refusal) => { completion.interrupted(refusal.code); Err(io_error(refusal.code))?; unreachable!() }
			};
			let next = match next {
				Ok(Ok(next)) => next,
				_ => { upstream_failed(&debits.label, "timed out"); completion.finish(Some("egress_timeout")).await; Err(io_error("egress_timeout"))?; unreachable!() }
			};
			let Some(bytes) = next else {
				// The final debit can still refuse; the client then sees an
				// incomplete body rather than a clean end.
				if let Some(refusal) = completion.finish(None).await { Err(io_error(refusal.code))?; }
				break;
			};
			let bytes = match bytes {
				Ok(bytes) => bytes,
				Err(error) => {
					// An upstream that echoes the upload fails when the upload's
					// debit was refused; that refusal is the real cause.
					if debits.refused.get().is_none() { upstream_failed(&debits.label, &upstream_cause(error)); }
					let code = debits.refused.get().map_or("upstream_interrupted", |refusal| refusal.code);
					completion.finish(Some(code)).await; Err(io_error(code))?; unreachable!()
				}
			};
			debits.count(Direction::Received, bytes.len());
			yield Frame::data(bytes);
			// allow-same-task-mux: pure egress proxy byte-debit flush racing cancellation watch; no DB tx, provider, or Runner work
			let debit = tokio::select! {
				biased;
				refusal = stopped(&mut active_rx) => Err((refusal, true)),
				result = debits.flush_due(Direction::Received, deadline) => result.map_err(|refusal| (refusal, false)),
			};
			if let Err((refusal, interrupted)) = debit {
				if interrupted { completion.interrupted(refusal.code); } else { completion.finish(Some(refusal.code)).await; }
				Err(io_error(refusal.code))?;
			}
		}
	};
	bridge_response(status, headers, output, bridge_active, Some(bridge_debits))
}

fn bridge_response(
	status: StatusCode,
	headers: hyper::HeaderMap,
	output: impl futures_util::Stream<Item = Result<Frame<Bytes>, BoxError>> + Send + 'static,
	mut bridge_active: Active,
	bridge_debits: Option<Arc<Debits>>,
) -> Response<Body> {
	// Drive the upstream independently of downstream backpressure. Otherwise a
	// client that stops reading also prevents the stop check from dropping the
	// upstream response. The single-frame channel bounds buffered output.
	let (sender, receiver) = tokio::sync::mpsc::channel(1);
	tokio::spawn(async move {
		let interrupted = {
			let mut output = Box::pin(output);
			let stop = loop {
				// allow-same-task-mux: pure egress proxy frame forward racing cancellation watch; no DB tx, provider, or Runner work
				let frame = tokio::select! {
					biased;
					refusal = stopped(&mut bridge_active) => break Some(refusal),
					frame = output.next() => frame,
				};
				let Some(frame) = frame else { break None };
				// allow-same-task-mux: pure egress proxy frame send racing cancellation watch; no DB tx, provider, or Runner work
				tokio::select! {
					biased;
					refusal = stopped(&mut bridge_active) => break Some(refusal),
					result = sender.send(frame) => if result.is_err() { break None },
				}
			};
			// Dropping `output` below writes the request's record. The stream
			// never saw this stop (the bridge won the race), so name it here or
			// the record would blame a client that went away.
			if let Some(refusal) = stop
				&& let Some(bridge_debits) = bridge_debits
			{
				let _ = bridge_debits.interrupted.set(refusal.code);
			}
			stop
		};
		if let Some(refusal) = interrupted {
			let _ = sender.send(Err(io_error(refusal.code))).await;
		}
	});
	let output = futures_util::stream::unfold(receiver, |mut receiver| async move {
		receiver.recv().await.map(|frame| (frame, receiver))
	});
	let mut result = Response::new(StreamBody::new(output).boxed_unsync());
	*result.status_mut() = status;
	*result.headers_mut() = headers;
	result
}

pub fn external_agent_target(rest: &str, query: Option<&str>) -> Result<Url, BoxError> {
	if rest.is_empty()
		|| rest.contains('\\')
		|| rest.chars().any(char::is_control)
		|| rest.split('/').any(|segment| segment == "..")
	{
		return Err(io_error("invalid_egress_route"));
	}
	let base = Url::parse(aidash_domain::external_agent::CLAUDE_API_ORIGIN)?;
	let mut url = base.join(rest.trim_start_matches('/'))?;
	if url.origin() != base.origin() || !url.username().is_empty() || url.password().is_some() {
		return Err(io_error("invalid_egress_route"));
	}
	url.set_query(query);
	url.set_fragment(None);
	Ok(url)
}

/// Asks `check` every few seconds while a stream is open and reports the first
/// refusal, or an authority that stays unreachable.
fn spawn_monitor<F>(
	revocation: Revocation,
	check: impl Fn() -> F + Send + Sync + 'static,
) -> (tokio::task::JoinHandle<()>, Active)
where
	F: Future<Output = aidash_application::Result<()>> + Send + 'static,
{
	let (active_tx, active_rx) = watch::channel(None);
	let monitor = tokio::spawn(async move {
		let mut interval = tokio::time::interval(Duration::from_secs(4));
		interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		interval.tick().await;
		let mut failures = 0;
		loop {
			interval.tick().await;
			match tokio::time::timeout(Duration::from_secs(1), check()).await {
				Ok(Ok(())) => failures = 0,
				Ok(Err(error)) if Refusal::of(&error) != Refusal::UNAVAILABLE => {
					let _ = active_tx.send(Some(Refusal::of(&error)));
					break;
				}
				_ => {
					failures += 1;
					if failures >= 3 {
						let _ = active_tx.send(Some(Refusal::UNAVAILABLE));
						break;
					}
				}
			}
		}
	});
	(
		monitor,
		Active {
			checked: active_rx,
			revocation,
		},
	)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
	fn drop(&mut self) {
		self.0.abort();
	}
}

/// Forwards `/v3/external-agent-gateway/{operation_id}/{*rest}` from an isolated
/// Claude Code ACP Pod to `https://api.anthropic.com/{rest}` (directly or via the
/// Workspace Secret Broker with a fresh capability token).
async fn forward_external_agent_gateway(
	request: Request<hyper::body::Incoming>,
	client: reqwest::Client,
	public: reqwest::Client,
	settings: Arc<GatewaySettings>,
) -> Response<Body> {
	use aidash_domain::external_agent::{CLAUDE_API_ORIGIN, GATEWAY_HEADER, GATEWAY_PATH_PREFIX};
	let tail = request
		.uri()
		.path()
		.strip_prefix(GATEWAY_PATH_PREFIX)
		.unwrap_or("");
	let Some((op_raw, rest)) = tail.split_once('/') else {
		return refuse(StatusCode::NOT_FOUND, "egress_route_not_found");
	};
	let Ok(operation_id) = uuid::Uuid::parse_str(op_raw) else {
		return refuse(StatusCode::NOT_FOUND, "egress_route_not_found");
	};
	let query = request.uri().query().map(str::to_owned);
	let service_url = match external_agent_target(rest, query.as_deref()) {
		Ok(url) => url,
		Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_egress_route"),
	};
	let Some(token) = request
		.headers()
		.get(GATEWAY_HEADER)
		.and_then(|value| value.to_str().ok())
		.map(str::trim)
		.filter(|value| !value.is_empty() && value.len() <= 2048)
		.map(str::to_owned)
	else {
		return refuse(StatusCode::UNAUTHORIZED, "gateway_token_required");
	};
	let Some(scopes) = settings.agents.clone() else {
		return refuse(StatusCode::FORBIDDEN, "gateway_forbidden");
	};
	let operation_id = operation_id.into();
	let admission = match scopes
		.admit_external_agent_gateway(operation_id, &token, request.method().as_str(), rest)
		.await
	{
		Ok(admission) => admission,
		Err(aidash_application::Error::Unauthorized) => {
			return refuse(StatusCode::UNAUTHORIZED, "gateway_token_invalid");
		}
		Err(aidash_application::Error::ForbiddenBecause(_)) => {
			return refuse(StatusCode::FORBIDDEN, "gateway_forbidden");
		}
		Err(aidash_application::Error::Invalid(message)) if message == "secret_unavailable" => {
			return refuse(StatusCode::FAILED_DEPENDENCY, "secret_unavailable");
		}
		Err(
			aidash_application::Error::Invalid(_)
			| aidash_application::Error::Upstream(_)
			| aidash_application::Error::Internal(_)
			| aidash_application::Error::Unavailable(_),
		) => {
			return refuse(StatusCode::SERVICE_UNAVAILABLE, "broker_unavailable");
		}
		Err(error) => {
			let cause = without(
				without(error.to_string(), &token, "[token]"),
				rest,
				"[path]",
			);
			tracing::error!(
				%operation_id,
				method = %request.method(),
				%cause,
				"External agent gateway admission failed"
			);
			return refuse(
				StatusCode::SERVICE_UNAVAILABLE,
				aidash_domain::egress::UNAVAILABLE,
			);
		}
	};
	let authority = admission.authority;
	if authority.generation == aidash_domain::ExecutionGeneration::FIRST
		|| !aidash_domain::workspace_secrets::header_valid(admission.attach.header())
		|| (admission.route.is_some() && admission.credential.is_some())
		|| admission
			.route
			.as_ref()
			.is_some_and(|route| route.workspace_id != authority.workspace_id)
		|| matches!(
			admission.destination,
			aidash_domain::keyless::Destination::Forbidden
		) {
		return refuse(StatusCode::FORBIDDEN, "gateway_forbidden");
	}
	if !settings.accepts(&authority.workspace_id) {
		return refuse(StatusCode::FORBIDDEN, "egress_wrong_ip_group");
	}
	let remaining = (admission.expires_at - chrono::Utc::now())
		.to_std()
		.unwrap_or_default();
	if remaining.is_zero() {
		return refuse(StatusCode::FORBIDDEN, "operation_expired");
	}
	let deadline = tokio::time::Instant::now() + remaining;
	let attacher = match &admission.route {
		Some(route) => Some(attachment::Attacher::Broker(route)),
		None if admission.credential.is_none() => Some(attachment::Attacher::Server {
			address: &settings.attacher,
			path: format!("agents/{operation_id}/{rest}"),
			proof: &token,
		}),
		None => None,
	};
	let hop = if let Some(attacher) = attacher {
		match attacher.hop(&client, &service_url, CLAUDE_API_ORIGIN).await {
			Ok(hop) => Some(hop),
			Err(refusal) => return refusal.response(),
		}
	} else {
		None
	};
	let brokered = hop.is_some();
	let server_hop = hop.as_ref().is_some_and(|hop| hop.server);
	let upstream_url = hop.as_ref().map_or(service_url, |hop| hop.target.clone());
	let selected = if let Some(hop) = &hop {
		&hop.client
	} else {
		match admission.destination {
			aidash_domain::keyless::Destination::PublicOnly => &public,
			aidash_domain::keyless::Destination::Permitted => &client,
			aidash_domain::keyless::Destination::Forbidden => {
				return refuse(StatusCode::FORBIDDEN, "destination_forbidden");
			}
		}
	};
	let attach_header = admission.attach.header();
	let mut upstream = selected
		.request(request.method().clone(), upstream_url)
		.headers(attachment::filtered(request.headers(), attach_header));
	if let Some(hop) = hop {
		upstream = upstream.header(SECRET_CALL, hop.proof);
	} else if let Some(secret) = &admission.credential {
		upstream = match &admission.attach {
			aidash_capability::workspace_secret::Attach::Bearer => {
				upstream.bearer_auth(secret.expose_secret())
			}
			aidash_capability::workspace_secret::Attach::Header { name } => {
				let Ok(mut value) = hyper::header::HeaderValue::from_str(secret.expose_secret())
				else {
					return refuse(StatusCode::FAILED_DEPENDENCY, "secret_unavailable");
				};
				value.set_sensitive(true);
				upstream.header(name, value)
			}
		};
	} else {
		return refuse(StatusCode::FAILED_DEPENDENCY, "secret_unavailable");
	}
	let label = Label {
		service: "external_agent_gateway".to_owned(),
		method: request.method().to_string(),
	};
	let revocation = settings.revocations.subscribe((
		aidash_domain::egress::ScopeId {
			workspace_id: authority.workspace_id,
			run_id: authority.run_id,
		},
		authority.generation,
	));
	if scopes
		.external_agent_gateway_active(operation_id, &authority)
		.await
		.is_err()
	{
		return refuse(StatusCode::FORBIDDEN, "gateway_forbidden");
	}
	let (monitor, mut active_rx) = spawn_monitor(revocation, move || {
		let scopes = scopes.clone();
		async move {
			scopes
				.external_agent_gateway_active(operation_id, &authority)
				.await
		}
	});
	let monitor_guard = AbortOnDrop(monitor);
	let head = request.method() == hyper::Method::HEAD;
	let mut incoming = request.into_body().into_data_stream();
	let upload = async_stream::try_stream! {
		loop {
			let frame = tokio::time::timeout_at(deadline, tokio::time::timeout(IDLE, incoming.next()))
				.await
				.map_err(|_| io_error("operation_expired"))?
				.map_err(|_| io_error("egress_idle_timeout"))?;
			let Some(frame) = frame else { break; };
			yield frame.map_err(|_| io_error("egress_upload_interrupted"))?;
		}
	}
	.map_err(|error: BoxError| error);
	// allow-same-task-mux: pure egress external-agent gateway upload send racing cancellation watch; no DB tx, provider, or Runner work
	let response = match tokio::select! {
		biased;
		refusal = stopped(&mut active_rx) => return refusal.response(),
		response = tokio::time::timeout_at(
			deadline,
			upstream.body(reqwest::Body::wrap_stream(upload)).send(),
		) => response,
	} {
		Ok(Ok(response)) => response,
		Ok(Err(error)) => {
			upstream_failed(&label, &upstream_cause(error));
			if server_hop {
				return failure(StatusCode::SERVICE_UNAVAILABLE, "broker_unavailable");
			}
			return failure(StatusCode::BAD_GATEWAY, "EGRESS_UNAVAILABLE");
		}
		Err(_) => return refuse(StatusCode::FORBIDDEN, "operation_expired"),
	};
	if brokered
		&& let Some(code) = response
			.headers()
			.get(BROKER_ERROR)
			.and_then(|value| value.to_str().ok())
	{
		let (status, code) = broker_failure(code);
		if broker_reports_failure(code) {
			upstream_failed(&label, code);
		}
		return failure(status, code);
	}
	let mut headers = attachment::filtered(response.headers(), attach_header);
	headers.insert("cache-control", "no-store".parse().unwrap());
	let status = response.status();
	if head || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED) {
		let mut result = Response::new(
			Full::new(Bytes::new())
				.map_err(|never| match never {})
				.boxed_unsync(),
		);
		*result.status_mut() = status;
		*result.headers_mut() = headers;
		return result;
	}
	let mut downstream = response.bytes_stream();
	let bridge_active = active_rx.clone();
	let output = async_stream::try_stream! {
		let _monitor = monitor_guard;
		loop {
			// allow-same-task-mux: pure egress external-agent gateway downstream read racing cancellation watch; no DB tx, provider, or Runner work
			let checked = tokio::select! {
				biased;
				refusal = stopped(&mut active_rx) => Err(refusal),
				next = tokio::time::timeout_at(deadline, tokio::time::timeout(IDLE, downstream.next())) => Ok(next),
			};
			let next = match checked {
				Ok(next) => next,
				Err(refusal) => {
					Err(io_error(refusal.code))?;
					unreachable!()
				}
			};
			let next = match next {
				Ok(Ok(next)) => next,
				_ => {
					upstream_failed(&label, "timed out");
					Err(io_error("egress_timeout"))?;
					unreachable!()
				}
			};
			let Some(bytes) = next else { break; };
			match bytes {
				Ok(bytes) => yield Frame::data(bytes),
				Err(error) => {
					upstream_failed(&label, &upstream_cause(error));
					Err(io_error("upstream_interrupted"))?;
					unreachable!()
				}
			}
		}
	};
	bridge_response(status, headers, output, bridge_active, None)
}

#[cfg(test)]
mod tests;

mod progress;
mod proxy;

/// Share API replica connections by Workspace under the same process resource
/// pressure rule as the Egress gateway. The caller holds the permit through
/// the final response body.
#[cfg(feature = "cloud-adapters")]
pub async fn web_request_slot(
	scope: &ScopeSettings,
	memory_limit: Option<u64>,
) -> aidash_application::Result<impl Send + use<>> {
	static MANAGER: std::sync::LazyLock<(tokio::sync::watch::Sender<bool>, proxy::TunnelManager)> =
		std::sync::LazyLock::new(|| {
			let (sender, receiver) = tokio::sync::watch::channel(false);
			(sender, proxy::TunnelManager::new(receiver))
		});
	let (_, manager) = &*MANAGER;
	let memory_limit = resources::memory_limit(memory_limit);
	let acquire = manager.acquire_watched(scope, || None);
	tokio::pin!(acquire);
	resources::sample(manager, memory_limit);
	loop {
		match tokio::time::timeout(resources::SAMPLE_INTERVAL, &mut acquire).await {
			Ok(result) => {
				return result
					.map(|(permit, _)| permit)
					.map_err(|(_, reason)| aidash_application::Error::Refused(reason.into()));
			}
			Err(_) => resources::sample(manager, memory_limit),
		}
	}
}

mod buffers;
mod resources;
pub use resources::ReplicaMemoryPressure;
