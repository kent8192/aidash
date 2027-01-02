//! Worker implementation of [`aidash_harness::ExecutionPods`] (ADR 0295).

use crate::{
	Store,
	execution_pods::{configured_idle_grace, map_pod_end_reason},
	registry,
};
use aidash_application::{Error, OutsideTx, Result, ports::tools::SessionScope};
use aidash_domain::{ForbiddenReason, PodReason, RunAuthority, RunPodState};
use aidash_harness::{ExecutionPods, PodLeave, PodRecoveryFacts};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::{ExecutionPodErrorCode, task::SuspendOutcome};
use async_trait::async_trait;
use chrono::{Duration, Utc};

pub(crate) struct WorkerExecutionPods {
	store: Store,
}

impl WorkerExecutionPods {
	pub(crate) fn new(store: Store) -> Self {
		Self { store }
	}

	async fn active_lease(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<Option<(registry::Runner, aidash_integrations::runner::PodLease)>> {
		let Some(runner) = registry::Runner::for_agents(&self.store).await? else {
			return Ok(None);
		};
		let Some(pod) = self
			.store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await?
		else {
			return Ok(None);
		};
		// H2-2: Only renew a Pod actively bound to this exact execution generation.
		// Never extend an Idle Pod or a prior generation's Pod that we haven't rebound.
		if !matches!(pod.state, RunPodState::Starting | RunPodState::Running)
			|| pod.execution_generation != auth.generation
		{
			return Ok(None);
		}
		let expires_at = self
			.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					let run = state.admit(auth, now)?;
					Ok(run
						.lease_expires_at
						.filter(|end| *end > now)
						.unwrap_or_else(|| now + Duration::seconds(30)))
				},
			)
			.await?;
		let lease =
			registry::pod_lease_for(SessionScope::Run(auth), pod.pod_generation, expires_at);
		Ok(Some((runner, lease)))
	}
}

