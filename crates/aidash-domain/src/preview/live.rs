//! A Live preview: one Run's Web server in its Execution Pod,
//! which keeps serving only inside its idle and absolute limits (ADR 0070).
//!
//! The rules here are free of storage, clocks and transports: the Runner starts
//! the Pod, the server persists the facts and the Preview gateway refreshes the
//! idle timer, and both ask these functions what the state means.
use crate::{Error, Result, capabilities::faults::PodFault};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The Deployment's default idle limit: 15 minutes without a gateway request.
pub const DEFAULT_IDLE_SECONDS: i64 = 900;
/// The Deployment's default absolute limit: 2 hours from start.
pub const DEFAULT_ABSOLUTE_SECONDS: i64 = 7200;
/// How long a start may wait for the declared port to accept connections.
pub const START_SECONDS: i64 = 120;
/// The shortest limit a Deployment may configure, so a start is never useless.
pub const MINIMUM_SECONDS: i64 = 60;
/// The longest absolute limit a Deployment may configure.
pub const MAXIMUM_ABSOLUTE_SECONDS: i64 = 24 * 3600;
/// A Pod runs as an unprivileged user, so it cannot bind a privileged port.
pub const MINIMUM_PORT: u16 = 1024;
/// The bounded startup log tail a start returns.
pub const MAX_STARTUP_LOG_BYTES: usize = 16 * 1024;

/// The idle and absolute lifetimes of a Live preview. A Tenant may only lower
/// the Deployment's ceilings, as with Test Limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
	pub idle_seconds: i64,
	pub absolute_seconds: i64,
}

impl Default for Limits {
	fn default() -> Self {
		Self {
			idle_seconds: DEFAULT_IDLE_SECONDS,
			absolute_seconds: DEFAULT_ABSOLUTE_SECONDS,
		}
	}
}

impl Limits {
	/// Validate one set of limits: both positive, idle no longer than absolute.
	pub fn new(idle_seconds: i64, absolute_seconds: i64) -> Result<Self> {
		if idle_seconds < MINIMUM_SECONDS
			|| absolute_seconds < MINIMUM_SECONDS
			|| idle_seconds > absolute_seconds
			|| absolute_seconds > MAXIMUM_ABSOLUTE_SECONDS
		{
			return Err(Error::Invalid(
				"live preview limits must be positive and idle no longer than absolute".into(),
			));
		}
		Ok(Self {
			idle_seconds,
			absolute_seconds,
		})
	}

	/// A Tenant's values, lowered to the Deployment's ceilings. A Tenant cannot
	/// raise either one, and the idle limit never outlives the absolute one.
	pub fn lower_than(&self, ceiling: &Self) -> Result<Self> {
		let idle_seconds = self.idle_seconds.min(ceiling.idle_seconds);
		let absolute_seconds = self.absolute_seconds.min(ceiling.absolute_seconds);
		Self::new(idle_seconds.min(absolute_seconds), absolute_seconds)
	}

	/// Whether `self` stays within `ceiling`.
	pub fn within(&self, ceiling: &Self) -> bool {
		self.idle_seconds <= ceiling.idle_seconds
			&& self.absolute_seconds <= ceiling.absolute_seconds
	}

	pub fn idle(&self) -> TimeDelta {
		TimeDelta::seconds(self.idle_seconds)
	}

	pub fn absolute(&self) -> TimeDelta {
		TimeDelta::seconds(self.absolute_seconds)
	}
}

/// What a Live preview is doing now, as a viewer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
	/// A start is being dispatched: it has no Pod it can serve from yet.
	Starting,
	/// Its Pod is serving its declared port.
	Running,
	/// A stored preview that predated direct access to the Execution Pod.
	Stale,
	/// It is not serving: the process stopped, or a stop is in progress.
	Stopped,
}

impl State {
	pub fn as_str(&self) -> &'static str {
		match self {
			Self::Starting => "starting",
			Self::Running => "running",
			Self::Stale => "stale",
			Self::Stopped => "stopped",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"starting" => Ok(Self::Starting),
			"running" => Ok(Self::Running),
			"stale" => Ok(Self::Stale),
			"stopped" => Ok(Self::Stopped),
			_ => Err(Error::UnsupportedState(format!(
				"unknown live preview state {value}"
			))),
		}
	}
}

/// Why a Live preview stopped. A person reading the status sees the first four;
/// the rest explain a stop they did not ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
	/// A person or the Run itself asked to stop it.
	Stopped,
	/// Starting another Live preview replaced it (at most one per Run).
	Replaced,
	/// The Run was cancelled.
	RunCancelled,
	/// The Run's authority no longer admits it.
	RunAuthorityRevoked,
	/// A Node holding something the Run read did not answer five checks in a
	/// row. Nothing was refused, so this is not a revocation (ADR 0116).
	NodeUnreachable,
	/// Its Tenant is being deleted.
	TenantDeleted,
	/// Its Working Area was cleaned up.
	AreaCleanedUp,
	/// No gateway request within the idle limit.
	Idle,
	/// Reached its absolute limit.
	Absolute,
	/// The Web server never accepted connections, or the Pod died.
	StartFailed,
}

