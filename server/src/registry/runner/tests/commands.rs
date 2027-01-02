//! Which requests the Runner gets for one Script call, and under whose authority.
use super::*;
use crate::{
	registry::tests::{participant, without_a_runner},
	testing::tenant_of,
};
use aidash_domain::{ids::TaskId, registry::bindings::QualifiedRef};
use app::script_tools::{ScriptAdmission, ScriptCall, ScriptOutcome, ScriptRepository};

/// A Runner that does what it is asked, or refuses each Pod with a code.
struct Front {
	asked: Arc<Mutex<Vec<(String, Value)>>>,
	runner: Runner,
	_front: Fixture,
	_server: MockServiceWorker,
}

impl Front {
	async fn start(refusal: Option<&'static str>) -> Self {
		let asked = Arc::new(Mutex::new(Vec::new()));
		let server = MockServiceWorker::new();
		let seen = asked.clone();
		let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/[a-z]+/[a-z]+$").unwrap();
		server.handle(rest::post(route).respond_with(move |request| {
			let body: Value = request.body_json().unwrap();
			let call = request.url.rsplitn(3, '/').take(2).collect::<Vec<_>>();
			let call = format!("{}/{}", call[1], call[0]);
			seen.lock().unwrap().push((call.clone(), body.clone()));
			let operation = &body["operation_id"];
			let place = &body["placement"]["scratch_space_id"];
			match call.as_str() {
				"pods/ensure" => match refusal {
					Some(code) => {
						let refusal = json!({"code": code, "message": "not now"});
						MockResponse::json(refusal).with_status(409)
					}
					None => MockResponse::json(json!({
						"protocol": "aidash-runner/3",
						"pod": "new",
						"claim": "scratch",
						"pod_uid": "uid-1",
						"node": "node-1",
						"reused": false,
					})),
				},
				"scripts/run" | "scripts/stop" => MockResponse::json(json!({
					"operation_id": operation, "status": "completed", "ok": true,
					"output": {}, "error": null, "termination_confirmed": true,
					"image_digest": format!("sha256:{}", "e".repeat(64)),
				})),
				"commands/result" => MockResponse::json(json!({
					"operation_id": operation, "status": "completed",
					"scratch_space_id": place, "run_id": place,
				})),
				"pods/stop" => MockResponse::json(json!({"stopped": true})),
				"layer/release" => MockResponse::json(json!({"released": true})),
				other => panic!("unexpected {other}"),
			}
		}));
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		Self {
			asked,
			runner,
			_front: front,
			_server: server,
		}
	}

	/// What it was asked since the last time.
	fn asked(&self) -> Vec<(String, Value)> {
		std::mem::take(&mut *self.asked.lock().unwrap())
	}

	fn calls(&self) -> Vec<String> {
		self.asked().into_iter().map(|(call, _)| call).collect()
	}
}

/// A call of a new Script with these effects, which has begun.
async fn begun(
	store: &Store,
	outside: &mut OutsideTx,
	(ws, person): (WorkspaceId, IdentityId),
	caller: ScriptCaller,
	effects: &[&str],
) -> (ScriptCall, ScriptVersion, Uuid) {
	let by = crate::testing::in_tenant(store, outside, ws, |state, _| state.access(person)).await;
	let config = json!({
		"language": "python", "source": "print('{}')", "replay": "unsafe",
		"declared_effects": effects, "input_schema": {}, "output_schema": {},
		"examples": [{"name": "smoke", "input": {}, "expected_output": {}}],
	});
	let version = ScriptVersion {
		tenant_id: by.tenant_id(),
		id: Uuid::now_v7(),
		reference: QualifiedRef {
			id: "probe".into(),
			version: "1.0.0".into(),
		},
		description: String::new(),
		config: serde_json::from_value(config).unwrap(),
		artifacts: vec![],
	};
	store.save(by, &version).await.unwrap();
	let call = ScriptCall {
		workspace_id: ws,
		caller,
		script_tool_id: version.id,
		idempotency_key: "one".into(),
		input: json!({"page": 1}),
	};
	let digest = call.request_sha256().unwrap();
	let ScriptAdmission::Execute { operation_id, .. } =
		store.reserve(&call, &digest).await.unwrap()
	else {
		panic!("a new call has to start");
	};
	let (_, version) = store.version(&call).await.unwrap();
	(call, version, operation_id)
}

const SECONDS: NonZeroU32 = NonZeroU32::new(600).unwrap();

