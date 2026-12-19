//! Stateful App Pod lifecycle coordinator parameterized by [`AppPodBackend`].

use super::{
	APP_API_HOST, AppPodBackend, AppPodKey, AppPodSpec, AppPodState, DEFAULT_APP_POD_MEMORY_BYTES,
	DRAIN_TIMEOUT, READINESS_TIMEOUT, WITHDRAW_STOP_TIMEOUT, app_pod_spec,
	eviction::{EvictionCandidate, select_evictions},
	validate_key,
};
use aidash_application::{Error, Result};
use std::{
	collections::{HashMap, HashSet},
	sync::{Mutex, MutexGuard},
	time::{Duration, Instant},
};

/// Deployment configuration used to construct validated [`AppPodSpec`] values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPodRuntimeConfig {
	pub image: String,
	pub package_root: String,
	pub api_host: String,
	pub default_memory_bytes: u64,
}

impl AppPodRuntimeConfig {
	/// Build a configuration targeting [`APP_API_HOST`] and [`DEFAULT_APP_POD_MEMORY_BYTES`].
	pub fn new(image: impl Into<String>, package_root: impl Into<String>) -> Self {
		Self {
			image: image.into(),
			package_root: package_root.into(),
			api_host: APP_API_HOST.to_owned(),
			default_memory_bytes: DEFAULT_APP_POD_MEMORY_BYTES,
		}
	}

	/// Build the validated [`AppPodSpec`] for `key`.
	pub fn spec_for(&self, key: AppPodKey) -> Result<AppPodSpec> {
		validate_key(&key)?;
		let root = self.package_root.trim_end_matches('/');
		if root.is_empty() {
			return Err(Error::Invalid(
				"app pod package_root must not be empty".into(),
			));
		}
		let package_mount = format!("{root}/{}/{}/{}", key.tenant, key.app_id, key.version);
		app_pod_spec(key, &self.image, package_mount, &self.api_host)
	}
}

/// Outcome of [`AppPodManager::switch_serving_version`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchOutcome {
	/// The new Serving Version is `Ready`, and the old version (if running) entered drain/stop.
	Switched {
		new_endpoint: String,
		drained_old: bool,
	},
	/// The new Serving Version is not `Ready` yet; the old version keeps serving untouched.
	Pending { new_state: AppPodState },
}

/// Summary returned by [`AppPodManager::tick`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickReport {
	pub became_ready: Vec<AppPodKey>,
	pub drained_reaped: Vec<AppPodKey>,
	pub readiness_timed_out: Vec<AppPodKey>,
	pub switches_completed: Vec<(AppPodKey, AppPodKey)>,
	pub stop_errors: Vec<(AppPodKey, String)>,
}

struct PodEntry {
	state: AppPodState,
	always_on: bool,
	memory_bytes: u64,
	attempt: u64,
}