impl StopReason {
	pub fn as_str(&self) -> &'static str {
		match self {
			Self::Stopped => "stopped",
			Self::Replaced => "replaced",
			Self::RunCancelled => "run_cancelled",
			Self::RunAuthorityRevoked => "run_authority_revoked",
			Self::NodeUnreachable => "node_unreachable",
			Self::TenantDeleted => "tenant_deleted",
			Self::AreaCleanedUp => "area_cleaned_up",
			Self::Idle => "idle",
			Self::Absolute => "absolute",
			Self::StartFailed => "start_failed",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"stopped" => Ok(Self::Stopped),
			"replaced" => Ok(Self::Replaced),
			"run_cancelled" => Ok(Self::RunCancelled),
			"run_authority_revoked" => Ok(Self::RunAuthorityRevoked),
			"node_unreachable" => Ok(Self::NodeUnreachable),
			"tenant_deleted" => Ok(Self::TenantDeleted),
			"area_cleaned_up" => Ok(Self::AreaCleanedUp),
			"idle" => Ok(Self::Idle),
			"absolute" => Ok(Self::Absolute),
			"start_failed" => Ok(Self::StartFailed),
			_ => Err(Error::UnsupportedState(format!(
				"unknown live preview stop reason {value}"
			))),
		}
	}
}

/// A stop always has a reason. Keep its original reason through late
/// dispatch reports, repeated stops, and termination acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
	Starting,
	Running,
	Stale,
	Stopped(StopReason),
}
impl Lifecycle {
	pub fn restore(state: State, reason: Option<StopReason>) -> Result<Self> {
		match (state, reason) {
			(State::Starting, None) => Ok(Self::Starting),
			(State::Running, None) => Ok(Self::Running),
			(State::Stale, None) => Ok(Self::Stale),
			(State::Stopped, Some(reason)) => Ok(Self::Stopped(reason)),
			_ => Err(Error::UnsupportedState(
				"inconsistent live preview stop reason".into(),
			)),
		}
	}
	pub fn state(self) -> State {
		match self {
			Self::Starting => State::Starting,
			Self::Running => State::Running,
			Self::Stale => State::Stale,
			Self::Stopped(_) => State::Stopped,
		}
	}
	pub fn reason(self) -> Option<StopReason> {
		match self {
			Self::Stopped(reason) => Some(reason),
			_ => None,
		}
	}
	/// Common update for all nonterminal rows, including atomic bulk stops.
	pub fn request_stop(reason: StopReason) -> (Self, bool) {
		(Self::Stopped(reason), false)
	}
	pub fn stop(self, reason: StopReason) -> Self {
		Self::request_stop(self.reason().unwrap_or(reason)).0
	}
}
/// One persisted Live preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePreview {
	pub id: Uuid,
	pub tenant: String,
	pub run_id: Uuid,
	/// The port the Pod declares and the Preview gateway reaches.
	pub port: u16,
	pub lifecycle: Lifecycle,
	pub limits: Limits,
	pub started_at: DateTime<Utc>,
	pub last_request_at: DateTime<Utc>,
	/// The absolute deadline, persisted so a restart still stops it.
	pub expires_at: DateTime<Utc>,
	/// Where the gateway reaches the Pod; `None` until the Runner reports it.
	pub pod_host: Option<String>,
	/// Whether the Runner proved the Pod is gone.
	pub termination_confirmed: bool,
	/// Since when a Node on the Run's chain has not answered its Read Recheck.
	/// While set, the preview withholds its responses (ADR 0129).
	pub unconfirmed_since: Option<DateTime<Utc>>,
}

impl LivePreview {
	pub fn state(&self) -> State {
		self.lifecycle.state()
	}
	pub fn stop_reason(&self) -> Option<StopReason> {
		self.lifecycle.reason()
	}
	pub fn late_dispatch(&mut self) {
		if self.state().is_stopped() {
			self.termination_confirmed = false;
		}
	}
	pub fn confirm_termination(&mut self) {
		if self.state().is_stopped() {
			self.termination_confirmed = true;
		}
	}
	pub fn timeout(&self, now: DateTime<Utc>) -> Option<StopReason> {
		self.expired(now)
			.or_else(|| self.start_expired(now).then_some(StopReason::StartFailed))
	}
	pub fn tick(&mut self, now: DateTime<Utc>) -> bool {
		let Some(reason) = self.timeout(now) else {
			return false;
		};
		self.stopping(reason);
		true
	}

