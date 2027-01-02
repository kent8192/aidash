//! Scope-authenticated forward proxy.

use super::{
	resources::under_pressure,
	revocations::{Execution, Revocation, Revocations},
};
use aidash_application::egress::{Direction, EgressScopes, RefusalTally, ScopeSettings};
use http_body_util::BodyExt;
use hyper::body::Body as _;
use std::{
	io,
	sync::{
		Arc,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

const BATCH: u64 = 1024 * 1024;
/// How long one debit may wait for the store before its Host connection ends.
/// A slow store is not a refusal: the connection stops moving bytes and waits,
/// and only the monitor's three failed checks decide that the store is gone
/// (ADR 0112). This bound names a debit stuck behind the daily row's lock (#909).
const DEBIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// The first pause after a debit the store did not answer; it doubles up to
/// [`DEBIT_RETRY_MAX`].
const DEBIT_RETRY: std::time::Duration = std::time::Duration::from_millis(250);
const DEBIT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(2);
/// The longest a refund may take, when a tunnel ends or a day turns.
const REFUND_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// A debit that waited [`DEBIT_WAIT`] without an answer.
const BUDGET_WAIT_TIMEOUT: &str = "egress_budget_wait_timeout";

/// Records the time since it was made when it is dropped, so that a debit cut
/// short by [`DEBIT_WAIT`] or a closing tunnel is still measured. Those are the
/// slow waits that the measurement is for (#909).
struct Elapsed(metrics::Histogram, tokio::time::Instant);
impl Drop for Elapsed {
	fn drop(&mut self) {
		self.0.record(self.1.elapsed().as_secs_f64());
	}
}
/// Counts a debit in flight for as long as it lives. A tunnel whose bytes wait
/// on the store, through the debit's retries and pauses, is busy rather than
/// quiet, so it does not make way for a waiting connection (#909 decision 2).
struct Charging<'a>(&'a AtomicUsize);
impl<'a> Charging<'a> {
	fn start(count: &'a AtomicUsize) -> Self {
		count.fetch_add(1, Ordering::Relaxed);
		Self(count)
	}
}
impl Drop for Charging<'_> {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}
/// A Pod can repeat these failures at will, by reaching a host that always fails
/// or by opening connections during a stall, so each kind logs at most one line
/// per interval. The rest go to `debug`, and the counters stay exact.
const FAILURE_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// One last try at the final record once the process is stopping. With a refund
/// of up to 5 s each way before it, this stays inside the 20 s application drain.
const STOPPING_ATTEMPT: std::time::Duration = std::time::Duration::from_secs(5);
/// A live connection, or one whose final record was never written.
const UNSETTLED: &str = "unsettled";
const INVALID_TARGET: &str = "invalid_proxy_target";
const WRITE_FAILED: &str = "write failed";
/// The client reset or stopped reading. A tunnel cannot see inside TLS, so this
/// may be a finished download or an abandoned one, and it is no failure of ours.
const CLIENT_CLOSED: &str = "egress_client_closed";

/// Failures of each kind since that kind's last log line.
#[derive(Default)]
pub(super) struct FailureLog {
	kinds: std::sync::Mutex<std::collections::HashMap<&'static str, ThinnedLine>>,
}
#[derive(Default)]
struct ThinnedLine {
	unlogged: u64,
	logged_at: Option<tokio::time::Instant>,
}
impl FailureLog {
	/// The number of failures a line should report, when one is due.
	fn due(&self, kind: &'static str) -> Option<u64> {
		let mut kinds = self.kinds.lock().unwrap();
		let line = kinds.entry(kind).or_default();
		line.unlogged += 1;
		if line
			.logged_at
			.is_some_and(|at| at.elapsed() < FAILURE_LOG_INTERVAL)
		{
			return None;
		}
		line.logged_at = Some(tokio::time::Instant::now());
		Some(std::mem::take(&mut line.unlogged))
	}

	/// Our own store or authority failed. A line names no destination.
	fn internal(&self, kind: &'static str, connection: Option<uuid::Uuid>, cause: &str) {
		let connection = connection.map(|id| id.to_string());
		let connection = connection.as_deref();
		match self.due(kind) {
			Some(failures) => tracing::error!(
				kind,
				connection,
				failures,
				cause,
				"Egress host connection failed"
			),
			None => tracing::debug!(kind, connection, cause, "Egress host connection failed"),
		}
	}
}

/// How one connection reports its failures. Under "allow all hosts" a Pod chooses
/// the host freely, so it stays out of the log; the connection's record has it.
#[derive(Clone, Default)]
pub(super) struct FailureReport {
	failures: Arc<FailureLog>,
	connection: uuid::Uuid,
	host: String,
}
impl FailureReport {
	fn cause(&self, cause: impl std::fmt::Display) -> String {
		let cause = cause.to_string();
		if self.host.is_empty() {
			return cause;
		}
		cause.replace(&self.host, "[host]")
	}

	fn upstream(&self, kind: &'static str, cause: impl std::fmt::Display) {
		metrics::counter!("aidash_egress_host_connection_failures_total", "kind" => kind)
			.increment(1);
		let cause = self.cause(cause);
		let connection = self.connection.to_string();
		match self.failures.due(kind) {
			Some(failures) => tracing::warn!(
				kind,
				connection,
				failures,
				cause,
				"Egress host connection failed"
			),
			None => tracing::debug!(kind, connection, cause, "Egress host connection failed"),
		}
	}

	fn internal(&self, kind: &'static str, cause: impl std::fmt::Display) {
		self.failures
			.internal(kind, Some(self.connection), &self.cause(cause));
	}
}

#[derive(Default)]
struct CapacityCounts {
	open: std::collections::HashMap<aidash_domain::WorkspaceId, usize>,
	total: usize,
	files_short: bool,
	memory_short: bool,
	waiting: std::collections::HashMap<Execution, usize>,
	waiting_total: usize,
	queue: std::collections::HashMap<
		aidash_domain::WorkspaceId,
		std::collections::VecDeque<uuid::Uuid>,
	>,
}

impl CapacityCounts {
	fn shortage(&self) -> bool {
		self.files_short || self.memory_short
	}
}

#[derive(Default)]
struct Capacity {
	counts: std::sync::Mutex<CapacityCounts>,
	changed: tokio::sync::Notify,
}

/// A tunnel idle this long makes way for a connection of its Scratch Space
/// that waits for a limit (#845). Clients keep CONNECT tunnels open between
/// requests, so without this a waiter would only get a slot once some tunnel
/// reached the five-minute idle timeout.
const RECLAIM_IDLE: std::time::Duration = std::time::Duration::from_secs(2);
/// How often an open tunnel looks for waiters.
const RECLAIM_CHECK: std::time::Duration = std::time::Duration::from_millis(500);
/// A tunnel closed to make way. The client opens another when it needs one.
const RECLAIMED: &str = "egress_idle_reclaimed";

/// How often a Scratch Space with waiting connections is checked, so that a
/// stopped Space ends their wait at once (#845 decision 2). One check serves
/// every waiting connection of a credential.
const WAIT_RECHECK: std::time::Duration = std::time::Duration::from_secs(1);

/// The answer to a connection whose Scratch Space stopped while it waited.
type Stopped = (hyper::StatusCode, &'static str);
pub(super) const FAIR_SHARE_REFUSAL: Stopped =
	(hyper::StatusCode::SERVICE_UNAVAILABLE, "egress_fair_share");

/// What lets a tunnel make way for its Scratch Space's waiting connections.
#[derive(Clone)]
struct Reclaim {
	manager: Arc<TunnelManager>,
	scope: Execution,
}

/// Hosts of one scope kept apart in a minute's tallies.
const TALLY_HOSTS: usize = 50;

/// Connections that ended before they held a limit, by scope, minute (since
/// the epoch), host and reason, until the next write (#845).
#[derive(Default)]
struct Tallies {
	counts: std::collections::HashMap<(Execution, i64, String, &'static str), u64>,
	/// Distinct hosts kept apart per scope and minute.
	hosts: std::collections::HashMap<(Execution, i64), usize>,
}

/// The hosts a scope that may reach any host reached this minute.
struct Reach {
	minute: i64,
	hosts: std::collections::HashSet<String>,
	told: bool,
}

/// Counts a connection dropped while waiting for a limit unless the gateway
/// itself is stopping.
struct PendingTally {
	manager: Arc<TunnelManager>,
	scope: ScopeSettings,
	host: String,
	armed: bool,
}
impl Drop for PendingTally {
	fn drop(&mut self) {
		if self.armed && !is_stopping(&self.manager.stopping) {
			self.manager.tally(&self.scope, &self.host, CLIENT_CLOSED);
		}
	}
}

type Watched = Arc<
	std::sync::Mutex<
		std::collections::HashMap<
			(Execution, String),
			tokio::sync::watch::Receiver<Option<Stopped>>,
		>,
	>,
>;

/// Whether a check of a waiting connection's Scratch Space decided that it may
/// not go on. A transient failure decides nothing: the connection keeps waiting
/// and is checked once more before it is forwarded.
fn stopped_by(
	checked: Result<aidash_application::Result<ScopeSettings>, tokio::time::error::Elapsed>,
) -> Option<Stopped> {
	use aidash_application::Error;
	use hyper::StatusCode;
	match checked {
		Ok(Err(Error::Refused(code))) if code == "egress_budget_exhausted" => {
			Some((StatusCode::TOO_MANY_REQUESTS, "egress_budget_exhausted"))
		}
		Ok(Err(Error::ForbiddenBecause(_) | Error::Unauthorized)) => {
			Some((StatusCode::FORBIDDEN, "egress_credential_revoked"))
		}
		_ => None,
	}
}

/// Tracks authenticated Host connections and External service requests.
pub(super) struct TunnelManager {
	pub(super) revocations: Revocations,
	pub(super) buffers: Arc<super::buffers::BufferPool>,
	capacity: Arc<Capacity>,
	tallies: std::sync::Mutex<Tallies>,
	reach: std::sync::Mutex<std::collections::HashMap<aidash_domain::egress::ScopeId, Reach>>,
	/// The check of each credential that has connections waiting, which tells
	/// them when their Scratch Space stopped.
	watched: Watched,
	tasks: std::sync::Mutex<tokio::task::JoinSet<()>>,
	stopping: tokio::sync::watch::Receiver<bool>,
	pub(super) failures: Arc<FailureLog>,
	/// Hosts that tests send to a loopback stand-in (see
	/// [`super::serve_with_test_upstreams`]). Absent from production builds.
	#[cfg(any(test, feature = "test-support"))]
	routes: std::collections::HashMap<String, std::net::SocketAddr>,
}
struct TunnelLease {
	permit: Arc<TunnelPermit>,
	manager: Arc<TunnelManager>,
}
pub(super) struct TunnelPermit {
	pub(super) revocation: Revocation,
	capacity: Arc<Capacity>,
	workspace_id: aidash_domain::WorkspaceId,
}
impl Drop for TunnelPermit {
	fn drop(&mut self) {
		let mut counts = self.capacity.counts.lock().unwrap();
		let open = counts.open.get_mut(&self.workspace_id).unwrap();
		*open -= 1;
		metrics::gauge!("aidash_egress_open_connections", "workspace_id" => self.workspace_id.to_string())
			.set(*open as f64);
		if *open == 0 {
			counts.open.remove(&self.workspace_id);
		}
		counts.total -= 1;
		metrics::gauge!("aidash_egress_open_connections_total").set(counts.total as f64);
		if counts.shortage() && counts.waiting_total != 0 {
			self.capacity.changed.notify_waiters();
		}
	}
}

/// Counts a waiter until admission, cancellation or shutdown.
struct WaitTurn {
	capacity: Arc<Capacity>,
	scope: Execution,
	ticket: uuid::Uuid,
}
impl Drop for WaitTurn {
	fn drop(&mut self) {
		let mut counts = self.capacity.counts.lock().unwrap();
		let waiting = counts.waiting.get_mut(&self.scope).unwrap();
		*waiting -= 1;
		if *waiting == 0 {
			counts.waiting.remove(&self.scope);
		}
		let queue = counts.queue.get_mut(&self.scope.0.workspace_id).unwrap();
		if queue.front() == Some(&self.ticket) {
			queue.pop_front();
			self.capacity.changed.notify_waiters();
		} else {
			queue.retain(|ticket| *ticket != self.ticket);
		}
		if queue.is_empty() {
			counts.queue.remove(&self.scope.0.workspace_id);
		}
		counts.waiting_total -= 1;
		metrics::gauge!("aidash_egress_waiting_connections").set(counts.waiting_total as f64);
	}
}
impl TunnelManager {
	pub(super) fn new(stopping: tokio::sync::watch::Receiver<bool>) -> Self {
		Self {
			buffers: Arc::default(),
			revocations: Revocations::default(),
			capacity: Arc::default(),
			tallies: Default::default(),
			reach: Default::default(),
			watched: Default::default(),
			tasks: std::sync::Mutex::new(tokio::task::JoinSet::new()),
			stopping,
			failures: Arc::default(),
			#[cfg(any(test, feature = "test-support"))]
			routes: Default::default(),
		}
	}

	/// Sends Host connections for each named host to its loopback stand-in
	/// instead of resolving the name.
	#[cfg(any(test, feature = "test-support"))]
	pub(super) fn with_routes(
		mut self,
		routes: std::collections::HashMap<String, std::net::SocketAddr>,
	) -> Self {
		self.routes = routes;
		self
	}

	/// The addresses a Host connection may reach. Only a host a test routed is
	/// exempt from the public-address rule; every other host is resolved and
	/// checked as in production.
	async fn addresses(
		&self,
		host: &str,
		port: u16,
		resolve: impl AsyncFnOnce(&str, u16) -> io::Result<Vec<std::net::SocketAddr>>,
	) -> io::Result<Vec<std::net::SocketAddr>> {
		#[cfg(any(test, feature = "test-support"))]
		if let Some(address) = self.routes.get(&host.to_ascii_lowercase()) {
			return Ok(vec![*address]);
		}
		resolve(host, port).await
	}

	pub(super) fn update_pressure(&self, files: Option<f64>, memory: Option<f64>) {
		let mut counts = self.capacity.counts.lock().unwrap();
		let previous = (counts.files_short, counts.memory_short);
		counts.files_short = under_pressure(counts.files_short, files);
		counts.memory_short = under_pressure(counts.memory_short, memory);
		if previous != (counts.files_short, counts.memory_short) {
			metrics::gauge!("aidash_egress_resource_shortage").set(f64::from(counts.shortage()));
			metrics::gauge!("aidash_egress_resource_shortage_by_type", "resource" => "open_files")
				.set(f64::from(counts.files_short));
			metrics::gauge!("aidash_egress_resource_shortage_by_type", "resource" => "memory")
				.set(f64::from(counts.memory_short));
			self.capacity.changed.notify_waiters();
		}
	}

	#[cfg(test)]
	fn try_acquire(&self, scope: &ScopeSettings) -> Option<TunnelPermit> {
		let mut counts = self.capacity.counts.lock().unwrap();
		let revocation = self
			.revocations
			.subscribe((scope.id, scope.execution_generation));
		self.try_admit(&mut counts, &scope.id, None, &revocation)
			.unwrap()
	}

	fn try_admit(
		&self,
		counts: &mut CapacityCounts,
		scope: &aidash_domain::egress::ScopeId,
		ticket: Option<uuid::Uuid>,
		revocation: &Revocation,
	) -> Result<Option<TunnelPermit>, Stopped> {
		if revocation.revoked() {
			return Err((hyper::StatusCode::FORBIDDEN, "egress_credential_revoked"));
		}
		let workspace_id = &scope.workspace_id;
		let open = counts.open.get(workspace_id).copied().unwrap_or(0);
		// Comparing to the floored mean is exact for integer connection counts.
		let over_share = open > counts.total / counts.open.len().max(1);
		if counts.memory_short {
			if over_share {
				return Err(FAIR_SHARE_REFUSAL);
			}
		} else if (counts.files_short && over_share)
			|| counts
				.queue
				.get(workspace_id)
				.is_some_and(|queue| queue.front().copied() != ticket)
		{
			return Ok(None);
		}
		counts.open.insert(*workspace_id, open + 1);
		counts.total += 1;
		metrics::gauge!("aidash_egress_open_connections", "workspace_id" => workspace_id.to_string())
			.set((open + 1) as f64);
		metrics::gauge!("aidash_egress_open_connections_total").set(counts.total as f64);
		if counts.shortage() && counts.waiting_total != 0 {
			self.capacity.changed.notify_waiters();
		}
		Ok(Some(TunnelPermit {
			revocation: revocation.clone(),
			capacity: self.capacity.clone(),
			workspace_id: *workspace_id,
		}))
	}

	/// Waits through open-file pressure while observing credential revocation
	/// and shutdown. Memory pressure refuses excess connections promptly.
	pub(super) async fn acquire_watched(
		&self,
		scope: &ScopeSettings,
		watch: impl FnOnce() -> Option<tokio::sync::watch::Receiver<Option<Stopped>>>,
	) -> Result<(TunnelPermit, std::time::Duration), Stopped> {
		let execution = (scope.id, scope.execution_generation);
		let mut revocation = self.revocations.subscribe(execution);
		let scope = &scope.id;
		let mut stopping = self.stopping.clone();
		let shutdown = (hyper::StatusCode::SERVICE_UNAVAILABLE, "egress_stopping");
		if is_stopping(&stopping) {
			return Err(shutdown);
		}
		let started = tokio::time::Instant::now();
		let turn = {
			let mut counts = self.capacity.counts.lock().unwrap();
			if let Some(permit) = self.try_admit(&mut counts, scope, None, &revocation)? {
				return Ok((permit, std::time::Duration::ZERO));
			}
			let ticket = uuid::Uuid::new_v4();
			*counts.waiting.entry(execution).or_default() += 1;
			counts
				.queue
				.entry(scope.workspace_id)
				.or_default()
				.push_back(ticket);
			counts.waiting_total += 1;
			metrics::gauge!("aidash_egress_waiting_connections").set(counts.waiting_total as f64);
			WaitTurn {
				capacity: self.capacity.clone(),
				scope: execution,
				ticket,
			}
		};
		let watched = watch();
		let space_stopped = async move {
			if let Some(mut watched) = watched
				&& let Ok(stopped) = watched.wait_for(Option::is_some).await
				&& let Some(stopped) = *stopped
			{
				return stopped;
			}
			std::future::pending().await
		};
		tokio::pin!(space_stopped);
		let _elapsed = Elapsed(
			metrics::histogram!("aidash_egress_fair_share_wait_seconds"),
			started,
		);
		loop {
			let changed = self.capacity.changed.notified();
			tokio::pin!(changed);
			changed.as_mut().enable();
			if is_stopping(&stopping) {
				return Err(shutdown);
			}
			{
				let mut counts = self.capacity.counts.lock().unwrap();
				if let Some(permit) =
					self.try_admit(&mut counts, scope, Some(turn.ticket), &revocation)?
				{
					return Ok((permit, started.elapsed()));
				}
			}
			// allow-same-task-mux: pure in-memory egress admission wait racing Notify, shutdown watch, and space stop; no DB tx, provider, or Runner work
			tokio::select! {
				_ = revocation.cancelled() => return Err((hyper::StatusCode::FORBIDDEN, "egress_credential_revoked")),
				_ = changed => {},
				_ = stopping.changed() => {},
				stopped = &mut space_stopped => return Err(stopped),
			}
		}
	}
	/// Counts a connection that ended before it held a limit. A minute keeps
	/// at most `TALLY_HOSTS` hosts of one scope apart; Sandboxed code chooses
	/// the host names, so the rest are counted together under an empty host.
	pub(super) fn tally(&self, scope: &ScopeSettings, host: &str, reason: &'static str) {
		let minute = chrono::Utc::now().timestamp().div_euclid(60);
		let mut tallies = self.tallies.lock().unwrap();
		let scope = (scope.id, scope.execution_generation);
		let key = (scope, minute, host.to_owned(), reason);
		let key = if tallies.counts.contains_key(&key) {
			key
		} else {
			let hosts = tallies.hosts.entry((scope, minute)).or_default();
			if *hosts >= TALLY_HOSTS {
				(scope, minute, String::new(), reason)
			} else {
				*hosts += 1;
				key
			}
		};
		*tallies.counts.entry(key).or_default() += 1;
	}
	/// Writes the tallies counted so far. A failed write loses those counts,
	/// which the log and `aidash_egress_settle_failures_total` say.
	pub(super) async fn flush_tallies(&self, scopes: &dyn EgressScopes) {
		let taken = std::mem::take(&mut *self.tallies.lock().unwrap());
		let current = chrono::Utc::now().timestamp().div_euclid(60);
		self.reach
			.lock()
			.unwrap()
			.retain(|_, reach| reach.minute == current);
		if taken.counts.is_empty() {
			return;
		}
		let tallies = taken
			.counts
			.into_iter()
			.map(
				|(((scope, execution_generation), minute, host, reason), count)| RefusalTally {
					scope,
					execution_generation,
					minute: chrono::DateTime::from_timestamp(minute * 60, 0).unwrap_or_default(),
					host,
					reason: reason.to_owned(),
					count,
				},
			)
			.collect();
		let cause = match tokio::time::timeout(
			super::SETTLE_ATTEMPT,
			scopes.record_refusals(tallies),
		)
		.await
		{
			Ok(Ok(())) => return,
			Ok(Err(error)) => error.to_string(),
			Err(_) => "attempt timed out".to_owned(),
		};
		super::settle_failure("refusal_tallies", "abandoned");
		self.failures.internal("refusal_tallies", None, &cause);
	}
	/// Notes a host reached by a scope that may reach any host, and says whether
	/// the scope has just passed its anomaly rule's distinct hosts for the
	/// minute. Each scope is reported once a minute at most.
	fn reached(&self, scope: &ScopeSettings, host: &str) -> Option<usize> {
		let minute = chrono::Utc::now().timestamp().div_euclid(60);
		let mut reach = self.reach.lock().unwrap();
		let entry = reach.entry(scope.id).or_insert_with(|| Reach {
			minute,
			hosts: Default::default(),
			told: false,
		});
		if entry.minute != minute {
			*entry = Reach {
				minute,
				hosts: Default::default(),
				told: false,
			};
		}
		if entry.told {
			return None;
		}
		entry.hosts.insert(host.to_owned());
		let hosts = entry.hosts.len();
		if hosts > scope.anomaly.distinct_hosts_per_minute as usize {
			entry.told = true;
			entry.hosts = Default::default();
			return Some(hosts);
		}
		None
	}
	/// The check that tells a credential's waiting connections their Scratch
	/// Space stopped. One task checks every `WAIT_RECHECK` for all of them, so
	/// a burst of waiters costs the store one read a second (#845 decision 28),
	/// and it ends once none of them waits any longer.
	pub(super) fn watch_space(
		&self,
		scopes: Arc<dyn EgressScopes>,
		scope: &ScopeSettings,
		token: &str,
	) -> tokio::sync::watch::Receiver<Option<Stopped>> {
		let mut watched = self.watched.lock().unwrap();
		let key = ((scope.id, scope.execution_generation), token.to_owned());
		if let Some(receiver) = watched.get(&key) {
			return receiver.clone();
		}
		let (sender, receiver) = tokio::sync::watch::channel(None);
		watched.insert(key.clone(), receiver.clone());
		let all = self.watched.clone();
		let (scope, token) = (scope.clone(), token.to_owned());
		tokio::spawn(async move {
			let mut checks = tokio::time::interval(WAIT_RECHECK);
			checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
			checks.tick().await;
			loop {
				checks.tick().await;
				{
					// Waiters subscribe under this lock, so none can join a
					// check that is about to end.
					let mut watched = all.lock().unwrap();
					if sender.receiver_count() <= 1 {
						watched.remove(&key);
						return;
					}
				}
				let checked = tokio::time::timeout(
					WAIT_RECHECK * 5,
					super::live_scope(&*scopes, &scope, &token),
				)
				.await;
				if let Some(stopped) = stopped_by(checked) {
					sender.send_replace(Some(stopped));
					all.lock().unwrap().remove(&key);
					return;
				}
			}
		});
		receiver
	}
	/// Whether a connection of this Scratch Space waits for a limit now.
	fn has_waiters(&self, scope: &Execution) -> bool {
		self.capacity
			.counts
			.lock()
			.unwrap()
			.waiting
			.contains_key(scope)
	}
	pub(super) async fn drain(&self) {
		loop {
			let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
			if tasks.is_empty() {
				break;
			}
			while tasks.join_next().await.is_some() {}
		}
	}
}

/// Reserve before forwarding. A crash can leave unused reservation charged,
/// but never permits traffic beyond the durable daily budget.
pub(super) struct Batch {
	scopes: Arc<dyn EgressScopes>,
	settings: ScopeSettings,
	direction: Direction,
	day: chrono::NaiveDate,
	remaining: u64,
	cumulative: u64,
	unused: u64,
	reported: u64,
	failure: FailureReport,
	/// Why the store last did not answer a debit, for a connection that ends
	/// waiting on it.
	unanswered: Option<String>,
}
/// A failed debit, named so that `tunnel_ended` tells our own store from the
/// upstream. A decision keeps the code it was made with.
fn debit_failed(error: aidash_application::Error) -> io::Error {
	use aidash_application::Error;
	match error {
		Error::Refused(code) => io::Error::other(code),
		Error::ForbiddenBecause(_) | Error::Unauthorized => {
			io::Error::other("egress_credential_revoked")
		}
		error => io::Error::other(format!("egress_authority_unavailable: {error}")),
	}
}
/// Whether the store answered a debit with a decision. Anything else is a store
/// that did not answer, and the debit is tried again (#909).
fn debit_decided(error: &aidash_application::Error) -> bool {
	aidash_application::egress::DebitRefusal::of(error).is_some()
		|| matches!(error, aidash_application::Error::Refused(_))
}
impl Batch {
	pub(super) fn new(
		scopes: Arc<dyn EgressScopes>,
		settings: ScopeSettings,
		direction: Direction,
		failure: FailureReport,
	) -> Self {
		Self {
			scopes,
			settings,
			direction,
			day: chrono::Utc::now().date_naive(),
			remaining: 0,
			cumulative: 0,
			unused: 0,
			reported: 0,
			failure,
			unanswered: None,
		}
	}
	pub(super) fn consume(&mut self, bytes: u64) {
		self.remaining = self.remaining.saturating_sub(bytes);
	}
	pub(super) async fn charge(&mut self, bytes: usize) -> io::Result<()> {
		let day = chrono::Utc::now().date_naive();
		if day != self.day {
			self.report_forwarded().await?;
			self.unused = self.unused.saturating_add(self.remaining);
			if self.remaining != 0 {
				// Reported like the refund that ends a tunnel, which this one is.
				// The day's unused bytes stay counted; the connection goes on.
				let remaining = self.remaining;
				let previous = self.day;
				if let Err(error) = self.refund(remaining, previous).await {
					super::settle_failure("refund", "abandoned");
					self.failure.internal("refund", &error);
				}
			}
			self.day = day;
			self.remaining = 0;
		}
		let bytes = bytes as u64;
		if self.remaining < bytes {
			self.report_forwarded().await?;
			let need = bytes - self.remaining;
			let amount = BATCH.max(need);
			match self.debit(amount, day).await {
				Ok(()) => self.remaining += amount,
				Err(aidash_application::Error::Refused(code))
					if code == "egress_budget_exhausted" && amount != need =>
				{
					self.debit(need, day).await.map_err(debit_failed)?;
					self.remaining += need;
				}
				Err(error) => return Err(debit_failed(error)),
			}
		}
		Ok(())
	}
	/// Debits until the store decides. A store that does not answer is tried
	/// again; the caller bounds the whole wait with [`DEBIT_WAIT`].
	/// Every retry uses the same cumulative target, including after a lost commit answer.
	async fn debit(
		&mut self,
		amount: u64,
		day: chrono::NaiveDate,
	) -> std::result::Result<(), aidash_application::Error> {
		let _elapsed = Elapsed(
			metrics::histogram!("aidash_egress_debit_seconds"),
			tokio::time::Instant::now(),
		);
		let target = self.cumulative.checked_add(amount).ok_or(
			aidash_application::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
		)?;
		let mut pause = DEBIT_RETRY;
		let result = loop {
			match self
				.scopes
				.debit(
					&self.settings,
					self.direction,
					target,
					day,
					self.failure.connection,
				)
				.await
			{
				Err(error) if !debit_decided(&error) => {
					metrics::counter!("aidash_egress_debit_retries_total").increment(1);
					tracing::debug!(%error, "the store did not answer a debit; trying again");
					self.unanswered = Some(error.to_string());
					tokio::time::sleep(pause).await;
					pause = (pause * 2).min(DEBIT_RETRY_MAX);
				}
				result => break result,
			}
		};
		self.unanswered = None;
		if result.is_ok() {
			self.cumulative = target;
		}
		result
	}
	pub(super) async fn report_forwarded(&mut self) -> io::Result<()> {
		let actual = self
			.cumulative
			.saturating_sub(self.unused)
			.saturating_sub(self.remaining);
		if actual == self.reported {
			return Ok(());
		}
		let mut delay = DEBIT_RETRY;
		loop {
			match self
				.scopes
				.report_forwarded(
					&self.settings,
					self.failure.connection,
					self.direction,
					actual,
					self.day,
				)
				.await
			{
				Ok(()) => break,
				Err(error) if debit_decided(&error) => return Err(debit_failed(error)),
				Err(error) => {
					self.unanswered = Some(error.to_string());
					tokio::time::sleep(delay).await;
					delay = (delay * 2).min(DEBIT_RETRY_MAX);
				}
			}
		}
		self.unanswered = None;
		self.reported = actual;
		Ok(())
	}

	/// Returns unused bytes of `day`, waiting at most [`REFUND_WAIT`].
	async fn refund(&self, bytes: u64, day: chrono::NaiveDate) -> io::Result<()> {
		let started = tokio::time::Instant::now();
		let result = tokio::time::timeout(
			REFUND_WAIT,
			self.scopes
				.refund(&self.settings, self.direction, bytes, day),
		)
		.await;
		metrics::histogram!("aidash_egress_refund_seconds").record(started.elapsed().as_secs_f64());
		match result {
			Ok(Ok(())) => Ok(()),
			Ok(Err(error)) => Err(io::Error::other(format!("egress_refund_failed: {error}"))),
			Err(_) => Err(io::Error::other("egress_refund_timeout")),
		}
	}
}
impl Batch {
	/// Returns the unused reservation. A refund that fails leaves those bytes
	/// counted for the day; it does not change how the connection ended (#909).
	pub(super) async fn settle(&mut self) -> io::Result<()> {
		let remaining = std::mem::take(&mut self.remaining);
		if remaining != 0 {
			self.refund(remaining, self.day).await?;
		}
		Ok(())
	}
}

#[allow(clippy::too_many_arguments)] // Each relay direction tracks its own transfer state.
async fn pump<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
	mut read: R,
	mut write: W,
	buffers: &super::buffers::BufferPool,
	batch: &mut Batch,
	activity: tokio::sync::watch::Sender<()>,
	charging: &AtomicUsize,
	mut cancel: tokio::sync::watch::Receiver<bool>,
	count: Arc<AtomicU64>,
) -> io::Result<()> {
	loop {
		if *cancel.borrow() {
			return Err(io::Error::other("egress_cancelled"));
		}
		// allow-same-task-mux: pure egress TCP byte pump read racing cancel watch; no DB tx, provider, or Runner work
		let (buffer, n) = tokio::select! {
			chunk = buffers.read(&mut read) => chunk?,
			_ = cancel.changed() => return Err(io::Error::other("egress_cancelled")),
		};
		if n == 0 {
			drop(buffer);
			// allow-same-task-mux: pure egress TCP byte pump shutdown racing cancel watch; no DB tx, provider, or Runner work
			return tokio::select! {
				result = write.shutdown() => result,
				_ = cancel.changed() => Err(io::Error::other("egress_cancelled")),
			};
		}
		activity.send_replace(());
		{
			let _charging = Charging::start(charging);
			// allow-same-task-mux: pure egress byte-budget debit wait racing cancel watch; no DB tx, provider, or Runner work
			tokio::select! {
				result = tokio::time::timeout(DEBIT_WAIT, batch.charge(n)) => result.map_err(|_| match batch.unanswered.take() {
					Some(cause) => io::Error::other(format!("{BUDGET_WAIT_TIMEOUT}: {cause}")),
					None => io::Error::other(BUDGET_WAIT_TIMEOUT),
				})??,
				_ = cancel.changed() => return Err(io::Error::other("egress_cancelled")),
			}
		}
		let mut written = 0;
		while written < n {
			if *cancel.borrow() {
				return Err(io::Error::other("egress_cancelled"));
			}
			// allow-same-task-mux: pure egress TCP byte pump write racing cancel watch; no DB tx, provider, or Runner work
			let result = tokio::select! {
				result = write.write(&buffer.bytes()[written..n]) => result,
				_ = cancel.changed() => return Err(io::Error::other("egress_cancelled")),
			};
			match result {
				Ok(0) => {
					return Err(io::Error::new(io::ErrorKind::WriteZero, "upstream closed"));
				}
				Ok(bytes) => {
					activity.send_replace(());
					written += bytes;
					batch.remaining -= bytes as u64;
					count.fetch_add(bytes as u64, Ordering::Relaxed);
				}
				// Only a failed read keeps its kind, so that a tunnel can tell which
				// side went away.
				Err(error) => {
					return Err(io::Error::other(format!("{WRITE_FAILED}: {error}")));
				}
			}
		}
	}
}

#[cfg(test)]
async fn tunnel<C, U>(
	client: C,
	upstream: U,
	scopes: Arc<dyn EgressScopes>,
	settings: ScopeSettings,
) -> (u64, u64, io::Result<()>)
where
	C: AsyncRead + AsyncWrite + Unpin,
	U: AsyncRead + AsyncWrite + Unpin,
{
	let (_stop, receiver) = tokio::sync::watch::channel(false);
	tunnel_controlled(
		client,
		upstream,
		scopes,
		settings,
		"token".into(),
		"registry.npmjs.org".into(),
		TunnelReports::default(),
		receiver,
	)
	.await
}

#[derive(Default)]
struct TunnelReports {
	revocation: Option<Revocation>,
	buffers: Arc<super::buffers::BufferPool>,
	settle_ms: Arc<AtomicU64>,
	sent: Arc<AtomicU64>,
	received: Arc<AtomicU64>,
	failure: FailureReport,
	/// `None` where nothing waits on the tunnel's slot, as in unit tests.
	reclaim: Option<Reclaim>,
}

#[allow(clippy::too_many_arguments)] // The tunnel binds both streams, authority and lifecycle state.
async fn tunnel_controlled<C, U>(
	client: C,
	upstream: U,
	scopes: Arc<dyn EgressScopes>,
	settings: ScopeSettings,
	credential: String,
	host: String,
	counts: TunnelReports,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> (u64, u64, io::Result<()>)
where
	C: AsyncRead + AsyncWrite + Unpin,
	U: AsyncRead + AsyncWrite + Unpin,
{
	let (client_read, client_write) = tokio::io::split(client);
	let (upstream_read, upstream_write) = tokio::io::split(upstream);
	let buffers = counts.buffers;
	let sent = counts.sent;
	let received = counts.received;
	let failure = counts.failure;
	let settle_ms = counts.settle_ms;
	let reclaim = counts.reclaim;
	let mut sent_batch = Batch::new(
		scopes.clone(),
		settings.clone(),
		Direction::Sent,
		failure.clone(),
	);
	let mut received_batch = Batch::new(
		scopes.clone(),
		settings.clone(),
		Direction::Received,
		failure.clone(),
	);
	let (activity_tx, mut activity_rx) = tokio::sync::watch::channel(());
	let charging = AtomicUsize::new(0);
	let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
	let result = {
		let transfer = async {
			let send = async {
				let result = pump(
					client_read,
					upstream_write,
					&buffers,
					&mut sent_batch,
					activity_tx.clone(),
					&charging,
					cancel_rx.clone(),
					sent.clone(),
				)
				.await;
				if result.is_err() {
					cancel_tx.send_replace(true);
				}
				result.map_err(|error| match error.kind() {
					io::ErrorKind::ConnectionReset => io::Error::other(CLIENT_CLOSED),
					_ => error,
				})
			};
			let receive = async {
				let result = pump(
					upstream_read,
					client_write,
					&buffers,
					&mut received_batch,
					activity_tx.clone(),
					&charging,
					cancel_rx.clone(),
					received.clone(),
				)
				.await;
				if result.is_err() {
					cancel_tx.send_replace(true);
				}
				result.map_err(|error| {
					if error.to_string().starts_with(WRITE_FAILED) {
						io::Error::other(CLIENT_CLOSED)
					} else {
						error
					}
				})
			};
			// allow-same-task-mux: pure bidirectional egress TCP tunnel pump; no DB tx, provider, or Runner work
			let (sent, received) = tokio::join!(send, receive);
			match (sent, received) {
				(Err(first), Err(second)) if first.to_string() == "egress_cancelled" => Err(second),
				(Err(first), _) => Err(first),
				(_, result) => result,
			}
		};
		tokio::pin!(transfer);
		let lifetime = tokio::time::sleep(settings.tunnel_limits.max_lifetime);
		tokio::pin!(lifetime);
		let idle = tokio::time::sleep(settings.tunnel_limits.idle_timeout);
		tokio::pin!(idle);
		let monitor = async {
			let mut checks = tokio::time::interval(std::time::Duration::from_secs(4));
			checks.tick().await;
			let mut failures = 0;
			loop {
				checks.tick().await;
				let started = tokio::time::Instant::now();
				let checked = tokio::time::timeout(
					std::time::Duration::from_secs(1),
					super::live_scope(&*scopes, &settings, &credential),
				)
				.await;
				metrics::histogram!("aidash_egress_host_connection_check_seconds")
					.record(started.elapsed().as_secs_f64());
				let cause = match checked {
					Ok(Ok(current)) => {
						failures = 0;
						if let Err(code) = current.permits_tunnel(&host) {
							let reason = if code == "egress_host_forbidden" {
								"egress_host_revoked"
							} else {
								code
							};
							break io::Error::other(reason);
						}
						continue;
					}
					Ok(Err(aidash_application::Error::Refused(code))) => {
						break io::Error::other(code);
					}
					Ok(Err(
						aidash_application::Error::ForbiddenBecause(_)
						| aidash_application::Error::Unauthorized,
					)) => break io::Error::other("egress_credential_revoked"),
					Ok(Err(error)) => error.to_string().replace(&credential, "[token]"),
					Err(_) => "the check timed out".to_owned(),
				};
				failures += 1;
				if failures >= 3 {
					break io::Error::other(format!("egress_authority_unavailable: {cause}"));
				}
			}
		};
		tokio::pin!(monitor);
		let revoked = async move {
			match counts.revocation {
				Some(mut signal) => signal.cancelled().await,
				None => std::future::pending().await,
			}
		};
		tokio::pin!(revoked);
		let mut quiet_since = tokio::time::Instant::now();
		let mut reclaim_check = tokio::time::interval(RECLAIM_CHECK);
		reclaim_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
		let stopped = loop {
			if *stopping.borrow() {
				break (Some(io::Error::other("egress_shutdown")), None);
			}
			// allow-same-task-mux: pure egress tunnel supervisor racing transfer, idle/lifetime timers, reclaim check, shutdown watch, and authority monitor; no DB tx, provider, or Runner work
			tokio::select! {
				biased;
				_ = &mut revoked => break (Some(io::Error::other("egress_credential_revoked")), None),
				_ = &mut lifetime => break (Some(io::Error::new(io::ErrorKind::TimedOut, "egress_lifetime_exceeded")), None),
				changed = stopping.changed() => if changed.is_err() || *stopping.borrow() { break (Some(io::Error::other("egress_shutdown")), None); },
				error = &mut monitor => break (Some(error), None),
				result = &mut transfer => break (None, Some(result)),
				_ = &mut idle => break (Some(io::Error::new(io::ErrorKind::TimedOut, "egress_idle_timeout")), None),
				_ = activity_rx.changed() => {
					quiet_since = tokio::time::Instant::now();
					idle.as_mut().reset(quiet_since + settings.tunnel_limits.idle_timeout);
				},
				_ = reclaim_check.tick(), if reclaim.is_some() => {
					// A debit in flight is not quiet, and quiet starts again once
					// it ends. Gating on the count alone is not enough: `select!`
					// may run this tick after a debit lands but before its write
					// reports activity, with `quiet_since` from before the debit.
					if charging.load(Ordering::Relaxed) != 0 {
						quiet_since = tokio::time::Instant::now();
					} else if let Some(reclaim) = &reclaim
						&& quiet_since.elapsed() >= RECLAIM_IDLE
						&& reclaim.manager.has_waiters(&reclaim.scope)
					{
						metrics::counter!("aidash_egress_host_connection_reclaimed_total").increment(1);
						break (Some(io::Error::other(RECLAIMED)), None);
					}
				},
			}
		};
		cancel_tx.send_replace(true);
		match stopped {
			(Some(error), _) => {
				let _ = transfer.await;
				Err(error)
			}
			(None, Some(result)) => result,
			(None, None) => unreachable!(),
		}
	};
	// The bytes have already moved, so a refund that fails or times out is the
	// store's loss only: it is counted and reported, and the connection ends
	// the way its transfer did (#909).
	let settling = std::time::Instant::now();
	// The terminal audit retries any tail that this bounded attempt could not post.
	// allow-same-task-mux: pure egress proxy final forwarded-byte HTTP reports; no DB tx, provider, or Runner work
	let _ = tokio::join!(
		tokio::time::timeout(REFUND_WAIT, sent_batch.report_forwarded()),
		tokio::time::timeout(REFUND_WAIT, received_batch.report_forwarded()),
	);
	let sent_settle = sent_batch.settle().await;
	let received_settle = received_batch.settle().await;
	settle_ms.store(
		settling.elapsed().as_millis().min(u64::MAX as u128) as u64,
		Ordering::Relaxed,
	);
	for settled in [sent_settle, received_settle] {
		if let Err(error) = settled {
			super::settle_failure("refund", "abandoned");
			failure.internal("refund", &error);
		}
	}
	(
		sent.load(Ordering::Relaxed),
		received.load(Ordering::Relaxed),
		result,
	)
}

/// Resolve once and connect to the verified addresses, preventing DNS rebinding.
pub(super) async fn public_addresses(
	host: &str,
	port: u16,
) -> io::Result<Vec<std::net::SocketAddr>> {
	let lookup = host
		.strip_prefix('[')
		.and_then(|value| value.strip_suffix(']'))
		.unwrap_or(host);
	let addresses: Vec<_> =
		tokio::time::timeout(super::IDLE, tokio::net::lookup_host((lookup, port)))
			.await
			.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "egress_dns_timeout"))??
			.collect();
	if addresses.is_empty()
		|| addresses
			.iter()
			.any(|address| !aidash_domain::capabilities::outbound::public_ip(address.ip()))
	{
		return Err(io::Error::new(
			io::ErrorKind::PermissionDenied,
			"destination_forbidden",
		));
	}
	Ok(addresses)
}

pub(super) struct Audit {
	execution_generation: aidash_domain::ExecutionGeneration,
	admission_ms: Option<u64>,
	settle_ms: Arc<AtomicU64>,
	id: uuid::Uuid,
	manager: Arc<TunnelManager>,
	scopes: Arc<dyn EgressScopes>,
	scope: aidash_domain::egress::ScopeId,
	host: String,
	port: u16,
	started: std::time::Instant,
	sent: Arc<AtomicU64>,
	pub(super) received: Arc<AtomicU64>,
	pub(super) outcome: &'static str,
	/// The code the client received, when the gateway answered with one.
	pub(super) error: Option<&'static str>,
	/// How long the connection waited for its Host connection limits.
	wait_ms: u64,
	finished: bool,
	started_record: bool,
}
/// The start record holds up the connection, so it gives up quickly. During a
/// stall its cause reads as a timeout; the database's own error shows at
/// admission, which runs first and waits out the pool's 10 s.
async fn write_start_record(
	scopes: &dyn EgressScopes,
	record: aidash_application::egress::ConnectionRecord,
) -> Result<(), String> {
	let mut cause = String::new();
	for attempt in 0..3 {
		match tokio::time::timeout(
			std::time::Duration::from_secs(2),
			scopes.record(record.clone()),
		)
		.await
		{
			Ok(Ok(())) => return Ok(()),
			Ok(Err(error)) => cause = error.to_string(),
			Err(_) => cause = "attempt timed out".to_owned(),
		}
		if attempt < 2 {
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	}
	Err(cause)
}

/// Nobody waits on the final record, so it outlasts a stall of about a minute,
/// unless the process is stopping: then it gets one more attempt and no more.
async fn settle_record(
	scopes: Arc<dyn EgressScopes>,
	record: aidash_application::egress::ConnectionRecord,
	mut stopping: tokio::sync::watch::Receiver<bool>,
	report: FailureReport,
) {
	let mut settling = super::Settling::new();
	loop {
		let limit = if is_stopping(&stopping) {
			STOPPING_ATTEMPT
		} else {
			super::SETTLE_ATTEMPT
		};
		let cause = match tokio::time::timeout(limit, scopes.record(record.clone())).await {
			Ok(Ok(())) => return,
			Ok(Err(error)) => error.to_string(),
			Err(_) => "attempt timed out".to_owned(),
		};
		let retrying = !is_stopping(&stopping)
			// allow-same-task-mux: pure backoff retry sleep racing shutdown watch in egress connection record reporting; no DB tx, provider, or Runner work
			&& tokio::select! {
				waited = settling.wait() => waited,
				_ = stopping.changed() => true,
			};
		if !retrying {
			super::settle_failure("connection_record", "abandoned");
			report.internal("final_record", cause);
			return;
		}
		super::settle_failure("connection_record", "retried");
		tracing::debug!(
			connection = %record.id,
			cause = %report.cause(cause),
			"Egress connection record failed; retrying"
		);
	}
}

fn is_stopping(stopping: &tokio::sync::watch::Receiver<bool>) -> bool {
	*stopping.borrow() || stopping.has_changed().is_err()
}

impl Audit {
	pub(super) fn new(
		scope: &ScopeSettings,
		host: &str,
		port: u16,
		admission_ms: u64,
		wait_ms: u64,
		manager: Arc<TunnelManager>,
		scopes: Arc<dyn EgressScopes>,
	) -> Self {
		Self {
			execution_generation: scope.execution_generation,
			admission_ms: Some(admission_ms),
			settle_ms: Arc::new(AtomicU64::new(0)),
			id: uuid::Uuid::new_v4(),
			manager,
			scopes,
			scope: scope.id,
			host: host.to_owned(),
			port,
			started: std::time::Instant::now(),
			sent: Arc::new(AtomicU64::new(0)),
			received: Arc::new(AtomicU64::new(0)),
			outcome: "refused",
			error: None,
			wait_ms,
			finished: false,
			started_record: false,
		}
	}

	pub(super) fn take_for_stream(&mut self) -> Self {
		self.finished = true;
		Self {
			execution_generation: self.execution_generation,
			admission_ms: self.admission_ms,
			settle_ms: self.settle_ms.clone(),
			id: self.id,
			manager: self.manager.clone(),
			scopes: self.scopes.clone(),
			scope: self.scope,
			host: self.host.clone(),
			port: self.port,
			started: self.started,
			sent: self.sent.clone(),
			received: self.received.clone(),
			outcome: self.outcome,
			error: self.error,
			wait_ms: self.wait_ms,
			finished: false,
			started_record: self.started_record,
		}
	}

	fn record(&self) -> aidash_application::egress::ConnectionRecord {
		aidash_application::egress::ConnectionRecord {
			execution_generation: self.execution_generation,
			admission_ms: self.admission_ms,
			settle_ms: None,
			id: self.id,
			scope: self.scope,
			host: self.host.clone(),
			port: self.port,
			sent_bytes: self.sent.load(Ordering::Relaxed),
			received_bytes: self.received.load(Ordering::Relaxed),
			duration_ms: self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
			outcome: self.outcome.to_owned(),
			error: self.error.map(str::to_owned),
			wait_ms: Some(self.wait_ms),
		}
	}
	/// Answer the client with an error code and keep it in the record.
	pub(super) fn fail(
		&mut self,
		status: hyper::StatusCode,
		code: &'static str,
	) -> hyper::Response<super::Body> {
		self.error = Some(code);
		super::failure(status, code)
	}
	pub(super) fn report(&self) -> FailureReport {
		FailureReport {
			failures: self.manager.failures.clone(),
			connection: self.id,
			host: self.host.clone(),
		}
	}
	pub(super) async fn start(&mut self) -> bool {
		if self.started_record {
			return true;
		}
		let mut record = self.record();
		record.outcome = UNSETTLED.into();
		match write_start_record(&*self.scopes, record).await {
			Ok(()) => self.started_record = true,
			Err(cause) => {
				self.report().internal("start_record", cause);
				self.finished = true;
			}
		}
		self.started_record
	}
	pub(super) async fn finish(&mut self) {
		let mut record = self.record();
		record.settle_ms = Some(self.settle_ms.load(Ordering::Relaxed));
		settle_record(
			self.scopes.clone(),
			record,
			self.manager.stopping.clone(),
			self.report(),
		)
		.await;
		self.finished = true;
	}
}
impl Drop for Audit {
	fn drop(&mut self) {
		if self.finished {
			return;
		}
		let settling = settle_record(
			self.scopes.clone(),
			self.record(),
			self.manager.stopping.clone(),
			self.report(),
		);
		let mut tasks = self.manager.tasks.lock().unwrap();
		while tasks.try_join_next().is_some() {}
		tasks.spawn(settling);
	}
}

pub(super) fn credential(headers: &hyper::HeaderMap) -> Option<String> {
	use base64::Engine;
	let mut values = headers.get_all(hyper::header::PROXY_AUTHORIZATION).iter();
	let value = values.next()?.to_str().ok()?;
	if values.next().is_some() || value.len() > 4096 {
		return None;
	}
	let (scheme, value) = value.split_once(' ')?;
	if scheme.eq_ignore_ascii_case("bearer") && !value.is_empty() {
		return Some(value.to_owned());
	}
	if scheme.eq_ignore_ascii_case("basic") {
		let decoded = base64::engine::general_purpose::STANDARD
			.decode(value)
			.ok()?;
		let decoded = std::str::from_utf8(&decoded).ok()?;
		let (_, token) = decoded.split_once(':')?;
		if !token.is_empty() {
			return Some(token.to_owned());
		}
	}
	None
}

pub(super) fn auth_required() -> hyper::Response<super::Body> {
	let mut response = super::refuse(
		hyper::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
		"proxy_auth_required",
	);
	response.headers_mut().insert(
		hyper::header::PROXY_AUTHENTICATE,
		hyper::header::HeaderValue::from_static("Basic realm=\"aidash-egress\""),
	);
	response
}

/// The Sandbox sees only the code; an unexpected cause stays in the server's log.
/// Where its text came from is not under this function's control, so the token
/// is taken back out.
pub(super) fn admission_refusal(
	error: &aidash_application::Error,
	token: &str,
	failures: &FailureLog,
) -> (hyper::StatusCode, &'static str) {
	let refused = refusal(error);
	if refused.0 == hyper::StatusCode::SERVICE_UNAVAILABLE {
		let cause = error.to_string().replace(token, "[token]");
		failures.internal("admission", None, &cause);
	} else if refused.0 == hyper::StatusCode::FORBIDDEN
		&& let Some(failures) = failures.due("admission_forbidden")
	{
		tracing::warn!(
			kind = "admission_forbidden",
			failures,
			status = 403,
			"Egress connection admission refused"
		);
	}
	refused
}

fn refusal(error: &aidash_application::Error) -> (hyper::StatusCode, &'static str) {
	use aidash_application::Error;
	match error {
		Error::Unauthorized => (
			hyper::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
			"proxy_auth_required",
		),
		Error::ForbiddenBecause(_) => (hyper::StatusCode::FORBIDDEN, "egress_forbidden"),
		Error::Refused(code) if code == "egress_budget_exhausted" => (
			hyper::StatusCode::TOO_MANY_REQUESTS,
			"egress_budget_exhausted",
		),
		_ => (hyper::StatusCode::SERVICE_UNAVAILABLE, "egress_unavailable"),
	}
}

fn millis(duration: std::time::Duration) -> u64 {
	duration.as_millis().min(u64::MAX as u128) as u64
}

/// Admission, capacity waits, auditing and DNS can all outlive the lease.
/// Recheck the original credential and generation immediately before dialing.
pub(super) async fn still_active(
	scopes: &dyn EgressScopes,
	scope: &ScopeSettings,
	token: &str,
	host: &str,
	connect: bool,
) -> Result<(), (hyper::StatusCode, &'static str)> {
	use aidash_application::Error;
	use hyper::StatusCode;
	match tokio::time::timeout(
		std::time::Duration::from_secs(5),
		super::live_scope(scopes, scope, token),
	)
	.await
	{
		Ok(Ok(current)) => {
			let res = if connect {
				current.permits_tunnel(host)
			} else {
				current.permits_host(host)
			};
			match res {
				Ok(()) => Ok(()),
				Err("egress_host_forbidden") => Err((StatusCode::FORBIDDEN, "egress_host_revoked")),
				Err(code) => Err((StatusCode::FORBIDDEN, code)),
			}
		}
		Ok(Err(Error::Refused(code))) if code == "egress_budget_exhausted" => {
			Err((StatusCode::TOO_MANY_REQUESTS, "egress_budget_exhausted"))
		}
		Ok(Err(Error::ForbiddenBecause(_) | Error::Unauthorized)) => {
			Err((StatusCode::FORBIDDEN, "egress_credential_revoked"))
		}
		_ => Err((
			StatusCode::SERVICE_UNAVAILABLE,
			"egress_authority_unavailable",
		)),
	}
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn forward(
	request: hyper::Request<hyper::body::Incoming>,
	scopes: Arc<dyn EgressScopes>,
	manager: Arc<TunnelManager>,
	settings: Arc<super::GatewaySettings>,
	package_clients: super::Clients,
	deb_indexes: super::packages::DebIndexCache,
	connection_lease: Arc<std::sync::Mutex<Option<Arc<TunnelPermit>>>>,
	resolve: impl AsyncFnOnce(&str, u16) -> io::Result<Vec<std::net::SocketAddr>>,
) -> hyper::Response<super::Body> {
	use hyper::{Method, StatusCode};
	let Some(token) = credential(request.headers()) else {
		return auth_required();
	};
	// Measure credential resolution and budget admission.
	let admitting = std::time::Instant::now();
	let scope = match scopes.resolve(&token).await {
		Ok(scope) => scope,
		Err(error) => {
			let (status, code) = admission_refusal(&error, &token, &manager.failures);
			if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
				return auth_required();
			}
			return super::refuse(status, code);
		}
	};
	if !settings.accepts_tenant(&scope.tenant_id, &scope.id.workspace_id) {
		return super::refuse(StatusCode::FORBIDDEN, "egress_wrong_ip_group");
	}
	if let Err(error) = scopes.admit_connection(&scope).await {
		let (status, code) = admission_refusal(&error, &token, &manager.failures);
		return super::refuse(status, code);
	}
	metrics::histogram!("aidash_egress_proxy_admission_seconds")
		.record(admitting.elapsed().as_secs_f64());
	let connect = request.method() == Method::CONNECT;
	if !connect && scope.inspect_downloads {
		return super::packages::forward_plain_http(
			request,
			token,
			scope,
			admitting,
			package_clients,
			scopes,
			manager,
			settings,
			deb_indexes,
			connection_lease,
		)
		.await;
	}
	let parsed = if connect {
		request
			.uri()
			.authority()
			.and_then(|a| url::Url::parse(&format!("https://{a}/")).ok())
	} else {
		url::Url::parse(&request.uri().to_string()).ok()
	};
	// Until a connection holds its limits it costs the store nothing: what ends
	// it before then is counted per minute instead of written one row each, so
	// no number of attempts can load the database (#845).
	let refuse = |host: &str, status: StatusCode, code: &'static str| {
		manager.tally(&scope, host, code);
		super::failure(status, code)
	};
	let Some(url) = parsed else {
		return refuse("", StatusCode::BAD_REQUEST, INVALID_TARGET);
	};
	let Some(host) = url.host_str() else {
		return refuse("", StatusCode::BAD_REQUEST, INVALID_TARGET);
	};
	if host.len() > 253 {
		return refuse("", StatusCode::BAD_REQUEST, INVALID_TARGET);
	}
	let host = host.to_owned();
	let lower_host = host.to_ascii_lowercase();
	if lower_host == "aidash.internal" || lower_host.ends_with(".aidash.internal") {
		return refuse(&host, StatusCode::BAD_REQUEST, INVALID_TARGET);
	}
	let valid_target = url.username().is_empty()
		&& url.password().is_none()
		&& url.fragment().is_none()
		&& ((connect && url.scheme() == "https" && url.port_or_known_default() == Some(443))
			|| (!connect && url.scheme() == "http" && url.port_or_known_default() == Some(80)));
	let Some(port) = url.port_or_known_default().filter(|_| valid_target) else {
		return refuse(&host, StatusCode::BAD_REQUEST, INVALID_TARGET);
	};
	let host_check = if connect {
		scope.permits_tunnel(&host)
	} else {
		scope.permits_host(&host)
	};
	if let Err(code) = host_check {
		return refuse(&host, StatusCode::FORBIDDEN, code);
	}
	if scope.allowed_hosts.allow_all
		&& scope.operator_allows_all
		&& let Some(hosts) = manager.reached(&scope, &host)
	{
		metrics::counter!("aidash_egress_many_hosts_total").increment(1);
		let (scopes, id) = (scopes.clone(), scope.id);
		let report = manager.failures.clone();
		let mut tasks = manager.tasks.lock().unwrap();
		while tasks.try_join_next().is_some() {}
		tasks.spawn(async move {
			if let Err(error) = scopes.notify_many_hosts(&id, hosts).await {
				report.internal("many_hosts_notice", None, &error.to_string());
			}
		});
	}
	let mut pending = PendingTally {
		manager: manager.clone(),
		scope: scope.clone(),
		host: host.clone(),
		armed: true,
	};
	// A Space that stops ends its connections' waits at once (#845 decision 2).
	let acquired = manager
		.acquire_watched(&scope, || {
			Some(manager.watch_space(scopes.clone(), &scope, &token))
		})
		.await;
	pending.armed = false;
	let (permit, waited) = match acquired {
		Ok((permit, waited)) => (Arc::new(permit), waited),
		Err((status, code)) => return refuse(&host, status, code),
	};
	let mut audit = Audit {
		execution_generation: scope.execution_generation,
		admission_ms: Some(super::millis(admitting.elapsed().saturating_sub(waited))),
		settle_ms: Arc::new(AtomicU64::new(0)),
		id: uuid::Uuid::new_v4(),
		manager: manager.clone(),
		scopes: scopes.clone(),
		scope: scope.id,
		host: host.clone(),
		port,
		started: std::time::Instant::now(),
		sent: Arc::new(AtomicU64::new(0)),
		received: Arc::new(AtomicU64::new(0)),
		outcome: "refused",
		error: None,
		wait_ms: millis(waited),
		finished: false,
		started_record: false,
	};
	if !audit.start().await {
		return super::refuse(StatusCode::SERVICE_UNAVAILABLE, "egress_audit_unavailable");
	}

	if !connect {
		*connection_lease.lock().unwrap() = Some(permit.clone());
	}
	let addresses = match manager.addresses(&host, port, resolve).await {
		Ok(addresses) => addresses,
		Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
			return audit.fail(StatusCode::FORBIDDEN, "egress_destination_forbidden");
		}
		Err(error) => {
			audit.report().upstream("dns", error);
			audit.outcome = "dns_error";
			return audit.fail(StatusCode::BAD_GATEWAY, "egress_dns_failed");
		}
	};
	if let Err((status, code)) = still_active(&*scopes, &scope, &token, &host, connect).await {
		return audit.fail(status, code);
	}
	if permit.revocation.revoked() {
		return audit.fail(StatusCode::FORBIDDEN, "egress_credential_revoked");
	}
	if connect {
		let upstream = match connect_upstream(&addresses).await {
			Ok(upstream) => upstream,
			Err(error) => {
				audit.report().upstream("connect", error);
				audit.outcome = "connect_error";
				return audit.fail(StatusCode::BAD_GATEWAY, "egress_connect_failed");
			}
		};
		return connect_tunnel(
			request, upstream, scopes, scope, token, audit, permit, manager,
		)
		.await;
	}
	forward_http(
		request,
		url,
		addresses,
		scopes,
		scope,
		token,
		audit,
		TunnelLease { permit, manager },
	)
	.await
}