#[rstest]
#[case::for_a_person(false, &[])]
#[case::for_a_run(true, &["records:read"])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_starts_once_in_a_pod_that_only_a_run_keeps(
	#[case] is_run: bool,
	#[case] effects: &[&str],
) {
	let (_db, store, ws, person) = workspace().await;
	let front = Front::start(None).await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let caller = match is_run {
			true => ScriptCaller::Run(auth),
			false => ScriptCaller::Person(person),
		};
		let (call, version, operation_id) =
			begun(&store, outside, (ws, person), caller, effects).await;
		let sandbox = ScriptSandbox {
			runner: front.runner.http.clone(),
			access: Arc::new(Commands {
				store: store.clone(),
				runner: front.runner.clone(),
			}),
			example_seconds: SECONDS,
		};
		let start = ScriptRun {
			operation_id,
			call: &call,
			version: &version,
			seconds: SECONDS,
			resumed: false,
		};
		let receipt = sandbox.start_or_poll(outside, &start).await.unwrap();
		assert_eq!(receipt.operation_id, operation_id);
		assert_eq!(receipt.status, ScriptStatus::Completed);
		let asked = front.asked();
		let calls: Vec<&str> = asked.iter().map(|(call, _)| call.as_str()).collect();
		assert_eq!(calls, ["pods/ensure", "scripts/run"]);
		let place = match is_run {
			true => auth.run_id.get(),
			false => operation_id,
		};
		for (_, body) in &asked {
			assert_eq!(body["placement"]["scratch_space_id"], json!(place));
			assert_eq!(body["placement"]["pod_generation"], 1);
		}
		let run = &asked[1].1;
		assert_eq!(run["operation_id"], json!(operation_id));
		assert_eq!(run["input"], json!({"page": 1}));
		// Only a Script that declares what it reaches gets something to reach it with.
		let credential = run["proxy_credential"].as_str();
		assert_eq!(credential.is_some(), !effects.is_empty());
		assert!(credential.is_none_or(|text| text.starts_with("aidash-script-v1.workspace.")));

		// Another Worker asks how it went. That needs neither a Pod nor a start.
		let poll = ScriptRun {
			resumed: true,
			..start
		};
		let again = sandbox.start_or_poll(outside, &poll).await.unwrap();
		assert_eq!(again, receipt);
		assert_eq!(front.calls(), ["commands/result", "scripts/stop"]);

		discard(&sandbox.runner, outside, &poll).await;
		let given_back: &[&str] = match is_run {
			true => &[],
			false => &["pods/stop", "layer/release"],
		};
		assert_eq!(front.calls(), given_back);
	})
	.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_starts_only_what_was_reserved_and_can_be_stopped_until_it_ended() {
	if !without_a_runner().await {
		return;
	}
	let (_db, store, ws, person) = workspace().await;
	let front = Front::start(None).await;
	test_root(async |outside| {
		let caller = ScriptCaller::Person(person);
		let (call, version, operation_id) = begun(&store, outside, (ws, person), caller, &[]).await;
		let commands = Commands {
			store: store.clone(),
			runner: front.runner.clone(),
		};
		let mut changed = version.clone();
		changed.config.source = "print('other')".into();
		let request = |version, operation_id, resumed| ScriptRun {
			operation_id,
			call: &call,
			version,
			seconds: SECONDS,
			resumed,
		};
		for (what, request) in [
			("resumed", request(&version, operation_id, true)),
			("changed", request(&changed, operation_id, false)),
			("not reserved", request(&version, Uuid::now_v7(), false)),
		] {
			let start = commands.admit(outside, &request, ScriptAction::Start);
			let refused = start.await.err().unwrap();
			assert!(refused.is_forbidden(), "{what}: {refused:?}");
		}
		let request = request(&version, operation_id, false);

		// A retired Script starts no more. What runs already can still be ended.
		let tenant = tenant_of(&store, outside, ws).await;
		let id = version.id.to_string();
		let retire = Request {
			method: "DELETE".into(),
			path: String::new(),
			headers: Default::default(),
			body: Default::default(),
			query: Default::default(),
		};
		let path = ["scripts", id.as_str()];
		crate::registry::tenant(&store, outside, person, tenant, &path, &retire)
			.await
			.unwrap();
		let start = commands.admit(outside, &request, ScriptAction::Start);
		let refused = start.await.err().unwrap();
		assert!(matches!(refused, app::Error::NotFound(_)), "{refused:?}");
		for action in [ScriptAction::Observe, ScriptAction::Stop] {
			let (lease, credential) = commands.admit(outside, &request, action).await.unwrap();
			assert_eq!(lease.pod_id, operation_id);
			assert!(credential.is_none());
		}

		let lost = ScriptOutcome::Unknown("no answer".into());
		store.settle(&call, operation_id, lost).await.unwrap();
		for action in [ScriptAction::Observe, ScriptAction::Stop] {
			let refused = commands.admit(outside, &request, action).await.err();
			assert!(refused.unwrap().is_forbidden(), "{action:?}");
		}
		assert!(front.calls().is_empty());

		// The server itself has no Runner here, and says so instead of losing the call.
		let unavailable = |error: app::Error| matches!(error, app::Error::Unavailable(_));
		let input = json!({});
		let example = ScriptRunner::example(&store, outside, operation_id, &version, &input).await;
		assert!(unavailable(example.unwrap_err()));
		let Err(ScriptFailure::Transport(error)) =
			ScriptRunner::start_or_poll(&store, outside, &request).await
		else {
			panic!("no Runner refused this call");
		};
		assert!(unavailable(error));
		let stop = ScriptRunner::stop(&store, outside, &request).await;
		assert!(unavailable(stop.unwrap_err()));
	})
	.await;
}