	/// A row for a start that is being dispatched. The state stays `Starting`
	/// until the Runner reports the port is accepting, so a crash mid-start
	/// leaves nothing claiming to serve; a sweep ends it after the start
	/// deadline.
	#[allow(clippy::too_many_arguments)]
	pub fn starting(
		id: Uuid,
		tenant: impl Into<String>,
		run_id: Uuid,
		port: u16,
		limits: Limits,
		now: DateTime<Utc>,
	) -> Result<Self> {
		let port = requested_port(port)?;
		Ok(Self {
			id,
			tenant: tenant.into(),
			run_id,
			port,
			lifecycle: Lifecycle::Starting,
			started_at: now,
			last_request_at: now,
			expires_at: now + limits.absolute(),
			limits,
			pod_host: None,
			termination_confirmed: true,
			unconfirmed_since: None,
		})
	}

	/// The Runner's declared port accepts connections: now it serves.
	pub fn serving(&mut self, pod_host: impl Into<String>, now: DateTime<Utc>) {
		if self.lifecycle != Lifecycle::Starting {
			self.late_dispatch();
			return;
		}
		self.pod_host = Some(pod_host.into());
		self.lifecycle = Lifecycle::Running;
		self.started_at = now;
		self.last_request_at = now;
		self.expires_at = now + self.limits.absolute();
		self.termination_confirmed = false;
	}

	/// Whether a start that never became ready has exhausted its wait. The
	/// dispatcher waits [`START_SECONDS`], plus a margin for a slow restart.
	pub fn start_expired(&self, now: DateTime<Utc>) -> bool {
		self.state() == State::Starting
			&& now >= self.started_at + TimeDelta::seconds(START_SECONDS + 30)
	}

	pub fn running(&self) -> bool {
		matches!(self.state(), State::Running | State::Stale)
	}

	/// A gateway request keeps it alive, but never past its absolute deadline.
	pub fn touched(&mut self, now: DateTime<Utc>) {
		if self.admits(now) && now > self.last_request_at {
			self.last_request_at = now;
		}
	}

	/// The moment its idle limit would expire; `None` once it stopped.
	pub fn idle_deadline(&self) -> Option<DateTime<Utc>> {
		self.running()
			.then(|| self.last_request_at + self.limits.idle())
	}

	/// Whether a gate request is still admitted.
	pub fn admits(&self, now: DateTime<Utc>) -> bool {
		self.running() && now < self.expires_at && now < self.last_request_at + self.limits.idle()
	}

	/// The reason it must now stop by itself, if any.
	pub fn expired(&self, now: DateTime<Utc>) -> Option<StopReason> {
		if !self.running() {
			return None;
		}
		if now >= self.expires_at {
			return Some(StopReason::Absolute);
		}
		if now >= self.last_request_at + self.limits.idle() {
			return Some(StopReason::Idle);
		}
		None
	}

	/// Begin stopping; it stops serving at once and the hold stays until the
	/// Runner proves the Pod is gone.
	pub fn stopping(&mut self, reason: StopReason) {
		if self.state().is_stopped() {
			return;
		}
		(self.lifecycle, self.termination_confirmed) = Lifecycle::request_stop(reason);
	}

	/// The Runner proved the Pod stopped: the row is settled.
	pub fn stopped(&mut self, reason: StopReason) {
		self.lifecycle = self.lifecycle.stop(reason);
		self.termination_confirmed = true;
	}

	/// A stop that must still reach the Runner before the row is settled.
	pub fn needs_termination(&self) -> bool {
		self.state().is_stopped() && !self.termination_confirmed
	}
}

impl State {
	pub fn is_stopped(self) -> bool {
		self == Self::Stopped
	}
}

fn requested_port(port: u16) -> Result<u16> {
	if port < MINIMUM_PORT {
		return Err(PodFault::PreviewPortPrivileged.into());
	}
	Ok(port)
}

/// What a start's own arguments must satisfy. A caller checks it before it replaces the
/// running preview, so a refusal of the arguments has run nothing.
pub fn admit_start(command: &str, port: u16) -> Result<()> {
	requested_port(port)?;
	if command.trim().is_empty() {
		return Err(PodFault::PreviewCommandEmpty.into());
	}
	Ok(())
}

/// A bounded startup log tail: the last bytes the Runner's Pod wrote, on a
/// character boundary, so a model sees why a start failed without a dump.
pub fn startup_tail(log: &str) -> String {
	let bytes = log.as_bytes();
	if bytes.len() <= MAX_STARTUP_LOG_BYTES {
		return log.to_owned();
	}
	let start = bytes.len() - MAX_STARTUP_LOG_BYTES;
	let start = (start..bytes.len())
		.find(|index| std::str::from_utf8(&bytes[*index..]).is_ok())
		.unwrap_or(bytes.len());
	String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(test)]
mod tests;