async fn connect_upstream(addresses: &[std::net::SocketAddr]) -> io::Result<tokio::net::TcpStream> {
	tokio::time::timeout(super::IDLE, tokio::net::TcpStream::connect(addresses))
		.await
		.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connecting timed out"))?
}

/// The outcome for a connection's record. An end with no named code leaves its
/// cause in the log, as does a lost authority, whose code alone does not say why.
fn tunnel_ended(report: &FailureReport, result: &io::Result<()>) -> &'static str {
	let outcome = tunnel_outcome(result);
	if let Err(error) = result {
		match outcome {
			"interrupted" => report.upstream("transfer", error),
			"egress_authority_unavailable" | BUDGET_WAIT_TIMEOUT => {
				report.internal("authority", error)
			}
			_ => {}
		}
	}
	outcome
}

fn tunnel_outcome(result: &io::Result<()>) -> &'static str {
	let Err(error) = result else {
		return "completed";
	};
	let message = error.to_string();
	for code in [
		"egress_budget_exhausted",
		"egress_idle_timeout",
		RECLAIMED,
		"egress_lifetime_exceeded",
		"egress_shutdown",
		"egress_credential_revoked",
		"egress_host_revoked",
		aidash_domain::egress::INSPECTION_REQUIRED,
		aidash_domain::egress::SOURCE_FORBIDDEN,
		"egress_authority_unavailable",
		BUDGET_WAIT_TIMEOUT,
		"egress_refund_failed",
		"egress_refund_timeout",
		CLIENT_CLOSED,
	] {
		if message.contains(code) {
			return code;
		}
	}
	"interrupted"
}