impl PodEntry {
	fn set_always_on(&mut self, always_on: bool) {
		self.always_on = always_on;
		if let AppPodState::Ready {
			always_on: flag, ..
		} = &mut self.state
		{
			*flag = always_on;
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSwitch {
	old_version: String,
	new_version: String,
}

#[derive(Clone, Copy, Debug)]
struct PendingStop {
	deadline: Instant,
	attempt: u64,
}

struct ManagerState {
	pods: HashMap<AppPodKey, PodEntry>,
	pending_switches: HashMap<(String, String), PendingSwitch>,
	withdrawn: HashSet<AppPodKey>,
	pending_stops: HashMap<AppPodKey, PendingStop>,
	next_attempt: u64,
}

impl ManagerState {
	fn new() -> Self {
		Self {
			pods: HashMap::new(),
			pending_switches: HashMap::new(),
			withdrawn: HashSet::new(),
			pending_stops: HashMap::new(),
			next_attempt: 1,
		}
	}

	fn take_attempt(&mut self) -> u64 {
		let attempt = self.next_attempt;
		self.next_attempt += 1;
		attempt
	}

	fn drain_old(
		&mut self,
		old_key: &AppPodKey,
		new_key: &AppPodKey,
		now: Instant,
	) -> CompletedSwitch {
		let app_key = (new_key.tenant.clone(), new_key.app_id.clone());
		if self.pending_switches.get(&app_key).is_some_and(|pending| {
			pending.old_version == old_key.version && pending.new_version == new_key.version
		}) {
			self.pending_switches.remove(&app_key);
		}
		let (drained_old, stop_old_immediately) =
			match self.pods.get(old_key).map(|entry| &entry.state) {
				Some(AppPodState::Ready { endpoint, .. }) => {
					let endpoint = endpoint.clone();
					if let Some(entry) = self.pods.get_mut(old_key) {
						entry.state = AppPodState::Draining {
							endpoint,
							drain_deadline: now + DRAIN_TIMEOUT,
						};
					}
					(true, None)
				}
				Some(AppPodState::Draining { .. }) => (true, None),
				Some(AppPodState::Starting { .. }) => {
					let attempt = self.take_attempt();
					if let Some(entry) = self.pods.get_mut(old_key) {
						entry.attempt = attempt;
						entry.state = AppPodState::Stopped;
					}
					(false, Some(attempt))
				}
				_ => (false, None),
			};
		CompletedSwitch {
			old_key: old_key.clone(),
			new_key: new_key.clone(),
			drained_old,
			stop_old_immediately,
		}
	}
}

struct StartDecision {
	attempt: u64,
	stop_draining_first: bool,
}

struct CompletedSwitch {
	old_key: AppPodKey,
	new_key: AppPodKey,
	drained_old: bool,
	stop_old_immediately: Option<u64>,
}

/// Coordinates App Pod startup, readiness, version switching, withdrawal, draining, and eviction.
///
/// There is intentionally no idle timeout clock and no fixed pod count cap (#1658 Decision 18).
pub struct AppPodManager<B: AppPodBackend> {
	backend: B,
	config: AppPodRuntimeConfig,
	state: Mutex<ManagerState>,
}

impl<B: AppPodBackend> AppPodManager<B> {
	/// Create a manager driving `backend` with `config`.
	pub fn new(backend: B, config: AppPodRuntimeConfig) -> Self {
		Self {
			backend,
			config,
			state: Mutex::new(ManagerState::new()),
		}
	}

	/// Access the underlying backend (for metrics or test inspection).
	pub fn backend(&self) -> &B {
		&self.backend
	}

	/// Read the current lifecycle state of `key`, if tracked.
	pub fn state(&self, key: &AppPodKey) -> Option<AppPodState> {
		self.lock().pods.get(key).map(|entry| entry.state.clone())
	}

	/// Return the serving endpoint for new requests, or `None` unless the pod is `Ready` and not withdrawn.
	pub fn serving_endpoint(&self, key: &AppPodKey) -> Option<String> {
		let state = self.lock();
		if state.withdrawn.contains(key) {
			return None;
		}
		match &state.pods.get(key)?.state {
			AppPodState::Ready { endpoint, .. } => Some(endpoint.clone()),
			_ => None,
		}
	}

	/// Whether `key` has been withdrawn and must refuse serving and startup.
	pub fn is_withdrawn(&self, key: &AppPodKey) -> bool {
		self.lock().withdrawn.contains(key)
	}

	/// Number of pods currently tracked in memory (no fixed cap is enforced).
	pub fn pod_count(&self) -> usize {
		self.lock().pods.len()
	}

	/// Explicitly toggle the Tenant Administrator `always_on` flag for `key`.
	pub fn set_always_on(&self, key: &AppPodKey, always_on: bool) -> bool {
		let mut state = self.lock();
		if let Some(entry) = state.pods.get_mut(key) {
			entry.set_always_on(always_on);
			true
		} else {
			false
		}
	}

	/// Update the tracked memory footprint (in bytes) used by [`Self::evict_for_room`].
	pub fn set_memory_bytes(&self, key: &AppPodKey, memory_bytes: u64) -> bool {
		let mut state = self.lock();
		if let Some(entry) = state.pods.get_mut(key) {
			entry.memory_bytes = memory_bytes;
			true
		} else {
			false
		}
	}

	/// Ensure `key` is starting or ready, coalescing concurrent start calls for the same key.
	///
	/// Suitable for pre-warming (#1658 Decision 17): calling this on an already-`Ready` pod does
	/// not update `last_used_at` and never starts a duplicate pod. Passing `always_on = true`
	/// promotes an existing pod without letting a `false` call clear an administrator pin.
	pub async fn ensure_started(
		&self,
		key: &AppPodKey,
		always_on: bool,
		now: Instant,
	) -> Result<AppPodState> {
		let (state, _probed) = self.ensure_started_inner(key, always_on, now).await?;
		Ok(state)
	}

	async fn ensure_started_inner(
		&self,
		key: &AppPodKey,
		always_on: bool,
		now: Instant,
	) -> Result<(AppPodState, bool)> {
		let spec = self.config.spec_for(key.clone())?;
		let decision = {
			let mut state = self.lock();
			if state.withdrawn.contains(key) {
				return Err(Error::Refused(format!("app version {key} is withdrawn")));
			}
			if let Some(entry) = state.pods.get_mut(key) {
				match entry.state {
					AppPodState::Ready { .. } | AppPodState::Starting { .. } => {
						if always_on {
							entry.set_always_on(true);
						}
						return Ok((entry.state.clone(), false));
					}
					AppPodState::Draining { .. } => {
						let attempt = state.take_attempt();
						let effective_always_on = entry.always_on || always_on;
						entry.attempt = attempt;
						entry.set_always_on(effective_always_on);
						entry.state = AppPodState::Starting { started_at: now };
						state.pending_stops.remove(key);
						StartDecision {
							attempt,
							stop_draining_first: true,
						}
					}
					AppPodState::Stopped | AppPodState::Failed { .. } => {
						let attempt = state.take_attempt();
						let effective_always_on = entry.always_on || always_on;
						entry.attempt = attempt;
						entry.set_always_on(effective_always_on);
						entry.state = AppPodState::Starting { started_at: now };
						state.pending_stops.remove(key);
						StartDecision {
							attempt,
							stop_draining_first: false,
						}
					}
				}
			} else {
				let attempt = state.take_attempt();
				state.pods.insert(
					key.clone(),
					PodEntry {
						state: AppPodState::Starting { started_at: now },
						always_on,
						memory_bytes: self.config.default_memory_bytes,
						attempt,
					},
				);
				state.pending_stops.remove(key);
				StartDecision {
					attempt,
					stop_draining_first: false,
				}
			}
		};

		if decision.stop_draining_first {
			if let Err(error) = self.backend.stop_pod(key, Duration::ZERO).await {
				tracing::warn!(pod = %key, %error, "failed to stop draining pod before restart");
			}
			let state = self.lock();
			if state.withdrawn.contains(key) {
				return Err(Error::Refused(format!("app version {key} is withdrawn")));
			}
			if let Some(entry) = state.pods.get(key)
				&& entry.attempt != decision.attempt
			{
				return Ok((entry.state.clone(), false));
			}
		}

		if let Err(error) = self.backend.start_pod(&spec).await {
			let mut state = self.lock();
			if let Some(entry) = state.pods.get_mut(key)
				&& entry.attempt == decision.attempt
			{
				entry.state = AppPodState::Failed {
					reason: error.to_string(),
				};
				let app_key = (key.tenant.clone(), key.app_id.clone());
				if state
					.pending_switches
					.get(&app_key)
					.is_some_and(|pending| pending.new_version == key.version)
				{
					state.pending_switches.remove(&app_key);
				}
			}
			return Err(error);
		}

		match self.probe_attempt(key, decision.attempt, now).await {
			Ok((Some(endpoint), completed)) => {
				if let Some(switch) = completed
					&& let Some(old_attempt) = switch.stop_old_immediately
					&& let Err(error) = self.backend.stop_pod(&switch.old_key, Duration::ZERO).await
				{
					tracing::warn!(
						pod = %switch.old_key,
						%error,
						"failed to stop superseded starting pod"
					);
					self.record_pending_stop(switch.old_key, old_attempt, now);
				}
				let state = self.lock();
				if state.withdrawn.contains(key) {
					return Err(Error::Refused(format!("app version {key} is withdrawn")));
				}
				let ready = state
					.pods
					.get(key)
					.map(|entry| entry.state.clone())
					.unwrap_or(AppPodState::Ready {
						endpoint,
						started_at: now,
						last_used_at: now,
						always_on,
					});
				Ok((ready, true))
			}
			Ok((None, _)) => {
				let state = self.lock();
				if state.withdrawn.contains(key) {
					return Err(Error::Refused(format!("app version {key} is withdrawn")));
				}
				let current = state
					.pods
					.get(key)
					.map(|entry| entry.state.clone())
					.unwrap_or(AppPodState::Starting { started_at: now });
				Ok((current, true))
			}
			Err(error) => {
				tracing::debug!(pod = %key, %error, "initial readiness probe deferred");
				let state = self.lock();
				if state.withdrawn.contains(key) {
					return Err(Error::Refused(format!("app version {key} is withdrawn")));
				}
				let current = state
					.pods
					.get(key)
					.map(|entry| entry.state.clone())
					.unwrap_or(AppPodState::Starting { started_at: now });
				Ok((current, true))
			}
		}
	}

	/// Record a request routed to `key` so LRU eviction tracks real usage.
	///
	/// `/_aidash/events` SSE streams do not pass through the App Pod and must not call this
	/// method (#1658 Decision 21). Returns `true` only if `key` is currently `Ready`.
	pub fn record_request(&self, key: &AppPodKey, now: Instant) -> bool {
		let mut state = self.lock();
		if let Some(entry) = state.pods.get_mut(key)
			&& let AppPodState::Ready { last_used_at, .. } = &mut entry.state
		{
			*last_used_at = (*last_used_at).max(now);
			true
		} else {
			false
		}
	}

	/// Switch the Serving Version of `(tenant, app_id)` from `old_version` to `new_version`.
	///
	/// Starts `new_version` first and transitions `old_version` to `Draining` (60 s) only once
	/// `new_version` is `Ready` (#1658 Decision 12). If `new_version` is still starting, the
	/// pending switch is recorded and completes automatically during a later call or [`Self::tick`].
	pub async fn switch_serving_version(
		&self,
		tenant: &str,
		app_id: &str,
		old_version: &str,
		new_version: &str,
		always_on: bool,
		now: Instant,
	) -> Result<SwitchOutcome> {
		let old_key = AppPodKey::new(tenant, app_id, old_version);
		let new_key = AppPodKey::new(tenant, app_id, new_version);
		validate_key(&old_key)?;
		validate_key(&new_key)?;

		if old_version == new_version {
			let state = self.ensure_started(&new_key, always_on, now).await?;
			return Ok(match state {
				AppPodState::Ready { endpoint, .. } => SwitchOutcome::Switched {
					new_endpoint: endpoint,
					drained_old: false,
				},
				other => SwitchOutcome::Pending { new_state: other },
			});
		}

		if self.is_withdrawn(&new_key) {
			return Err(Error::Refused(format!(
				"app version {new_key} is withdrawn"
			)));
		}

		let (mut new_state, probed) = self.ensure_started_inner(&new_key, always_on, now).await?;
		let mut completed_from_probe = None;
		if !probed && matches!(new_state, AppPodState::Starting { .. }) {
			let attempt = self.lock().pods.get(&new_key).map(|entry| entry.attempt);
			if let Some(attempt) = attempt
				&& let Ok((Some(_), completed)) = self.probe_attempt(&new_key, attempt, now).await
				&& let Some(updated) = self.state(&new_key)
			{
				completed_from_probe = completed;
				new_state = updated;
			}
		}

		match new_state {
			AppPodState::Ready { endpoint, .. } => {
				let completed = if let Some(completed) = completed_from_probe {
					completed
				} else {
					let mut state = self.lock();
					if state.withdrawn.contains(&new_key)
						|| !matches!(
							state.pods.get(&new_key).map(|entry| &entry.state),
							Some(AppPodState::Ready { .. })
						) {
						return Err(Error::Refused(format!(
							"app version {new_key} is no longer ready"
						)));
					}
					state.drain_old(&old_key, &new_key, now)
				};
				if let Some(old_attempt) = completed.stop_old_immediately
					&& let Err(error) = self.backend.stop_pod(&old_key, Duration::ZERO).await
				{
					tracing::warn!(
						pod = %old_key,
						%error,
						"failed to stop superseded starting pod"
					);
					self.record_pending_stop(old_key, old_attempt, now);
				}
				Ok(SwitchOutcome::Switched {
					new_endpoint: endpoint,
					drained_old: completed.drained_old,
				})
			}
			AppPodState::Starting { .. } => {
				let mut state = self.lock();
				if !state.withdrawn.contains(&new_key) {
					state.pending_switches.insert(
						(tenant.to_owned(), app_id.to_owned()),
						PendingSwitch {
							old_version: old_version.to_owned(),
							new_version: new_version.to_owned(),
						},
					);
				}
				Ok(SwitchOutcome::Pending { new_state })
			}
			other => Ok(SwitchOutcome::Pending { new_state: other }),
		}
	}

	/// Withdraw `(tenant, app_id, version)` immediately with no automatic fallback (#1658 Decision 13).
	///
	/// Marks the version withdrawn and `Stopped` before awaiting [`AppPodBackend::stop_pod`] with
	/// [`WITHDRAW_STOP_TIMEOUT`] so concurrent routing immediately treats it as unavailable.
	pub async fn withdraw_version(
		&self,
		tenant: &str,
		app_id: &str,
		version: &str,
		now: Instant,
	) -> Result<()> {
		let key = AppPodKey::new(tenant, app_id, version);
		validate_key(&key)?;

		let stop_attempt = {
			let mut state = self.lock();
			state.withdrawn.insert(key.clone());
			let app_key = (tenant.to_owned(), app_id.to_owned());
			if state.pending_switches.get(&app_key).is_some_and(|pending| {
				pending.old_version == version || pending.new_version == version
			}) {
				state.pending_switches.remove(&app_key);
			}
			if let Some(entry) = state.pods.get_mut(&key) {
				let should_stop = matches!(
					entry.state,
					AppPodState::Starting { .. }
						| AppPodState::Ready { .. }
						| AppPodState::Draining { .. }
				);
				let attempt = state.take_attempt();
				entry.attempt = attempt;
				entry.state = AppPodState::Stopped;
				if should_stop { Some(attempt) } else { None }
			} else {
				None
			}
		};

		if let Some(attempt) = stop_attempt {
			match self.backend.stop_pod(&key, WITHDRAW_STOP_TIMEOUT).await {
				Ok(()) => {
					self.lock().pending_stops.remove(&key);
				}
				Err(error) => {
					self.record_pending_stop(key, attempt, now + WITHDRAW_STOP_TIMEOUT);
					return Err(error);
				}
			}
		}
		Ok(())
	}

	/// Pure LRU eviction selector returning keys to stop to reclaim `needed_bytes` (#1658 Decision 18).
	///
	/// Never selects `Starting` or `Draining` pods, selects non-`always_on` `Ready` pods
	/// least-recently-used first, and selects `always_on` pods only after non-`always_on` pods are
	/// exhausted. Does not mutate manager state or stop any pod.
	pub fn evict_for_room(&self, needed_bytes: u64, _now: Instant) -> Vec<AppPodKey> {
		let state = self.lock();
		let candidates: Vec<EvictionCandidate> = state
			.pods
			.iter()
			.filter_map(|(key, entry)| match entry.state {
				AppPodState::Ready {
					last_used_at,
					always_on,
					..
				} => Some(EvictionCandidate {
					key: key.clone(),
					last_used_at,
					always_on,
					memory_bytes: entry.memory_bytes,
				}),
				AppPodState::Starting { .. }
				| AppPodState::Draining { .. }
				| AppPodState::Stopped
				| AppPodState::Failed { .. } => None,
			})
			.collect();
		drop(state);
		select_evictions(&candidates, needed_bytes)
	}

	/// Stop a single `Ready` pod chosen for eviction. Returns `Ok(false)` if the pod is no longer `Ready`.
	pub async fn evict(&self, key: &AppPodKey, timeout: Duration, now: Instant) -> Result<bool> {
		let attempt = {
			let mut state = self.lock();
			let Some(entry) = state.pods.get_mut(key) else {
				return Ok(false);
			};
			if !matches!(entry.state, AppPodState::Ready { .. }) {
				return Ok(false);
			}
			let attempt = state.take_attempt();
			entry.attempt = attempt;
			entry.state = AppPodState::Stopped;
			attempt
		};
		match self.backend.stop_pod(key, timeout).await {
			Ok(()) => {
				self.lock().pending_stops.remove(key);
				Ok(true)
			}
			Err(error) => {
				self.record_pending_stop(key.clone(), attempt, now + timeout);
				Err(error)
			}
		}
	}

	/// Advance time-bounded transitions:
	/// - Reap `Draining` pods whose drain deadline has elapsed (`>= DRAIN_TIMEOUT`).
	/// - Fail and stop `Starting` pods whose readiness window has elapsed (`>= READINESS_TIMEOUT`).
	/// - Probe remaining `Starting` pods and complete any pending version switch once ready.
	/// - Retry any deferred stops left by earlier backend failures.
	///
	/// `Ready` pods are never stopped by this clock (#1658 Decision 18).
	pub async fn tick(&self, now: Instant) -> TickReport {
		let (to_drain_reap, to_timeout, to_probe, to_retry_stop) = {
			let mut state = self.lock();
			let mut drain_reap = Vec::new();
			let mut timed_out = Vec::new();
			let mut probe = Vec::new();
			let mut expired_switch_apps = Vec::new();

			let keys: Vec<AppPodKey> = state.pods.keys().cloned().collect();
			for key in keys {
				let Some(entry) = state.pods.get(&key) else {
					continue;
				};
				match entry.state {
					AppPodState::Draining { drain_deadline, .. } if now >= drain_deadline => {
						drain_reap.push(key);
					}
					AppPodState::Starting { started_at }
						if now.saturating_duration_since(started_at) >= READINESS_TIMEOUT =>
					{
						timed_out.push(key);
					}
					AppPodState::Starting { .. } => {
						probe.push((key, entry.attempt));
					}
					_ => {}
				}
			}

			let mut drain_with_attempt = Vec::with_capacity(drain_reap.len());
			for key in drain_reap {
				let attempt = state.take_attempt();
				if let Some(entry) = state.pods.get_mut(&key) {
					entry.attempt = attempt;
					entry.state = AppPodState::Stopped;
				}
				drain_with_attempt.push((key, attempt));
			}

			let mut timeout_with_attempt = Vec::with_capacity(timed_out.len());
			for key in timed_out {
				let attempt = state.take_attempt();
				if let Some(entry) = state.pods.get_mut(&key) {
					entry.attempt = attempt;
					entry.state = AppPodState::Failed {
						reason: format!("readiness timeout after {}s", READINESS_TIMEOUT.as_secs()),
					};
				}
				expired_switch_apps.push((
					key.tenant.clone(),
					key.app_id.clone(),
					key.version.clone(),
				));
				timeout_with_attempt.push((key, attempt));
			}

			for (tenant, app_id, version) in expired_switch_apps {
				let app_key = (tenant, app_id);
				if state
					.pending_switches
					.get(&app_key)
					.is_some_and(|pending| pending.new_version == version)
				{
					state.pending_switches.remove(&app_key);
				}
			}

			let retries: Vec<(AppPodKey, PendingStop)> = state
				.pending_stops
				.iter()
				.map(|(key, pending)| (key.clone(), *pending))
				.collect();
			(drain_with_attempt, timeout_with_attempt, probe, retries)
		};

		let mut report = TickReport::default();
		let mut attempted_stops = HashSet::new();

		for (key, attempt) in to_drain_reap {
			attempted_stops.insert(key.clone());
			report.drained_reaped.push(key.clone());
			if let Err(error) = self.backend.stop_pod(&key, Duration::ZERO).await {
				report.stop_errors.push((key.clone(), error.to_string()));
				self.record_pending_stop(key, attempt, now);
			} else {
				self.lock().pending_stops.remove(&key);
			}
		}

		for (key, attempt) in to_timeout {
			attempted_stops.insert(key.clone());
			report.readiness_timed_out.push(key.clone());
			if let Err(error) = self.backend.stop_pod(&key, Duration::ZERO).await {
				report.stop_errors.push((key.clone(), error.to_string()));
				self.record_pending_stop(key, attempt, now);
			} else {
				self.lock().pending_stops.remove(&key);
			}
		}

		for (key, attempt) in to_probe {
			match self.probe_attempt(&key, attempt, now).await {
				Ok((Some(_), completed)) => {
					report.became_ready.push(key);
					if let Some(switch) = completed {
						report
							.switches_completed
							.push((switch.old_key.clone(), switch.new_key));
						if let Some(old_attempt) = switch.stop_old_immediately {
							attempted_stops.insert(switch.old_key.clone());
							if let Err(error) =
								self.backend.stop_pod(&switch.old_key, Duration::ZERO).await
							{
								report
									.stop_errors
									.push((switch.old_key.clone(), error.to_string()));
								self.record_pending_stop(switch.old_key, old_attempt, now);
							} else {
								self.lock().pending_stops.remove(&switch.old_key);
							}
						}
					}
				}
				Ok((None, _)) => {}
				Err(error) => {
					tracing::debug!(
						pod = %key,
						%error,
						"readiness probe failed; retrying before timeout"
					);
				}
			}
		}

		for (key, pending) in to_retry_stop {
			if attempted_stops.contains(&key) {
				continue;
			}
			let still_stale = {
				let mut state = self.lock();
				match state.pods.get(&key) {
					None => true,
					Some(entry)
						if entry.attempt == pending.attempt
							&& matches!(
								entry.state,
								AppPodState::Stopped | AppPodState::Failed { .. }
							) =>
					{
						true
					}
					_ => {
						state.pending_stops.remove(&key);
						false
					}
				}
			};
			if !still_stale {
				continue;
			}
			let remaining = pending.deadline.saturating_duration_since(now);
			match self.backend.stop_pod(&key, remaining).await {
				Ok(()) => {
					self.lock().pending_stops.remove(&key);
				}
				Err(error) => {
					report.stop_errors.push((key, error.to_string()));
				}
			}
		}

		report
	}

	async fn probe_attempt(
		&self,
		key: &AppPodKey,
		attempt: u64,
		now: Instant,
	) -> Result<(Option<String>, Option<CompletedSwitch>)> {
		let Some(endpoint) = self.backend.probe_ready(key).await? else {
			return Ok((None, None));
		};
		let mut state = self.lock();
		if state.withdrawn.contains(key) {
			return Ok((None, None));
		}
		let Some(entry) = state.pods.get_mut(key) else {
			return Ok((None, None));
		};
		if entry.attempt != attempt {
			return Ok((None, None));
		}
		let AppPodState::Starting { started_at } = entry.state else {
			return Ok((None, None));
		};
		entry.state = AppPodState::Ready {
			endpoint: endpoint.clone(),
			started_at,
			last_used_at: now,
			always_on: entry.always_on,
		};

		let app_key = (key.tenant.clone(), key.app_id.clone());
		let completed = if state
			.pending_switches
			.get(&app_key)
			.is_some_and(|pending| pending.new_version == key.version)
		{
			let pending = state
				.pending_switches
				.remove(&app_key)
				.expect("pending switch verified above");
			let old_key = AppPodKey::new(&key.tenant, &key.app_id, pending.old_version);
			Some(state.drain_old(&old_key, key, now))
		} else {
			None
		};
		Ok((Some(endpoint), completed))
	}

	fn record_pending_stop(&self, key: AppPodKey, attempt: u64, deadline: Instant) {
		self.lock()
			.pending_stops
			.insert(key, PendingStop { deadline, attempt });
	}

	fn lock(&self) -> MutexGuard<'_, ManagerState> {
		self.state
			.lock()
			.expect("app pod manager state lock poisoned")
	}
}
