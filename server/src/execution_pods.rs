//! Always-on Execution Pod release and resource-pressure service (ADR 0295).
//!
//! Runs in the Server role (Workers scale to zero during waits). Releasing is safe across
//! multiple server replicas because each row transition uses compare-and-set on
//! `(state, pod_generation)`.

use crate::{Error, Result, Store, database, registry, store::execution_pods::ReleaseClaim};
use aidash_application::{OutsideTx, ports::tools::SessionScope};
use aidash_domain::{
	PodReason, RunAuthority, RunPodState,
	execution_pod::{DEFAULT_IDLE_GRACE, MAX_IDLE_GRACE_SECONDS},
};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::ExecutionPodErrorCode;
use chrono::{Duration as ChronoDuration, Utc};
use std::{
	collections::HashMap,
	num::NonZeroU64,
	time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const OBSERVE_INTERVAL: Duration = Duration::from_secs(15);
const DUE_BATCH_LIMIT: usize = 64;
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

fn parse_idle_grace(raw: Option<&str>) -> Result<ChronoDuration> {
	match raw {
		Some(value) => value
			.parse::<u64>()
			.ok()
			.filter(|seconds| *seconds <= MAX_IDLE_GRACE_SECONDS)
			.map(|seconds| ChronoDuration::seconds(seconds as i64))
			.ok_or_else(|| {
				Error::Invalid(format!(
					"AIDASH_EXECUTION_POD_IDLE_SECONDS must be an integer from 0 to {MAX_IDLE_GRACE_SECONDS}"
				))
			}),
		None => Ok(DEFAULT_IDLE_GRACE),
	}
}

/// Deployment-configured idle grace period (`AIDASH_EXECUTION_POD_IDLE_SECONDS`, 0..=86400).
pub fn configured_idle_grace() -> Result<ChronoDuration> {
	match std::env::var("AIDASH_EXECUTION_POD_IDLE_SECONDS") {
		Ok(value) => parse_idle_grace(Some(&value)),
		Err(std::env::VarError::NotPresent) => parse_idle_grace(None),
		Err(error) => Err(Error::Invalid(error.to_string())),
	}
}

#[derive(Default)]
pub(crate) struct ReleaseState {
	retries: HashMap<(Uuid, NonZeroU64), (Instant, Duration)>,
	obs_boot: Option<Uuid>,
	obs_cursor: u64,
	last_observed: Option<Instant>,
}

impl ReleaseState {
	fn backoff_keys(&self, now: Instant) -> Vec<(Uuid, NonZeroU64)> {
		self.retries
			.iter()
			.filter(|(_, (next_at, _))| now < *next_at)
			.map(|(key, _)| *key)
			.collect()
	}

	fn succeeded(&mut self, key: (Uuid, NonZeroU64)) {
		self.retries.remove(&key);
	}

	fn failed(&mut self, key: (Uuid, NonZeroU64), now: Instant) {
		let delay = self
			.retries
			.get(&key)
			.map_or(INITIAL_RETRY_BACKOFF, |(_, prev)| {
				(*prev * 2).min(MAX_RETRY_BACKOFF)
			});
		self.retries.insert(key, (now + delay, delay));
	}
}

pub(crate) fn map_pod_end_reason(reason: Option<&str>, default: PodReason) -> PodReason {
	match reason {
		Some("oom" | "pod_oom" | "out_of_memory") => PodReason::OutOfMemory,
		Some("evicted" | "pod_evicted") => PodReason::Evicted,
		Some("pod_lost") => PodReason::PodLost,
		Some("termination_unconfirmed") => PodReason::TerminationUnconfirmed,
		Some("stopped") => PodReason::LeaseEnded,
		_ => default,
	}
}

/// Re-read the DB row after a Runner `StaleGeneration` refusal: if the row has moved
/// on (rebound/replaced/gone), clear backoff; if the exact same `(Releasing, pod_gen,
/// exec_gen)` row is still stuck, back it off so later due candidates make progress (M2-6).
async fn settle_stale_release(
	store: &Store,
	outside: &mut OutsideTx,
	claimed: &aidash_domain::RunPod,
	key: (Uuid, NonZeroU64),
	state: &mut ReleaseState,
) {
	match store
		.get_execution_pod(outside, claimed.workspace_id, claimed.run_id)
		.await
	{
		Ok(Some(current))
			if current.state == RunPodState::Releasing
				&& current.pod_generation == claimed.pod_generation
				&& current.execution_generation == claimed.execution_generation =>
		{
			state.failed(key, Instant::now());
		}
		Ok(_) => state.succeeded(key),
		Err(_) => state.failed(key, Instant::now()),
	}
}

/// Execute one pass of due-Pod release and observation/pressure checking.
pub(crate) async fn pass(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &registry::Runner,
	grace: ChronoDuration,
	state: &mut ReleaseState,
) -> Result<()> {
	let now_inst = Instant::now();
	let skip = state.backoff_keys(now_inst);
	let due = store
		.due_pods(outside, grace, DUE_BATCH_LIMIT, &skip)
		.await?;
	for pod in due {
		let key = (pod.run_id.get(), pod.pod_generation);
		let space = aidash_domain::ScratchSpace {
			workspace_id: pod.workspace_id,
			task_id: pod.task_id,
			run_id: pod.run_id,
		};
		// H1/H2-1: CAS on (state, pod_generation, execution_generation) and re-evaluate
		// `RunPod::is_due` under the Run lock before ever calling the Runner.
		let Some(claimed) = store
			.claim_pod_release(
				outside,
				space,
				pod.state,
				pod.pod_generation,
				pod.execution_generation,
				ReleaseClaim::Due,
				grace,
			)
			.await?
		else {
			continue;
		};
		let lease = registry::pod_lease_for(
			SessionScope::Run(RunAuthority {
				workspace_id: claimed.workspace_id,
				task_id: claimed.task_id,
				run_id: claimed.run_id,
				generation: claimed.execution_generation,
			}),
			claimed.pod_generation,
			Utc::now() + ChronoDuration::seconds(30),
		);
		let client = runner.http.pod(&lease);
		// H3-2: Retire any unretired prior incarnation recorded on the row BEFORE stopping
		// the current incarnation or marking the row Gone, so prior Pods can never leak.
		if let Some(older) = claimed.retire_through {
			match client
				.retire_with_reason(outside, older, Some(claimed.reason.as_str()))
				.await
			{
				Ok(()) => {
					if !store
						.clear_pod_retire_through(
							outside,
							space,
							claimed.pod_generation,
							claimed.execution_generation,
							older,
						)
						.await?
					{
						state.succeeded(key);
						continue;
					}
				}
				Err(error)
					if RunnerRefusal::of(&error)
						.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration) =>
				{
					tracing::info!(
						run_id = %claimed.run_id,
						pod_generation = claimed.pod_generation.get(),
						retire_through = older.get(),
						"Execution Pod prior-generation retire superseded by newer generation"
					);
					settle_stale_release(store, outside, &claimed, key, state).await;
					continue;
				}
				Err(error) => {
					tracing::warn!(
						run_id = %claimed.run_id,
						pod_generation = claimed.pod_generation.get(),
						retire_through = older.get(),
						%error,
						"Execution Pod prior-generation retire failed; will retry"
					);
					state.failed(key, Instant::now());
					continue;
				}
			}
		}
		let stop_res = client
			.stop_with_reason(
				outside,
				&claimed.run_id.to_string(),
				Some(claimed.reason.as_str()),
			)
			.await;
		// H1: StaleGeneration means another execution generation rebound this Pod — never treat
		// it as confirmed stop or mark the row Gone!
		let stop_ok = match stop_res {
			Ok(()) => true,
			Err(error)
				if RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::PodDiscarded) =>
			{
				true
			}
			Err(error)
				if RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration) =>
			{
				tracing::info!(
					run_id = %claimed.run_id,
					pod_generation = claimed.pod_generation.get(),
					execution_generation = claimed.execution_generation.get(),
					"Execution Pod stop superseded by newer generation; skipping release"
				);
				settle_stale_release(store, outside, &claimed, key, state).await;
				continue;
			}
			Err(error) => {
				tracing::warn!(
					run_id = %claimed.run_id,
					pod_generation = claimed.pod_generation.get(),
					reason = %claimed.reason,
					%error,
					"Execution Pod stop failed; will retry"
				);
				false
			}
		};
		if !stop_ok {
			state.failed(key, Instant::now());
			continue;
		}
		let release_res = client.release(outside, None).await;
		let release_ok = match release_res {
			Ok(()) => true,
			Err(error)
				if RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::LayerGone) =>
			{
				true
			}
			Err(error)
				if RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration) =>
			{
				tracing::info!(
					run_id = %claimed.run_id,
					pod_generation = claimed.pod_generation.get(),
					execution_generation = claimed.execution_generation.get(),
					"Execution Pod layer release superseded by newer generation"
				);
				settle_stale_release(store, outside, &claimed, key, state).await;
				continue;
			}
			Err(error) => {
				tracing::warn!(
					run_id = %claimed.run_id,
					pod_generation = claimed.pod_generation.get(),
					%error,
					"Execution Pod layer release failed; will retry"
				);
				false
			}
		};
		if !release_ok {
			state.failed(key, Instant::now());
			continue;
		}
		store
			.pod_gone(
				outside,
				space,
				claimed.pod_generation,
				Some(claimed.execution_generation),
				claimed.reason,
				true,
			)
			.await?;
		state.succeeded(key);
	}

	let pressure_flagged = store.take_pod_pressure();
	let db_pressure = store.has_pressure_waiting_pod(outside).await?;
	let observe_due = state
		.last_observed
		.is_none_or(|last| last.elapsed() >= OBSERVE_INTERVAL);
	let mut runner_pressure = false;
	// M7: Poll observations whenever ANY non-Gone Pod exists (not only when Idle Pods exist),
	// reconcile every observed `pod_gone` by run_id into `Releasing` (H8), and advance the cursor
	// only when all persistence succeeded.
	if observe_due && store.has_live_pods(outside).await? {
		state.last_observed = Some(Instant::now());
		match runner
			.http
			.observations(outside, state.obs_boot, state.obs_cursor)
			.await
		{
			Ok(poll) => {
				let boot_changed = state.obs_boot != Some(poll.boot);
				if boot_changed {
					state.obs_boot = Some(poll.boot);
				}
				let mut all_persisted = true;
				for event in &poll.observations {
					if event.kind != "pod_gone" {
						continue;
					}
					let (Some(run_id), Some(pod_gen)) = (
						event.pod_id.map(aidash_domain::RunId::from),
						event.pod_generation.and_then(NonZeroU64::new),
					) else {
						continue;
					};
					let why = map_pod_end_reason(
						event.detail.get("reason").and_then(|v| v.as_str()),
						PodReason::PodLost,
					);
					let uid = event
						.detail
						.get("pod_uid")
						.or_else(|| event.detail.get("uid"))
						.and_then(|v| v.as_str());
					// M3-1: Retry on benign CAS races (e.g. Starting -> Running) for the same
					// incarnation, and keep obs_cursor behind if the exact incarnation still
					// could not be persisted so Runner's one-shot pod_gone is never lost.
					let mut recorded = false;
					for _ in 0..3 {
						match store.find_pod_by_run(outside, run_id).await {
							Ok(Some(pod))
								if pod.pod_generation == pod_gen
									&& pod.state != RunPodState::Gone
									&& uid.is_none_or(|want| {
										pod.pod_uid.as_deref().is_none_or(|have| have == want)
									}) =>
							{
								let space = aidash_domain::ScratchSpace {
									workspace_id: pod.workspace_id,
									task_id: pod.task_id,
									run_id: pod.run_id,
								};
								match store
									.release_pod_matching(
										outside,
										space,
										pod.state,
										pod_gen,
										pod.execution_generation,
										uid,
										why,
									)
									.await
								{
									Ok(true) => {
										recorded = true;
										break;
									}
									Ok(false) => continue,
									Err(error) => {
										tracing::warn!(
											run_id = %run_id,
											pod_generation = pod_gen.get(),
											%error,
											"failed to record observed pod_gone as Releasing; will replay cursor"
										);
										break;
									}
								}
							}
							Ok(_) => {
								recorded = true;
								break;
							}
							Err(error) => {
								tracing::warn!(run_id = %run_id, %error, "failed to look up observed pod_gone");
								break;
							}
						}
					}
					if !recorded {
						all_persisted = false;
					}
				}
				if all_persisted {
					state.obs_cursor = poll.next;
				} else if boot_changed {
					state.obs_cursor = 0;
				}
				runner_pressure = poll.snapshot.pods.iter().any(|p| {
					matches!(
						p.capacity.as_deref(),
						Some("unschedulable" | "resize_deferred")
					)
				});
			}
			Err(error) => {
				tracing::warn!(%error, "Runner observation poll failed");
			}
		}
	}
	// M6/H2-1: Release at most one longest-idle Pod under resource pressure, using CAS claim.
	if pressure_flagged || db_pressure || runner_pressure {
		for oldest in store.idle_pods(outside, 8).await? {
			let space = aidash_domain::ScratchSpace {
				workspace_id: oldest.workspace_id,
				task_id: oldest.task_id,
				run_id: oldest.run_id,
			};
			if store
				.claim_pod_release(
					outside,
					space,
					RunPodState::Idle,
					oldest.pod_generation,
					oldest.execution_generation,
					ReleaseClaim::ResourcePressure,
					grace,
				)
				.await?
				.is_some()
			{
				break;
			}
		}
	}
	Ok(())
}