#[allow(clippy::too_many_arguments)] // The upgrade carries its resolved scope, audit and lease.
async fn connect_tunnel(
	mut request: hyper::Request<hyper::body::Incoming>,
	upstream: tokio::net::TcpStream,
	scopes: Arc<dyn EgressScopes>,
	scope: ScopeSettings,
	credential: String,
	mut audit: Audit,
	permit: Arc<TunnelPermit>,
	manager: Arc<TunnelManager>,
) -> hyper::Response<super::Body> {
	audit.outcome = "interrupted";
	if !audit.start().await {
		return super::failure(
			hyper::StatusCode::SERVICE_UNAVAILABLE,
			"egress_audit_unavailable",
		);
	}
	let report = audit.report();
	let sent = audit.sent.clone();
	let received = audit.received.clone();
	let upgrade = hyper::upgrade::on(&mut request);
	let stopping = manager.stopping.clone();
	let buffers = manager.buffers.clone();
	let reclaim = Some(Reclaim {
		manager: manager.clone(),
		scope: (scope.id, scope.execution_generation),
	});
	let mut tasks = manager.tasks.lock().unwrap();
	while tasks.try_join_next().is_some() {}
	tasks.spawn(async move {
		match tokio::time::timeout(std::time::Duration::from_secs(5), upgrade).await {
			Ok(Ok(client)) => {
				let (_, _, result) = tunnel_controlled(
					hyper_util::rt::TokioIo::new(client),
					upstream,
					scopes,
					scope,
					credential,
					audit.host.clone(),
					TunnelReports {
						revocation: Some(permit.revocation.clone()),
						buffers,
						settle_ms: audit.settle_ms.clone(),
						sent: sent.clone(),
						received: received.clone(),
						failure: report.clone(),
						reclaim,
					},
					stopping,
				)
				.await;
				audit.outcome = tunnel_ended(&report, &result);
			}
			Ok(Err(error)) => {
				report.upstream("upgrade", super::causes(&error));
				audit.outcome = "upgrade_failed";
			}
			Err(_) => {
				report.upstream("upgrade", "the upgrade timed out");
				audit.outcome = "upgrade_failed";
			}
		}
		// A stall must not hold the Scratch Space's limit while the record retries.
		drop(permit);
		audit.finish().await;
	});
	hyper::Response::builder()
		.status(hyper::StatusCode::OK)
		.body(
			http_body_util::Full::new(bytes::Bytes::new())
				.map_err(|never| match never {})
				.boxed_unsync(),
		)
		.unwrap()
}

