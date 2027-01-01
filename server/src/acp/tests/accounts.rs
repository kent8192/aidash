//! The account that a person has with a harness: what their Runs do with it, and what is left of a
//! sign-in that brings none.
use super::{turns::Scripted, *};
use crate::{
	http::{Reply, Request},
	registry::tests::without_a_runner,
};

const HARNESS: &str = "claude_code";
const PROFILE: &str = "archives/profile";
const LISTENER: &str = "http://localhost:35475/callback";

/// The person of a Personal Tenant and its first Workspace.
struct Owner {
	store: Store,
	person: IdentityId,
	tenant: TenantId,
	ws: WorkspaceId,
}

impl Owner {
	async fn of(store: &Store, person: IdentityId) -> Self {
		let (tenant, workspace) = test_root(async |outside| {
			app::tenants::first_login(outside, store, person, Utc::now())
				.await
				.unwrap()
		})
		.await;
		Self {
			store: store.clone(),
			person,
			tenant: tenant.id,
			ws: workspace.id,
		}
	}

	fn ask(
		&self,
		method: &'static str,
		tail: &[&'static str],
		body: Value,
	) -> JoinHandle<crate::Result<Reply>> {
		let (store, person, tenant) = (self.store.clone(), self.person, self.tenant);
		let tail = tail.to_vec();
		let request = Request {
			method: method.into(),
			path: String::new(),
			headers: Default::default(),
			body: body.to_string().into(),
			query: Default::default(),
		};
		tokio::spawn(async move {
			test_root(async |outside| {
				profiles::handle(&store, outside, person, tenant, &tail, &request).await
			})
			.await
		})
	}

	fn begin(&self) -> JoinHandle<crate::Result<Reply>> {
		self.ask("POST", &[HARNESS, "sign-in"], json!({}))
	}

	/// The person brings the address that the vendor's page sent their browser to.
	fn bring(&self) -> JoinHandle<crate::Result<Reply>> {
		let address = format!("{LISTENER}?code=c&state=once");
		let body = json!({"callback_url": address});
		self.ask("POST", &[HARNESS, "callback"], body)
	}

	async fn forget(&self) {
		let (status, _) = told(self.ask("DELETE", &[HARNESS], Value::Null)).await;
		assert_eq!(status, StatusCode::NO_CONTENT);
	}

	/// The state of the account and which login it has.
	async fn account(&self) -> Value {
		let (status, accounts) = told(self.ask("GET", &[], Value::Null)).await;
		assert_eq!(status, StatusCode::OK);
		json!([accounts[0]["state"], accounts[0]["credential_generation"]])
	}

	/// Sign in until the vendor's page is there. Returns also what the person sees.
	async fn reach(&self, runner: &FakeRunner, seen: &[OperationId]) -> (Pod, Value) {
		let begun = self.begin();
		let pod = runner.next(&self.store, seen).await;
		let page = reqwest::Url::parse_with_params(
			"https://claude.com/cai/oauth/authorize",
			[
				("response_type", "code"),
				("redirect_uri", LISTENER),
				("state", "once"),
			],
		)
		.unwrap();
		let challenge = json!({
			"flow": "loopback_redirect", "harness": HARNESS, "authorization_url": page.as_str(),
			"callback_host": "localhost", "callback_port": 35475, "callback_path": "/callback",
		});
		let (status, answer) = pod.post("auth/challenge", challenge).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
		let (status, shown) = told(begun).await;
		assert_eq!(status, StatusCode::OK, "{shown}");
		(pod, shown)
	}

	/// The account has `login` from now on.
	async fn sign_in(
		&self,
		runner: &FakeRunner,
		seen: &[OperationId],
		login: &'static str,
	) -> OperationId {
		let (pod, _) = self.reach(runner, seen).await;
		pod.put(PROFILE, login).await;
		let done = json!({"reply": {"status": "authenticated"}, "write_back_failed": []});
		let (status, answer) = pod.post("complete", done).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
		pod.operation
	}

	/// A Task for Claude Code, which the account of the person pays for.
	async fn visited(&self) -> TaskId {
		let (ws, person) = (self.ws, self.person);
		test_root(async |outside| {
			let agent = in_tenant(&self.store, outside, ws, |state, now| {
				let agent = NewSpecialist {
					agent: AgentRef {
						agent_id: "visitor".into(),
						agent_version: "1.0.0".into(),
					},
					name: "Visitor".into(),
					instructions: "Compare the editions.".into(),
					engine: AgentEngine::ExternalAcp {
						harness: Harness::ClaudeCode,
						model: None,
						connection_id: None,
					},
					uses: Default::default(),
				};
				state.register_agent(person, agent, now)
			})
			.await;
			let new = NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: person,
				title: "Compare".into(),
				goal: GoalText::parse("List the differences").unwrap(),
				limits: TaskLimits {
					initial_participants: 1,
					..Default::default()
				},
				duty_event_id: None,
			};
			self.store
				.transact(outside, ws, move |state, now| {
					state.start_task(new, &[agent], now)
				})
				.await
				.unwrap()
		})
		.await
	}
}