/// Always-on Server-role loop releasing expired/ended/paused Execution Pods.
pub async fn serve(store: Store, stop: watch::Receiver<bool>) -> Result<()> {
	let grace = configured_idle_grace()?;
	let shutdown = stop.clone();
	database::run_service("execution pods", move |outside| {
		let (store, mut stop) = (store.clone(), shutdown.clone());
		Box::pin(async move {
			let mut state = ReleaseState::default();
			while !*stop.borrow() {
				match registry::Runner::for_agents(&store).await {
					Ok(Some(runner)) => {
						if let Err(error) = pass(&store, outside, &runner, grace, &mut state).await
						{
							tracing::warn!(%error, "Execution Pod release pass failed");
						}
					}
					Ok(None) => {}
					Err(error) => {
						tracing::warn!(%error, "Execution Pod Runner config unavailable");
					}
				}
				outside
					.settle()
					.await
					.map_err(aidash_application::Error::from)?;
				outside
					.require_disposed("Execution Pod release pass")
					.map_err(aidash_application::Error::from)?;
				tokio::select! {
					_ = stop.changed() => break,
					_ = tokio::time::sleep(POLL_INTERVAL) => {},
					_ = store.pod_wakeup.notified() => {},
				}
			}
			Ok(())
		})
	})
	.await
}

#[cfg(test)]
mod tests;