#[allow(clippy::too_many_arguments)] // The forwarder carries the admitted target, audit and lease.
async fn forward_http(
	request: hyper::Request<hyper::body::Incoming>,
	url: url::Url,
	addresses: Vec<std::net::SocketAddr>,
	scopes: Arc<dyn EgressScopes>,
	scope: ScopeSettings,
	credential: String,
	mut audit: Audit,
	lease: TunnelLease,
) -> hyper::Response<super::Body> {
	let TunnelLease { permit, manager } = lease;
	use hyper::{StatusCode, header};
	if !audit.start().await {
		return super::failure(StatusCode::SERVICE_UNAVAILABLE, "egress_audit_unavailable");
	}
	let upstream = match connect_upstream(&addresses).await {
		Ok(socket) => socket,
		Err(error) => {
			audit.report().upstream("connect", error);
			audit.outcome = "connect_error";
			return audit.fail(StatusCode::BAD_GATEWAY, "egress_connect_failed");
		}
	};
	audit.outcome = "interrupted";
	let report = audit.report();
	let (client, proxy) = tokio::io::duplex(64 * 1024);
	let sent = audit.sent.clone();
	let received = audit.received.clone();
	let (result_tx, mut transfer) = tokio::sync::oneshot::channel();
	let (client_error_tx, client_error) = tokio::sync::oneshot::channel();
	let stopping = manager.stopping.clone();
	let buffers = manager.buffers.clone();
	// Idle reclamation is for CONNECT tunnels kept open between requests
	// (#845 decision 27). This connection carries one request with
	// `Connection: close`, so a quiet one is a request still in flight, which
	// it would only cut.
	let reclaim = None;
	{
		let mut tasks = manager.tasks.lock().unwrap();
		while tasks.try_join_next().is_some() {}
		let report = report.clone();
		tasks.spawn(async move {
			let (_, _, result) = tunnel_controlled(
				proxy,
				upstream,
				scopes,
				scope,
				credential,
				audit.host.clone(),
				TunnelReports {
					revocation: Some(permit.revocation.clone()),
					buffers,
					settle_ms: audit.settle_ms.clone(),
					sent: sent.clone(),
					received: received.clone(),
					failure: report.clone(),
					reclaim,
				},
				stopping,
			)
			.await;
			let outcome = tunnel_ended(&report, &result);
			audit.outcome = outcome;
			let _ = result_tx.send(outcome);
			// A stall must not hold the Scratch Space's limit while the record retries.
			drop(permit);
			audit.error = client_error.await.ok();
			audit.finish().await;
		});
	}
	// Sending a proxy error or dropping the sender lets the transfer task
	// finalize the record. It publishes its outcome before waiting for this,
	// since that outcome may determine the client's response.
	let fail = |status, code| {
		let _ = client_error_tx.send(code);
		super::failure(status, code)
	};
	let (mut sender, connection) =
		match hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(client)).await {
			Ok(pair) => pair,
			Err(error) => {
				report.upstream("handshake", super::causes(&error));
				return fail(StatusCode::BAD_GATEWAY, "egress_connect_failed");
			}
		};
	tokio::spawn(async move {
		let _ = connection.await;
	});
	let (mut parts, body) = request.into_parts();
	let target = match url[url::Position::BeforePath..].parse() {
		Ok(target) => target,
		Err(_) => return fail(StatusCode::BAD_REQUEST, INVALID_TARGET),
	};
	parts.uri = target;
	let connection_headers = parts
		.headers
		.get("connection")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("")
		.split(',')
		.map(|s| s.trim().to_ascii_lowercase())
		.collect::<Vec<_>>();
	for name in parts.headers.keys().cloned().collect::<Vec<_>>() {
		if matches!(
			name.as_str(),
			"proxy-authorization"
				| "proxy-authenticate"
				| "connection"
				| "keep-alive"
				| "transfer-encoding"
				| "upgrade" | "te"
				| "trailer" | "host"
		) || connection_headers.iter().any(|item| item == name.as_str())
		{
			parts.headers.remove(name);
		}
	}
	let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
	let Ok(host) = header::HeaderValue::from_str(host) else {
		return fail(StatusCode::BAD_REQUEST, INVALID_TARGET);
	};
	parts.headers.insert(header::HOST, host);
	parts.headers.insert(
		header::CONNECTION,
		header::HeaderValue::from_static("close"),
	);
	let pending_response = sender.send_request(hyper::Request::from_parts(parts, body));
	tokio::pin!(pending_response);
	let failed = |code, cause| {
		let status = match code {
			"egress_credential_revoked" | "egress_host_revoked" => StatusCode::FORBIDDEN,
			"egress_budget_exhausted" => StatusCode::TOO_MANY_REQUESTS,
			"egress_authority_unavailable" | BUDGET_WAIT_TIMEOUT | "egress_shutdown" => {
				StatusCode::SERVICE_UNAVAILABLE
			}
			"egress_idle_timeout" | "egress_lifetime_exceeded" => StatusCode::GATEWAY_TIMEOUT,
			_ => {
				report.upstream("request", cause);
				return fail(StatusCode::BAD_GATEWAY, "egress_upstream_failed");
			}
		};
		fail(status, code)
	};
	// allow-same-task-mux: pure egress HTTP proxy send racing duplex transfer completion; no DB tx, provider, or Runner work
	let (response, transfer_completed) = tokio::select! {
		response = &mut pending_response => match response {
			Ok(response) => (response, false),
			Err(error) => {
				// The duplex closes before the relay finishes settling its byte debits.
				// Check why it closed before blaming the upstream for Hyper's EOF.
				let code = tokio::time::timeout(super::IDLE, &mut transfer).await
					.ok().and_then(Result::ok).unwrap_or("interrupted");
				return failed(code, super::causes(&error));
			}
		},
		outcome = &mut transfer => match outcome {
			// The transfer may finish after writing the response into the duplex
			// buffer but before Hyper has parsed its headers.
			Ok("completed") => match pending_response.await {
				Ok(response) => (response, true),
				Err(error) => return failed("completed", super::causes(&error)),
			},
			ended => {
				let code = ended.unwrap_or("interrupted");
				return failed(code, format!("ended before a response: {code}"));
			}
		},
	};
	let (mut parts, body) = response.into_parts();
	let close_delimited = !parts.headers.contains_key(header::CONTENT_LENGTH)
		&& !parts.headers.contains_key(header::TRANSFER_ENCODING)
		&& !body.is_end_stream();
	let connection_headers = parts
		.headers
		.get("connection")
		.and_then(|v| v.to_str().ok())
		.unwrap_or("")
		.split(',')
		.map(|s| s.trim().to_ascii_lowercase())
		.collect::<Vec<_>>();
	for name in parts.headers.keys().cloned().collect::<Vec<_>>() {
		if matches!(
			name.as_str(),
			"proxy-authenticate"
				| "connection"
				| "keep-alive"
				| "transfer-encoding"
				| "upgrade" | "te"
				| "trailer"
		) || connection_headers.iter().any(|item| item == name.as_str())
		{
			parts.headers.remove(name);
		}
	}
	let stream = async_stream::try_stream! {
		let mut body = body;
		while let Some(frame) = body.frame().await {
			yield frame.map_err(|error| Box::new(error) as super::BoxError)?;
		}
		if close_delimited && !transfer_completed && !matches!(tokio::time::timeout(super::IDLE, &mut transfer).await, Ok(Ok("completed"))) {
			Err(super::io_error("egress_response_interrupted"))?;
		}
	};
	hyper::Response::from_parts(
		parts,
		http_body_util::StreamBody::new(stream).boxed_unsync(),
	)
}

#[cfg(test)]
mod tests {
	use aidash_application::egress::{EgressScopes, ScopeSettings, test_support::MemoryScopes};
	use aidash_application::upstream::Service;
	use aidash_domain::egress::{AllowedHosts, AnomalyRule, DailyBudget, ScopeId};
	use std::sync::{Arc, atomic::Ordering};
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	mod edges;