/// What the person's browser gets.
async fn told(asked: JoinHandle<crate::Result<Reply>>) -> (StatusCode, Value) {
	match asked.await.unwrap() {
		Ok(reply) => (
			reply.status,
			serde_json::from_slice(&reply.body).unwrap_or_default(),
		),
		Err(error) => {
			let refusal = error.http_response();
			(
				refusal.status,
				serde_json::from_slice(&refusal.body).unwrap(),
			)
		}
	}
}

/// Try to send a login.
async fn give(pod: &Pod, login: &'static str) -> (StatusCode, String) {
	let (status, answer) = pod.send("PUT", PROFILE, &pod.token, login).await;
	(status, String::from_utf8(answer.to_vec()).unwrap())
}

/// Wait until the Pod can read what the person brought.
async fn is_answered(pod: &Pod) {
	tokio::time::timeout(PATIENCE, async {
		loop {
			let (status, told) = pod.get("auth/callback").await;
			assert_eq!(status, StatusCode::OK);
			let told: Value = serde_json::from_slice(&told).unwrap();
			if !told["callback_url"].is_null() {
				return;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the address from the person");
}

/// The job of `pod` broke off without a word.
fn fail(runner: &FakeRunner, pod: &Pod) {
	let mut jobs = runner.jobs.lock().unwrap();
	jobs.get_mut(&pod.operation.get()).unwrap().1 = "failed";
}

/// The vendor did not take the login that the turn had.
fn signed_out() -> Value {
	json!({
		"reply": {
			"status": "failed", "reason": "authentication_required", "prompt_queued": false,
		},
		"write_back_failed": [],
	})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_renews_the_login_and_its_run_waits_once_the_vendor_refuses_it() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first = owner.sign_in(&runner, &[], "the login").await;
	assert_eq!(owner.account().await, json!(["active", 2]));
	owner.visited().await;

	let worker = work(&store, owner.ws);
	let turn = runner.next(&store, &[first]).await;
	assert!(turn.job.job.gateway.is_none());
	let manifest = turn.manifest().await;
	assert_eq!(manifest["gateway"], Value::Null);
	assert_eq!(manifest["profile_archive_url"], PROFILE);
	assert_eq!(manifest["profile_writable"], true);
	// It cannot give back what it was not lent.
	let (status, _) = give(&turn, "of somebody else").await;
	assert_eq!(status, StatusCode::CONFLICT);

	let has = async |login: &'static str| {
		assert_eq!(
			turn.get(PROFILE).await,
			(StatusCode::OK, Bytes::from_static(login.as_bytes()))
		);
	};
	has("the login").await;
	// The answer to the first one may get lost.
	turn.put(PROFILE, "a renewed login").await;
	turn.put(PROFILE, "a renewed login").await;
	has("a renewed login").await;
	assert_eq!(owner.account().await, json!(["active", 4]));

	let (status, answer) = turn.post("complete", signed_out()).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
	assert_eq!(owner.account().await, json!(["needs_reconnection", 4]));
	let (status, answer) = give(&turn, "a login that nobody takes").await;
	assert_eq!(status, StatusCode::CONFLICT);
	assert!(answer.contains("PROFILE_GENERATION_STALE"), "{answer}");
	runner.end(&turn);
	let (auth, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::WaitingForOperation);
	// Nobody tries the refused login again.
	let idle = work(&store, owner.ws).await.unwrap().unwrap();
	assert_eq!(idle, None);

	// The person signs in again, and the Run goes on.
	let seen = [first, turn.operation];
	let second = owner.sign_in(&runner, &seen, "a new login").await;
	assert_eq!(owner.account().await, json!(["active", 5]));
	let worker = work(&store, owner.ws);
	let seen = [first, turn.operation, second];
	let next = runner.next(&store, &seen).await;
	assert_eq!(
		next.get(PROFILE).await,
		(StatusCode::OK, Bytes::from("a new login"))
	);
	next.stop().await;
	runner.end(&next);
	let (again, phase) = finished(worker).await;
	assert_eq!((again.run_id, phase), (auth.run_id, RunPhase::Retired));
}

/// What a turn says about a login that is not the account's any more changes nothing.
#[rstest]
#[case::signed_in_again(true, json!(["active", 3]))]
#[case::forgotten(false, json!(["revoked", 3]))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_does_not_touch_the_login_that_took_the_place_of_its_own(
	#[case] is_replaced: bool,
	#[case] account: Value,
) {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first = owner.sign_in(&runner, &[], "the login").await;
	owner.visited().await;
	let worker = work(&store, owner.ws);
	let turn = runner.next(&store, &[first]).await;
	assert_eq!(turn.get(PROFILE).await.0, StatusCode::OK);

	if is_replaced {
		let seen = [first, turn.operation];
		owner.sign_in(&runner, &seen, "a new login").await;
	} else {
		owner.forget().await;
		// There is none to lend.
		assert_eq!(turn.get(PROFILE).await.0, StatusCode::NO_CONTENT);
	}
	let (status, answer) = give(&turn, "a renewed login").await;
	assert_eq!(status, StatusCode::CONFLICT);
	assert!(answer.contains("PROFILE_GENERATION_STALE"), "{answer}");
	let (status, answer) = turn.post("complete", signed_out()).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
	assert_eq!(owner.account().await, account);

	runner.end(&turn);
	let (_, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::WaitingForOperation);
}

#[rstest]
#[case::vendor_refused(json!({"reply": {"status": "failed"}}), true)]
#[case::files_got_lost(
	json!({"reply": {"status": "authenticated"}, "write_back_failed": ["profile"]}),
	true
)]
#[case::no_files(json!({"reply": {"status": "authenticated"}, "write_back_failed": []}), false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_that_brings_no_login_leaves_no_account_and_can_begin_again(
	#[case] completion: Value,
	#[case] has_files: bool,
) {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let (pod, _) = owner.reach(&runner, &[]).await;
	let brought = owner.bring();
	is_answered(&pod).await;
	if has_files {
		pod.put(PROFILE, "half a login").await;
	}
	let (status, answer) = pod.post("complete", completion).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");

	let (status, answer) = told(brought).await;
	assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
	let answer = answer["error"].as_str().unwrap();
	assert!(answer.contains("did not succeed"), "{answer}");
	assert_eq!(owner.account().await, json!(["pending", 1]));
	// The Pod of an attempt that is over can add nothing to the account.
	assert_eq!(pod.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert_eq!(give(&pod, "a late login").await.0, StatusCode::FORBIDDEN);
	assert_eq!(told(owner.bring()).await.0, StatusCode::CONFLICT);

	owner.sign_in(&runner, &[pod.operation], "the login").await;
	assert_eq!(owner.account().await, json!(["active", 2]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_goes_on_as_long_as_its_job_runs_and_begins_anew_after_that() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	for (method, tail) in [
		("POST", &["gemini", "sign-in"][..]),
		("PATCH", &[HARNESS][..]),
		// Nobody has begun to sign in.
		("DELETE", &[HARNESS][..]),
	] {
		let (status, _) = told(owner.ask(method, tail, json!({}))).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{method} {tail:?}");
	}
	assert_eq!(told(owner.bring()).await.0, StatusCode::NOT_FOUND);

	let (first, shown) = owner.reach(&runner, &[]).await;
	// The person lost the page and asks for it again.
	assert_eq!(told(owner.begin()).await, (StatusCode::OK, shown));
	assert_eq!(runner.jobs.lock().unwrap().len(), 1);
	assert_eq!(first.get("unknown").await.0, StatusCode::NOT_FOUND);

	fail(&runner, &first);
	let begun = owner.begin();
	let second = runner.next(&store, &[first.operation]).await;
	assert_eq!(first.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert_eq!(second.get("manifest").await.0, StatusCode::OK);
	let (status, answer) = told(owner.bring()).await;
	assert_eq!(status, StatusCode::CONFLICT);
	let answer = answer["error"].as_str().unwrap();
	assert!(answer.contains("not reached the vendor's page"), "{answer}");

	// This one breaks off before there is a page to show.
	fail(&runner, &second);
	assert_eq!(told(begun).await.0, StatusCode::UNPROCESSABLE_ENTITY);
	assert_eq!(told(owner.bring()).await.0, StatusCode::CONFLICT);
	assert_eq!(owner.account().await, json!(["pending", 1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whoever_removes_the_account_ends_the_sign_in_that_is_open() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let (pod, _) = owner.reach(&runner, &[]).await;
	pod.put(PROFILE, "half a login").await;
	let brought = owner.bring();
	is_answered(&pod).await;

	owner.forget().await;
	let status = runner.jobs.lock().unwrap()[&pod.operation.get()].1;
	assert_eq!(status, "cancelled");
	assert_eq!(told(brought).await.0, StatusCode::UNPROCESSABLE_ENTITY);
	assert_eq!(pod.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert_eq!(give(&pod, "the login").await.0, StatusCode::FORBIDDEN);
	assert_eq!(owner.account().await, json!(["revoked", 2]));
}

#[rstest::rstest]
#[case(422, StatusCode::BAD_GATEWAY)]
#[case(503, StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_that_the_runner_does_not_take_is_over_at_once(
	#[case] refusal: u16,
	#[case] expected: StatusCode,
) {
	let (_db, mut store, _, person) = workspace().await;
	let scripted = Scripted::start(match refusal {
		503 => |_, _| {
			(
				503,
				json!({"code":"pod_unavailable","message":"runner detail"}),
			)
		},
		_ => |_, _| {
			(
				422,
				json!({"code":"invalid_request","message":"runner detail"}),
			)
		},
	})
	.await;
	store.runner = Some(scripted.runner.clone());
	let owner = Owner::of(&store, person).await;
	let (status, answer) = told(owner.begin()).await;
	assert_eq!(status, expected, "{answer}");
	assert!(!answer.to_string().contains("runner detail"));
	assert_eq!(scripted.steps(), ["submit"]);
	// Nothing waits for a page that never comes.
	let (status, answer) = told(owner.bring()).await;
	assert_eq!(status, StatusCode::CONFLICT);
	let answer = answer["error"].as_str().unwrap();
	assert!(answer.contains("The sign-in is over"), "{answer}");
}

/// The profile that the test runs with names no Runner, as in a Deployment without one.
#[tokio::test]
async fn a_deployment_without_a_runner_names_the_setting_that_is_missing() {
	if !without_a_runner().await {
		return;
	}
	let (_db, store, _, person) = workspace().await;
	let owner = Owner::of(&store, person).await;
	let (status, answer) = told(owner.begin()).await;
	assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
	let answer = answer["error"].as_str().unwrap();
	assert!(answer.contains("AIDASH_CAPABILITY_PROFILE"), "{answer}");
}