#[rstest]
#[case::no_pod_was_before_that_of_a_trial("stale_generation", None)]
#[case::no_pod_was_before_the_first_one("stale_generation", Some(1))]
#[case::for_another_reason("settings_mismatch", Some(400))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_pod_is_not_asked_for_again(
	#[case] code: &'static str,
	#[case] generation: Option<i64>,
) {
	let (_db, store, ws, person) = workspace().await;
	let front = Front::start(Some(code)).await;
	let scope = match generation {
		Some(generation) => {
			let auth = test_root(async |outside| {
				let agent = hire(&store, outside, ws, "writer", "Tidy the files.").await;
				store
					.transact(outside, ws, |state, now| {
						let new = NewTask {
							id: Uuid::new_v4().into(),
							workspace_id: ws,
							requester: person,
							title: "Tidy".into(),
							goal: GoalText::parse("Tidy the files.")?,
							limits: TaskLimits::default(),
							duty_event_id: None,
						};
						let task = state.start_task(new, &[agent], now)?;
						let run = *state.task(task)?.runs.keys().next().unwrap();
						if generation > 1 {
							let row = state.task_mut(task)?.runs.get_mut(&run).unwrap();
							row.execution_generation = (generation - 1).try_into()?;
						}
						state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
					})
					.await
					.unwrap()
			})
			.await;
			SessionScope::Run(auth)
		}
		None => SessionScope::Trial {
			place: TrialPlace::Workspace(ws),
			id: Uuid::from_u128(4),
		},
	};
	let lease = lease(scope);
	let refused = test_root(async |outside| {
		let ensured = front.runner.ensure_pod(&store, outside, &lease, 1).await;
		ensured.err().unwrap()
	})
	.await;
	let refusal = RunnerRefusal::of(&refused).unwrap();
	assert_eq!(refusal.status, 409);
	assert_eq!(refusal.code, ExecutionPodErrorCode::from(code));
	assert_eq!(front.calls(), ["pods/ensure"]);
}

#[rstest]
#[case::nobody_ran(true)]
#[case::its_task_is_gone(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_never_had_a_pod_gives_none_back(#[case] is_known: bool) {
	let (_db, mut store, ws, person) = workspace().await;
	let front = Front::start(None).await;
	store.runner = Some(front.runner.clone());
	test_root(async |outside| {
		let agent = hire(&store, outside, ws, "writer", "Tidy the files.").await;
		let started = store
			.transact(outside, ws, |state, now| {
				let new = NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Tidy".into(),
					goal: GoalText::parse("Tidy the files.")?,
					limits: TaskLimits::default(),
					duty_event_id: None,
				};
				let task = state.start_task(new, &[agent], now)?;
				let run = *state.task(task)?.runs.keys().next().unwrap();
				Ok((task, run))
			})
			.await;
		let (task_id, run_id) = started.unwrap();
		let space = aidash_domain::ScratchSpace {
			workspace_id: ws,
			task_id: match is_known {
				true => task_id,
				false => TaskId::from(Uuid::new_v4()),
			},
			run_id,
		};
		retire_run_pods(&store, outside, space).await;
	})
	.await;
	assert!(front.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn script_observe_and_stop_stay_pinned_to_starting_pod_generation_after_replacement() {
	let (_db, store, ws, person) = workspace().await;
	let front = Front::start(None).await;
	test_root(async |outside| {
		let auth = participant(&store, outside, ws, person, "alpha", Default::default()).await;
		let (call, version, operation_id) =
			begun(&store, outside, (ws, person), ScriptCaller::Run(auth), &[]).await;
		let commands = Commands {
			store: store.clone(),
			runner: front.runner.clone(),
		};
		let request = ScriptRun {
			operation_id,
			call: &call,
			version: &version,
			seconds: SECONDS,
			resumed: false,
		};
		// Start pins pod_generation = 1 in script_calls.logs.
		let (start_lease, _) = commands
			.admit(outside, &request, ScriptAction::Start)
			.await
			.unwrap();
		assert_eq!(start_lease.pod_generation.get(), 1);

		// Replace the Run's execution_pod row so live pod_generation advances to 2.
		store
			.replace_pod(outside, auth, NonZeroU64::MIN, PodReason::PodLost)
			.await
			.unwrap();
		assert_eq!(
			store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap()
				.pod_generation
				.get(),
			2
		);

		// M5: Observe and Stop must still target pod_generation = 1, not the replacement 2.
		for action in [ScriptAction::Observe, ScriptAction::Stop] {
			let (lease, _) = commands.admit(outside, &request, action).await.unwrap();
			assert_eq!(lease.pod_generation.get(), 1, "{action:?}");
		}
	})
	.await;
}