	fn test_settings() -> ScopeSettings {
		ScopeSettings {
			tenant_id: uuid::Uuid::nil().into(),
			execution_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
			id: ScopeId {
				workspace_id: uuid::Uuid::new_v4().into(),
				run_id: uuid::Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts::default(),
			budget: DailyBudget::default(),
			anomaly: AnomalyRule::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
			services: None,
			inspect_downloads: false,
			vendor_hosts: Vec::new(),
			denied_hosts: Default::default(),
		}
	}

	// A second Workspace with one connection puts the first over its share.
	fn shortage(manager: &super::TunnelManager, scope: &ScopeSettings) -> [super::TunnelPermit; 2] {
		let mut neighbor = scope.clone();
		neighbor.id.workspace_id = uuid::Uuid::new_v4().into();
		let neighbor = manager.try_acquire(&neighbor).unwrap();
		let extra = manager.try_acquire(scope).unwrap();
		manager.update_pressure(Some(0.81), None);
		[extra, neighbor]
	}

	#[tokio::test]
	async fn one_thousand_idle_tunnels_release_relay_buffers() {
		let pool = Arc::new(super::super::buffers::BufferPool::default());
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let (_stop, stopping) = tokio::sync::watch::channel(false);
		let mut peers = Vec::new();
		let mut relays = tokio::task::JoinSet::new();
		let (waiting, mut polled) = tokio::sync::mpsc::channel(1);
		for _ in 0..1000 {
			let (client, proxy_client) = tokio::io::duplex(32);
			let (proxy_upstream, upstream) = tokio::io::duplex(32);
			peers.push((client, upstream));
			let relay = super::tunnel_controlled(
				proxy_client,
				proxy_upstream,
				scopes.clone(),
				settings.clone(),
				"token".into(),
				"registry.npmjs.org".into(),
				super::TunnelReports {
					buffers: pool.clone(),
					..Default::default()
				},
				stopping.clone(),
			);
			let waiting = waiting.clone();
			relays.spawn(async move {
				tokio::pin!(relay);
				assert!(futures_util::poll!(&mut relay).is_pending());
				waiting.send(()).await.unwrap();
				relay.await
			});
		}
		for _ in 0..1000 {
			polled.recv().await.unwrap();
		}
		assert_eq!(pool.borrowed_bytes(), 0);
		let (client, upstream) = &mut peers[0];
		client.write_all(b"alive").await.unwrap();
		let mut bytes = [0; 5];
		upstream.read_exact(&mut bytes).await.unwrap();
		assert_eq!(&bytes, b"alive");
		relays.shutdown().await;
		assert_eq!(pool.borrowed_bytes(), 0);
	}

	#[tokio::test(start_paused = true)]
	async fn memory_shortage_refuses_excess_connections_without_waiting() {
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let dominant = test_settings();
		let _held = manager.try_acquire(&dominant).unwrap();
		let _pressure = shortage(&manager, &dominant);
		let waiting = tokio::spawn({
			let (manager, dominant) = (manager.clone(), dominant.clone());
			async move { manager.acquire_watched(&dominant, || None).await.err() }
		});
		tokio::task::yield_now().await;
		assert!(!waiting.is_finished());

		// The resource changed even though aggregate shortage was already active.
		manager.update_pressure(Some(0.75), Some(0.81));
		let refusal = manager.acquire_watched(&dominant, || panic!("memory refusal queued"));
		tokio::pin!(refusal);
		assert!(matches!(
			futures_util::poll!(&mut refusal),
			std::task::Poll::Ready(Err((
				hyper::StatusCode::SERVICE_UNAVAILABLE,
				"egress_fair_share"
			)))
		));
		assert_eq!(waiting.await.unwrap(), Some(super::FAIR_SHARE_REFUSAL));

		let mut newcomer = dominant.clone();
		newcomer.id.workspace_id = uuid::Uuid::new_v4().into();
		let (_, waited) = manager.acquire_watched(&newcomer, || None).await.unwrap();
		assert!(waited.is_zero());

		// Memory hysteresis holds independently of the file threshold.
		manager.update_pressure(Some(0.65), Some(0.75));
		assert_eq!(
			manager.acquire_watched(&dominant, || None).await.err(),
			Some(super::FAIR_SHARE_REFUSAL),
		);
		manager.update_pressure(Some(0.65), Some(0.69));
		let (_, waited) = manager.acquire_watched(&dominant, || None).await.unwrap();
		assert!(waited.is_zero());
	}

	#[tokio::test(start_paused = true)]
	async fn shortage_waits_only_above_the_share_and_records_elapsed_time() {
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let dominant = test_settings();
		let held = Vec::from_iter((0..600).map(|_| manager.try_acquire(&dominant).unwrap()));
		let _pressure = shortage(&manager, &dominant);
		let pending = tokio::spawn({
			let (manager, dominant) = (manager.clone(), dominant.clone());
			async move { manager.acquire_watched(&dominant, || None).await.unwrap() }
		});
		let mut newcomer = dominant.clone();
		newcomer.id.workspace_id = uuid::Uuid::new_v4().into();
		let (_, elapsed) = manager.acquire_watched(&newcomer, || None).await.unwrap();
		assert!(elapsed.is_zero());
		tokio::task::yield_now().await;
		manager.update_pressure(Some(0.70), Some(0.70));
		tokio::time::sleep(std::time::Duration::from_secs(30)).await;
		assert!(!pending.is_finished());
		manager.update_pressure(Some(0.69), Some(0.69));
		let (_, waited) = pending.await.unwrap();
		assert_eq!(waited, std::time::Duration::from_secs(30));
		drop(held);
	}

	#[tokio::test]
	async fn a_minute_keeps_fifty_hosts_of_a_scope_apart() {
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = super::TunnelManager::new(receiver);
		let settings = test_settings();
		for index in 0..60 {
			manager.tally(
				&settings,
				&format!("h{index}.example"),
				"egress_host_forbidden",
			);
		}
		manager.tally(&settings, "h0.example", "egress_host_forbidden");
		let scopes = MemoryScopes::new("token".into(), settings);
		manager.flush_tallies(&scopes).await;
		let tallies = scopes.refusals();
		assert_eq!(tallies.len(), 51);
		assert_eq!(tallies.iter().map(|tally| tally.count).sum::<u64>(), 61);
		let rest = tallies.iter().find(|tally| tally.host.is_empty()).unwrap();
		assert_eq!(rest.count, 10);
		manager.flush_tallies(&scopes).await;
		assert_eq!(scopes.refusals().len(), 51, "a flush takes what it writes");
	}

	#[tokio::test(start_paused = true)]
	async fn a_stopping_gateway_ends_every_wait_at_once() {
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let one = test_settings();
		let _held = manager.try_acquire(&one).unwrap();
		let _pressure = shortage(&manager, &one);
		let waiting = tokio::spawn({
			let manager = manager.clone();
			let one = one.clone();
			async move { manager.acquire_watched(&one, || None).await.err() }
		});
		tokio::task::yield_now().await;
		let started = tokio::time::Instant::now();
		stop.send(true).unwrap();
		assert_eq!(
			waiting.await.unwrap(),
			Some((hyper::StatusCode::SERVICE_UNAVAILABLE, "egress_stopping"))
		);
		assert_eq!(started.elapsed(), std::time::Duration::ZERO);
	}

	#[tokio::test(start_paused = true)]
	async fn a_space_that_stops_ends_its_waits_at_once_with_one_check_for_all() {
		let one = test_settings();
		let memory = Arc::new(MemoryScopes::new("token".into(), one.clone()));
		let scopes: Arc<dyn EgressScopes> = memory.clone();
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let _held = manager.try_acquire(&one).unwrap();
		let _pressure = shortage(&manager, &one);
		let waiters: Vec<_> = (0..3)
			.map(|_| {
				let (manager, one, scopes) = (manager.clone(), one.clone(), scopes.clone());
				tokio::spawn(async move {
					manager
						.acquire_watched(&one, || Some(manager.watch_space(scopes, &one, "token")))
						.await
						.err()
				})
			})
			.collect();
		tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
		assert_eq!(memory.checks(), 1, "one check serves every waiter");
		assert!(waiters.iter().all(|waiter| !waiter.is_finished()));
		assert!(manager.has_waiters(&(one.id, one.execution_generation)));
		assert!(!manager.has_waiters(&(one.id, one.execution_generation.next().unwrap())));
		let started = tokio::time::Instant::now();
		memory.revoke();
		for waiter in waiters {
			assert_eq!(
				waiter.await.unwrap(),
				Some((hyper::StatusCode::FORBIDDEN, "egress_credential_revoked"))
			);
		}
		assert!(started.elapsed() <= super::WAIT_RECHECK);
		assert_eq!(manager.capacity.counts.lock().unwrap().waiting_total, 0);
		assert!(manager.watched.lock().unwrap().is_empty());
	}

	#[tokio::test(start_paused = true)]
	async fn takeover_cancels_waiting_connections_of_the_old_generation_before_any_poll() {
		let old = test_settings();
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let held = manager.try_acquire(&old).unwrap();
		let _pressure = shortage(&manager, &old);
		let waiting = tokio::spawn({
			let (old, manager) = (old.clone(), manager.clone());
			async move { manager.acquire_watched(&old, || None).await.err() }
		});
		tokio::task::yield_now().await;
		assert!(manager.has_waiters(&(old.id, old.execution_generation)));
		let mut successor = old.clone();
		successor.execution_generation = old.execution_generation.next().unwrap();
		let next = manager
			.revocations
			.subscribe((successor.id, successor.execution_generation));
		manager
			.revocations
			.revoke(old.id.workspace_id, old.id.run_id, old.execution_generation);
		let outcome = tokio::time::timeout(std::time::Duration::from_millis(100), waiting)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(
			outcome,
			Some((hyper::StatusCode::FORBIDDEN, "egress_credential_revoked"))
		);
		assert!(held.revocation.revoked());
		assert!(!next.revoked());
		assert!(!manager.has_waiters(&(old.id, old.execution_generation)));
	}

	#[tokio::test(start_paused = true)]
	async fn slow_partial_writes_are_activity() {
		let mut settings = test_settings();
		settings.tunnel_limits.idle_timeout = std::time::Duration::from_secs(3);
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let (mut client, gateway_client) = tokio::io::duplex(32);
		let (gateway_server, mut server) = tokio::io::duplex(1);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes,
			settings,
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver,
		));
		client.write_all(b"abcdef").await.unwrap();
		for byte in b"abcdef" {
			let read = server.read_u8().await.unwrap();
			assert_eq!(read, *byte);
			tokio::time::advance(std::time::Duration::from_secs(1)).await;
			tokio::task::yield_now().await;
		}
		assert!(
			!task.is_finished(),
			"active writes must keep the tunnel open"
		);
		task.abort();
	}

	/// A tunnel of a Space whose slot is held, with a connection of the same
	/// Space waiting or not, idle from the start.
	async fn idle_tunnel(with_waiter: bool) -> (bool, Option<String>) {
		let settings = test_settings();

		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver.clone()));
		let held = manager.try_acquire(&settings).unwrap();
		let _pressure = shortage(&manager, &settings);
		let waiter = with_waiter.then(|| {
			let manager = manager.clone();
			let settings = settings.clone();
			tokio::spawn(async move { manager.acquire_watched(&settings, || None).await.is_ok() })
		});
		let (_client, gateway_client) = tokio::io::duplex(32);
		let (gateway_server, _server) = tokio::io::duplex(32);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes,
			settings.clone(),
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports {
				reclaim: Some(super::Reclaim {
					manager: manager.clone(),
					scope: (settings.id, settings.execution_generation),
				}),
				..Default::default()
			},
			receiver,
		));
		tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
		let finished = task.is_finished();
		let ended = if finished {
			task.await.unwrap().2.err().map(|error| error.to_string())
		} else {
			task.abort();
			None
		};
		drop(held);
		if let Some(waiter) = waiter {
			assert!(waiter.await.unwrap(), "the waiter gets the slot");
		}
		(finished, ended)
	}

	#[tokio::test(start_paused = true)]
	async fn an_idle_tunnel_makes_way_for_a_waiting_connection_of_its_space() {
		let (finished, ended) = idle_tunnel(true).await;
		assert!(finished, "two idle seconds with a waiter close the tunnel");
		assert_eq!(ended.as_deref(), Some(super::RECLAIMED));
		assert_eq!(
			super::tunnel_outcome(&Err(std::io::Error::other(super::RECLAIMED))),
			super::RECLAIMED,
			"a reclaimed tunnel is not a transfer failure"
		);
	}

	#[tokio::test(start_paused = true)]
	async fn an_idle_tunnel_stays_open_while_nobody_waits() {
		let (finished, _) = idle_tunnel(false).await;
		assert!(!finished);
	}

	struct StalledChecks(Arc<MemoryScopes>, std::sync::atomic::AtomicUsize);
	#[async_trait::async_trait]
	impl EgressScopes for StalledChecks {
		async fn resolve(&self, c: &str) -> aidash_application::Result<ScopeSettings> {
			self.0.resolve(c).await
		}
		async fn admit_external(
			&self,
			c: &str,
			s: &str,
			permit: aidash_domain::external_operations::DispatchPermit,
		) -> aidash_application::Result<aidash_application::egress::ExternalAdmission> {
			self.0.admit_external(c, s, permit).await
		}
		async fn admit_connection(&self, s: &ScopeSettings) -> aidash_application::Result<()> {
			self.0.admit_connection(s).await
		}
		async fn check_active(
			&self,
			_: &ScopeSettings,
			_: &str,
		) -> aidash_application::Result<ScopeSettings> {
			std::future::pending().await
		}
		async fn debit(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
			reservation: uuid::Uuid,
		) -> aidash_application::Result<()> {
			self.0.debit(s, d, n, day, reservation).await
		}
		async fn report_forwarded(
			&self,
			s: &ScopeSettings,
			connection: uuid::Uuid,
			d: aidash_application::egress::Direction,
			bytes: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			self.0.report_forwarded(s, connection, d, bytes, day).await
		}
		async fn refund(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			self.0.refund(s, d, n, day).await
		}
		async fn record(
			&self,
			r: aidash_application::egress::ConnectionRecord,
		) -> aidash_application::Result<()> {
			if self
				.1
				.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
					left.checked_sub(1)
				})
				.is_ok()
			{
				return Err(aidash_application::Error::upstream(
					Service::Egress,
					"call Egress gateway",
					"temporary audit failure",
				));
			}
			self.0.record(r).await
		}
		async fn record_refusals(
			&self,
			tallies: Vec<aidash_application::egress::RefusalTally>,
		) -> aidash_application::Result<()> {
			self.0.record_refusals(tallies).await
		}
		async fn notify_many_hosts(
			&self,
			id: &aidash_domain::egress::ScopeId,
			hosts: usize,
		) -> aidash_application::Result<()> {
			self.0.notify_many_hosts(id, hosts).await
		}
	}
	#[tokio::test(start_paused = true)]
	async fn shutdown_interrupts_a_stalled_authority_check() {
		let settings = test_settings();
		let scopes = Arc::new(StalledChecks(
			Arc::new(MemoryScopes::new("token".into(), settings.clone())),
			std::sync::atomic::AtomicUsize::new(0),
		));
		let (_client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, _server) = tokio::io::duplex(64);
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes,
			settings,
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver,
		));
		tokio::task::yield_now().await;
		tokio::time::advance(std::time::Duration::from_secs(5)).await;
		tokio::task::yield_now().await;
		stop.send(true).unwrap();
		let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
			.await
			.expect("shutdown must not wait for the authority")
			.unwrap();
		assert!(
			result
				.2
				.unwrap_err()
				.to_string()
				.contains("egress_shutdown")
		);
	}

	#[tokio::test(start_paused = true)]
	async fn repeated_authority_timeouts_are_not_reported_as_suspension() {
		let settings = test_settings();
		let scopes = Arc::new(StalledChecks(
			Arc::new(MemoryScopes::new("token".into(), settings.clone())),
			std::sync::atomic::AtomicUsize::new(0),
		));
		let (_client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, _server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes,
			settings,
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver,
		));
		tokio::task::yield_now().await;
		for _ in 0..5 {
			tokio::time::advance(std::time::Duration::from_secs(5)).await;
			tokio::task::yield_now().await;
		}
		let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
			.await
			.unwrap()
			.unwrap();
		assert!(
			result
				.2
				.unwrap_err()
				.to_string()
				.contains("egress_authority_unavailable")
		);
	}

	struct RevokedCredential(
		Arc<MemoryScopes>,
		std::sync::atomic::AtomicBool,
		std::sync::atomic::AtomicBool,
	);
	#[async_trait::async_trait]
	impl EgressScopes for RevokedCredential {
		async fn resolve(&self, c: &str) -> aidash_application::Result<ScopeSettings> {
			if self.1.load(Ordering::SeqCst) {
				return Err(aidash_application::Error::Unauthorized);
			}
			let mut current = self.0.resolve(c).await?;
			if self.2.load(Ordering::SeqCst) {
				current.allowed_hosts = AllowedHosts::none();
			}
			Ok(current)
		}
		async fn admit_external(
			&self,
			c: &str,
			s: &str,
			permit: aidash_domain::external_operations::DispatchPermit,
		) -> aidash_application::Result<aidash_application::egress::ExternalAdmission> {
			self.0.admit_external(c, s, permit).await
		}
		async fn admit_connection(&self, s: &ScopeSettings) -> aidash_application::Result<()> {
			self.0.admit_connection(s).await
		}
		async fn check_active(
			&self,
			s: &ScopeSettings,
			c: &str,
		) -> aidash_application::Result<ScopeSettings> {
			let current = self.resolve(c).await?;
			self.0.check_active(s, c).await?;
			Ok(current)
		}
		async fn debit(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
			reservation: uuid::Uuid,
		) -> aidash_application::Result<()> {
			self.0.debit(s, d, n, day, reservation).await
		}
		async fn report_forwarded(
			&self,
			s: &ScopeSettings,
			connection: uuid::Uuid,
			d: aidash_application::egress::Direction,
			bytes: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			self.0.report_forwarded(s, connection, d, bytes, day).await
		}
		async fn refund(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			self.0.refund(s, d, n, day).await
		}
		async fn record(
			&self,
			r: aidash_application::egress::ConnectionRecord,
		) -> aidash_application::Result<()> {
			self.0.record(r).await
		}
		async fn record_refusals(
			&self,
			tallies: Vec<aidash_application::egress::RefusalTally>,
		) -> aidash_application::Result<()> {
			self.0.record_refusals(tallies).await
		}
		async fn notify_many_hosts(
			&self,
			id: &aidash_domain::egress::ScopeId,
			hosts: usize,
		) -> aidash_application::Result<()> {
			self.0.notify_many_hosts(id, hosts).await
		}
	}

	#[tokio::test(start_paused = true)]
	async fn narrowing_allowlist_closes_an_existing_tunnel() {
		let settings = test_settings();
		let scopes = Arc::new(RevokedCredential(
			Arc::new(MemoryScopes::new("token".into(), settings.clone())),
			std::sync::atomic::AtomicBool::new(false),
			std::sync::atomic::AtomicBool::new(false),
		));
		let (_client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, _server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes.clone(),
			settings,
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver,
		));
		tokio::task::yield_now().await;
		scopes.2.store(true, Ordering::SeqCst);
		tokio::time::advance(std::time::Duration::from_secs(5)).await;
		let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
			.await
			.unwrap()
			.unwrap();
		assert!(
			result
				.2
				.unwrap_err()
				.to_string()
				.contains("egress_host_revoked")
		);
	}

	#[tokio::test(start_paused = true)]
	async fn takeover_closes_idle_and_active_tunnels_and_settles_the_original_batch() {
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let (mut client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, mut server) = tokio::io::duplex(64);
		let (_idle_client, idle_gateway) = tokio::io::duplex(64);
		let (idle_upstream, _idle_server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let idle_task = tokio::spawn(super::tunnel_controlled(
			idle_gateway,
			idle_upstream,
			scopes.clone(),
			settings.clone(),
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver.clone(),
		));
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			scopes.clone(),
			settings,
			"token".into(),
			"registry.npmjs.org".into(),
			super::TunnelReports::default(),
			receiver,
		));
		client.write_all(b"a").await.unwrap();
		let mut data = [0];
		server.read_exact(&mut data).await.unwrap();
		for _ in 0..5 {
			client.write_all(b"b").await.unwrap();
			server.read_exact(&mut data).await.unwrap();
		}
		assert_eq!(scopes.checks(), 0, "no check per read");
		tokio::task::yield_now().await;
		let generation = scopes
			.resolve("token")
			.await
			.unwrap()
			.execution_generation
			.next()
			.unwrap();
		scopes.take_over("next".into(), generation).unwrap();
		assert!(scopes.resolve("token").await.is_err());
		tokio::time::advance(std::time::Duration::from_secs(5)).await;
		let (sent, _, result) = task.await.unwrap();
		assert_eq!(sent, 6);
		assert!(
			result
				.unwrap_err()
				.to_string()
				.contains("egress_credential_revoked")
		);
		assert!(
			idle_task
				.await
				.unwrap()
				.2
				.unwrap_err()
				.to_string()
				.contains("egress_credential_revoked")
		);
		assert_eq!(scopes.usage(chrono::Utc::now().date_naive()).0, 6);
	}

	#[tokio::test(start_paused = true)]
	async fn tunnel_stops_on_idle_lifetime_and_shutdown() {
		for mode in 0..3 {
			let mut settings = test_settings();
			settings.tunnel_limits.idle_timeout =
				std::time::Duration::from_secs(if mode == 0 { 2 } else { 100 });
			settings.tunnel_limits.max_lifetime =
				std::time::Duration::from_secs(if mode == 1 { 2 } else { 100 });
			let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
			let (_client, gateway_client) = tokio::io::duplex(64);
			let (gateway_server, _server) = tokio::io::duplex(64);
			let (stop, receiver) = tokio::sync::watch::channel(false);
			let task = tokio::spawn(super::tunnel_controlled(
				gateway_client,
				gateway_server,
				scopes,
				settings,
				"token".into(),
				"registry.npmjs.org".into(),
				super::TunnelReports::default(),
				receiver,
			));
			tokio::task::yield_now().await;
			if mode == 2 {
				stop.send(true).unwrap();
			} else {
				tokio::time::advance(std::time::Duration::from_secs(3)).await;
			}
			let (_, _, result) = task.await.unwrap();
			let expected = [
				"egress_idle_timeout",
				"egress_lifetime_exceeded",
				"egress_shutdown",
			][mode];
			assert!(result.unwrap_err().to_string().contains(expected));
		}
	}

	#[tokio::test]
	async fn tunnel_counts_both_directions_and_enforces_budget() {
		let settings = ScopeSettings {
			tenant_id: uuid::Uuid::nil().into(),
			execution_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
			id: ScopeId {
				workspace_id: uuid::Uuid::new_v4().into(),
				run_id: uuid::Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts::default(),
			denied_hosts: Default::default(),
			inspect_downloads: false,
			budget: DailyBudget {
				sent_bytes: 3,
				received_bytes: 3,
			},
			anomaly: AnomalyRule::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
			services: None,
			vendor_hosts: Vec::new(),
		};
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let (mut client, gateway_client) = tokio::io::duplex(32);
		let (gateway_server, mut server) = tokio::io::duplex(32);
		let task = tokio::spawn(super::tunnel(
			gateway_client,
			gateway_server,
			scopes,
			settings,
		));
		client.write_all(b"abc").await.unwrap();
		let mut data = [0; 3];
		server.read_exact(&mut data).await.unwrap();
		assert_eq!(&data, b"abc");
		server.write_all(b"xyz").await.unwrap();
		client.read_exact(&mut data).await.unwrap();
		assert_eq!(&data, b"xyz");
		client.write_all(b"q").await.unwrap();
		let result = task.await.unwrap();
		assert_eq!(result.0, 3);
		assert_eq!(result.1, 3);
		assert!(result.2.is_err());
	}

	#[tokio::test]
	async fn public_ipv6_literal_is_resolved_without_brackets() {
		let url = url::Url::parse("https://[2606:4700:4700::1111]/").unwrap();
		let addresses = super::public_addresses(url.host_str().unwrap(), 443)
			.await
			.unwrap();
		assert_eq!(
			addresses,
			vec!["[2606:4700:4700::1111]:443".parse().unwrap()]
		);
	}

	#[tokio::test]
	async fn a_lingering_upload_releases_its_tunnel_capacity() {
		let mut settings = test_settings();
		settings.allowed_hosts.hosts = vec!["127.0.0.1".into()];

		let scopes = Arc::new(MemoryScopes::new("token".into(), settings));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let server = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes,
			Default::default(),
			receiver,
		));
		let mut first = tokio::net::TcpStream::connect(address).await.unwrap();
		first.write_all(b"POST http://127.0.0.1/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: Bearer token\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut answer = Vec::new();
		tokio::time::timeout(
			std::time::Duration::from_secs(3),
			first.read_to_end(&mut answer),
		)
		.await
		.unwrap()
		.unwrap();
		assert!(String::from_utf8_lossy(&answer).contains("egress_destination_forbidden"));
		let mut second = tokio::net::TcpStream::connect(address).await.unwrap();
		second.write_all(b"GET http://127.0.0.1/ HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut answer = Vec::new();
		tokio::time::timeout(
			std::time::Duration::from_secs(3),
			second.read_to_end(&mut answer),
		)
		.await
		.unwrap()
		.unwrap();
		assert!(
			String::from_utf8_lossy(&answer).contains("egress_destination_forbidden"),
			"{}",
			String::from_utf8_lossy(&answer)
		);
		drop(first);
		stop.send(true).unwrap();
		server.await.unwrap().unwrap();
	}

	#[tokio::test]
	async fn host_and_external_service_memory_refusals_are_returned_and_counted() {
		use super::super::Clients;
		use hyper_util::rt::TokioIo;

		let scope = settings_allowing_any_host();
		let scopes = Arc::new(MemoryScopes::new("token".into(), scope.clone()));
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let _held = manager.try_acquire(&scope).unwrap();
		let _pressure = shortage(&manager, &scope);
		manager.update_pressure(Some(0.60), Some(0.81));

		for (target, service) in [
			("registry.npmjs.org", false),
			(aidash_domain::egress::SERVICES_HOST, true),
		] {
			let (mut client, gateway) = tokio::io::duplex(1024);
			let scopes = scopes.clone();
			let manager = manager.clone();
			let authority = hyper::service::service_fn(move |request| {
				let scopes = scopes.clone();
				let manager = manager.clone();
				async move {
					let settings = Arc::new(Default::default());
					let lease = Arc::new(std::sync::Mutex::new(None));
					let response = if service {
						super::super::forward_service(
							request,
							Clients::new(super::super::IDLE, |builder| builder).unwrap(),
							scopes,
							manager,
							settings,
							lease,
						)
						.await
					} else {
						super::forward(
							request,
							scopes,
							manager,
							settings,
							Default::default(),
							Default::default(),
							lease,
							super::public_addresses,
						)
						.await
					};
					Ok::<_, std::convert::Infallible>(response)
				}
			});
			let server = tokio::spawn(async move {
				hyper::server::conn::http1::Builder::new()
					.keep_alive(false)
					.serve_connection(TokioIo::new(gateway), authority)
					.await
					.unwrap();
			});
			client.write_all(format!("GET http://{target}/package HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
			let mut response = String::new();
			tokio::time::timeout(
				std::time::Duration::from_secs(2),
				client.read_to_string(&mut response),
			)
			.await
			.expect("an over-share connection must not queue under memory pressure")
			.unwrap();
			assert!(response.starts_with("HTTP/1.1 503"));
			assert!(response.contains("egress_fair_share"));
			server.await.unwrap();
		}
		manager.flush_tallies(&*scopes).await;
		let tallies = scopes.refusals();
		for host in ["registry.npmjs.org", aidash_domain::egress::SERVICES_HOST] {
			assert!(tallies.iter().any(|tally| {
				tally.host == host && tally.reason == "egress_fair_share" && tally.count == 1
			}));
		}
		assert!(scopes.records().is_empty());
	}

	#[tokio::test]
	async fn a_shared_gateway_rejects_credentials_assigned_to_a_dedicated_group() {
		let scope = test_settings();
		let settings = super::super::GatewaySettings {
			workspace_groups: [(scope.id.workspace_id, "dedicated".into())].into(),
			group: Some("shared".into()),
			..Default::default()
		};
		let scopes = Arc::new(MemoryScopes::new("token".into(), scope));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let gateway = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			settings,
			receiver,
		));
		for target in [
			"http://registry.npmjs.org/",
			"http://services.aidash.internal/api/",
		] {
			let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
			socket
				.write_all(
					format!(
						"GET {target} HTTP/1.1\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n"
					)
					.as_bytes(),
				)
				.await
				.unwrap();
			let mut response = String::new();
			socket.read_to_string(&mut response).await.unwrap();
			assert!(response.starts_with("HTTP/1.1 403"));
			assert!(response.contains("egress_wrong_ip_group"));
		}
		assert!(scopes.records().is_empty());
		stop.send_replace(true);
		gateway.await.unwrap().unwrap();
	}

	#[tokio::test]
	async fn proxy_requires_scope_credential_and_rejects_private_resolution() {
		let settings = ScopeSettings {
			tenant_id: uuid::Uuid::nil().into(),
			execution_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
			id: ScopeId {
				workspace_id: uuid::Uuid::new_v4().into(),
				run_id: uuid::Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts {
				hosts: vec!["127.0.0.1".into()],
				allow_all: false,
			},
			denied_hosts: Default::default(),
			inspect_downloads: false,
			budget: DailyBudget::default(),
			anomaly: AnomalyRule::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
			services: None,
			vendor_hosts: Vec::new(),
		};
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let gateway = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			stopping,
		));
		async fn request(address: std::net::SocketAddr, auth: &str) -> String {
			let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
			socket
				.write_all(
					format!(
						"CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n{auth}Connection: close\r\n\r\n"
					)
					.as_bytes(),
				)
				.await
				.unwrap();
			let mut response = String::new();
			socket.read_to_string(&mut response).await.unwrap();
			response
		}
		assert!(request(address, "").await.starts_with("HTTP/1.1 407"));
		assert!(
			request(address, "Proxy-Authorization: Bearer invalid\r\n")
				.await
				.starts_with("HTTP/1.1 407")
		);
		assert!(
			request(address, "Proxy-Authorization: Bearer token\r\n")
				.await
				.starts_with("HTTP/1.1 403")
		);
		let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
		socket.write_all(b"GET http://127.0.0.1/private?secret=value HTTP/1.1\r\nHost: 127.0.0.1\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut response = String::new();
		socket.read_to_string(&mut response).await.unwrap();
		assert!(response.starts_with("HTTP/1.1 403"));
		let again = request(address, "Proxy-Authorization: Bearer token\r\n").await;
		assert!(again.contains("egress_destination_forbidden"));
		tokio::time::timeout(std::time::Duration::from_secs(3), async {
			while scopes
				.records()
				.first()
				.is_none_or(|record| record.outcome != "refused")
			{
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
		let records = scopes.records();
		assert_eq!(records[0].host, "127.0.0.1");
		assert_eq!(records[0].outcome, "refused");
		assert_eq!(
			records[0].error.as_deref(),
			Some("egress_destination_forbidden")
		);
		assert_eq!(records[0].wait_ms, Some(0));
		let generation = records[0].execution_generation.next().unwrap();
		scopes.take_over("successor".into(), generation).unwrap();
		assert!(
			request(address, "Proxy-Authorization: Bearer token\r\n")
				.await
				.starts_with("HTTP/1.1 407")
		);
		assert!(
			request(address, "Proxy-Authorization: Bearer successor\r\n")
				.await
				.contains("egress_destination_forbidden")
		);
		assert!(
			scopes
				.records()
				.iter()
				.any(|r| r.execution_generation == generation)
		);
		stop.send(true).unwrap();
		gateway.await.unwrap().unwrap();
	}
	#[tokio::test]
	async fn forbidden_hosts_are_tallied_and_never_stop_the_space() {
		let scopes = Arc::new(MemoryScopes::new("token".into(), test_settings()));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let server = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			receiver,
		));
		for index in [0, 1, 2, 0] {
			let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
			client.write_all(format!("CONNECT denied{index}.example:443 HTTP/1.1\r\nHost: denied{index}.example:443\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
			let mut response = String::new();
			client.read_to_string(&mut response).await.unwrap();
			assert!(response.contains("egress_host_forbidden"), "{response}");
		}
		stop.send(true).unwrap();
		server.await.unwrap().unwrap();
		assert!(scopes.records().is_empty(), "no row before a permit");
		assert_eq!(scopes.notifications(), 0);
		let mut tallies: Vec<_> = scopes
			.refusals()
			.into_iter()
			.map(|tally| (tally.host, tally.reason, tally.count))
			.collect();
		tallies.sort();
		let forbidden =
			|host: &str, count| (host.to_owned(), "egress_host_forbidden".to_owned(), count);
		assert_eq!(
			tallies,
			vec![
				forbidden("denied0.example", 2),
				forbidden("denied1.example", 1),
				forbidden("denied2.example", 1),
			]
		);
	}

	#[tokio::test]
	async fn a_space_that_may_reach_any_host_is_reported_once_for_many_hosts() {
		let mut settings = test_settings();
		settings.allowed_hosts.allow_all = true;
		settings.operator_allows_all = true;
		settings.anomaly.distinct_hosts_per_minute = 2;
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let server = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			receiver,
		));
		// Reserved names never resolve, so nothing leaves the machine.
		for index in [0, 1, 1, 2, 3] {
			let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
			client.write_all(format!("CONNECT h{index}.invalid:443 HTTP/1.1\r\nHost: h{index}.invalid:443\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
			let mut response = String::new();
			client.read_to_string(&mut response).await.unwrap();
			assert!(!response.contains("egress_host_forbidden"), "{response}");
		}
		stop.send(true).unwrap();
		server.await.unwrap().unwrap();
		assert_eq!(
			scopes.notifications(),
			1,
			"a third host passes the rule once"
		);
	}

	#[tokio::test]
	async fn no_private_address_is_reached_even_where_every_host_is_allowed() {
		let mut settings = test_settings();
		settings.allowed_hosts.allow_all = true;
		settings.operator_allows_all = true;
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let server = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes,
			Default::default(),
			receiver,
		));
		for host in [
			"127.0.0.1",
			"localhost",
			"0.0.0.0",
			"10.0.0.1",
			"172.16.0.1",
			"192.168.0.1",
			"100.64.0.1",
			"169.254.169.254",
			"[::1]",
			"[fd00::1]",
			"[fe80::1]",
			"[::ffff:169.254.169.254]",
		] {
			for request in [
				format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443"),
				format!("GET http://{host}/ HTTP/1.1\r\nHost: {host}"),
			] {
				let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
				let request = format!(
					"{request}\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n"
				);
				client.write_all(request.as_bytes()).await.unwrap();
				let mut response = String::new();
				client.read_to_string(&mut response).await.unwrap();
				assert!(response.starts_with("HTTP/1.1 403"), "{host}: {response}");
				assert!(
					response.contains("egress_destination_forbidden"),
					"{host}: {response}"
				);
			}
		}
		stop.send(true).unwrap();
		server.await.unwrap().unwrap();
	}

	#[tokio::test]
	async fn oversized_host_is_rejected_without_an_audit_row() {
		let scopes = Arc::new(MemoryScopes::new("token".into(), test_settings()));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			receiver,
		));
		let host = [
			"a".repeat(63),
			"b".repeat(63),
			"c".repeat(63),
			"d".repeat(63),
		]
		.join(".");
		for attempt in 0..3 {
			let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
			client.write_all(format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
			let mut response = String::new();
			client.read_to_string(&mut response).await.unwrap();
			assert!(response.contains("invalid_proxy_target"), "{attempt}");
		}

		stop.send(true).unwrap();
		task.await.unwrap().unwrap();
		assert!(scopes.records().is_empty());
		let tallies = scopes.refusals();
		assert_eq!(tallies.len(), 1);
		assert_eq!(
			(tallies[0].host.as_str(), tallies[0].count),
			("", 3),
			"an oversized host is not kept"
		);
	}

	#[tokio::test]
	async fn audit_insert_is_retried_before_a_connection_is_admitted() {
		let mut settings = test_settings();
		settings.allowed_hosts.hosts = vec!["127.0.0.1".into()];
		let memory = Arc::new(MemoryScopes::new("token".into(), settings));
		let scopes = Arc::new(StalledChecks(
			memory.clone(),
			std::sync::atomic::AtomicUsize::new(1),
		));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes,
			Default::default(),
			receiver,
		));
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		// The connection holds its limits, so it has a row, which is retried; a
		// private address then refuses it without anything leaving the machine.
		client.write_all(b"CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut response = String::new();
		client.read_to_string(&mut response).await.unwrap();
		assert!(
			response.contains("egress_destination_forbidden"),
			"{response}"
		);
		stop.send(true).unwrap();
		task.await.unwrap().unwrap();
		assert_eq!(memory.records().len(), 1);
		assert_eq!(
			memory.records()[0].error.as_deref(),
			Some("egress_destination_forbidden")
		);
	}

	#[tokio::test]
	async fn invalid_ports_are_tallied_before_shutdown_finishes() {
		let scopes = Arc::new(MemoryScopes::new("token".into(), test_settings()));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			receiver,
		));
		for port in [22, 0] {
			let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
			client.write_all(format!("CONNECT registry.npmjs.org:{port} HTTP/1.1\r\nHost: registry.npmjs.org:{port}\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
			let mut response = String::new();
			client.read_to_string(&mut response).await.unwrap();
			assert!(response.contains("invalid_proxy_target"));
		}

		stop.send(true).unwrap();
		task.await.unwrap().unwrap();
		assert!(scopes.records().is_empty(), "no row before a permit");
		let tallies = scopes.refusals();
		assert_eq!(tallies.len(), 1);
		assert_eq!(
			(
				tallies[0].host.as_str(),
				tallies[0].reason.as_str(),
				tallies[0].count
			),
			("registry.npmjs.org", "invalid_proxy_target", 2)
		);
	}

	#[tokio::test]
	async fn a_refused_proxied_upload_reaches_a_client_that_sends_everything_first() {
		let scopes = Arc::new(MemoryScopes::new("token".into(), test_settings()));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let server = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes,
			Default::default(),
			receiver,
		));
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		let length = 64 * 64 * 1024;
		client.write_all(format!("POST http://denied.example/upload HTTP/1.1\r\nHost: denied.example\r\nProxy-Authorization: Bearer token\r\nContent-Length: {length}\r\n\r\n").as_bytes()).await.unwrap();
		client.write_all(&vec![1; length]).await.unwrap();
		let mut response = String::new();
		client.read_to_string(&mut response).await.unwrap();
		assert!(response.starts_with("HTTP/1.1 403"), "{response}");
		assert!(response.contains("egress_host_forbidden"), "{response}");
		stop.send(true).unwrap();
		server.await.unwrap().unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn absolute_http_forwards_without_proxy_credentials_and_records_wire_bytes(
		#[values(false, true)] allow_all: bool,
	) {
		const HOST: &str = "api.x.com";
		use hyper::{Request, Response, service::service_fn};
		use std::convert::Infallible;
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (socket, _) = upstream.accept().await.unwrap();
			let service = service_fn(|request: Request<hyper::body::Incoming>| async move {
				assert!(request.headers().get("proxy-authorization").is_none());
				assert_eq!(
					request.uri().path_and_query().unwrap().as_str(),
					"/private?secret=value"
				);
				Ok::<_, Infallible>(Response::new(http_body_util::Full::new(
					bytes::Bytes::from_static(b"hello"),
				)))
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.await
				.unwrap();
		});
		let settings = ScopeSettings {
			tenant_id: uuid::Uuid::nil().into(),
			execution_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
			id: ScopeId {
				workspace_id: uuid::Uuid::new_v4().into(),
				run_id: uuid::Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts {
				hosts: if allow_all { vec![] } else { vec![HOST.into()] },
				allow_all,
			},
			denied_hosts: Default::default(),
			inspect_downloads: false,
			budget: DailyBudget::default(),
			anomaly: AnomalyRule::default(),
			operator_allows_all: true,
			tunnel_limits: Default::default(),
			services: None,
			vendor_hosts: Vec::new(),
		};
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings));
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let gateway_address = gateway.local_addr().unwrap();
		let gateway_scopes = scopes.clone();
		let gateway_task = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let (_stop, receiver) = tokio::sync::watch::channel(false);
			let manager = Arc::new(super::TunnelManager::new(receiver));
			let service_manager = manager.clone();
			let service = service_fn(move |request| {
				let manager = service_manager.clone();
				let scopes = gateway_scopes.clone();
				async move {
					let result = super::forward(
						request,
						scopes,
						manager,
						Arc::default(),
						Default::default(),
						Default::default(),
						Default::default(),
						async |host, port| {
							assert_eq!((host, port), (HOST, 80));
							Ok(vec![upstream_address])
						},
					)
					.await;
					Ok::<_, Infallible>(result)
				}
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.await
				.unwrap();
			manager.drain().await;
		});
		let mut client = tokio::net::TcpStream::connect(gateway_address)
			.await
			.unwrap();
		client.write_all(b"GET http://api.x.com/private?secret=value HTTP/1.1\r\nHost: api.x.com\r\nProxy-Authorization: Bearer token\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut response = Vec::new();
		client.read_to_end(&mut response).await.unwrap();
		assert!(
			response.starts_with(b"HTTP/1.1 200") && response.ends_with(b"hello"),
			"response: {}",
			String::from_utf8_lossy(&response)
		);
		upstream_task.await.unwrap();
		gateway_task.await.unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(3), async {
			while scopes.records().is_empty() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
		let records = scopes.records();
		assert_eq!(records[0].host, HOST);
		assert!(!format!("{:?}", records[0]).contains("token"));
		assert!(!format!("{:?}", records[0]).contains("secret=value"));
		assert!(records[0].sent_bytes > 5);
		assert!(records[0].received_bytes > 5);
	}
	/// A plain HTTP request is never idle between requests, so a slow answer
	/// is not cut to make way for a waiting connection of its Space (#845).
	#[tokio::test]
	async fn a_slow_plain_http_answer_is_not_reclaimed_for_a_waiting_connection() {
		use hyper::{Request, Response, service::service_fn};
		use std::convert::Infallible;
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (socket, _) = upstream.accept().await.unwrap();
			let service = service_fn(|_: Request<hyper::body::Incoming>| async move {
				// Quiet for longer than a tunnel may be before it makes way.
				tokio::time::sleep(super::RECLAIM_IDLE + std::time::Duration::from_secs(1)).await;
				Ok::<_, Infallible>(Response::new(http_body_util::Full::new(
					bytes::Bytes::from_static(b"hello"),
				)))
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.await
				.unwrap();
		});
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let gateway_address = gateway.local_addr().unwrap();
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let pressure_slot = Arc::new(std::sync::Mutex::new(None));
		let gateway_pressure = pressure_slot.clone();
		let gateway_manager = manager.clone();
		let gateway_settings = settings.clone();
		let waiter = Arc::new(std::sync::Mutex::new(None));
		let gateway_waiter = waiter.clone();
		let gateway_task = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let service = service_fn(move |request| {
				let manager = gateway_manager.clone();
				let scopes = scopes.clone();
				let settings = gateway_settings.clone();
				let waiter = gateway_waiter.clone();
				let pressure = gateway_pressure.clone();
				async move {
					let audit = super::Audit {
						execution_generation: settings.execution_generation,
						admission_ms: None,
						settle_ms: Arc::new(super::AtomicU64::new(0)),
						id: uuid::Uuid::new_v4(),
						manager: manager.clone(),
						scopes: scopes.clone(),
						scope: settings.id,
						host: "test.invalid".into(),
						port: 80,
						started: std::time::Instant::now(),
						sent: Arc::new(super::AtomicU64::new(0)),
						received: Arc::new(super::AtomicU64::new(0)),
						outcome: "refused",
						error: None,
						wait_ms: 0,
						finished: false,
						started_record: false,
					};
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					*pressure.lock().unwrap() = Some(shortage(&manager, &settings));
					// Another connection of the Space waits for this one to close.
					*waiter.lock().unwrap() = Some(tokio::spawn({
						let (manager, settings) = (manager.clone(), settings.clone());
						async move { manager.acquire_watched(&settings, || None).await.is_ok() }
					}));
					let result = super::forward_http(
						request,
						url::Url::parse("http://test.invalid/slow").unwrap(),
						vec![upstream_address],
						scopes,
						settings,
						"token".into(),
						audit,
						super::TunnelLease { permit, manager },
					)
					.await;
					Ok::<_, Infallible>(result)
				}
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.await
				.unwrap();
		});
		let mut client = tokio::net::TcpStream::connect(gateway_address)
			.await
			.unwrap();
		client.write_all(b"GET http://test.invalid/slow HTTP/1.1\r\nHost: test.invalid\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut response = Vec::new();
		client.read_to_end(&mut response).await.unwrap();
		let response = String::from_utf8_lossy(&response);
		assert!(response.starts_with("HTTP/1.1 200"), "response: {response}");
		assert!(response.ends_with("hello"), "response: {response}");
		upstream_task.await.unwrap();
		gateway_task.await.unwrap();
		let waiter = waiter.lock().unwrap().take().unwrap();
		assert!(
			waiter.await.unwrap(),
			"the waiter gets the slot once the answer is done"
		);
		manager.drain().await;
	}

	#[tokio::test]
	async fn interrupted_close_delimited_http_response_does_not_end_cleanly() {
		exercise_close_delimited_response(true).await;
	}
	#[tokio::test]
	async fn complete_close_delimited_http_response_ends_cleanly() {
		exercise_close_delimited_response(false).await;
	}
	async fn exercise_close_delimited_response(interrupt: bool) {
		use hyper::service::service_fn;
		use std::convert::Infallible;
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (mut socket, _) = upstream.accept().await.unwrap();
			let mut request = [0; 4096];
			let _ = socket.read(&mut request).await.unwrap();
			socket
				.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\npartial")
				.await
				.unwrap();
			if interrupt {
				std::future::pending::<()>().await;
			}
		});
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = gateway.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let gateway_manager = manager.clone();
		let task = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let service = service_fn(move |request| {
				let manager = gateway_manager.clone();
				let scopes = scopes.clone();
				let settings = settings.clone();
				async move {
					let audit = super::Audit {
						execution_generation: settings.execution_generation,
						admission_ms: None,
						settle_ms: Arc::new(super::AtomicU64::new(0)),
						id: uuid::Uuid::new_v4(),
						manager: manager.clone(),
						scopes: scopes.clone(),
						scope: settings.id,
						host: "registry.npmjs.org".into(),
						port: 80,
						started: std::time::Instant::now(),
						sent: Arc::new(super::AtomicU64::new(0)),
						received: Arc::new(super::AtomicU64::new(0)),
						outcome: "refused",
						error: None,
						wait_ms: 0,
						finished: false,
						started_record: false,
					};
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					Ok::<_, Infallible>(
						super::forward_http(
							request,
							url::Url::parse("http://registry.npmjs.org/file").unwrap(),
							vec![upstream_address],
							scopes,
							settings,
							"token".into(),
							audit,
							super::TunnelLease { permit, manager },
						)
						.await,
					)
				}
			});
			let _ = hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.await;
		});
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		client.write_all(b"GET http://registry.npmjs.org/file HTTP/1.1\r\nHost: registry.npmjs.org\r\nConnection: close\r\n\r\n").await.unwrap();
		let mut response = Vec::new();
		let mut bytes = [0; 1024];
		while !response.windows(7).any(|part| part == b"partial") {
			let n =
				tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut bytes))
					.await
					.unwrap()
					.unwrap();
			assert!(n > 0);
			response.extend_from_slice(&bytes[..n]);
		}
		if interrupt {
			stop.send(true).unwrap();
		}
		let read = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			client.read_to_end(&mut response),
		)
		.await
		.unwrap();
		if !interrupt {
			read.unwrap();
		} else if let Err(error) = read {
			assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
		}
		assert!(
			String::from_utf8_lossy(&response)
				.to_ascii_lowercase()
				.contains("transfer-encoding: chunked")
		);
		assert_eq!(response.ends_with(b"0\r\n\r\n"), !interrupt);
		if !interrupt {
			stop.send(true).unwrap();
		}
		task.await.unwrap();
		manager.drain().await;
		upstream_task.abort();
	}

	#[tokio::test]
	async fn shutdown_drains_upgraded_tunnel_and_persists_usage_and_record() {
		exercise_tunnel_termination(false).await;
	}
	#[tokio::test]
	async fn aborted_tunnel_records_live_counters_and_interruption() {
		exercise_tunnel_termination(true).await;
	}
	async fn exercise_tunnel_termination(abort: bool) {
		use hyper::service::service_fn;
		use std::convert::Infallible;
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(
			"secret-credential".into(),
			settings.clone(),
		));
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = gateway.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(receiver));
		let gateway_manager = manager.clone();
		let gateway_scopes = scopes.clone();
		let gateway_task = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let service = service_fn(move |request| {
				let manager = gateway_manager.clone();
				let scopes = gateway_scopes.clone();
				let settings = settings.clone();
				async move {
					let audit = super::Audit {
						execution_generation: settings.execution_generation,
						admission_ms: None,
						settle_ms: Arc::new(super::AtomicU64::new(0)),
						id: uuid::Uuid::new_v4(),
						manager: manager.clone(),
						scopes: scopes.clone(),
						scope: settings.id,
						host: "registry.npmjs.org".into(),
						port: 443,
						started: std::time::Instant::now(),
						sent: Arc::new(super::AtomicU64::new(0)),
						received: Arc::new(super::AtomicU64::new(0)),
						outcome: "refused",
						error: None,
						wait_ms: 0,
						finished: false,
						started_record: false,
					};
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					let upstream = tokio::net::TcpStream::connect(upstream_address)
						.await
						.unwrap();
					Ok::<_, Infallible>(
						super::connect_tunnel(
							request,
							upstream,
							scopes,
							settings,
							"secret-credential".into(),
							audit,
							permit,
							manager,
						)
						.await,
					)
				}
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.with_upgrades()
				.await
				.unwrap();
		});
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		client
			.write_all(
				b"CONNECT registry.npmjs.org:443 HTTP/1.1\r\nHost: registry.npmjs.org:443\r\n\r\n",
			)
			.await
			.unwrap();
		let mut head = Vec::new();
		while !head.ends_with(b"\r\n\r\n") {
			head.push(client.read_u8().await.unwrap());
		}
		assert!(head.starts_with(b"HTTP/1.1 200"));
		let (mut remote, _) = upstream.accept().await.unwrap();
		client.write_all(b"hello").await.unwrap();
		let mut buffer = [0; 5];
		remote.read_exact(&mut buffer).await.unwrap();
		let live = scopes.records();
		assert_eq!(live.len(), 1);
		assert_eq!(live[0].outcome, "unsettled");
		gateway_task.await.unwrap();
		if abort {
			manager.tasks.lock().unwrap().abort_all();
		} else {
			stop.send(true).unwrap();
		}
		manager.drain().await;
		let usage = scopes.usage(chrono::Utc::now().date_naive()).0;
		if abort {
			assert!(usage >= 5);
		} else {
			assert_eq!(usage, 5);
		}
		let records = scopes.records();
		assert_eq!(records.len(), 1);
		assert_eq!(records[0].sent_bytes, 5);
		assert_eq!(
			records[0].outcome,
			if abort {
				"interrupted"
			} else {
				"egress_shutdown"
			}
		);
		assert!(!format!("{:?}", records[0]).contains("secret-credential"));
	}

	#[cfg(feature = "test-support")]
	#[tokio::test]
	async fn committed_takeover_closes_idle_connect_before_the_next_poll_and_refuses_reuse() {
		use super::super::{GatewaySettings, TestUpstreams, serve_with_test_upstreams};
		use std::time::Duration;
		use tokio::{
			net::{TcpListener, TcpStream},
			time::timeout,
		};
		let old = test_settings();
		let scopes = Arc::new(MemoryScopes::new("old".into(), old.clone()));
		let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let settings = GatewaySettings::default();
		let revocations = settings.revocations.clone();
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let gateway = tokio::spawn(serve_with_test_upstreams(
			listener,
			scopes.clone(),
			settings,
			stopping,
			TestUpstreams {
				hosts: [("registry.npmjs.org".into(), upstream.local_addr().unwrap())].into(),
				..Default::default()
			},
		));
		let connect = || async {
			let mut socket = TcpStream::connect(address).await.unwrap();
			socket.write_all(b"CONNECT registry.npmjs.org:443 HTTP/1.1\r\nHost: registry.npmjs.org:443\r\nProxy-Authorization: Bearer old\r\n\r\n").await.unwrap();
			let mut head = Vec::new();
			while !head.ends_with(b"\r\n\r\n") {
				head.push(socket.read_u8().await.unwrap());
			}
			(socket, head)
		};
		let (mut client, head) = connect().await;
		assert!(head.starts_with(b"HTTP/1.1 200"));
		let (mut server, _) = upstream.accept().await.unwrap();
		let checks = scopes.checks();
		scopes
			.take_over("new".into(), old.execution_generation.next().unwrap())
			.unwrap();
		revocations.revoke(old.id.workspace_id, old.id.run_id, old.execution_generation);
		timeout(Duration::from_secs(1), async {
			let mut buf = [0];
			assert_eq!(client.read(&mut buf).await.unwrap(), 0);
			assert_eq!(server.read(&mut buf).await.unwrap(), 0);
		})
		.await
		.expect("the takeover signal must release both sockets before a periodic check");
		assert_eq!(checks, scopes.checks());
		let (_, head) = connect().await;
		assert!(head.starts_with(b"HTTP/1.1 407"));
		assert!(
			timeout(Duration::from_millis(100), upstream.accept())
				.await
				.is_err()
		);
		stop.send(true).unwrap();
		gateway.await.unwrap().unwrap();
		let records = scopes.records();
		assert_eq!(records.len(), 1);
		assert_eq!(records[0].execution_generation, old.execution_generation);
		assert_eq!(records[0].outcome, "egress_credential_revoked");
	}

	#[tokio::test]
	async fn connect_upgrades_and_counts_tunnel_bytes() {
		use hyper::service::service_fn;
		use std::convert::Infallible;
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (mut socket, _) = upstream.accept().await.unwrap();
			let mut input = [0; 5];
			socket.read_exact(&mut input).await.unwrap();
			assert_eq!(&input, b"hello");
			socket.write_all(b"world").await.unwrap();
			socket.shutdown().await.unwrap();
		});
		let settings = ScopeSettings {
			tenant_id: uuid::Uuid::nil().into(),
			execution_generation: aidash_domain::ExecutionGeneration::FIRST.next().unwrap(),
			id: ScopeId {
				workspace_id: uuid::Uuid::new_v4().into(),
				run_id: uuid::Uuid::new_v4().into(),
			},
			allowed_hosts: AllowedHosts::default(),
			denied_hosts: Default::default(),
			inspect_downloads: false,
			budget: DailyBudget::default(),
			anomaly: AnomalyRule::default(),
			operator_allows_all: false,
			tunnel_limits: Default::default(),
			services: None,
			vendor_hosts: Vec::new(),
		};
		let scopes = Arc::new(MemoryScopes::new("token".into(), settings.clone()));
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = gateway.local_addr().unwrap();
		let gateway_scopes = scopes.clone();
		let gateway_task = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let (_stop, receiver) = tokio::sync::watch::channel(false);
			let manager = Arc::new(super::TunnelManager::new(receiver));
			let service_manager = manager.clone();
			let service = service_fn(move |request| {
				let manager = service_manager.clone();
				let scopes = gateway_scopes.clone();
				let settings = settings.clone();
				async move {
					let audit = super::Audit {
						execution_generation: settings.execution_generation,
						admission_ms: None,
						settle_ms: Arc::new(super::AtomicU64::new(0)),
						id: uuid::Uuid::new_v4(),
						manager: manager.clone(),
						scopes: scopes.clone(),
						scope: settings.id,
						host: "test.invalid".into(),
						port: 443,
						started: std::time::Instant::now(),
						sent: Arc::new(super::AtomicU64::new(0)),
						received: Arc::new(super::AtomicU64::new(0)),
						outcome: "refused",
						error: None,
						wait_ms: 0,
						finished: false,
						started_record: false,
					};
					let upstream = tokio::net::TcpStream::connect(upstream_address)
						.await
						.unwrap();
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					Ok::<_, Infallible>(
						super::connect_tunnel(
							request,
							upstream,
							scopes,
							settings,
							"token".into(),
							audit,
							permit,
							manager,
						)
						.await,
					)
				}
			});
			hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.with_upgrades()
				.await
				.unwrap();
			manager.drain().await;
		});
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		client
			.write_all(b"CONNECT test.invalid:443 HTTP/1.1\r\nHost: test.invalid:443\r\n\r\n")
			.await
			.unwrap();
		let mut head = Vec::new();
		while !head.ends_with(b"\r\n\r\n") {
			head.push(client.read_u8().await.unwrap());
		}
		assert!(head.starts_with(b"HTTP/1.1 200"));
		client.write_all(b"hello").await.unwrap();
		client.shutdown().await.unwrap();
		let mut reply = [0; 5];
		client.read_exact(&mut reply).await.unwrap();
		assert_eq!(&reply, b"world");
		upstream_task.await.unwrap();
		gateway_task.await.unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(3), async {
			while scopes.records().is_empty() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.unwrap();
		let records = scopes.records();
		assert_eq!(records[0].sent_bytes, 5);
		assert_eq!(records[0].received_bytes, 5);
		assert_eq!(records[0].outcome, "completed");
	}

	/// A store that fails the chosen calls, repeating what it was given in the
	/// error's text as a database error can.
	struct FaultyScopes {
		memory: Arc<MemoryScopes>,
		resolve_fails: bool,
		credential_revoked: bool,
		debit_fails: bool,
		/// The number of debits still to fail before the store answers again.
		debit_failures: std::sync::atomic::AtomicU32,
		debit_targets: Arc<std::sync::Mutex<Vec<(uuid::Uuid, u64)>>>,
		/// How long each debit takes before it is answered.
		debit_delay: std::time::Duration,
		refund_fails: bool,
		record_hangs: bool,
		record_fails:
			Box<dyn Fn(&aidash_application::egress::ConnectionRecord) -> bool + Send + Sync>,
	}
	impl FaultyScopes {
		fn new(settings: &ScopeSettings) -> Self {
			Self {
				memory: Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone())),
				resolve_fails: false,
				credential_revoked: false,
				debit_fails: false,
				debit_failures: Default::default(),
				debit_targets: Default::default(),
				debit_delay: std::time::Duration::ZERO,
				refund_fails: false,
				record_hangs: false,
				record_fails: Box::new(|_| false),
			}
		}
	}
	#[async_trait::async_trait]
	impl EgressScopes for FaultyScopes {
		async fn resolve(&self, c: &str) -> aidash_application::Result<ScopeSettings> {
			if self.credential_revoked {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			if self.resolve_fails {
				return Err(aidash_application::Error::upstream(
					Service::Egress,
					"call Egress gateway",
					format!("pool timed out resolving {c}"),
				));
			}
			self.memory.resolve(c).await
		}
		async fn admit_external(
			&self,
			c: &str,
			s: &str,
			permit: aidash_domain::external_operations::DispatchPermit,
		) -> aidash_application::Result<aidash_application::egress::ExternalAdmission> {
			self.memory.admit_external(c, s, permit).await
		}
		async fn admit_connection(&self, s: &ScopeSettings) -> aidash_application::Result<()> {
			self.memory.admit_connection(s).await
		}
		async fn check_active(
			&self,
			s: &ScopeSettings,
			c: &str,
		) -> aidash_application::Result<ScopeSettings> {
			self.memory.check_active(s, c).await
		}
		async fn debit(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
			reservation: uuid::Uuid,
		) -> aidash_application::Result<()> {
			self.debit_targets.lock().unwrap().push((reservation, n));
			tokio::time::sleep(self.debit_delay).await;
			let failing = self
				.debit_failures
				.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
					left.checked_sub(1)
				})
				.is_ok();
			if self.debit_fails || failing {
				return Err(aidash_application::Error::upstream(
					Service::Egress,
					"call Egress gateway",
					"pool timed out debiting",
				));
			}
			self.memory.debit(s, d, n, day, reservation).await
		}
		async fn report_forwarded(
			&self,
			s: &ScopeSettings,
			connection: uuid::Uuid,
			d: aidash_application::egress::Direction,
			bytes: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			self.memory
				.report_forwarded(s, connection, d, bytes, day)
				.await
		}
		async fn refund(
			&self,
			s: &ScopeSettings,
			d: aidash_application::egress::Direction,
			n: u64,
			day: chrono::NaiveDate,
		) -> aidash_application::Result<()> {
			if self.refund_fails {
				return Err(aidash_application::Error::upstream(
					Service::Egress,
					"call Egress gateway",
					"pool timed out refunding",
				));
			}
			self.memory.refund(s, d, n, day).await
		}
		async fn record(
			&self,
			r: aidash_application::egress::ConnectionRecord,
		) -> aidash_application::Result<()> {
			if self.record_hangs {
				return std::future::pending().await;
			}
			if (self.record_fails)(&r) {
				return Err(aidash_application::Error::upstream(
					Service::Egress,
					"call Egress gateway",
					format!("pool timed out recording {}", r.host),
				));
			}
			self.memory.record(r).await
		}
		async fn record_refusals(
			&self,
			tallies: Vec<aidash_application::egress::RefusalTally>,
		) -> aidash_application::Result<()> {
			self.memory.record_refusals(tallies).await
		}
		async fn notify_many_hosts(
			&self,
			id: &aidash_domain::egress::ScopeId,
			hosts: usize,
		) -> aidash_application::Result<()> {
			self.memory.notify_many_hosts(id, hosts).await
		}
	}

	const CREDENTIAL: &str = "canary-credential";
	const HOST: &str = "canary-host.invalid";
	const FAILED: &str = "Egress host connection failed";

	fn failures(kind: &str) -> String {
		format!(r#"aidash_egress_host_connection_failures_total{{kind="{kind}"}}"#)
	}

	fn assert_private(logs: &str) {
		for private in [CREDENTIAL, HOST, "private-path"] {
			assert!(!logs.contains(private), "{private} in {logs}");
		}
	}

	fn lines_at<'a>(logs: &'a str, level: &str, kind: &str) -> Vec<&'a str> {
		logs.lines()
			.filter(|line| line.contains(level) && line.contains(&format!("kind=\"{kind}\"")))
			.collect()
	}

	fn audit_for(
		manager: &Arc<super::TunnelManager>,
		scopes: Arc<dyn EgressScopes>,
		settings: &ScopeSettings,
	) -> super::Audit {
		super::Audit {
			execution_generation: settings.execution_generation,
			admission_ms: None,
			settle_ms: Arc::new(super::AtomicU64::new(0)),
			id: uuid::Uuid::new_v4(),
			manager: manager.clone(),
			scopes,
			scope: settings.id,
			host: HOST.into(),
			port: 80,
			started: std::time::Instant::now(),
			sent: Arc::new(super::AtomicU64::new(0)),
			received: Arc::new(super::AtomicU64::new(0)),
			outcome: "refused",
			error: None,
			wait_ms: 0,
			finished: false,
			started_record: false,
		}
	}

	/// Sends one plain HTTP request through `forward_http` and returns the raw
	/// response once the connection has ended.
	async fn forward_once(
		manager: &Arc<super::TunnelManager>,
		scopes: Arc<dyn EgressScopes>,
		settings: &ScopeSettings,
		addresses: Vec<std::net::SocketAddr>,
	) -> String {
		use hyper::service::service_fn;
		use std::convert::Infallible;
		// Keep the local HTTP exchange independent of kernel scheduling when
		// the test clock is paused. The upstream connection still uses TCP.
		let (mut client, gateway) = tokio::io::duplex(4096);
		let manager = manager.clone();
		let settings = settings.clone();
		let served = tokio::spawn(async move {
			let service = service_fn(move |request| {
				let manager = manager.clone();
				let scopes = scopes.clone();
				let settings = settings.clone();
				let addresses = addresses.clone();
				async move {
					let audit = audit_for(&manager, scopes.clone(), &settings);
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					let result = super::forward_http(
						request,
						url::Url::parse(&format!("http://{HOST}/private-path")).unwrap(),
						addresses,
						scopes,
						settings,
						CREDENTIAL.into(),
						audit,
						super::TunnelLease { permit, manager },
					)
					.await;
					Ok::<_, Infallible>(result)
				}
			});
			let _ = hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(gateway), service)
				.await;
		});
		client
			.write_all(
				format!(
					"GET http://{HOST}/private-path HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"
				)
				.as_bytes(),
			)
			.await
			.unwrap();
		let mut response = Vec::new();
		let _ = client.read_to_end(&mut response).await;
		served.await.unwrap();
		String::from_utf8_lossy(&response).into_owned()
	}

	fn closed_address() -> (tokio::net::TcpSocket, std::net::SocketAddr) {
		// Keep the port bound without listening. Darwin drops SYNs to this
		// socket, so the callers use a paused clock there to test the timeout.
		let socket = tokio::net::TcpSocket::new_v4().unwrap();
		socket
			.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
			.unwrap();
		let address = socket.local_addr().unwrap();
		(socket, address)
	}

	fn manager() -> (tokio::sync::watch::Sender<bool>, Arc<super::TunnelManager>) {
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let manager = super::TunnelManager::new(receiver);
		(stop, Arc::new(manager))
	}

	async fn proxy_response(scopes: Arc<dyn EgressScopes>, request: String) -> String {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes,
			Default::default(),
			receiver,
		));
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		client.write_all(request.as_bytes()).await.unwrap();
		let mut response = String::new();
		client.read_to_string(&mut response).await.unwrap();
		stop.send(true).unwrap();
		task.await.unwrap().unwrap();
		response
	}

	#[cfg_attr(target_vendor = "apple", tokio::test(start_paused = true))]
	#[cfg_attr(not(target_vendor = "apple"), tokio::test)]
	async fn a_failed_upstream_connection_leaves_its_cause_without_host_or_credential() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let (_reservation, closed) = closed_address();
		let bind_error = tokio::net::TcpListener::bind(closed).await.unwrap_err();
		assert_eq!(bind_error.kind(), std::io::ErrorKind::AddrInUse);
		let response = forward_once(&manager, scopes.clone(), &settings, vec![closed]).await;
		assert!(response.contains("egress_connect_failed"), "{response}");
		manager.drain().await;
		assert_eq!(scopes.records()[0].outcome, "connect_error");
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "connect").len(), 1, "{logs}");
		assert!(logs.contains(FAILED), "{logs}");
		let cause = logs.to_lowercase();
		assert!(
			cause.contains("refused")
				|| (cfg!(target_vendor = "apple") && cause.contains("timed out")),
			"{logs}"
		);
		assert!(logs.contains(&scopes.records()[0].id.to_string()), "{logs}");
		assert_private(&logs);
		assert_eq!(observed.count(&failures("connect")), 1);
	}

	#[cfg_attr(target_vendor = "apple", tokio::test(start_paused = true))]
	#[cfg_attr(not(target_vendor = "apple"), tokio::test)]
	async fn repeated_upstream_failures_log_one_line_and_count_every_one() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let (_reservation, closed) = closed_address();
		// Overlap the attempts so even timeouts fit in one log interval.
		let attempts =
			(0..5).map(|_| forward_once(&manager, scopes.clone(), &settings, vec![closed]));
		for response in futures_util::future::join_all(attempts).await {
			assert!(response.contains("egress_connect_failed"), "{response}");
		}
		manager.drain().await;
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "connect").len(), 1, "{logs}");
		assert_eq!(lines_at(&logs, "DEBUG", "connect").len(), 4, "{logs}");
		assert_eq!(observed.count(&failures("connect")), 5);
	}

	#[tokio::test]
	async fn only_waiters_dropped_before_shutdown_are_counted_as_client_closed() {
		let (stop, manager) = manager();
		let settings = test_settings();
		let scopes = MemoryScopes::new(CREDENTIAL.into(), settings.clone());
		let waiting = || super::PendingTally {
			manager: manager.clone(),
			scope: settings.clone(),
			host: HOST.into(),
			armed: true,
		};
		let client_closed = waiting();
		let shutdown_aborted = waiting();
		drop(client_closed);
		stop.send(true).unwrap();
		drop(shutdown_aborted);
		manager.flush_tallies(&scopes).await;
		let tallies = scopes.refusals();
		assert_eq!(tallies.len(), 1);
		assert_eq!(tallies[0].reason, "egress_client_closed");
		assert_eq!(tallies[0].count, 1);
	}

	#[tokio::test]
	async fn revoking_plain_http_before_the_headers_preserves_the_reason() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = upstream.local_addr().unwrap();
		let revocations = manager.revocations.clone();
		let id = settings.id;
		let generation = settings.execution_generation;
		let upstream_task = tokio::spawn(async move {
			let (mut socket, _) = upstream.accept().await.unwrap();
			let mut head = Vec::new();
			while !head.ends_with(b"\r\n\r\n") {
				head.push(socket.read_u8().await.unwrap());
			}
			revocations.revoke(id.workspace_id, id.run_id, generation);
			assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
		});
		let response = tokio::time::timeout(
			std::time::Duration::from_secs(5),
			forward_once(&manager, scopes.clone(), &settings, vec![address]),
		)
		.await
		.unwrap();
		assert!(response.starts_with("HTTP/1.1 403"), "{response}");
		assert!(response.contains("egress_credential_revoked"), "{response}");
		upstream_task.await.unwrap();
		manager.drain().await;
		let records = scopes.records();
		assert_eq!(records[0].outcome, "egress_credential_revoked");
		assert_eq!(
			records[0].error.as_deref(),
			Some("egress_credential_revoked")
		);
		assert_eq!(observed.count(&failures("request")), 0);
	}

	#[tokio::test]
	async fn an_upstream_closing_without_a_response_leaves_the_cause_of_the_request() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (mut socket, _) = upstream.accept().await.unwrap();
			let mut request = [0; 4096];
			let _ = socket.read(&mut request).await.unwrap();
		});
		let response = forward_once(&manager, scopes.clone(), &settings, vec![address]).await;
		assert!(response.contains("egress_upstream_failed"), "{response}");
		upstream_task.await.unwrap();
		manager.drain().await;
		let records = scopes.records();
		assert_eq!(records.len(), 1);
		assert_eq!(records[0].error.as_deref(), Some("egress_upstream_failed"));
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "request").len(), 1, "{logs}");
		assert!(logs.contains("closed"), "{logs}");
		assert_private(&logs);
		assert_eq!(observed.count(&failures("request")), 1);
	}

	#[tokio::test]
	async fn a_failed_upgrade_leaves_its_cause() {
		use hyper::service::service_fn;
		use std::convert::Infallible;
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let upstream_address = upstream.local_addr().unwrap();
		let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = gateway.local_addr().unwrap();
		let (service_manager, service_scopes) = (manager.clone(), scopes.clone());
		let served = tokio::spawn(async move {
			let (socket, _) = gateway.accept().await.unwrap();
			let service = service_fn(move |request| {
				let manager = service_manager.clone();
				let scopes = service_scopes.clone();
				let settings = settings.clone();
				async move {
					let scopes: Arc<dyn EgressScopes> = scopes;
					let mut audit = audit_for(&manager, scopes.clone(), &settings);
					audit.started_record = true;
					let permit = Arc::new(manager.try_acquire(&settings).unwrap());
					let upstream = tokio::net::TcpStream::connect(upstream_address)
						.await
						.unwrap();
					let result = super::connect_tunnel(
						request,
						upstream,
						scopes,
						settings,
						CREDENTIAL.into(),
						audit,
						permit,
						manager,
					)
					.await;
					Ok::<_, Infallible>(result)
				}
			});
			let _ = hyper::server::conn::http1::Builder::new()
				.serve_connection(hyper_util::rt::TokioIo::new(socket), service)
				.with_upgrades()
				.await;
		});
		let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
		// A plain request never upgrades, so the wait for it fails when the
		// connection ends.
		client
			.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
			.await
			.unwrap();
		let mut response = Vec::new();
		let _ = client.read_to_end(&mut response).await;
		served.await.unwrap();
		manager.drain().await;
		assert_eq!(scopes.records()[0].outcome, "upgrade_failed");
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "upgrade").len(), 1, "{logs}");
		assert_private(&logs);
		assert_eq!(observed.count(&failures("upgrade")), 1);
	}

	#[tokio::test]
	async fn a_failed_name_lookup_leaves_its_cause_without_the_host() {
		let observed = super::super::tests::Observed::start();
		let mut settings = test_settings();
		settings.allowed_hosts.hosts = vec![HOST.into()];
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings));
		let response = proxy_response(
			scopes.clone(),
			format!(
				"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
			),
		)
		.await;
		assert!(response.contains("egress_dns_failed"), "{response}");
		assert_eq!(scopes.records()[0].outcome, "dns_error");
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "dns").len(), 1, "{logs}");
		assert_private(&logs);
		assert_eq!(observed.count(&failures("dns")), 1);
	}

	#[tokio::test]
	async fn connections_through_one_listener_share_one_thinned_line() {
		let observed = super::super::tests::Observed::start();
		let mut settings = test_settings();
		settings.allowed_hosts.hosts = vec![HOST.into()];
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::super::serve_with_scopes(
			listener,
			scopes.clone(),
			Default::default(),
			receiver,
		));
		for _ in 0..3 {
			let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
			client
				.write_all(
					format!(
						"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
					)
					.as_bytes(),
				)
				.await
				.unwrap();
			let mut response = String::new();
			client.read_to_string(&mut response).await.unwrap();
			assert!(response.contains("egress_dns_failed"), "{response}");
		}
		stop.send(true).unwrap();
		task.await.unwrap().unwrap();
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "WARN", "dns").len(), 1, "{logs}");
		assert_eq!(lines_at(&logs, "DEBUG", "dns").len(), 2, "{logs}");
		assert_eq!(observed.count(&failures("dns")), 3);
		assert_eq!(scopes.records().len(), 3);
		assert!(scopes.records().iter().all(|r| r.outcome == "dns_error"));
	}

	#[tokio::test]
	async fn an_unexpected_admission_failure_is_logged_and_counted_without_the_credential() {
		let observed = super::super::tests::Observed::start();
		let mut scopes = FaultyScopes::new(&test_settings());
		scopes.resolve_fails = true;
		let response = proxy_response(
			Arc::new(scopes),
			format!(
				"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
			),
		)
		.await;
		assert!(response.contains("egress_unavailable"), "{response}");
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "admission").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out"), "{logs}");
		assert_private(&logs);
		assert_eq!(
			observed.count(r#"aidash_egress_refused_total{reason="egress_unavailable"}"#),
			1
		);
	}

	#[tokio::test]
	async fn revoked_credentials_are_observable_without_a_connection_record() {
		let observed = super::super::tests::Observed::start();
		let mut scopes = FaultyScopes::new(&test_settings());
		scopes.credential_revoked = true;
		let scopes = Arc::new(scopes);
		let response = proxy_response(
			scopes.clone(),
			format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"),
		).await;
		assert!(response.starts_with("HTTP/1.1 403"), "{response}");
		assert_eq!(
			observed.count(r#"aidash_egress_refused_total{reason="egress_forbidden"}"#),
			1
		);
		let logs = observed.logs();
		assert_eq!(
			lines_at(&logs, "WARN", "admission_forbidden").len(),
			1,
			"{logs}"
		);
		assert_private(&logs);
		assert!(scopes.memory.records().is_empty());
	}

	#[tokio::test]
	async fn refusals_before_a_record_exists_are_counted_by_reason() {
		let observed = super::super::tests::Observed::start();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), test_settings()));
		proxy_response(
			scopes.clone(),
			format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nConnection: close\r\n\r\n"),
		)
		.await;
		proxy_response(
			scopes.clone(),
			format!(
				"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer wrong\r\nConnection: close\r\n\r\n"
			),
		)
		.await;
		assert_eq!(
			observed.count(r#"aidash_egress_refused_total{reason="proxy_auth_required"}"#),
			2
		);
		assert!(!observed.logs().contains("ERROR"), "{}", observed.logs());
		assert!(scopes.records().is_empty());
	}

	#[tokio::test]
	async fn a_start_record_that_cannot_be_written_refuses_and_logs_its_cause() {
		let observed = super::super::tests::Observed::start();
		let mut settings = test_settings();
		settings.allowed_hosts.hosts = vec![HOST.into()];
		let mut scopes = FaultyScopes::new(&settings);
		scopes.record_fails = Box::new(|_| true);
		let response = proxy_response(
			Arc::new(scopes),
			format!(
				"CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\nProxy-Authorization: Bearer {CREDENTIAL}\r\nConnection: close\r\n\r\n"
			),
		)
		.await;
		assert!(response.contains("egress_audit_unavailable"), "{response}");
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "start_record").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out"), "{logs}");
		assert_private(&logs);
		assert_eq!(
			observed.count(r#"aidash_egress_refused_total{reason="egress_audit_unavailable"}"#),
			1
		);
	}

	#[tokio::test]
	async fn the_start_record_is_unsettled() {
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		let (_stop, manager) = manager();
		let mut audit = audit_for(&manager, scopes.clone(), &settings);
		assert!(audit.start().await);
		assert_eq!(scopes.records()[0].outcome, "unsettled");
		audit.finished = true;
	}

	#[tokio::test(start_paused = true)]
	async fn the_log_is_thinned_per_kind_and_reports_the_number_since_its_last_line() {
		let log = super::FailureLog::default();
		assert_eq!(log.due("connect"), Some(1));
		assert_eq!(log.due("connect"), None);
		assert_eq!(log.due("connect"), None);
		assert_eq!(log.due("dns"), Some(1), "one kind must not hide another");
		tokio::time::advance(std::time::Duration::from_secs(10)).await;
		assert_eq!(log.due("connect"), Some(3));
		assert_eq!(log.due("connect"), None);
	}

	#[tokio::test]
	async fn only_an_end_with_no_named_code_counts_as_a_transfer_failure() {
		let observed = super::super::tests::Observed::start();
		let report = super::FailureReport {
			host: HOST.into(),
			..Default::default()
		};
		let failed = |text: &str| Err(std::io::Error::other(text.to_owned()));
		assert_eq!(super::tunnel_ended(&report, &Ok(())), "completed");
		assert_eq!(
			super::tunnel_ended(&report, &failed("egress_idle_timeout")),
			"egress_idle_timeout"
		);
		assert_eq!(
			super::tunnel_ended(&report, &failed(super::CLIENT_CLOSED)),
			super::CLIENT_CLOSED
		);
		assert_eq!(observed.count(&failures("transfer")), 0);
		assert_eq!(
			super::tunnel_ended(&report, &failed(&format!("reset by {HOST}"))),
			"interrupted"
		);
		assert_eq!(observed.count(&failures("transfer")), 1);
		assert_eq!(
			super::tunnel_ended(
				&report,
				&failed("egress_authority_unavailable: the check timed out")
			),
			"egress_authority_unavailable"
		);
		assert_eq!(observed.count(&failures("transfer")), 1);
		let logs = observed.logs();
		assert!(logs.contains("reset by [host]"), "{logs}");
		assert_eq!(lines_at(&logs, "ERROR", "authority").len(), 1, "{logs}");
		assert!(logs.contains("the check timed out"), "{logs}");
		assert_private(&logs);
	}

	/// Closing with linger 0 sends a reset rather than a normal close.
	fn reset(socket: tokio::net::TcpStream) {
		socket2::SockRef::from(&socket)
			.set_linger(Some(std::time::Duration::ZERO))
			.unwrap();
		drop(socket);
	}

	async fn socket_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let near = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
			.await
			.unwrap();
		let (far, _) = listener.accept().await.unwrap();
		(near, far)
	}

	#[tokio::test]
	async fn a_reset_tells_which_side_went_away() {
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let settings = test_settings();
		let scopes = Arc::new(MemoryScopes::new(CREDENTIAL.into(), settings.clone()));
		for (client_resets, outcome) in [(true, super::CLIENT_CLOSED), (false, "interrupted")] {
			let (gateway_client, client) = socket_pair().await;
			let (gateway_upstream, upstream) = socket_pair().await;
			let task = tokio::spawn(super::tunnel_controlled(
				gateway_client,
				gateway_upstream,
				scopes.clone(),
				settings.clone(),
				CREDENTIAL.into(),
				HOST.into(),
				super::TunnelReports::default(),
				receiver.clone(),
			));
			let (gone, stays) = if client_resets {
				(client, upstream)
			} else {
				(upstream, client)
			};
			reset(gone);
			let result = task.await.unwrap().2;
			drop(stays);
			assert_eq!(super::tunnel_outcome(&result), outcome, "{result:?}");
		}
	}

	/// The bytes have moved by the time a refund runs, so its failure is reported
	/// but does not change how the connection ended (#909).
	#[tokio::test(start_paused = true)]
	async fn a_failed_refund_leaves_its_cause_and_keeps_the_connection_s_outcome() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.refund_fails = true;
		let (mut client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, mut server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			Arc::new(scopes),
			settings,
			CREDENTIAL.into(),
			HOST.into(),
			super::TunnelReports::default(),
			receiver,
		));
		client.write_all(b"hello").await.unwrap();
		let mut received = [0; 5];
		server.read_exact(&mut received).await.unwrap();
		drop(client);
		drop(server);
		let (_, _, result) = task.await.unwrap();
		assert_ne!(super::tunnel_outcome(&result), "egress_refund_failed");
		assert!(
			!result
				.as_ref()
				.is_err_and(|error| error.to_string().contains("refund")),
			"{result:?}"
		);
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "refund").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out refunding"), "{logs}");
		assert_eq!(
			observed.count(
				r#"aidash_egress_settle_failures_total{stage="refund",outcome="abandoned"}"#
			),
			1
		);
	}

	/// A store that cannot be asked is our own failure, not the upstream's. Its
	/// debit is tried again, and the connection ends only after waiting
	/// [`super::DEBIT_WAIT`], naming why (#909).
	#[tokio::test(start_paused = true)]
	async fn a_debit_the_store_never_answers_ends_as_a_budget_wait_and_not_an_upstream_transfer() {
		let observed = super::super::tests::Observed::start();
		let settings = settings_allowing_any_host();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.debit_fails = true;
		let (mut client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, _server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let reports = super::TunnelReports::default();
		let report = reports.failure.clone();
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			Arc::new(scopes),
			settings,
			CREDENTIAL.into(),
			HOST.into(),
			reports,
			receiver,
		));
		client.write_all(b"hello").await.unwrap();
		let started = tokio::time::Instant::now();
		let (_, _, result) = task.await.unwrap();
		assert!(
			started.elapsed() >= super::DEBIT_WAIT,
			"{:?}",
			started.elapsed()
		);
		assert_eq!(
			super::tunnel_ended(&report, &result),
			super::BUDGET_WAIT_TIMEOUT,
			"{result:?}"
		);
		assert!(observed.count("aidash_egress_debit_retries_total") > 1);
		// The debit cut short by the wait is still measured.
		assert_eq!(observed.count("aidash_egress_debit_seconds_count"), 1);
		assert_eq!(observed.count(&failures("transfer")), 0);
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "authority").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out debiting"), "{logs}");
		assert!(lines_at(&logs, "WARN", "transfer").is_empty(), "{logs}");
	}

	/// Settings whose monitor keeps allowing [`HOST`], for a tunnel that lives
	/// past its first five-second check.
	fn settings_allowing_any_host() -> ScopeSettings {
		let mut settings = test_settings();
		settings.allowed_hosts.allow_all = true;
		settings.operator_allows_all = true;
		settings
	}

	/// Runs one tunnel over `scopes`, sends `hello` upstream, and returns what
	/// the upstream read and how the tunnel ended once both sides close.
	async fn hello_through(
		settings: ScopeSettings,
		scopes: FaultyScopes,
		reports: super::TunnelReports,
	) -> ([u8; 5], std::io::Result<()>) {
		let (mut client, gateway_client) = tokio::io::duplex(64);
		let (gateway_server, mut server) = tokio::io::duplex(64);
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		let task = tokio::spawn(super::tunnel_controlled(
			gateway_client,
			gateway_server,
			Arc::new(scopes),
			settings,
			CREDENTIAL.into(),
			HOST.into(),
			reports,
			receiver,
		));
		client.write_all(b"hello").await.unwrap();
		let mut received = [0; 5];
		if let Err(error) = server.read_exact(&mut received).await {
			panic!("{error}: {:?}", task.await.unwrap().2);
		}
		drop(client);
		drop(server);
		(received, task.await.unwrap().2)
	}

	/// A debit slower than the monitor's five-second check is a slow store, not
	/// a refusal: the bytes wait for it and then move (#909).
	#[tokio::test(start_paused = true)]
	async fn a_slow_debit_holds_the_bytes_instead_of_closing_the_connection() {
		let observed = super::super::tests::Observed::start();
		let settings = settings_allowing_any_host();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.debit_delay = std::time::Duration::from_secs(12);
		let (received, result) = hello_through(settings, scopes, Default::default()).await;
		assert_eq!(&received, b"hello");
		assert!(
			!result
				.as_ref()
				.is_err_and(|error| error.to_string().contains("egress_")),
			"{result:?}"
		);
		assert_eq!(observed.count("aidash_egress_debit_retries_total"), 0);
	}

	/// A debit the store fails to answer a few times is tried again, and the
	/// connection goes on once the store answers (#909).
	#[tokio::test(start_paused = true)]
	async fn a_debit_the_store_fails_for_a_while_is_tried_again() {
		let observed = super::super::tests::Observed::start();
		let settings = settings_allowing_any_host();
		let scopes = FaultyScopes::new(&settings);
		scopes.debit_failures.store(4, Ordering::SeqCst);
		let targets = scopes.debit_targets.clone();
		let (received, result) = hello_through(settings, scopes, Default::default()).await;
		assert_eq!(&received, b"hello");
		assert!(
			!result
				.as_ref()
				.is_err_and(|error| error.to_string().contains("egress_")),
			"{result:?}"
		);
		assert_eq!(observed.count("aidash_egress_debit_retries_total"), 4);
		let targets = targets.lock().unwrap();
		assert_eq!(targets.as_slice(), &[targets[0]; 5]);
	}

	/// Sends `hello` through the only tunnel its Scratch Space may hold while
	/// another connection of that Space waits for the slot, so the tunnel makes
	/// way once it has been quiet for [`super::RECLAIM_IDLE`]. Returns what the
	/// upstream read and how the tunnel ended.
	async fn hello_while_its_space_waits(
		configure: impl FnOnce(&mut FaultyScopes),
	) -> ([u8; 5], std::io::Result<()>) {
		let settings = settings_allowing_any_host();

		let mut scopes = FaultyScopes::new(&settings);
		configure(&mut scopes);
		let (_stop, stopping) = tokio::sync::watch::channel(false);
		let manager = Arc::new(super::TunnelManager::new(stopping));
		let held = manager.try_acquire(&settings).unwrap();
		let _pressure = shortage(&manager, &settings);
		let waiter = {
			let manager = manager.clone();
			let settings = settings.clone();
			tokio::spawn(async move { manager.acquire_watched(&settings, || None).await.is_ok() })
		};
		tokio::task::yield_now().await;
		assert!(manager.has_waiters(&(settings.id, settings.execution_generation)));
		let reports = super::TunnelReports {
			reclaim: Some(super::Reclaim {
				manager: manager.clone(),
				scope: (settings.id, settings.execution_generation),
			}),
			..Default::default()
		};
		let (received, result) = hello_through(settings.clone(), scopes, reports).await;
		// The connection waited the whole time, so the tunnel could have made way.
		assert!(manager.has_waiters(&(settings.id, settings.execution_generation)));
		drop(held);
		assert!(waiter.await.unwrap(), "the waiter gets the slot");
		(received, result)
	}

	/// A debit the store is slow to answer keeps its tunnel busy: the tunnel
	/// does not make way for a waiting connection of its Space, and the bytes
	/// move once the store answers (#909 decision 2).
	#[tokio::test(start_paused = true)]
	async fn a_slow_debit_is_not_an_idle_tunnel_to_reclaim() {
		let observed = super::super::tests::Observed::start();
		let (received, result) = hello_while_its_space_waits(|scopes| {
			// A multiple of the reclaim check, so the debit ends on one of its
			// ticks.
			scopes.debit_delay = std::time::Duration::from_secs(6);
		})
		.await;
		assert_eq!(&received, b"hello");
		assert!(
			!result
				.as_ref()
				.is_err_and(|error| error.to_string().contains("egress_")),
			"{result:?}"
		);
		assert_eq!(
			observed.count("aidash_egress_host_connection_reclaimed_total"),
			0
		);
	}

	/// The pauses between debits the store did not answer are part of the
	/// debit, not quiet on the tunnel (#909 decision 2).
	#[tokio::test(start_paused = true)]
	async fn a_debit_retried_after_pauses_is_not_an_idle_tunnel_to_reclaim() {
		let observed = super::super::tests::Observed::start();
		let (received, result) = hello_while_its_space_waits(|scopes| {
			scopes.debit_failures.store(4, Ordering::SeqCst);
		})
		.await;
		assert_eq!(&received, b"hello");
		assert!(
			!result
				.as_ref()
				.is_err_and(|error| error.to_string().contains("egress_")),
			"{result:?}"
		);
		assert_eq!(observed.count("aidash_egress_debit_retries_total"), 4);
		assert_eq!(
			observed.count("aidash_egress_host_connection_reclaimed_total"),
			0
		);
	}

	/// A tunnel that crosses UTC midnight refunds the day before it, and that
	/// refund is the same store failure as the one that ends a tunnel.
	#[tokio::test]
	async fn a_refund_that_fails_when_the_day_rolls_is_named_and_counted() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.refund_fails = true;
		let report = report_for(HOST);
		let mut batch = super::Batch::new(
			Arc::new(scopes),
			settings,
			aidash_application::egress::Direction::Sent,
			report.clone(),
		);
		batch.day = batch.day.pred_opt().unwrap();
		batch.remaining = 10;
		let result = batch.charge(1).await;
		// The day's unused bytes stay counted, and the connection goes on (#909).
		assert!(result.is_ok(), "{result:?}");
		assert_eq!(batch.day, chrono::Utc::now().date_naive());
		assert_eq!(observed.count(&failures("transfer")), 0);
		assert_eq!(
			observed.count(
				r#"aidash_egress_settle_failures_total{stage="refund",outcome="abandoned"}"#
			),
			1
		);
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "refund").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out refunding"), "{logs}");
	}

	fn record(settings: &ScopeSettings) -> aidash_application::egress::ConnectionRecord {
		aidash_application::egress::ConnectionRecord {
			execution_generation: settings.execution_generation,
			admission_ms: None,
			settle_ms: None,
			id: uuid::Uuid::new_v4(),
			scope: settings.id,
			host: HOST.into(),
			port: 443,
			sent_bytes: 0,
			received_bytes: 0,
			duration_ms: 0,
			outcome: "completed".into(),
			error: None,
			wait_ms: None,
		}
	}

	fn report_for(host: &str) -> super::FailureReport {
		super::FailureReport {
			host: host.into(),
			..Default::default()
		}
	}

	const RETRIED: &str =
		r#"aidash_egress_settle_failures_total{stage="connection_record",outcome="retried"}"#;
	const ABANDONED: &str =
		r#"aidash_egress_settle_failures_total{stage="connection_record",outcome="abandoned"}"#;

	#[tokio::test(start_paused = true)]
	async fn the_final_record_outlasts_the_stall_seen_in_709() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		let began = tokio::time::Instant::now();
		scopes.record_fails =
			Box::new(move |_| began.elapsed() < std::time::Duration::from_secs(47));
		let memory = scopes.memory.clone();
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		super::settle_record(
			Arc::new(scopes),
			record(&settings),
			receiver,
			report_for(HOST),
		)
		.await;
		assert!(began.elapsed() >= std::time::Duration::from_secs(47));
		assert_eq!(memory.records().len(), 1);
		assert!(observed.count(RETRIED) > 0);
		assert_eq!(observed.count(ABANDONED), 0);
		assert!(!observed.logs().contains("ERROR"), "{}", observed.logs());
	}

	#[tokio::test(start_paused = true)]
	async fn the_final_record_gives_up_after_about_a_minute_and_says_why() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.record_fails = Box::new(|_| true);
		let began = tokio::time::Instant::now();
		let (_stop, receiver) = tokio::sync::watch::channel(false);
		super::settle_record(
			Arc::new(scopes),
			record(&settings),
			receiver,
			report_for(HOST),
		)
		.await;
		assert!(began.elapsed() >= std::time::Duration::from_secs(60));
		assert!(began.elapsed() < std::time::Duration::from_secs(80));
		assert_eq!(observed.count(ABANDONED), 1);
		let logs = observed.logs();
		assert_eq!(lines_at(&logs, "ERROR", "final_record").len(), 1, "{logs}");
		assert!(logs.contains("pool timed out recording [host]"), "{logs}");
		assert_private(&logs);
	}

	#[tokio::test(start_paused = true)]
	async fn a_stop_during_the_wait_leaves_one_more_attempt() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counted = attempts.clone();
		scopes.record_fails = Box::new(move |_| {
			counted.fetch_add(1, Ordering::SeqCst);
			true
		});
		let (stop, receiver) = tokio::sync::watch::channel(false);
		let began = tokio::time::Instant::now();
		let task = tokio::spawn(super::settle_record(
			Arc::new(scopes),
			record(&settings),
			receiver,
			report_for(HOST),
		));
		tokio::task::yield_now().await;
		assert_eq!(attempts.load(Ordering::SeqCst), 1);
		stop.send(true).unwrap();
		task.await.unwrap();
		assert_eq!(attempts.load(Ordering::SeqCst), 2);
		assert!(began.elapsed() < std::time::Duration::from_secs(1));
		assert_eq!(observed.count(ABANDONED), 1);
	}

	#[tokio::test(start_paused = true)]
	async fn a_process_already_stopping_bounds_its_one_attempt() {
		let observed = super::super::tests::Observed::start();
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.record_hangs = true;
		let (stop, receiver) = tokio::sync::watch::channel(false);
		stop.send(true).unwrap();
		let began = tokio::time::Instant::now();
		super::settle_record(
			Arc::new(scopes),
			record(&settings),
			receiver,
			report_for(HOST),
		)
		.await;
		assert_eq!(began.elapsed(), super::STOPPING_ATTEMPT);
		assert_eq!(observed.count(ABANDONED), 1);
		assert!(observed.logs().contains("attempt timed out"));
	}

	#[tokio::test]
	async fn a_connection_gives_up_its_slot_while_its_final_record_retries() {
		let settings = test_settings();
		let mut scopes = FaultyScopes::new(&settings);
		scopes.record_fails = Box::new(|record| record.outcome != "unsettled");
		let memory = scopes.memory.clone();
		let (stop, manager) = manager();
		let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = upstream.local_addr().unwrap();
		let upstream_task = tokio::spawn(async move {
			let (mut socket, _) = upstream.accept().await.unwrap();
			let mut request = [0; 4096];
			let _ = socket.read(&mut request).await.unwrap();
			socket
				.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
				.await
				.unwrap();
		});
		let response = forward_once(&manager, Arc::new(scopes), &settings, vec![address]).await;
		assert!(response.ends_with("ok"), "{response}");
		upstream_task.await.unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(3), async {
			while !manager.capacity.counts.lock().unwrap().open.is_empty() {
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("the slot must be free while the record is still retrying");
		assert_eq!(memory.records()[0].outcome, "unsettled");
		stop.send(true).unwrap();
		manager.drain().await;
		assert_eq!(memory.records()[0].outcome, "unsettled");
	}

	#[tokio::test]
	async fn dependency_policy_blocks_denied_package_hosts_and_tunnel_when_inspect_downloads_set() {
		let (_stop, manager) = manager();

		// Denied package host returns egress_source_forbidden.
		let mut denied_settings = settings_allowing_any_host();
		denied_settings.denied_hosts.insert("pypi.org".into());
		let scopes = Arc::new(MemoryScopes::new("token".into(), denied_settings));
		assert_eq!(
			scopes
				.resolve("token")
				.await
				.unwrap()
				.permits_host("pypi.org"),
			Err("egress_source_forbidden")
		);

		// inspect_downloads blocks direct opaque CONNECT tunnels for non-vendor hosts so installs cannot bypass inspection (`PO.md`, `EG7`, `EG27`), while still permitting the inspecting package route (`permits_host`).
		let mut inspect_settings = settings_allowing_any_host();
		inspect_settings.inspect_downloads = true;
		assert_eq!(inspect_settings.permits_host("pypi.org"), Ok(()));
		assert_eq!(
			inspect_settings.permits_tunnel("pypi.org"),
			Err("egress_inspection_required")
		);
		assert_eq!(
			inspect_settings.permits_tunnel("api.example.com"),
			Err("egress_inspection_required")
		);
		assert_eq!(
			inspect_settings.permits_tunnel("api.anthropic.com"),
			Err("egress_inspection_required")
		);
		inspect_settings.vendor_hosts = vec!["api.anthropic.com".into()];
		assert_eq!(inspect_settings.permits_tunnel("api.anthropic.com"), Ok(()));

		// Mid-tunnel live recheck closes an active tunnel when policy denies the host.
		let mut live_settings = settings_allowing_any_host();
		live_settings.denied_hosts.insert(HOST.into());
		let scopes = Arc::new(MemoryScopes::new("token".into(), live_settings.clone()));
		let err = super::still_active(&*scopes, &live_settings, "token", HOST, true)
			.await
			.unwrap_err();
		assert_eq!(
			err,
			(hyper::StatusCode::FORBIDDEN, "egress_source_forbidden")
		);

		let _ = manager;
	}
}
