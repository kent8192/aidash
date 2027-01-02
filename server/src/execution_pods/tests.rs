use super::*;
use crate::{
	database::test_root,
	models::{ExecutionPods, RunActivities},
	registry::Runner,
	testing::{hire, workspace},
};
use aidash_application::ports::WorkspaceRepository;
use aidash_domain::{
	Attach, PodReason, RunAuthority, RunPodState, RuntimeKind,
	ids::{IdentityId, RunId, TaskId, WorkspaceId},
	task::{GoalText, Leave, NewTask, RunRefusal, TaskLimits},
};
use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
use reinhardt::db::orm::Model;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering},
};

struct MockRunner {
	calls: Arc<Mutex<Vec<(String, Value)>>>,
	fail_stop_once: Arc<AtomicBool>,
	fail_retire_once: Arc<AtomicBool>,
	stale_stop_once: Arc<AtomicBool>,
	unschedulable: Arc<AtomicBool>,
	observations: Arc<Mutex<Vec<Value>>>,
	_front: Fixture,
	_server: MockServiceWorker,
	runner: Runner,
}

impl MockRunner {
	async fn start() -> Self {
		let calls = Arc::new(Mutex::new(Vec::new()));
		let fail_stop_once = Arc::new(AtomicBool::new(false));
		let fail_retire_once = Arc::new(AtomicBool::new(false));
		let stale_stop_once = Arc::new(AtomicBool::new(false));
		let unschedulable = Arc::new(AtomicBool::new(false));
		let observations = Arc::new(Mutex::new(Vec::<Value>::new()));
		let server = MockServiceWorker::new();
		let boot = Uuid::new_v4();

		{
			let calls = calls.clone();
			let fail_stop = fail_stop_once.clone();
			let fail_retire = fail_retire_once.clone();
			let stale_stop = stale_stop_once.clone();
			let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/[a-z]+/[a-z]+$").unwrap();
			server.handle(rest::post(route).respond_with(move |request| {
				let body: Value = request.body_json().unwrap();
				let parts: Vec<_> = request.url.rsplitn(3, '/').take(2).collect();
				let call = format!("{}/{}", parts[1], parts[0]);
				calls.lock().unwrap().push((call.clone(), body));
				match call.as_str() {
					"pods/retire" => {
						if fail_retire.swap(false, Ordering::SeqCst) {
							return MockResponse::json(json!({
								"code": "runner_unavailable",
								"message": "temporary retire outage",
							}))
							.with_status(503);
						}
						MockResponse::json(json!({"stopped": [1]}))
					}
					"pods/stop" => {
						if fail_stop.swap(false, Ordering::SeqCst) {
							return MockResponse::json(json!({
								"code": "runner_unavailable",
								"message": "temporary outage",
							}))
							.with_status(503);
						}
						if stale_stop.swap(false, Ordering::SeqCst) {
							return MockResponse::json(json!({
								"code": "stale_generation",
								"message": "rebound to newer execution generation",
							}))
							.with_status(409);
						}
						MockResponse::json(json!({"stopped": true}))
					}
					"layer/release" => MockResponse::json(json!({"gone": true})),
					other => panic!("unexpected route {other}"),
				}
			}));
		}
		{
			let calls = calls.clone();
			let unschedulable = unschedulable.clone();
			let observations = observations.clone();
			let route = regex::Regex::new("/v3/task-pods/observations").unwrap();
			server.handle(rest::get(route).respond_with(move |_| {
				calls
					.lock()
					.unwrap()
					.push(("observations".into(), json!({})));
				let pods = if unschedulable.load(Ordering::SeqCst) {
					json!([{
						"pod_id": Uuid::new_v4(),
						"task_layer_id": null,
						"pod_generation": 1,
						"task_generation": 1,
						"uid": null,
						"node": null,
						"ready": false,
						"claim_uid": null,
						"reservation": null,
						"capacity": "unschedulable",
					}])
				} else {
					json!([])
				};
				let events = std::mem::take(&mut *observations.lock().unwrap());
				let next = if events.is_empty() {
					1
				} else {
					events.len() as u64 + 1
				};
				let now_unix = Utc::now().timestamp();
				MockResponse::json(json!({
					"boot": boot,
					"next": next,
					"observed_at": now_unix,
					"settled_at": now_unix,
					"complete": true,
					"snapshot": {"pods": pods, "volumes": [], "nodes": []},
					"observations": events,
					"warm_pool_size": 0,
				}))
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		Self {
			calls,
			fail_stop_once,
			fail_retire_once,
			stale_stop_once,
			unschedulable,
			observations,
			_front: front,
			_server: server,
			runner,
		}
	}

	fn take_calls(&self) -> Vec<(String, Value)> {
		std::mem::take(&mut *self.calls.lock().unwrap())
	}
}

async fn start_runs(
	store: &Store,
	ws: WorkspaceId,
	person: IdentityId,
	count: u16,
) -> (TaskId, Vec<RunAuthority>) {
	test_root(async |outside| {
		let agent = hire(store, outside, ws, "worker-agent", "Do work.").await;
		store
			.transact(outside, ws, move |state, now| {
				let new = NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Pods".into(),
					goal: GoalText::parse("Run environment tests.")?,
					limits: TaskLimits {
						initial_participants: count,
						max_concurrency: count,
						..Default::default()
					},
					duty_event_id: None,
				};
				let task = state.start_task(new, &[agent], now)?;
				let run_ids: Vec<RunId> = state.task(task)?.runs.keys().copied().collect();
				let mut auths = Vec::with_capacity(run_ids.len());
				for run_id in run_ids {
					auths.push(state.acquire(
						task,
						run_id,
						"worker-1",
						ChronoDuration::minutes(5),
						now,
					)?);
				}
				Ok((task, auths))
			})
			.await
			.unwrap()
	})
	.await
}

async fn backdate_pod_idle(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	run_id: RunId,
	idle_since: chrono::DateTime<Utc>,
	release_at: chrono::DateTime<Utc>,
) {
	store
		.workspace_tx(outside, ws, async move |tx| {
			ExecutionPods::objects()
				.filter(ExecutionPods::field_workspace_id().eq(ws.get()))
				.filter(ExecutionPods::field_run_id().eq(run_id.get()))
				.update_fields_with_conn(
					tx,
					[
						ExecutionPods::field_idle_since()
							.assign(Some(crate::database::postgres_timestamp(idle_since))),
						ExecutionPods::field_release_at()
							.assign(Some(crate::database::postgres_timestamp(release_at))),
					],
				)
				.await?;
			Ok(())
		})
		.await
		.unwrap();
}

async fn pod_activities(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	run_id: RunId,
) -> Vec<RunActivities> {
	store
		.look(outside, ws, async move |tx, _| {
			let rows = RunActivities::objects()
				.filter(RunActivities::field_workspace_id().eq(ws.get()))
				.filter(RunActivities::field_run_id().eq(run_id.get()))
				.filter(RunActivities::field_activity_kind().eq("execution_pod".to_owned()))
				.order_by(&["sequence"])
				.all_with_executor(tx)
				.await?;
			Ok(rows)
		})
		.await
		.unwrap()
}

#[test]
fn configured_idle_grace_validates_bounds() {
	assert_eq!(
		parse_idle_grace(None).unwrap(),
		ChronoDuration::seconds(300)
	);
	assert_eq!(
		parse_idle_grace(Some("0")).unwrap(),
		ChronoDuration::seconds(0)
	);
	assert_eq!(
		parse_idle_grace(Some("86400")).unwrap(),
		ChronoDuration::seconds(86400)
	);
	assert!(parse_idle_grace(Some("86401")).is_err());
	assert!(parse_idle_grace(Some("-1")).is_err());
	assert!(parse_idle_grace(Some("abc")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_pod_is_released_at_grace_expiry_without_worker_and_records_activities() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		let (pod, attach) = store
			.attach_pod(outside, auth, "img@sha256:aaa", RuntimeKind::Gvisor)
			.await
			.unwrap();
		assert_eq!(
			attach,
			Attach::Create {
				retire_through: None
			}
		);
		store
			.pod_attached(
				outside,
				auth,
				pod.pod_generation,
				Some("uid-1".into()),
				Some("node-1".into()),
				false,
			)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.leave(auth, Leave::Yield, now)
			})
			.await
			.unwrap();
		let idle = store.pod_idle(outside, auth, grace).await.unwrap().unwrap();
		assert_eq!(idle.state, RunPodState::Idle);

		// Before grace expires, the server loop leaves the Pod warm.
		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		assert!(
			mock.take_calls()
				.iter()
				.all(|(route, _)| route == "observations")
		);
		let still_idle = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(still_idle.state, RunPodState::Idle);

		// Once 300s have elapsed, the server loop stops and releases it without any Worker.
		let expired = Utc::now() - ChronoDuration::seconds(1);
		backdate_pod_idle(&store, outside, ws, auth.run_id, expired - grace, expired).await;
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert_eq!(calls.len(), 2, "{calls:?}");
		assert_eq!(calls[0].0, "pods/stop");
		assert_eq!(calls[0].1["reason"], "idle_expired");
		assert_eq!(calls[1].0, "layer/release");

		let gone = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone.state, RunPodState::Gone);
		assert_eq!(gone.reason, PodReason::IdleExpired);

		let activities = pod_activities(&store, outside, ws, auth.run_id).await;
		let statuses: Vec<_> = activities
			.iter()
			.map(|a| a.status.as_deref().unwrap_or_default())
			.collect();
		assert!(statuses.contains(&"created"), "{statuses:?}");
		assert!(statuses.contains(&"suspended"), "{statuses:?}");
		assert!(statuses.contains(&"released"), "{statuses:?}");
		let released = activities
			.iter()
			.find(|a| a.status.as_deref() == Some("released"))
			.unwrap();
		assert_eq!(released.payload["reason"], "idle_expired");
		assert_eq!(released.payload["pod_generation"], 1);
		assert_eq!(released.payload["image"], "img@sha256:aaa");
		assert_eq!(released.payload["runtime"], "gvisor");
		assert_eq!(released.payload["replacements"], 0);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_pod_retries_after_503_until_confirmed() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		store
			.attach_pod(outside, auth, "img@sha256:bbb", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.release_pod(outside, ws, auth.task_id, auth.run_id, PodReason::Paused)
			.await
			.unwrap();
		mock.fail_stop_once.store(true, Ordering::SeqCst);

		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let row = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(row.state, RunPodState::Releasing);
		let calls = mock.take_calls();
		assert_eq!(
			calls
				.iter()
				.filter(|(route, _)| route != "observations")
				.count(),
			1,
			"{calls:?}"
		);

		// Immediate re-pass is suppressed by backoff; clearing backoff retries and confirms `Gone`.
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		assert!(mock.take_calls().is_empty());

		let mut next = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut next)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert_eq!(calls.len(), 2, "{calls:?}");
		assert_eq!(calls[0].0, "pods/stop");
		assert_eq!(calls[1].0, "layer/release");
		let gone = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone.state, RunPodState::Gone);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn race_between_release_and_attach_keeps_new_incarnation() {
	let (_db, store, ws, person) = workspace().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth1 = auths[0];

	test_root(async |outside| {
		let (pod1, _) = store
			.attach_pod(outside, auth1, "img@sha256:ccc", RuntimeKind::Gvisor)
			.await
			.unwrap();
		assert_eq!(pod1.pod_generation.get(), 1);
		store
			.release_pod(
				outside,
				ws,
				auth1.task_id,
				auth1.run_id,
				PodReason::IdleExpired,
			)
			.await
			.unwrap();

		// Meanwhile a new execution generation attaches before release finishes.
		let auth2 = store
			.transact_task(outside, ws, auth1.task_id, move |state, now| {
				state.leave(auth1, Leave::Yield, now)?;
				state.acquire(
					auth1.task_id,
					auth1.run_id,
					"worker-2",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		let (pod2, attach2) = store
			.attach_pod(outside, auth2, "img@sha256:ccc", RuntimeKind::Gvisor)
			.await
			.unwrap();
		assert_eq!(pod2.pod_generation.get(), 2);
		assert_eq!(pod2.replacements, 1);
		assert_eq!(
			attach2,
			Attach::Create {
				retire_through: Some(pod1.pod_generation)
			}
		);

		// Late CAS confirmation for pod_generation 1 does not clobber pod_generation 2.
		let applied = store
			.pod_gone(
				outside,
				aidash_domain::ScratchSpace {
					workspace_id: ws,
					task_id: auth1.task_id,
					run_id: auth1.run_id,
				},
				pod1.pod_generation,
				Some(auth1.generation),
				PodReason::IdleExpired,
				true,
			)
			.await
			.unwrap();
		assert!(!applied);
		let current = store
			.get_execution_pod(outside, ws, auth1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(current.pod_generation.get(), 2);
		assert_eq!(current.state, RunPodState::Starting);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_end_while_waiting_marks_releasing_atomically_and_server_releases_pod() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		let (pod, _) = store
			.attach_pod(outside, auth, "img@sha256:ddd", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth, pod.pod_generation, None, None, false)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.leave(auth, Leave::Yield, now)
			})
			.await
			.unwrap();
		store.pod_idle(outside, auth, grace).await.unwrap();

		// Stopping the Run while no Worker holds it marks `execution_pods` Releasing in the same tx.
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.stop_run(auth.task_id, auth.run_id, person, now)
			})
			.await
			.unwrap();
		let row = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(row.state, RunPodState::Releasing);
		assert_eq!(row.reason, PodReason::RunEnded);

		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert_eq!(calls.len(), 2, "{calls:?}");
		assert_eq!(calls[0].0, "pods/stop");
		assert_eq!(calls[0].1["reason"], "run_ended");
		assert_eq!(calls[1].0, "layer/release");
		let gone = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone.state, RunPodState::Gone);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_pause_releases_idle_pod_immediately_and_blocks_acquisition_until_resumed() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		let (pod, _) = store
			.attach_pod(outside, auth, "img@sha256:eee", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth, pod.pod_generation, None, None, false)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.leave(auth, Leave::Yield, now)
			})
			.await
			.unwrap();
		store.pod_idle(outside, auth, grace).await.unwrap();

		// Pause the waiting Run: acquisition is refused, and its Idle Pod releases immediately.
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.pause_run(auth.task_id, auth.run_id, person, now)
			})
			.await
			.unwrap();
		let refused = store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.acquire(
					auth.task_id,
					auth.run_id,
					"worker-2",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap_err();
		assert_eq!(
			refused.to_string(),
			aidash_application::Error::from(aidash_domain::Error::from(RunRefusal::Paused))
				.to_string()
		);

		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert_eq!(calls.len(), 2, "{calls:?}");
		assert_eq!(calls[0].0, "pods/stop");
		assert_eq!(calls[0].1["reason"], "paused");
		let gone = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone.state, RunPodState::Gone);
		assert_eq!(gone.reason, PodReason::Paused);

		// Resuming allows a Worker to acquire the Run again.
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.resume_run(auth.task_id, auth.run_id, person, now)
			})
			.await
			.unwrap();
		let resumed_auth = store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.acquire(
					auth.task_id,
					auth.run_id,
					"worker-2",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		assert_eq!(resumed_auth.generation.get(), 2);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_pressure_releases_longest_idle_pod_first() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 2).await;
	let (older, newer) = (auths[0], auths[1]);
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		for auth in [older, newer] {
			let (pod, _) = store
				.attach_pod(outside, auth, "img@sha256:fff", RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(outside, auth, pod.pod_generation, None, None, false)
				.await
				.unwrap();
			store
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					state.leave(auth, Leave::Yield, now)
				})
				.await
				.unwrap();
			store.pod_idle(outside, auth, grace).await.unwrap();
		}
		let now = Utc::now();
		backdate_pod_idle(
			&store,
			outside,
			ws,
			older.run_id,
			now - ChronoDuration::seconds(120),
			now + ChronoDuration::seconds(180),
		)
		.await;
		backdate_pod_idle(
			&store,
			outside,
			ws,
			newer.run_id,
			now - ChronoDuration::seconds(10),
			now + ChronoDuration::seconds(290),
		)
		.await;
		mock.unschedulable.store(true, Ordering::SeqCst);

		let mut state = ReleaseState::default();
		// First pass observes `unschedulable` and schedules only the longest-idle Pod for release.
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let older_row = store
			.get_execution_pod(outside, ws, older.run_id)
			.await
			.unwrap()
			.unwrap();
		let newer_row = store
			.get_execution_pod(outside, ws, newer.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(older_row.state, RunPodState::Releasing);
		assert_eq!(older_row.reason, PodReason::ResourcePressure);
		assert_eq!(newer_row.state, RunPodState::Idle);

		// H2-1: Second pass must drain the Releasing(ResourcePressure) Pod through
		// pods/stop + layer/release all the way to Gone!
		mock.unschedulable.store(false, Ordering::SeqCst);
		mock.take_calls();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert!(calls.iter().any(|(route, _)| route == "pods/stop"));
		assert!(calls.iter().any(|(route, _)| route == "layer/release"));
		let older_gone = store
			.get_execution_pod(outside, ws, older.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(older_gone.state, RunPodState::Gone);
		assert_eq!(older_gone.reason, PodReason::ResourcePressure);
		let newer_still_idle = store
			.get_execution_pod(outside, ws, newer.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(newer_still_idle.state, RunPodState::Idle);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_release_candidate_cannot_clobber_rebound_pod_and_stale_stop_never_marks_gone() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth1 = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		let (pod1, _) = store
			.attach_pod(outside, auth1, "img@sha256:h1", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth1, pod1.pod_generation, None, None, false)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, auth1.task_id, move |state, now| {
				state.leave(auth1, Leave::Yield, now)
			})
			.await
			.unwrap();
		store.pod_idle(outside, auth1, grace).await.unwrap();
		let expired = Utc::now() - ChronoDuration::seconds(1);
		backdate_pod_idle(&store, outside, ws, auth1.run_id, expired - grace, expired).await;

		// A concurrent Worker acquires E2 and rebinds P1 BEFORE the release loop claims (Idle, P1, E1).
		let auth2 = store
			.transact_task(outside, ws, auth1.task_id, move |state, now| {
				state.acquire(
					auth1.task_id,
					auth1.run_id,
					"worker-2",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		let (pod2, attach2) = store
			.attach_pod(outside, auth2, "img@sha256:h1", RuntimeKind::Gvisor)
			.await
			.unwrap();
		assert_eq!(pod2.pod_generation, pod1.pod_generation);
		assert_eq!(attach2, Attach::Rebind);
		store
			.pod_attached(outside, auth2, pod2.pod_generation, None, None, true)
			.await
			.unwrap();

		let space = aidash_domain::ScratchSpace {
			workspace_id: ws,
			task_id: auth1.task_id,
			run_id: auth1.run_id,
		};
		// Stale claim for E1 must fail cleanly without modifying E2's Running P1.
		let claimed = store
			.claim_pod_release(
				outside,
				space,
				RunPodState::Idle,
				pod1.pod_generation,
				auth1.generation,
				ReleaseClaim::Due,
				grace,
			)
			.await
			.unwrap();
		assert!(claimed.is_none());
		// Stale worker release for E1 is also rejected.
		let stale_worker = store
			.release_pod_for(outside, auth1, None, PodReason::SaveFailed)
			.await
			.unwrap();
		assert!(stale_worker.is_none());
		// Stale pod_gone for E1 cannot mark P1/E2 Gone even if P1 were Releasing.
		assert!(
			!store
				.pod_gone(
					outside,
					space,
					pod1.pod_generation,
					Some(auth1.generation),
					PodReason::IdleExpired,
					false,
				)
				.await
				.unwrap()
		);
		let live = store
			.get_execution_pod(outside, ws, auth1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(live.state, RunPodState::Running);
		assert_eq!(live.execution_generation, auth2.generation);

		// Even when a Releasing pod receives `stale_generation` from Runner pods/stop,
		// `pass` must NOT call layer/release or mark the row Gone, and MUST back it off
		// when the exact same Releasing row remains in DB (M2-6).
		store
			.release_pod_for(outside, auth2, None, PodReason::Paused)
			.await
			.unwrap();
		mock.stale_stop_once.store(true, Ordering::SeqCst);
		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let calls = mock.take_calls();
		assert!(calls.iter().any(|(route, _)| route == "pods/stop"));
		assert!(!calls.iter().any(|(route, _)| route == "layer/release"));
		let still_releasing = store
			.get_execution_pod(outside, ws, auth1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(still_releasing.state, RunPodState::Releasing);
		assert!(
			state
				.backoff_keys(Instant::now())
				.contains(&(auth1.run_id.get(), pod1.pod_generation)),
			"persistent StaleGeneration mismatch must be backed off"
		);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn note_pod_leave_commits_idle_and_suspended_activity_atomically_with_yield() {
	let (_db, store, ws, person) = workspace().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		let (pod, _) = store
			.attach_pod(outside, auth, "img@sha256:h6", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth, pod.pod_generation, None, None, false)
			.await
			.unwrap();
		// Single yield transaction records PodLeave::Idle atomically (H6).
		store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.leave(auth, Leave::Yield, now)?;
				state.note_pod_leave(auth, aidash_domain::PodLeave::Idle)
			})
			.await
			.unwrap();
		let row = store
			.get_execution_pod(outside, ws, auth.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(row.state, RunPodState::Idle);
		let acts = pod_activities(&store, outside, ws, auth.run_id).await;
		let suspended: Vec<_> = acts
			.iter()
			.filter(|a| a.status.as_deref() == Some("suspended"))
			.collect();
		assert_eq!(suspended.len(), 1);
		assert!(suspended[0].stream_seq > 0);

		// Fallback WorkerExecutionPods::leave -> pod_idle is idempotent (no duplicate activity).
		store.pod_idle(outside, auth, grace).await.unwrap();
		let acts_after = pod_activities(&store, outside, ws, auth.run_id).await;
		assert_eq!(
			acts_after
				.iter()
				.filter(|a| a.status.as_deref() == Some("suspended"))
				.count(),
			1
		);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn db_pressure_observed_pod_gone_on_running_pod_and_backoff_skip_work_end_to_end() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 2).await;
	let (run1, run2) = (auths[0], auths[1]);
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		// M7 + H8: Running pod with zero Idle pods still polls observations and moves
		// observed `pod_gone` to `Releasing(OutOfMemory)` first (not `Gone` directly).
		let (p1, _) = store
			.attach_pod(outside, run1, "img@sha256:m7", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(
				outside,
				run1,
				p1.pod_generation,
				Some("uid-m7".into()),
				Some("node-1".into()),
				false,
			)
			.await
			.unwrap();
		mock.observations.lock().unwrap().push(json!({
			"pod_id": run1.run_id,
			"task_layer_id": run1.run_id,
			"pod_generation": 1,
			"task_generation": 1,
			"observed_at": Utc::now().to_rfc3339(),
			"kind": "pod_gone",
			"reason": "oom",
			"pod_uid": "uid-m7",
		}));
		let mut state = ReleaseState::default();
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let after_obs = store
			.get_execution_pod(outside, ws, run1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(after_obs.state, RunPodState::Releasing);
		assert_eq!(after_obs.reason, PodReason::OutOfMemory);

		// L1: Backing off run1 does not starve run2 in a limit-1 due_pods scan.
		store
			.attach_pod(outside, run2, "img@sha256:m7", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.release_pod(outside, ws, run2.task_id, run2.run_id, PodReason::Paused)
			.await
			.unwrap();
		let skipped = store
			.due_pods(outside, grace, 1, &[(run1.run_id.get(), p1.pod_generation)])
			.await
			.unwrap();
		assert_eq!(skipped.len(), 1);
		assert_eq!(skipped[0].run_id, run2.run_id);

		// Next pass drains both Releasing pods through pods/stop + layer/release -> Gone.
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		assert_eq!(
			store
				.get_execution_pod(outside, ws, run1.run_id)
				.await
				.unwrap()
				.unwrap()
				.state,
			RunPodState::Gone
		);
		assert_eq!(
			store
				.get_execution_pod(outside, ws, run2.run_id)
				.await
				.unwrap()
				.unwrap()
				.state,
			RunPodState::Gone
		);

		// M6: Cross-process DB pressure (Starting row with reason = resource_pressure)
		// triggers longest-idle release even when the in-process flag is false.
		let auth1_next = store
			.transact_task(outside, ws, run1.task_id, move |state, now| {
				state.leave(run1, Leave::Yield, now)?;
				state.acquire(
					run1.task_id,
					run1.run_id,
					"worker-a",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		let (p1_new, _) = store
			.attach_pod(outside, auth1_next, "img@sha256:m6", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(
				outside,
				auth1_next,
				p1_new.pod_generation,
				None,
				None,
				false,
			)
			.await
			.unwrap();
		store
			.transact_task(outside, ws, run1.task_id, move |state, now| {
				state.leave(auth1_next, Leave::Yield, now)?;
				state.note_pod_leave(auth1_next, aidash_domain::PodLeave::Idle)
			})
			.await
			.unwrap();
		let auth2_next = store
			.transact_task(outside, ws, run2.task_id, move |state, now| {
				state.leave(run2, Leave::Yield, now)?;
				state.acquire(
					run2.task_id,
					run2.run_id,
					"worker-b",
					ChronoDuration::minutes(5),
					now,
				)
			})
			.await
			.unwrap();
		store
			.attach_pod(outside, auth2_next, "img@sha256:m6", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.note_pod_pressure_for(outside, auth2_next)
			.await
			.unwrap();
		// Clear in-process flag to simulate a separate Worker process writing to Postgres.
		let _ = store.take_pod_pressure();
		let mut server_state = ReleaseState {
			last_observed: Some(Instant::now()),
			..Default::default()
		};
		pass(&store, outside, &mock.runner, grace, &mut server_state)
			.await
			.unwrap();
		let idle_row = store
			.get_execution_pod(outside, ws, run1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(idle_row.state, RunPodState::Releasing);
		assert_eq!(idle_row.reason, PodReason::ResourcePressure);

		// H2-1: Next pass stops and marks the DB-pressure-evicted Pod Gone.
		pass(&store, outside, &mock.runner, grace, &mut server_state)
			.await
			.unwrap();
		let gone_row = store
			.get_execution_pod(outside, ws, run1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone_row.state, RunPodState::Gone);
		assert_eq!(gone_row.reason, PodReason::ResourcePressure);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_a_run_durably_revokes_egress_grants_and_blocks_new_grants() {
	let (_db, store, ws, person) = workspace().await;
	let (_task, auths) = start_runs(&store, ws, person, 1).await;
	let auth = auths[0];

	test_root(async |outside| {
		// `acquire` already issued an active Egress grant for the running generation.
		let initially_active = store
			.read_task(outside, ws, auth.task_id, move |state, _| {
				let task = state.task(auth.task_id)?;
				Ok(task.grants.iter().any(|g| {
					g.run_id == auth.run_id
						&& g.execution_generation == auth.generation
						&& g.revoked_at.is_none()
				}))
			})
			.await
			.unwrap();
		assert!(
			initially_active,
			"acquire must issue an active Egress grant"
		);

		// Pause the Run: Egress grant must be durably revoked in the same transaction
		// while Worker authority (`admit`) remains active for pause settling (H2-5).
		let changed = store
			.transact_task(outside, ws, auth.task_id, move |state, now| {
				state.pause_run(auth.task_id, auth.run_id, person, now)
			})
			.await
			.unwrap();
		assert!(changed);

		let (grants_revoked, worker_admitted, domain_issue_refused, domain_admit_refused) = store
			.read_task(outside, ws, auth.task_id, move |state, now| {
				let task = state.task(auth.task_id)?;
				let run = state.admit(auth, now)?;
				let grant = task
					.grants
					.iter()
					.find(|g| g.run_id == auth.run_id && g.execution_generation == auth.generation)
					.expect("grant for generation");
				let mut unrevoked = grant.clone();
				unrevoked.revoked_at = None;
				Ok((
					grant.revoked_at.is_some(),
					run.paused_at.is_some(),
					aidash_domain::egress::EgressGrant::issue(run, &auth, now).is_err(),
					unrevoked.admit(run, &auth, now).is_err(),
				))
			})
			.await
			.unwrap();
		assert!(grants_revoked, "pause must durably revoke Egress grants");
		assert!(
			worker_admitted,
			"pause must keep Worker checkpoint authority"
		);
		assert!(
			domain_issue_refused,
			"paused Run must refuse new Egress grants"
		);
		assert!(
			domain_admit_refused,
			"paused Run must refuse Egress admission even before revocation check"
		);

		// Verify DB BEFORE INSERT trigger `egress_grants_follow_the_lease` fires 23514
		// (check_violation, before unique index) when inserting a grant for a paused Run.
		let insert_err = store
			.workspace_tx(outside, ws, async move |tx| {
				let now = Utc::now();
				crate::models::EgressGrants {
					workspace_id: ws.get(),
					run_id: auth.run_id.get(),
					execution_generation: auth.generation.get(),
					created_at: crate::database::postgres_timestamp(now),
					revoked_at: None,
				}
				.add(tx)
				.await
			})
			.await
			.unwrap_err();
		assert!(
			insert_err.has_database_code("23514"),
			"DB trigger must fail with 23514 check_violation on paused Run, got {insert_err:?}"
		);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_loop_retires_prior_generations_before_gone_and_upgrades_pod_lost_reason() {
	let (_db, store, ws, person) = workspace().await;
	let mock = MockRunner::start().await;
	let (_task, auths) = start_runs(&store, ws, person, 2).await;
	let (auth1, auth2) = (auths[0], auths[1]);
	let grace = ChronoDuration::seconds(300);

	test_root(async |outside| {
		// H3-2: P1 -> P2 sets retire_through = Some(1). Then Run pauses/releases without
		// ever calling ensure(P2). `pod_gone` MUST refuse while retire_through is set,
		// and `pass()` MUST retire(1) before pods/stop(2) + layer/release -> Gone.
		let (p1, _) = store
			.attach_pod(outside, auth1, "img@sha256:h32", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth1, p1.pod_generation, None, None, false)
			.await
			.unwrap();
		let p2 = store
			.replace_pod(outside, auth1, p1.pod_generation, PodReason::PodLost)
			.await
			.unwrap();
		assert_eq!(p2.pod_generation.get(), 2);
		assert_eq!(p2.retire_through, NonZeroU64::new(1));
		store
			.release_pod(outside, ws, auth1.task_id, auth1.run_id, PodReason::Paused)
			.await
			.unwrap();

		let space1 = aidash_domain::ScratchSpace {
			workspace_id: ws,
			task_id: auth1.task_id,
			run_id: auth1.run_id,
		};
		// Hard invariant: pod_gone refuses while retire_through is still present.
		assert!(
			store
				.pod_gone(
					outside,
					space1,
					p2.pod_generation,
					Some(auth1.generation),
					PodReason::Paused,
					true,
				)
				.await
				.is_err()
		);

		// First pass fails pods/retire(1): must NOT call pods/stop or mark Gone!
		mock.fail_retire_once.store(true, Ordering::SeqCst);
		let mut state = ReleaseState {
			last_observed: Some(Instant::now()),
			..Default::default()
		};
		pass(&store, outside, &mock.runner, grace, &mut state)
			.await
			.unwrap();
		let first_calls: Vec<_> = mock.take_calls().into_iter().map(|(c, _)| c).collect();
		assert_eq!(first_calls, vec!["pods/retire"]);
		let still_pending = store
			.get_execution_pod(outside, ws, auth1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(still_pending.state, RunPodState::Releasing);
		assert_eq!(still_pending.retire_through, NonZeroU64::new(1));

		// Clear backoff and retry: must call pods/retire(1) -> pods/stop(2) -> layer/release -> Gone.
		let mut retry_state = ReleaseState {
			last_observed: Some(Instant::now()),
			..Default::default()
		};
		pass(&store, outside, &mock.runner, grace, &mut retry_state)
			.await
			.unwrap();
		let retry_calls = mock.take_calls();
		let routes: Vec<_> = retry_calls.iter().map(|(c, _)| c.as_str()).collect();
		assert_eq!(routes, vec!["pods/retire", "pods/stop", "layer/release"]);
		assert_eq!(retry_calls[0].1["through_generation"], 1);
		let gone = store
			.get_execution_pod(outside, ws, auth1.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(gone.state, RunPodState::Gone);
		assert_eq!(gone.retire_through, None);

		// M3-3: Releasing(PodLost) upgraded to OutOfMemory when pod_gone observation arrives.
		let (p_oom, _) = store
			.attach_pod(outside, auth2, "img@sha256:m33", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(
				outside,
				auth2,
				p_oom.pod_generation,
				Some("uid-m33".into()),
				Some("node-1".into()),
				false,
			)
			.await
			.unwrap();
		let space2 = aidash_domain::ScratchSpace {
			workspace_id: ws,
			task_id: auth2.task_id,
			run_id: auth2.run_id,
		};
		assert!(
			store
				.release_pod_matching(
					outside,
					space2,
					RunPodState::Running,
					p_oom.pod_generation,
					auth2.generation,
					Some("uid-m33"),
					PodReason::PodLost,
				)
				.await
				.unwrap()
		);
		let before_upgrade = store
			.get_execution_pod(outside, ws, auth2.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(before_upgrade.state, RunPodState::Releasing);
		assert_eq!(before_upgrade.reason, PodReason::PodLost);

		assert!(
			store
				.release_pod_matching(
					outside,
					space2,
					RunPodState::Releasing,
					p_oom.pod_generation,
					auth2.generation,
					Some("uid-m33"),
					PodReason::OutOfMemory,
				)
				.await
				.unwrap()
		);
		let upgraded = store
			.get_execution_pod(outside, ws, auth2.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(upgraded.state, RunPodState::Releasing);
		assert_eq!(upgraded.reason, PodReason::OutOfMemory);

		// M4-1: Concurrent Server A calling pod_gone with stale PodLost MUST preserve
		// the upgraded OutOfMemory reason on BOTH the Gone row AND the final RunActivity!
		assert!(
			store
				.pod_gone(
					outside,
					space2,
					p_oom.pod_generation,
					Some(auth2.generation),
					PodReason::PodLost,
					true,
				)
				.await
				.unwrap()
		);
		let final_gone = store
			.get_execution_pod(outside, ws, auth2.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(final_gone.state, RunPodState::Gone);
		assert_eq!(final_gone.reason, PodReason::OutOfMemory);
		let acts = pod_activities(&store, outside, ws, auth2.run_id).await;
		let last = acts.last().expect("final lost activity");
		assert_eq!(last.status.as_deref(), Some("lost"));
		assert_eq!(last.payload["reason"], "out_of_memory");

		// M5-1: Replacing a Pod with TerminationUnconfirmed starts the new incarnation in
		// Starting(TerminationUnconfirmed). If the new incarnation is lost before attached(),
		// it MUST record PodLost (allowing subsequent OOM upgrade and final `lost` activity)
		// rather than leaking the previous incarnation's TerminationUnconfirmed.
		let (p3, _) = store
			.attach_pod(outside, auth2, "img@sha256:m51", RuntimeKind::Gvisor)
			.await
			.unwrap();
		store
			.pod_attached(outside, auth2, p3.pod_generation, None, None, false)
			.await
			.unwrap();
		let p4 = store
			.replace_pod(
				outside,
				auth2,
				p3.pod_generation,
				PodReason::TerminationUnconfirmed,
			)
			.await
			.unwrap();
		assert_eq!(p4.state, RunPodState::Starting);
		assert_eq!(p4.reason, PodReason::TerminationUnconfirmed);
		store
			.pod_retired(outside, auth2, p4.pod_generation, p3.pod_generation)
			.await
			.unwrap();
		assert!(
			store
				.release_pod_matching(
					outside,
					space2,
					RunPodState::Starting,
					p4.pod_generation,
					auth2.generation,
					None,
					PodReason::PodLost,
				)
				.await
				.unwrap()
		);
		let p4_releasing = store
			.get_execution_pod(outside, ws, auth2.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(p4_releasing.state, RunPodState::Releasing);
		assert_eq!(p4_releasing.reason, PodReason::PodLost);
		assert!(
			store
				.pod_gone(
					outside,
					space2,
					p4.pod_generation,
					Some(auth2.generation),
					PodReason::PodLost,
					true,
				)
				.await
				.unwrap()
		);
		let p4_gone = store
			.get_execution_pod(outside, ws, auth2.run_id)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(p4_gone.state, RunPodState::Gone);
		assert_eq!(p4_gone.reason, PodReason::PodLost);
		let p4_acts = pod_activities(&store, outside, ws, auth2.run_id).await;
		let p4_last = p4_acts.last().expect("p4 final lost activity");
		assert_eq!(p4_last.status.as_deref(), Some("lost"));
		assert_eq!(p4_last.payload["reason"], "pod_lost");
	})
	.await;
}