#[async_trait]
impl ExecutionPods for WorkerExecutionPods {
	async fn renew(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<()> {
		let Some((runner, lease)) = self.active_lease(outside, auth).await? else {
			return Ok(());
		};
		match runner.http.pod(&lease).renew(outside).await {
			Ok(_) => Ok(()),
			Err(error)
				if RunnerRefusal::of(&error).is_some_and(|r| {
					matches!(
						r.code,
						ExecutionPodErrorCode::PodSuspended
							| ExecutionPodErrorCode::PodDiscarded
							| ExecutionPodErrorCode::PodUnavailable
					)
				}) =>
			{
				Ok(())
			}
			Err(error) => Err(error),
		}
	}

	async fn suspend(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		let Some(runner) = registry::Runner::for_agents(&self.store).await? else {
			return Ok(false);
		};
		let Some(pod) = self
			.store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await?
		else {
			return Ok(false);
		};
		if pod.state == RunPodState::Gone {
			return Ok(false);
		}
		// H2-2: Reject a stale Worker generation; confirm our own lease is live.
		if pod.execution_generation > auth.generation {
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		self.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit_settling(auth, now)?;
					Ok(())
				},
			)
			.await?;
		let space = aidash_domain::ScratchSpace {
			workspace_id: auth.workspace_id,
			task_id: auth.task_id,
			run_id: auth.run_id,
		};
		// H3-2 / H4-2: Confirm retirement of any prior incarnation BEFORE returning
		// suspend success (or proceeding to checkpoint / yield / Idle / Gone).
		// If retirement fails, keep the row Releasing for the always-on server loop
		// and return Err so the harness never saves while an older Pod may still run.
		if let Some(older) = pod.retire_through {
			let retire_lease = registry::pod_lease_for(
				SessionScope::Run(RunAuthority {
					generation: pod.execution_generation,
					..auth
				}),
				pod.pod_generation,
				Utc::now() + Duration::seconds(30),
			);
			if let Err(error) = runner
				.http
				.pod(&retire_lease)
				.retire_with_reason(outside, older, Some("replaced"))
				.await
			{
				if !RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration)
				{
					let why = match pod.reason {
						PodReason::OutOfMemory | PodReason::Evicted | PodReason::PodLost => {
							pod.reason
						}
						_ => PodReason::TerminationUnconfirmed,
					};
					let _ = self
						.store
						.release_pod_matching(
							outside,
							space,
							pod.state,
							pod.pod_generation,
							pod.execution_generation,
							pod.pod_uid.as_deref(),
							why,
						)
						.await;
				}
				return Err(error);
			}
			if !self
				.store
				.clear_pod_retire_through(
					outside,
					space,
					pod.pod_generation,
					pod.execution_generation,
					older,
				)
				.await?
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
			}
		}
		// H2-2 / H3-1: A confirmed Idle Pod from an earlier generation was already
		// suspended before entering Idle, and this generation never rebound it.
		if pod.state == RunPodState::Idle
			&& pod.bound_execution_generation == Some(pod.execution_generation)
			&& pod.execution_generation < auth.generation
		{
			return Ok(true);
		}
		// H2-2 / H3-1: Send `pods/suspend` with the row's requested execution
		// generation first. If an earlier rebind crashed before Kubernetes patched
		// its placement, fall back once to `bound_execution_generation` (the last
		// confirmed Runner binding) on `StaleGeneration`.
		let primary_lease = registry::pod_lease_for(
			SessionScope::Run(RunAuthority {
				generation: pod.execution_generation,
				..auth
			}),
			pod.pod_generation,
			Utc::now() + Duration::seconds(30),
		);
		let mut used_lease = primary_lease;
		let mut suspend_res = runner.http.pod(&primary_lease).suspend(outside).await;
		if let Err(ref error) = suspend_res
			&& RunnerRefusal::of(error)
				.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration)
			&& let Some(bound) = pod
				.bound_execution_generation
				.filter(|&bound| bound != pod.execution_generation)
		{
			let fallback_lease = registry::pod_lease_for(
				SessionScope::Run(RunAuthority {
					generation: bound,
					..auth
				}),
				pod.pod_generation,
				Utc::now() + Duration::seconds(30),
			);
			used_lease = fallback_lease;
			suspend_res = runner.http.pod(&fallback_lease).suspend(outside).await;
		}
		match suspend_res {
			Ok(reply) => match reply.outcome {
				SuspendOutcome::Suspended => {
					super::pod_tools::sync_packages_if_tracked(
						&self.store,
						outside,
						&runner,
						&used_lease,
						auth,
						pod.pod_generation,
					)
					.await;
					Ok(true)
				}
				SuspendOutcome::Discarded => {
					let why = map_pod_end_reason(
						reply.reason.as_deref(),
						PodReason::TerminationUnconfirmed,
					);
					self.store
						.pod_gone(
							outside,
							space,
							pod.pod_generation,
							Some(pod.execution_generation),
							why,
							false,
						)
						.await?;
					Ok(false)
				}
				SuspendOutcome::Absent => {
					// Mark Releasing with exact CAS on (state, pod_gen, exec_gen) so the
					// server loop still executes pods/stop + layer/release for finalizer
					// and PVC cleanup, while preserving persisted OOM/Evicted reasons (H8, M2-1, M3-3).
					let why = map_pod_end_reason(reply.reason.as_deref(), PodReason::PodLost);
					self.store
						.release_pod_matching(
							outside,
							space,
							pod.state,
							pod.pod_generation,
							pod.execution_generation,
							pod.pod_uid.as_deref(),
							why,
						)
						.await?;
					Ok(false)
				}
			},
			Err(error)
				if RunnerRefusal::of(&error)
					.is_some_and(|r| r.code == ExecutionPodErrorCode::PodDiscarded) =>
			{
				self.store
					.pod_gone(
						outside,
						space,
						pod.pod_generation,
						Some(pod.execution_generation),
						PodReason::TerminationUnconfirmed,
						false,
					)
					.await?;
				Ok(false)
			}
			// H3: PodUnavailable, StaleGeneration, timeouts, and transport failures must
			// propagate so the harness never checkpoints or yields while processes may run.
			Err(error) => Err(error),
		}
	}

	async fn leave(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		how: PodLeave,
	) -> Result<()> {
		match how {
			PodLeave::Idle => {
				if let Some((pod_gen, ..)) =
					super::scratch::peek_merged_dirty_pod(auth.run_id, auth.generation)
				{
					self.store
						.release_pod_for(outside, auth, Some(pod_gen), PodReason::LeaseEnded)
						.await?;
					super::scratch::clear_released_merged_pod(
						auth.run_id,
						auth.generation,
						pod_gen,
					);
				} else {
					let grace = configured_idle_grace()?;
					self.store.pod_idle(outside, auth, grace).await?;
				}
			}
			PodLeave::Release(reason) => {
				self.store
					.release_pod_for(outside, auth, None, reason)
					.await?;
			}
		}
		Ok(())
	}

	async fn recovery_facts(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<PodRecoveryFacts> {
		let Some(pod) = self
			.store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await?
		else {
			return Ok(PodRecoveryFacts::default());
		};
		let pod_replaced = matches!(pod.state, RunPodState::Gone | RunPodState::Releasing);
		Ok(PodRecoveryFacts {
			pod_replaced,
			replacement_reason: pod_replaced.then(|| pod.reason.to_string()),
			current_image: Some(pod.image),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		database::test_root,
		registry::Runner,
		testing::{hire, workspace},
	};
	use aidash_application::ports::WorkspaceRepository;
	use aidash_domain::{
		RuntimeKind,
		task::{GoalText, NewTask, TaskLimits},
	};
	use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use serde_json::{Value, json};
	use std::sync::{Arc, Mutex};
	use uuid::Uuid;

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn suspend_propagates_unavailable_and_stale_and_marks_absent_releasing() {
		let (_db, mut store, ws, person) = workspace().await;
		let next_reply = Arc::new(Mutex::new(Vec::<(u16, Value)>::new()));
		let replies = next_reply.clone();
		let server = MockServiceWorker::new();
		let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/pods/suspend$").unwrap();
		server.handle(rest::post(route).respond_with(move |_| {
			let (status, body) = replies.lock().unwrap().remove(0);
			MockResponse::json(body).with_status(status)
		}));
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		store.runner = Some(Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		}));

		let auth = test_root(async |outside| {
			let agent = hire(&store, outside, ws, "worker-agent", "Do work.").await;
			store
				.transact(outside, ws, move |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Suspend".into(),
						goal: GoalText::parse("Verify suspend handling.")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "worker-1", Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		let pods = WorkerExecutionPods::new(store.clone());
		test_root(async |outside| {
			let (pod, _) = store
				.attach_pod(outside, auth, "img@sha256:h3", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth, pod.pod_generation, None, None, false)
				.await
				.unwrap();

			// H3: PodUnavailable and StaleGeneration MUST propagate as Err, never Ok(false).
			next_reply.lock().unwrap().extend([
				(
					503,
					json!({"code": "pod_unavailable", "message": "kube lookup failed"}),
				),
				(
					409,
					json!({"code": "stale_generation", "message": "rebound"}),
				),
				(200, json!({"outcome": "absent", "terminated": 0})),
			]);
			assert!(pods.suspend(outside, auth).await.is_err());
			assert!(pods.suspend(outside, auth).await.is_err());
			let still_running = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(still_running.state, RunPodState::Running);

			// H8: SuspendOutcome::Absent marks Releasing(PodLost), NOT Gone directly.
			assert!(!pods.suspend(outside, auth).await.unwrap());
			let releasing = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(releasing.state, RunPodState::Releasing);
			assert_eq!(releasing.reason, PodReason::PodLost);

			// M2-5: SuspendOutcome::Discarded with reason "pod_oom" preserves OutOfMemory
			// once the prior incarnation has been retired.
			let (pod2, _) = store
				.attach_pod(outside, auth, "img@sha256:m25", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_retired(outside, auth, pod2.pod_generation, pod.pod_generation)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth, pod2.pod_generation, None, None, false)
				.await
				.unwrap();
			next_reply.lock().unwrap().push((
				200,
				json!({"outcome": "discarded", "terminated": 0, "reason": "pod_oom"}),
			));
			assert!(!pods.suspend(outside, auth).await.unwrap());
			let gone = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(gone.state, RunPodState::Gone);
			assert_eq!(gone.reason, PodReason::OutOfMemory);
		})
		.await;
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn next_generation_without_pod_tool_skips_idle_suspend_and_suspends_crashed_prior_binding()
	 {
		let (_db, mut store, ws, person) = workspace().await;
		let seen_task_gens = Arc::new(Mutex::new(Vec::<u64>::new()));
		let seen = seen_task_gens.clone();
		let server = MockServiceWorker::new();
		let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/pods/(suspend|renew)$").unwrap();
		server.handle(rest::post(route).respond_with(move |req| {
			let body: Value = req.body_json().unwrap();
			seen.lock()
				.unwrap()
				.push(body["placement"]["task_generation"].as_u64().unwrap());
			MockResponse::json(json!({"outcome": "suspended", "terminated": 0}))
		}));
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		store.runner = Some(Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		}));

		let auth1 = test_root(async |outside| {
			let agent = hire(&store, outside, ws, "worker-agent", "Do work.").await;
			store
				.transact(outside, ws, move |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "NextGen".into(),
						goal: GoalText::parse("Verify H2-2.")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "worker-1", Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		let pods = WorkerExecutionPods::new(store.clone());
		test_root(async |outside| {
			// G1 attaches Pod P1 and leaves it Idle.
			let (p1, _) = store
				.attach_pod(outside, auth1, "img@sha256:h22", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth1, p1.pod_generation, None, None, false)
				.await
				.unwrap();
			store
				.transact_task(outside, ws, auth1.task_id, move |state, now| {
					state.leave(auth1, aidash_domain::task::Leave::Yield, now)?;
					state.note_pod_leave(auth1, PodLeave::Idle)
				})
				.await
				.unwrap();

			// G2 acquires without calling ensure_pod (Pod is still Idle bound to G1).
			let auth2 = store
				.transact_task(outside, ws, auth1.task_id, move |state, now| {
					state.acquire(
						auth1.task_id,
						auth1.run_id,
						"worker-2",
						Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			pods.renew(outside, auth2).await.unwrap();
			assert!(pods.suspend(outside, auth2).await.unwrap());
			assert!(
				seen_task_gens.lock().unwrap().is_empty(),
				"G2 must not call Runner renew or suspend for G1's already-Idle Pod"
			);

			// G2 yielding with Release(Paused) must still release G1's Idle Pod.
			pods.leave(outside, auth2, PodLeave::Release(PodReason::Paused))
				.await
				.unwrap();
			let paused_row = store
				.get_execution_pod(outside, ws, auth2.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(paused_row.state, RunPodState::Releasing);
			assert_eq!(paused_row.reason, PodReason::Paused);

			// Now simulate G2 leaving a Running Pod (crashed without suspend), and G3
			// acquiring and calling suspend before any ensure_pod: Runner must receive
			// G2's actual bound task_generation (not G3's).
			let (p2, _) = store
				.attach_pod(outside, auth2, "img@sha256:h22", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_retired(outside, auth2, p2.pod_generation, p1.pod_generation)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth2, p2.pod_generation, None, None, false)
				.await
				.unwrap();
			let auth3 = store
				.transact_task(outside, ws, auth2.task_id, move |state, now| {
					state.leave(auth2, aidash_domain::task::Leave::Yield, now)?;
					state.acquire(
						auth2.task_id,
						auth2.run_id,
						"worker-3",
						Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			assert!(pods.suspend(outside, auth3).await.unwrap());
			assert_eq!(
				*seen_task_gens.lock().unwrap(),
				vec![auth2.generation.get() as u64]
			);
		})
		.await;
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn suspend_recovers_mid_rebind_crash_preserves_absent_oom_and_guards_retire_through() {
		let (_db, mut store, ws, person) = workspace().await;
		let seen_suspend_gens = Arc::new(Mutex::new(Vec::<u64>::new()));
		let fail_retire = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let next_suspend = Arc::new(Mutex::new(Vec::<(u16, Value)>::new()));
		let server = MockServiceWorker::new();
		{
			let seen = seen_suspend_gens.clone();
			let replies = next_suspend.clone();
			let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/pods/suspend$").unwrap();
			server.handle(rest::post(route).respond_with(move |req| {
				let body: Value = req.body_json().unwrap();
				seen.lock()
					.unwrap()
					.push(body["placement"]["task_generation"].as_u64().unwrap());
				let (status, reply) = replies.lock().unwrap().remove(0);
				MockResponse::json(reply).with_status(status)
			}));
		}
		{
			let fail = fail_retire.clone();
			let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/pods/retire$").unwrap();
			server.handle(rest::post(route).respond_with(move |_| {
				if fail.load(std::sync::atomic::Ordering::SeqCst) {
					MockResponse::json(json!({"code": "runner_unavailable", "message": "down"}))
						.with_status(503)
				} else {
					MockResponse::json(json!({"stopped": [1]}))
				}
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		store.runner = Some(Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		}));

		let auth1 = test_root(async |outside| {
			let agent = hire(&store, outside, ws, "worker-agent", "Do work.").await;
			store
				.transact(outside, ws, move |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "Round3".into(),
						goal: GoalText::parse("Verify H3-1, H3-2, M3-3.")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "worker-1", Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		let pods = WorkerExecutionPods::new(store.clone());
		test_root(async |outside| {
			// H3-1: G1 attaches P1 (confirmed bound=G1), yields Idle; G2 calls attach_pod
			// (DB now Starting, exec=G2, bound=Some(G1)) then crashes before Runner rebind.
			// G3 suspends: Runner rejects G2 with StaleGeneration -> Worker falls back to G1!
			let (p1, _) = store
				.attach_pod(outside, auth1, "img@sha256:h31", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth1, p1.pod_generation, None, None, false)
				.await
				.unwrap();
			store
				.transact_task(outside, ws, auth1.task_id, move |state, now| {
					state.leave(auth1, aidash_domain::task::Leave::Yield, now)?;
					state.note_pod_leave(auth1, PodLeave::Idle)
				})
				.await
				.unwrap();
			let auth2 = store
				.transact_task(outside, ws, auth1.task_id, move |state, now| {
					state.acquire(
						auth1.task_id,
						auth1.run_id,
						"worker-2",
						Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			let (rebind_row, _) = store
				.attach_pod(outside, auth2, "img@sha256:h31", RuntimeKind::Gvisor)
				.await
				.unwrap();
			assert_eq!(rebind_row.state, RunPodState::Starting);
			assert_eq!(rebind_row.execution_generation, auth2.generation);
			assert_eq!(
				rebind_row.bound_execution_generation,
				Some(auth1.generation)
			);

			let auth3 = store
				.transact_task(outside, ws, auth2.task_id, move |state, now| {
					state.leave(auth2, aidash_domain::task::Leave::Yield, now)?;
					state.acquire(
						auth2.task_id,
						auth2.run_id,
						"worker-3",
						Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			next_suspend.lock().unwrap().extend([
				(
					409,
					json!({"code": "stale_generation", "message": "kube still on G1"}),
				),
				(200, json!({"outcome": "suspended", "terminated": 0})),
			]);
			assert!(pods.suspend(outside, auth3).await.unwrap());
			assert_eq!(
				*seen_suspend_gens.lock().unwrap(),
				vec![auth2.generation.get() as u64, auth1.generation.get() as u64,]
			);

			// M3-3: Absent with persisted "pod_oom" reason records Releasing(OutOfMemory).
			let (p1_g3, _) = store
				.attach_pod(outside, auth3, "img@sha256:h31", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth3, p1_g3.pod_generation, None, None, true)
				.await
				.unwrap();
			next_suspend.lock().unwrap().push((
				200,
				json!({"outcome": "absent", "terminated": 0, "reason": "pod_oom"}),
			));
			assert!(!pods.suspend(outside, auth3).await.unwrap());
			let oom_row = store
				.get_execution_pod(outside, ws, auth3.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(oom_row.state, RunPodState::Releasing);
			assert_eq!(oom_row.reason, PodReason::OutOfMemory);

			// H3-2 / H4-2: Replacing P1 -> P2 sets retire_through = Some(1). If pods/retire(1)
			// fails, suspend MUST return Err (blocking checkpoint/yield even if P2 would be
			// Absent or Discarded) AND leave the row Releasing with retire_through preserved.
			let (p2, _) = store
				.attach_pod(outside, auth3, "img@sha256:h31", RuntimeKind::Gvisor)
				.await
				.unwrap();
			assert_eq!(p2.pod_generation.get(), 2);
			assert_eq!(p2.retire_through, std::num::NonZeroU64::new(1));
			fail_retire.store(true, std::sync::atomic::Ordering::SeqCst);
			assert!(
				pods.suspend(outside, auth3).await.is_err(),
				"suspend must propagate Err when prior generation retirement fails"
			);
			let kept_releasing = store
				.get_execution_pod(outside, ws, auth3.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(kept_releasing.state, RunPodState::Releasing);
			assert_eq!(kept_releasing.retire_through, std::num::NonZeroU64::new(1));

			// Once pods/retire(1) succeeds, suspend clears retire_through and completes Absent.
			fail_retire.store(false, std::sync::atomic::Ordering::SeqCst);
			next_suspend
				.lock()
				.unwrap()
				.push((200, json!({"outcome": "absent", "terminated": 0})));
			assert!(!pods.suspend(outside, auth3).await.unwrap());
			let retired_and_absent = store
				.get_execution_pod(outside, ws, auth3.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(retired_and_absent.state, RunPodState::Releasing);
			assert_eq!(retired_and_absent.retire_through, None);
		})
		.await;
	}
}
