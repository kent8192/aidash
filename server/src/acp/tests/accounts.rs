//! OAuth broker isolation, renewal coalescing, single-use refresh handling, and adapter version
//! checks for External Agent personal accounts (ADR 0295 OA1–OA9).
use super::{turns::Scripted, *};
use crate::{
	http::{Reply, Request},
	models::{CredentialStoreResources, ExternalAgentProfiles},
	registry::tests::without_a_runner,
};
use aidash_application::ports::TenantRepository as _;
use aidash_capability::workspace_secret::Attach;
use aidash_domain::{
	ForbiddenReason, RunWaitDetail,
	external_agent::GATEWAY_HEADER,
	plan_connections::{PlanConnection, Scope as PlanScope, State as PlanState},
	provider_credentials::Provider,
};
use aidash_runner_protocol::job::{Call, HARNESS_NOT_ISOLATED_CODE, OAuthRefreshGrant};
use app::plan_connections::Repository as _;
use secrecy::ExposeSecret;

const HARNESS: &str = "claude_code";
const CREDENTIAL: &str = "auth/credential";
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
		let pod = runner.next_auth(&self.store, seen).await;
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

	/// Sign in with specific tokens and expiry.
	async fn sign_in_with(
		&self,
		runner: &FakeRunner,
		seen: &[OperationId],
		access_token: &str,
		refresh_token: &str,
		expires_at: DateTime<Utc>,
	) -> OperationId {
		let (pod, _) = self.reach(runner, seen).await;
		upload_credential(&pod, access_token, refresh_token, expires_at).await;
		let done = json!({"reply": {"status": "authenticated"}, "write_back_failed": []});
		let (status, answer) = pod.post("complete", done).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
		runner.end(&pod);
		pod.operation
	}

	/// Sign in with a fresh 4-hour access token.
	async fn sign_in(
		&self,
		runner: &FakeRunner,
		seen: &[OperationId],
		access_token: &str,
	) -> OperationId {
		self.sign_in_with(
			runner,
			seen,
			access_token,
			&format!("refresh-{access_token}"),
			Utc::now() + chrono::Duration::hours(4),
		)
		.await
	}

	/// A Task for an External Agent paid by personal subscription (`connection_id: None`).
	async fn visited_harness(&self, harness: Harness) -> TaskId {
		let (ws, person) = (self.ws, self.person);
		test_root(async |outside| {
			let agent = in_tenant(&self.store, outside, ws, |state, now| {
				let agent = NewSpecialist {
					agent: AgentRef {
						agent_id: format!("visitor-{}", harness.as_str()),
						agent_version: "1.0.0".into(),
					},
					name: "Visitor".into(),
					instructions: "Compare the editions.".into(),
					engine: AgentEngine::ExternalAcp {
						harness,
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

	async fn visited(&self) -> TaskId {
		self.visited_harness(Harness::ClaudeCode).await
	}
}

async fn upload_credential(
	pod: &Pod,
	access_token: &str,
	refresh_token: &str,
	expires_at: DateTime<Utc>,
) {
	let payload = json!({
		"access_token": access_token,
		"refresh_token": refresh_token,
		"expires_at_ms": expires_at.timestamp_millis(),
		"scopes": ["user:inference"],
		"account_label": "owner@example.test",
	})
	.to_string();
	pod.put(CREDENTIAL, payload).await;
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

/// Try to upload a credential to an auth job.
async fn give_credential(pod: &Pod, access_token: &str) -> (StatusCode, String) {
	let payload = json!({
		"access_token": access_token,
		"refresh_token": "refresh",
		"expires_at_ms": (Utc::now() + chrono::Duration::hours(4)).timestamp_millis(),
		"scopes": ["user:inference"],
	})
	.to_string();
	let (status, answer) = pod.send("PUT", CREDENTIAL, &pod.token, payload).await;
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

/// The auth job of `pod` broke off without a word.
fn fail_auth(runner: &FakeRunner, pod: &Pod) {
	let mut jobs = runner.jobs.lock().unwrap();
	jobs.get_mut(&pod.operation.get()).unwrap().1 = "failed";
}

/// The vendor refused the subscription bearer behind the gateway.
fn rejected(reason: &str) -> Value {
	json!({
		"reply": {
			"status": "failed", "reason": reason, "prompt_queued": false,
		},
		"write_back_failed": [],
	})
}

/// Canary test (OA1, OA3, OA6, OA9): OAuth tokens never appear in `AcpStart`, manifest, or any
/// turn control route; `jobs/{op}/archives/profile` is 404; model requests go through the Egress
/// gateway with `Attach::Bearer`, `is_subscription = true`, and `Payment::Included`; a refused
/// token (`api_key_rejected`) marks `needs_reconnection` and parks the Run with `AccountSignIn`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_turn_never_exposes_oauth_tokens_and_pays_through_gateway() {
	const CANARY_ACCESS: &str = "CANARY_CLAUDE_ACCESS_TOKEN_9911";
	const CANARY_REFRESH: &str = "CANARY_CLAUDE_REFRESH_TOKEN_8822";

	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first = owner
		.sign_in_with(
			&runner,
			&[],
			CANARY_ACCESS,
			CANARY_REFRESH,
			Utc::now() + chrono::Duration::hours(4),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 2]));
	let task = owner.visited().await;

	let worker = work(&store, owner.ws);
	let turn = runner.next_turn(&store, &[]).await;
	let start_json = serde_json::to_string(turn.start_payload()).unwrap();
	let manifest = turn.manifest().await;
	let manifest_json = manifest.to_string();
	let (session_status, session_bytes) = turn.get("archives/session").await;
	assert_eq!(session_status, StatusCode::NO_CONTENT);
	for canary in [CANARY_ACCESS, CANARY_REFRESH] {
		assert!(
			!start_json.contains(canary),
			"AcpStart leaked canary: {start_json}"
		);
		assert!(
			!manifest_json.contains(canary),
			"manifest leaked canary: {manifest_json}"
		);
		assert!(
			!String::from_utf8_lossy(&session_bytes).contains(canary),
			"session leaked canary"
		);
	}
	assert!(manifest.get("profile_archive_url").is_none());
	assert!(manifest.get("profile_writable").is_none());
	assert_eq!(
		turn.get("archives/profile").await.0,
		StatusCode::NOT_FOUND,
		"GET jobs/archives/profile must be removed"
	);
	assert_eq!(
		turn.send("PUT", "archives/profile", &turn.token, "evil")
			.await
			.0,
		StatusCode::NOT_FOUND,
		"PUT jobs/archives/profile must be removed"
	);
	assert_eq!(
		turn.get("auth/refresh").await.0,
		StatusCode::NOT_FOUND,
		"turn pods must never see auth/refresh"
	);
	assert_eq!(
		turn.send("PUT", "auth/credential", &turn.token, "{}")
			.await
			.0,
		StatusCode::NOT_FOUND,
		"turn pods must never upload credentials"
	);

	// The gateway resolves the server-held Bearer token and reserves Payment::Included.
	let token = turn.gateway().headers[GATEWAY_HEADER].clone();
	assert_eq!(manifest["gateway"]["headers"][GATEWAY_HEADER], token);
	let attempt = AttemptId::from(Uuid::new_v4());
	let admitted = gateway::local(store.clone())
		.admit_external_agent_gateway(
			turn.operation,
			ModelApi::Anthropic,
			&token,
			ModelCall::Inference(attempt),
		)
		.await
		.unwrap();
	assert!(admitted.is_subscription);
	assert_eq!(admitted.attach, Attach::Bearer);
	assert!(admitted.route.is_none());
	assert_eq!(
		admitted
			.credential
			.as_ref()
			.map(ExposeSecret::expose_secret),
		Some(CANARY_ACCESS)
	);
	let written = state(&store, owner.ws, move |state, _| {
		let row = &state.reservations[&attempt];
		Ok((row.payment, row.charge()))
	})
	.await;
	assert_eq!(written, (Payment::Included, Charge::Pending));
	gateway::local(store.clone())
		.settle_external_agent_gateway(
			turn.operation,
			&admitted.authority,
			attempt,
			&UsageOutcome::Completed(ReportedUsage {
				input_tokens: Some(400),
				output_tokens: Some(25),
				..Default::default()
			}),
		)
		.await
		.unwrap();

	// Under the gateway, an expired/revoked subscription token surfaces as `api_key_rejected`.
	let (status, answer) = turn.post("complete", rejected("api_key_rejected")).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
	assert_eq!(owner.account().await, json!(["needs_reconnection", 2]));
	runner.end(&turn);
	let (auth, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::WaitingForOperation);
	let detail = state(&store, owner.ws, move |state, now| {
		Ok(state.wait_details(task, now)?.get(&auth.run_id).copied())
	})
	.await;
	assert_eq!(detail, Some(RunWaitDetail::AccountSignIn));
	// Nobody tries the refused login again.
	let idle = work(&store, owner.ws).await.unwrap().unwrap();
	assert_eq!(idle, None);

	// The person signs in again, and the Run goes on with the fresh token.
	let second = owner
		.sign_in(&runner, &[first], "CANARY_CLAUDE_ACCESS_TOKEN_2")
		.await;
	assert_eq!(owner.account().await, json!(["active", 3]));
	let worker = work(&store, owner.ws);
	let next = runner.next_turn(&store, &[turn.operation]).await;
	let next_token = next.gateway().headers[GATEWAY_HEADER].clone();
	let admitted_next = gateway::local(store.clone())
		.admit_external_agent_gateway(
			next.operation,
			ModelApi::Anthropic,
			&next_token,
			ModelCall::Lookup,
		)
		.await
		.unwrap();
	assert_eq!(
		admitted_next
			.credential
			.as_ref()
			.map(ExposeSecret::expose_secret),
		Some("CANARY_CLAUDE_ACCESS_TOKEN_2")
	);
	next.stop().await;
	runner.end(&next);
	let (again, phase) = finished(worker).await;
	assert_eq!((again.run_id, phase), (auth.run_id, RunPhase::Retired));
	let _ = second;
}

/// What an older turn reports about a refused login never touches a newer sign-in or revocation.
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
	let first = owner.sign_in(&runner, &[], "old-access").await;
	owner.visited().await;
	let worker = work(&store, owner.ws);
	let turn = runner.next_turn(&store, &[]).await;

	if is_replaced {
		owner.sign_in(&runner, &[first], "new-access").await;
	} else {
		owner.forget().await;
	}
	let (status, answer) = turn.post("complete", rejected("api_key_rejected")).await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
	assert_eq!(owner.account().await, account);

	runner.end(&turn);
	let (_, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::WaitingForOperation);
}

/// Two concurrent turns near expiry coalesce into one `Call::Renew {}` auth job, and
/// `GET auth/refresh` hands out the single-use refresh token at most once (`OA6`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_concurrent_turns_near_expiry_coalesce_into_one_renewal_and_refresh_is_single_use() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let sign_in_op = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-access",
			"single-use-refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	let (s1, s2, t) = (store.clone(), store.clone(), owner.tenant);
	let caller_a = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let caller_b = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s2, outside, t, Harness::ClaudeCode).await
		})
		.await
	});

	let renew = runner.next_auth(&store, &[sign_in_op]).await;
	assert_eq!(renew.manifest().await["request"]["operation"], "renew");
	assert!(
		matches!(
			&renew.kind,
			PodKind::Auth(job) if matches!(job.job.request, Call::Renew {})
		),
		"renewal job must submit Call::Renew"
	);
	// Give the second caller time to join; still only one renewal job submitted.
	tokio::time::sleep(Duration::from_millis(150)).await;
	assert_eq!(
		runner.jobs.lock().unwrap().len(),
		2,
		"one sign-in + one coalesced renewal job"
	);

	let (status, body) = renew.get("auth/refresh").await;
	assert_eq!(status, StatusCode::OK, "{body:?}");
	let grant: OAuthRefreshGrant = serde_json::from_slice(&body).unwrap();
	assert_eq!(grant.refresh_token, "single-use-refresh-1");
	assert_eq!(grant.scopes, vec!["user:inference"]);
	// Second read of the single-use refresh token is refused.
	let (second_status, _) = renew.get("auth/refresh").await;
	assert_eq!(second_status, StatusCode::CONFLICT);

	upload_credential(
		&renew,
		"renewed-access-2",
		"single-use-refresh-2",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	let done = json!({"reply": {"status": "renewed"}, "write_back_failed": []});
	assert_eq!(renew.post("complete", done).await.0, StatusCode::NO_CONTENT);
	runner.end(&renew);

	caller_a.await.unwrap().unwrap();
	caller_b.await.unwrap().unwrap();
	assert_eq!(owner.account().await, json!(["active", 3]));
	let (token, generation) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant).await
	})
	.await
	.unwrap();
	assert_eq!(token.expose_secret(), "renewed-access-2");
	assert_eq!(generation, 3);
}

/// A lost renewal after `GET auth/refresh` (`was_taken = true`) NEVER reuses the spent refresh
/// token: it serves the old unexpired access token until expiry, then moves to `needs_reconnection`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_renewal_with_taken_refresh_never_reuses_token_and_serves_old_access_until_expiry() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let sign_in_op = owner
		.sign_in_with(
			&runner,
			&[],
			"still-valid-access",
			"spent-refresh",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	let (s1, t) = (store.clone(), owner.tenant);
	let ready = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let renew = runner.next_auth(&store, &[sign_in_op]).await;
	assert_eq!(renew.get("auth/refresh").await.0, StatusCode::OK);
	// Renewal Pod dies without uploading a new credential.
	fail_auth(&runner, &renew);

	// The old access token is still valid, so the turn proceeds without re-sending the spent token.
	ready.await.unwrap().unwrap();
	assert_eq!(runner.jobs.lock().unwrap().len(), 2);
	assert_eq!(owner.account().await, json!(["active", 2]));

	// Calling `ready()` again while unexpired still refuses to spawn a second renewal.
	test_root(async |outside| {
		crate::acp::accounts::ready(&store, outside, owner.tenant, Harness::ClaudeCode).await
	})
	.await
	.unwrap();
	assert_eq!(runner.jobs.lock().unwrap().len(), 2);

	// Once the old access token expires, `ready()` transitions to `needs_reconnection` without
	// ever re-issuing the spent refresh token.
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.access_expires_at = Some(Utc::now() - chrono::Duration::minutes(1));
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;
	let err = test_root(async |outside| {
		crate::acp::accounts::ready(&store, outside, owner.tenant, Harness::ClaudeCode).await
	})
	.await
	.unwrap_err();
	assert!(matches!(err, app::Error::ProviderUnbound { .. }), "{err:?}");
	assert_eq!(runner.jobs.lock().unwrap().len(), 2);
	assert_eq!(owner.account().await, json!(["needs_reconnection", 2]));
}

/// Missing or unverified `x-aidash-acp-adapter` headers return `409 HARNESS_NOT_ISOLATED`
/// before any gateway token is issued (`OA7`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_or_mismatched_acp_adapter_header_returns_409_harness_not_isolated() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let turn = runner.next_turn(&store, &[]).await;

	for bad in [
		None,
		Some(""),
		Some("claude_code@0.0.1"),
		Some("codex@2.13.0"),
	] {
		let (status, body) = turn.manifest_with_adapter(bad).await;
		assert_eq!(status, StatusCode::CONFLICT, "{bad:?}: {body}");
		assert_eq!(body["code"], HARNESS_NOT_ISOLATED_CODE);
		assert!(body.get("gateway").is_none());
	}
	let valid = turn.adapter_header();
	let (status, body) = turn.manifest_with_adapter(Some(&valid)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body["gateway"]["base_url"].is_string());

	state(&store, ws, move |state, now| {
		state.stop_task(task, person, now)
	})
	.await;
	turn.stop().await;
	runner.end(&turn);
	tokio::time::timeout(PATIENCE, worker)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap();
}

/// Antigravity personal subscription is refused at registration (`CredentialsNotIsolated`), while
/// Codex personal subscription routes through the person's ChatGPT Plan Connection (`OA3`, `OA5`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_subscription_is_refused_and_codex_uses_chatgpt_plan_gateway() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;

	// Antigravity without a Connection is refused when external-agent delegated sandbox is off.
	store.runner = Some(Runner::without_external_agents());
	let err = test_root(async |outside| {
		store
			.transact_tenant(outside, owner.tenant, |state, now| {
				state.register_agent(
					person,
					NewSpecialist {
						agent: AgentRef {
							agent_id: "agy-sub".into(),
							agent_version: "1.0.0".into(),
						},
						name: "Agy".into(),
						instructions: "Check.".into(),
						engine: AgentEngine::ExternalAcp {
							harness: Harness::Antigravity,
							model: None,
							connection_id: None,
						},
						uses: Default::default(),
					},
					now,
				)
			})
			.await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(
			err,
			app::Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)
		),
		"{err:?}"
	);
	store.runner = Some(runner.runner.clone());

	// Connect an active ChatGPT Plan Connection for `owner`, then run a Codex subscription turn.
	const PLAN_BEARER: &str = "CANARY_CHATGPT_PLAN_BEARER_7733";
	test_root(async |outside| {
		let tenant = store
			.tenant_tx(outside, owner.tenant, async |tx| {
				crate::store::tenants::read_tenant(tx, owner.tenant).await
			})
			.await
			.unwrap();
		let scope = PlanScope::of(&tenant, person).unwrap();
		let now = Utc::now();
		let connection_id = Uuid::now_v7();
		let resource = format!("aidash-store/plan-connections/{connection_id}");
		let version = format!("{resource}/versions/1");
		let payload = json!({
			"access_token": PLAN_BEARER,
			"refresh_token": "CANARY_CHATGPT_REFRESH_7744",
		})
		.to_string();
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let secret = CredentialStoreResources {
					tenant_id: owner.tenant.get(),
					resource: resource.clone(),
					current_version: Some(1),
					pinned_version: Some(1),
					secret_id: None,
					name: None,
					hosts: None,
					fingerprint: None,
					last4: None,
					revision: 1,
					created_at: now,
					updated_at: now,
					retired_at: None,
				};
				secret.add(tx).await?;
				let sealed = crate::identity::crypto::seal(
					&store,
					owner.tenant,
					&resource,
					1,
					&secrecy::SecretString::from(payload),
				)?;
				sealed.add(tx).await
			})
			.await
			.unwrap();
		let registered = PlanConnection {
			id: connection_id,
			tenant_id: owner.tenant,
			owner_identity_id: person,
			provider: Provider::Chatgpt,
			client_id: "client-1".into(),
			account: "chatgpt-sub-1".into(),
			secret_resource: resource,
			pinned_version: None,
			state: PlanState::NeedsReconnection,
			access_expires_at: now,
			earliest_refresh_at: None,
			refresh_expires_at: now,
			connected_at: now,
			refreshed_at: None,
			revision: 1,
		};
		assert!(
			store
				.insert_registered(
					outside,
					&registered,
					false,
					"plan_connection.tested",
					"owner"
				)
				.await
				.unwrap()
		);
		let snapshot = store.read_snapshot(outside, &scope).await.unwrap();
		let generation = snapshot.claim.unwrap().generation();
		let active = PlanConnection {
			pinned_version: Some(version),
			state: PlanState::Active,
			access_expires_at: now + chrono::Duration::hours(4),
			refresh_expires_at: now + chrono::Duration::days(30),
			revision: 2,
			..registered
		};
		store
			.save_reconnected(
				outside,
				&scope,
				1,
				generation,
				&active,
				"plan_connection.tested",
				"owner",
			)
			.await
			.unwrap();
	})
	.await;

	owner.visited_harness(Harness::Codex).await;
	let worker = work(&store, owner.ws);
	let turn = runner.next_turn(&store, &[]).await;
	let manifest = turn.manifest().await;
	assert_eq!(manifest["harness"], "codex");
	let start_json = serde_json::to_string(turn.start_payload()).unwrap();
	assert!(!start_json.contains(PLAN_BEARER));
	assert!(!manifest.to_string().contains(PLAN_BEARER));

	let gateway_token = turn.gateway().headers[GATEWAY_HEADER].clone();
	let attempt = AttemptId::from(Uuid::new_v4());
	let admitted = gateway::local(store.clone())
		.admit_external_agent_gateway(
			turn.operation,
			ModelApi::OpenAi,
			&gateway_token,
			ModelCall::Inference(attempt),
		)
		.await
		.unwrap();
	assert!(admitted.is_subscription);
	assert_eq!(admitted.attach, Attach::Bearer);
	assert_eq!(
		admitted
			.credential
			.as_ref()
			.map(ExposeSecret::expose_secret),
		Some(PLAN_BEARER)
	);
	gateway::local(store.clone())
		.settle_external_agent_gateway(
			turn.operation,
			&admitted.authority,
			attempt,
			&UsageOutcome::Completed(ReportedUsage::default()),
		)
		.await
		.unwrap();
	turn.stop().await;
	runner.end(&turn);
	let (_, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::Retired);
}

#[rstest]
#[case::vendor_refused(json!({"reply": {"status": "failed"}}), true)]
#[case::credential_not_uploaded(
	json!({"reply": {"status": "authenticated"}, "write_back_failed": ["credential"]}),
	true
)]
#[case::no_credential(json!({"reply": {"status": "authenticated"}, "write_back_failed": []}), false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_that_brings_no_login_leaves_no_account_and_can_begin_again(
	#[case] completion: Value,
	#[case] has_credential: bool,
) {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let (pod, _) = owner.reach(&runner, &[]).await;
	let brought = owner.bring();
	is_answered(&pod).await;
	if has_credential {
		upload_credential(
			&pod,
			"half-access",
			"half-refresh",
			Utc::now() + chrono::Duration::hours(4),
		)
		.await;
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
	assert_eq!(
		give_credential(&pod, "late-access").await.0,
		StatusCode::FORBIDDEN
	);
	assert_eq!(told(owner.bring()).await.0, StatusCode::CONFLICT);

	owner
		.sign_in(&runner, &[pod.operation], "good-access")
		.await;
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
		("POST", &["codex", "sign-in"][..]),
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

	fail_auth(&runner, &first);
	let begun = owner.begin();
	let second = runner.next_auth(&store, &[first.operation]).await;
	assert_eq!(first.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert_eq!(second.get("manifest").await.0, StatusCode::OK);
	let (status, answer) = told(owner.bring()).await;
	assert_eq!(status, StatusCode::CONFLICT);
	let answer = answer["error"].as_str().unwrap();
	assert!(answer.contains("not reached the vendor's page"), "{answer}");

	// This one breaks off before there is a page to show.
	fail_auth(&runner, &second);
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
	upload_credential(
		&pod,
		"half-access",
		"half-refresh",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	let brought = owner.bring();
	is_answered(&pod).await;

	owner.forget().await;
	let status = runner.jobs.lock().unwrap()[&pod.operation.get()].1;
	assert_eq!(status, "cancelled");
	assert_eq!(told(brought).await.0, StatusCode::UNPROCESSABLE_ENTITY);
	assert_eq!(pod.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert_eq!(
		give_credential(&pod, "late-access").await.0,
		StatusCode::FORBIDDEN
	);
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
	let (status, body) = told(owner.begin()).await;
	assert_eq!(status, expected, "{body}");
	assert!(
		!body.to_string().contains("runner detail"),
		"internal Runner detail must not leak to person: {body}"
	);
	assert_eq!(owner.account().await, json!(["pending", 1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_without_a_runner_is_refused_cleanly() {
	if !without_a_runner().await {
		return;
	}
	let (_db, store, _, person) = workspace().await;
	let owner = Owner::of(&store, person).await;
	let (status, _) = told(owner.begin()).await;
	assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// H2: If a renewal Pod uploads a verified new credential via `PUT auth/credential` and then
/// disappears before posting `/complete` (or the owning Worker disappears and the claim expires),
/// the verified uploaded credential is promoted idempotently instead of being discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewal_upload_survives_lost_complete_and_expired_claim() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let sign_in_op = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-access-1",
			"refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	// Case 1: Pod uploads credential then crashes before `/complete`.
	let (s1, t) = (store.clone(), owner.tenant);
	let ready = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let renew = runner.next_auth(&store, &[sign_in_op]).await;
	assert_eq!(renew.get("auth/refresh").await.0, StatusCode::OK);
	upload_credential(
		&renew,
		"survived-access-2",
		"survived-refresh-2",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	// Pod dies without ever sending POST /complete.
	fail_auth(&runner, &renew);

	let generation = ready.await.unwrap().unwrap();
	assert_eq!(generation, 3);
	assert_eq!(owner.account().await, json!(["active", 3]));
	let (token, got_gen) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant).await
	})
	.await
	.unwrap();
	assert_eq!(token.expose_secret(), "survived-access-2");
	assert_eq!(got_gen, 3);

	// Case 2: Owning Worker dies after upload and the claim lease expires; `access()` recovers it.
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.access_expires_at = Some(Utc::now() - chrono::Duration::minutes(1));
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;
	let (s2, t2) = (store.clone(), owner.tenant);
	let owner_task = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s2, outside, t2, Harness::ClaudeCode).await
		})
		.await
	});
	let renew2 = runner
		.next_auth(&store, &[sign_in_op, renew.operation])
		.await;
	assert_eq!(renew2.get("auth/refresh").await.0, StatusCode::OK);
	upload_credential(
		&renew2,
		"recovered-from-expired-claim",
		"refresh-3",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	// Simulate owning Worker dying without calling `finish_renewal`; with atomic promotion on
	// `PUT auth/credential`, the successor is already active at generation 4 and `renewal` is
	// cleared. If an unpromoted `renewal` exists, expiring its claim still recovers cleanly.
	owner_task.abort();
	let _ = owner_task.await;
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				if row.hold_state["renewal"].is_object() {
					let mut hold = row.hold_state.clone();
					hold["renewal"]["lease_until"] =
						json!(Utc::now() - chrono::Duration::seconds(10));
					row.hold_state = hold;
					row.put(tx).await?;
				}
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
	let (token2, gen2) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant).await
	})
	.await
	.unwrap();
	assert_eq!(token2.expose_secret(), "recovered-from-expired-claim");
	assert_eq!(gen2, 4);
}

/// M4: A failed re-login must return 422 to its waiting callback even if a concurrent renewal
/// advanced `credential_generation` while the re-login was in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_relogin_is_not_mistaken_for_concurrent_renewal_success() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-access",
			"refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	// Start a renewal in the background.
	let (s1, t) = (store.clone(), owner.tenant);
	let renew_waiter = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let renew = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew.get("auth/refresh").await.0, StatusCode::OK);

	// Simultaneously start an interactive re-login and deliver its callback.
	let (relogin, _) = owner.reach(&runner, &[first_op, renew.operation]).await;
	let callback_waiter = owner.bring();
	is_answered(&relogin).await;

	// The concurrent renewal completes and increments `credential_generation` (2 -> 3).
	upload_credential(
		&renew,
		"renewed-old-account",
		"refresh-2",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	let renewed = json!({"reply": {"status": "renewed"}, "write_back_failed": []});
	assert_eq!(
		renew.post("complete", renewed).await.0,
		StatusCode::NO_CONTENT
	);
	runner.end(&renew);
	renew_waiter.await.unwrap().unwrap();
	assert_eq!(owner.account().await, json!(["active", 3]));

	// Now the re-login fails: callback MUST receive 422, not 200.
	let failed_reply =
		json!({"reply": {"status": "failed", "reason": "denied"}, "write_back_failed": []});
	assert_eq!(
		relogin.post("complete", failed_reply).await.0,
		StatusCode::NO_CONTENT
	);
	runner.end(&relogin);
	assert_eq!(
		told(callback_waiter).await.0,
		StatusCode::UNPROCESSABLE_ENTITY
	);
}

/// M5: When renewal retries are exhausted before `was_taken`, no orphan `Renewal` claim is
/// left behind in `hold_state`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_renewal_retries_leave_no_orphan_claim() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-access",
			"refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	let (s1, t) = (store.clone(), owner.tenant);
	let waiter = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	// Both renewal attempts fail before fetching `auth/refresh` (`was_taken == false`).
	let mut seen = vec![first_op];
	for _ in 0..2 {
		let job = runner.next_auth(&store, &seen).await;
		seen.push(job.operation);
		fail_auth(&runner, &job);
	}
	let err = waiter.await.unwrap().unwrap_err();
	assert!(matches!(err, app::Error::Unavailable(_)), "{err:?}");

	// No orphan `renewal` claim may remain in `hold_state`.
	let hold_state = test_root(async |outside| {
		store
			.tenant_tx(outside, owner.tenant, async |tx| {
				Ok(ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap()
					.hold_state)
			})
			.await
			.unwrap()
	})
	.await;
	assert!(
		hold_state["renewal"].is_null(),
		"orphan renewal claim left after retry exhaustion: {hold_state}"
	);
}

/// M6: When a turn triggers a pre-turn renewal (bumping `credential_generation` after
/// `turn.started_at`) and the vendor immediately rejects that renewed token with
/// `api_key_rejected`, `signed_out` transitions the account to `needs_reconnection` instead of
/// sparing it; an independent newer sign-in is still spared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_post_renewal_generation_marks_needs_reconnection_while_newer_login_is_spared() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-access",
			"refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;

	// Turn opens BEFORE renewal (`turn_started_at < renewal_completed_at`).
	let turn_started_at = Utc::now() - chrono::Duration::seconds(5);
	let (s1, t) = (store.clone(), owner.tenant);
	let ready = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let renew = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew.get("auth/refresh").await.0, StatusCode::OK);
	upload_credential(
		&renew,
		"bad-renewed-access",
		"refresh-2",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	assert_eq!(
		renew
			.post(
				"complete",
				json!({"reply": {"status": "renewed"}, "write_back_failed": []})
			)
			.await
			.0,
		StatusCode::NO_CONTENT
	);
	runner.end(&renew);
	let renewed_gen = ready.await.unwrap().unwrap();
	assert_eq!(renewed_gen, 3);

	// Rejecting the exact renewed generation marks `needs_reconnection` even though
	// `login_updated_at > turn_started_at`.
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(renewed_gen),
			turn_started_at,
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 3]));

	// A subsequent fresh sign-in advances generation to 4; a late rejection from generation 3
	// MUST spare generation 4.
	let _ = owner
		.sign_in_with(
			&runner,
			&[first_op, renew.operation],
			"fresh-access-4",
			"refresh-4",
			Utc::now() + chrono::Duration::hours(4),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 4]));
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(renewed_gen),
			turn_started_at,
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["active", 4]));
}

/// M1: A Tenant-only `egress.tenant_endpoints` entry grants `has_gateway` ONLY to that Tenant
/// (never to other Tenants), and `Runner::isolation_for` uses that per-Tenant resolution.
#[tokio::test]
async fn tenant_specific_gateway_endpoint_isolates_only_its_own_tenant() {
	use aidash_application::tenants::TenantDirectory as _;
	let (_db, mut store, ws, _) = workspace().await;
	let tenant_a =
		test_root(async |outside| store.workspace_tenant(outside, ws).await.unwrap().unwrap())
			.await;
	let tenant_b = TenantId::from(Uuid::new_v4());
	let profile = json!({
		"admission": true,
		"runner": {
			"endpoint": "https://runner.test",
			"image": "runner",
			"external_agent_jobs": true,
			"acp_control_url": "https://server.test"
		},
		"egress": {
			"tenant_endpoints": {
				tenant_a.to_string(): "http://10.96.0.91:8950"
			}
		}
	});
	store.runner = Some(
		crate::registry::Runner::from_profile_value_for_test(profile).expect("runner profile"),
	);
	assert!(store.isolation_for(tenant_a, Some(ws)).has_gateway);
	assert!(store.isolation_for(tenant_a, None).has_gateway);
	assert!(!store.isolation_for(tenant_b, None).has_gateway);
}

/// H-R2-01: When a renewal uploads a verified successor credential and an old turn's
/// `api_key_rejected` arrives BEFORE `/complete` (while the DB generation is still G),
/// `signed_out` MUST promote the verified upload first instead of wiping `kept.renewal`
/// and marking `needs_reconnection`. Likewise, `access()` promotes a verified upload when
/// the old token expires before the renewal lease ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_generation_rejection_and_expiry_promote_uploaded_renewal_instead_of_wiping_it() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"old-access-gen2",
			"refresh-gen2",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 2]));

	// Start a renewal and upload new credentials (do NOT send `/complete` yet; lease still live).
	let (s1, t) = (store.clone(), owner.tenant);
	let ready_task = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t, Harness::ClaudeCode).await
		})
		.await
	});
	let renew = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew.get("auth/refresh").await.0, StatusCode::OK);
	upload_credential(
		&renew,
		"promoted-access-gen3",
		"refresh-gen3",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;

	// Old turn on generation 2 reports `api_key_rejected` before `/complete` arrives.
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(2),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["active", 3]));
	let (token, generation) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(generation, 3);
	assert_eq!(token.expose_secret(), "promoted-access-gen3");

	runner.end(&renew);
	assert_eq!(ready_task.await.unwrap().unwrap(), 3);

	// Part 2: Old token is ALREADY expired, renewal uploads a valid successor BEFORE
	// `lease_until` expires, and `access()` runs before `/complete` -> must promote instead
	// of transitioning to `needs_reconnection`.
	let expired_op = owner
		.sign_in_with(
			&runner,
			&[first_op, renew.operation],
			"already-expired-gen4",
			"refresh-gen4",
			Utc::now() + chrono::Duration::seconds(1),
		)
		.await;
	let (s2, t2) = (store.clone(), owner.tenant);
	let ready2 = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s2, outside, t2, Harness::ClaudeCode).await
		})
		.await
	});
	let renew2 = runner
		.next_auth(&store, &[first_op, renew.operation, expired_op])
		.await;
	assert_eq!(renew2.get("auth/refresh").await.0, StatusCode::OK);
	upload_credential(
		&renew2,
		"promoted-after-expiry-gen5",
		"refresh-gen5",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	tokio::time::sleep(Duration::from_millis(1200)).await;
	let (token2, gen2) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(gen2, 5);
	assert_eq!(token2.expose_secret(), "promoted-after-expiry-gen5");
	assert_eq!(owner.account().await, json!(["active", 5]));
	runner.end(&renew2);
	assert_eq!(ready2.await.unwrap().unwrap(), 5);
}

/// M-R2-06: When building the renewal `JobRequest` fails AFTER `claim_renewal` persisted
/// the claim (e.g., Runner external agents disabled), `ready()` clears the unspent claim
/// so no orphan claim blocks concurrent turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_renewal_request_build_clears_claim_instead_of_orphaning_it() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let _ = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-soon",
			"refresh-1",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	// Swap in a Runner whose `external_agents()` returns Err so `renew_job_request` fails
	// immediately after `claim_renewal` persists `kept.renewal`.
	store.runner = Some(crate::registry::Runner::without_external_agents());
	let err = test_root(async |outside| {
		crate::acp::accounts::ready(&store, outside, owner.tenant, Harness::ClaudeCode).await
	})
	.await;
	assert!(err.is_err());

	let hold_state: Value = test_root(async |outside| {
		store
			.tenant_tx(outside, owner.tenant, async |tx| {
				Ok(ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap()
					.hold_state)
			})
			.await
			.unwrap()
	})
	.await;
	assert!(
		hold_state["renewal"].is_null(),
		"request-build failure must clear the unspent claim: {hold_state}"
	);
}

/// M-R2-07: Within a single turn, a later request using a newer re-login generation (G+1)
/// MUST NOT overwrite the turn's initial generation (G), and upstream HTTP 401 tracking records
/// the exact generation rejected: rejecting G spares G+1, while rejecting G+1 marks G+1 as
/// `needs_reconnection`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_turn_multiple_generations_only_revokes_rejected_generation() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let op1 = owner
		.sign_in_with(
			&runner,
			&[],
			"access-gen2",
			"refresh-gen2",
			Utc::now() + chrono::Duration::hours(4),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 2]));

	// Open a real ACP turn via Worker + FakeRunner.
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next_turn(&store, &[op1]).await;
	let auth = state(&store, ws, move |state, _| {
		let run = state.task(task)?.runs.values().next().unwrap();
		Ok(RunAuthority {
			workspace_id: ws,
			task_id: task,
			run_id: run.id,
			generation: run.execution_generation,
		})
	})
	.await;
	let turn_op = pod.operation;

	// First request in turn uses generation 2.
	test_root(async |outside| {
		aidash_harness::acp::record_subscription_generation(outside, &store, auth, turn_op, 2)
			.await
			.unwrap();
	})
	.await;
	// Mid-turn user re-login advances account to generation 3.
	let _op2 = owner
		.sign_in_with(
			&runner,
			&[op1, turn_op],
			"fresh-access-gen3",
			"refresh-gen3",
			Utc::now() + chrono::Duration::hours(4),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 3]));

	// A concurrent/later request in the SAME turn resolves generation 3 -> MUST NOT overwrite 2.
	test_root(async |outside| {
		aidash_harness::acp::record_subscription_generation(outside, &store, auth, turn_op, 3)
			.await
			.unwrap();
		// Request 1 (which used generation 2) receives HTTP 401 from upstream.
		aidash_harness::acp::record_rejected_subscription_generation(
			outside, &store, auth, turn_op, 2,
		)
		.await
		.unwrap();
	})
	.await;

	let reloaded = test_root(async |outside| {
		store
			.read_task(outside, ws, task, move |state, now| {
				aidash_harness::acp::turn(state, auth, turn_op, now)
			})
			.await
			.unwrap()
	})
	.await;
	assert_eq!(reloaded.subscription_credential_generation, Some(2));
	assert_eq!(reloaded.rejected_subscription_generation, Some(2));

	// Turn fails with `api_key_rejected`: because rejected generation is 2 != 3, fresh login 3
	// MUST stay active.
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			reloaded
				.rejected_subscription_generation
				.or(reloaded.subscription_credential_generation),
			reloaded.started_at,
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["active", 3]));

	// If generation 3 itself later receives HTTP 401, recording rejected generation 3 catches it.
	test_root(async |outside| {
		aidash_harness::acp::record_rejected_subscription_generation(
			outside, &store, auth, turn_op, 3,
		)
		.await
		.unwrap();
	})
	.await;
	let reloaded_bad = test_root(async |outside| {
		store
			.read_task(outside, ws, task, move |state, now| {
				aidash_harness::acp::turn(state, auth, turn_op, now)
			})
			.await
			.unwrap()
	})
	.await;
	assert_eq!(reloaded_bad.rejected_subscription_generation, Some(3));
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			reloaded_bad
				.rejected_subscription_generation
				.or(reloaded_bad.subscription_credential_generation),
			reloaded_bad.started_at,
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 3]));
	runner.end(&pod);
	let _ = worker.await;
}

/// M-R2-04: A Workspace-only `egress.tenant_endpoints` entry enables Tenant-level sign-in /
/// Registry operations for the owning Tenant while still isolating execution strictly to the
/// configured Workspace (refusing sibling Workspaces and other Tenants).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_only_gateway_endpoint_is_consistent_across_tenant_and_workspaces() {
	use aidash_application::{
		ports::TenantRepository as _,
		tenants::{NewWorkspace, TenantDirectory as _},
	};
	let (_db, mut store, ws_a, person) = workspace().await;
	let tenant_a = test_root(async |outside| {
		store
			.workspace_tenant(outside, ws_a)
			.await
			.unwrap()
			.unwrap()
	})
	.await;
	let ws_b = test_root(async |outside| {
		store
			.transact_tenant(outside, tenant_a, move |state, now| {
				state.create_workspace(
					person,
					NewWorkspace {
						label: "No Gateway Workspace".into(),
						slug: None,
						access_mode: aidash_domain::WorkspaceAccessMode::Open,
						dreaming_enabled: None,
						network: None,
						member_ids: Default::default(),
						history_disclosure_accepted: true,
					},
					now,
				)
			})
			.await
			.unwrap()
			.id
	})
	.await;
	let tenant_b = TenantId::from(Uuid::new_v4());
	let profile = json!({
		"admission": true,
		"runner": {
			"endpoint": "https://runner.test",
			"image": "runner",
			"external_agent_jobs": true,
			"acp_control_url": "https://server.test"
		},
		"egress": {
			"tenant_endpoints": {
				ws_a.to_string(): "http://10.96.0.92:8950"
			}
		}
	});
	store.runner = Some(
		crate::registry::Runner::from_profile_value_for_test(profile).expect("runner profile"),
	);

	// Workspace A has the gateway; sibling Workspace B does not.
	assert!(store.isolation_for(tenant_a, Some(ws_a)).has_gateway);
	assert!(!store.isolation_for(tenant_a, Some(ws_b)).has_gateway);
	// Tenant-level operations (sign-in & Registry) see Tenant A's workspaces and allow it,
	// while Tenant B remains refused.
	let tenant_a_state_isolated = test_root(async |outside| {
		store
			.read_tenant(outside, tenant_a, |state, _| {
				Ok(state.isolation.has_gateway)
			})
			.await
			.unwrap()
	})
	.await;
	assert!(tenant_a_state_isolated);
	assert!(
		!store
			.isolation_for_tenant_workspaces(tenant_b, [ws_b])
			.has_gateway
	);
}

/// H-R3-01: When an old turn's `api_key_rejected` arrives AFTER `take_refresh` (`was_taken=true`)
/// and BEFORE the renewal Pod uploads the successor credential (`PUT auth/credential`),
/// `signed_out` MUST disable the old generation (`needs_reconnection`) while preserving the
/// in-flight `was_taken` renewal so the subsequent upload + `/complete` (or `access()` promotion
/// if `/complete` is lost) recovers cleanly to `["active", G+1]`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_generation_rejection_after_take_refresh_before_upload_preserves_in_flight_renewal() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"old-access-gen2",
			"refresh-gen2",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 2]));

	// Step 1: Start renewal and consume the single-use refresh token (`was_taken = true`).
	let (s1, t1) = (store.clone(), owner.tenant);
	let ready1 = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t1, Harness::ClaudeCode).await
		})
		.await
	});
	let renew1 = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew1.get("auth/refresh").await.0, StatusCode::OK);

	// Step 2: Old turn on generation 2 reports `api_key_rejected` BEFORE `PUT auth/credential`.
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(2),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 2]));

	// Step 3: Renewal Pod now uploads the successor issued by the vendor -> MUST succeed.
	upload_credential(
		&renew1,
		"successor-access-gen3",
		"successor-refresh-gen3",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	// Step 4: Renewal completes -> account recovers to `["active", 3]`.
	runner.end(&renew1);
	assert_eq!(ready1.await.unwrap().unwrap(), 3);
	assert_eq!(owner.account().await, json!(["active", 3]));
	let (tok, generation) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(generation, 3);
	assert_eq!(tok.expose_secret(), "successor-access-gen3");

	// Part 2 (lost `/complete` variant): `take_refresh -> signed_out(G) -> PUT auth/credential`
	// without `/complete` -> `access()` promotes directly out of `needs_reconnection` to G+1.
	let op4 = owner
		.sign_in_with(
			&runner,
			&[first_op, renew1.operation],
			"old-access-gen4",
			"refresh-gen4",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 4]));
	let (s2, t2) = (store.clone(), owner.tenant);
	let ready2 = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s2, outside, t2, Harness::ClaudeCode).await
		})
		.await
	});
	let renew2 = runner
		.next_auth(&store, &[first_op, renew1.operation, op4])
		.await;
	assert_eq!(renew2.get("auth/refresh").await.0, StatusCode::OK);
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(4),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 4]));
	upload_credential(
		&renew2,
		"promoted-from-needs-reconn-gen5",
		"refresh-gen5",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	// Do NOT call `runner.end(&renew2)` yet: `access()` must promote directly.
	let (tok2, gen2) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(gen2, 5);
	assert_eq!(tok2.expose_secret(), "promoted-from-needs-reconn-gen5");
	assert_eq!(owner.account().await, json!(["active", 5]));
	runner.end(&renew2);
	assert_eq!(ready2.await.unwrap().unwrap(), 5);
}

/// M-R3-01 & L-R5-02: Two concurrent `access()` calls racing on promoting an unpromoted
/// `renewal.uploaded` row in DB (both when the old token is already expired and when it is
/// still unexpired) MUST BOTH observe and return the promoted `(new_token, G+1)` rather than
/// returning stale `G` or `ProviderUnbound`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_access_calls_racing_on_upload_promotion_both_return_new_generation() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;

	// Helper: seed an unpromoted `renewal.uploaded` state directly in DB (compat / crash path)
	// so two concurrent `access()` calls genuinely race on `promote_uploaded_renewal`.
	let seed_unpromoted_upload = |store: Store,
	                              tenant: TenantId,
	                              op: OperationId,
	                              expected_gen: i64,
	                              access_tok: &'static str,
	                              refresh_tok: &'static str| async move {
		test_root(async |outside| {
			store
				.in_tenant(outside, tenant, async |tx| {
					let mut row = ExternalAgentProfiles::rows(tx, tenant.get())
						.await?
						.into_iter()
						.next()
						.unwrap();
					assert_eq!(row.credential_generation, expected_gen);
					let (sealed, expires_at) = crate::acp::accounts::seal_login(
						&store,
						tenant,
						row.id,
						expected_gen + 1,
						&aidash_runner_protocol::job::OAuthCredentialUpload {
							access_token: access_tok.into(),
							refresh_token: refresh_tok.into(),
							expires_at_ms: (Utc::now() + chrono::Duration::hours(4))
								.timestamp_millis(),
							scopes: vec!["user:inference".into()],
							account_label: None,
						},
					)?;
					let mut hold = row.hold_state.clone();
					hold["renewal"] = json!({
						"operation_id": op.to_string(),
						"lease_until": Utc::now() + chrono::Duration::minutes(3),
						"upload_until": Utc::now() + chrono::Duration::minutes(5),
						"credential_generation": expected_gen,
						"was_taken": true,
						"uploaded": sealed,
						"uploaded_expires_at": expires_at,
						"uploaded_label": null
					});
					row.hold_state = hold;
					row.put(tx).await
				})
				.await
				.unwrap();
		})
		.await;
	};

	// Case A: Old token is ALREADY expired when both `access()` calls race on promotion.
	let op1 = owner
		.sign_in_with(
			&runner,
			&[],
			"expiring-race-gen2",
			"refresh-race-gen2",
			Utc::now() + chrono::Duration::seconds(1),
		)
		.await;
	seed_unpromoted_upload(
		store.clone(),
		owner.tenant,
		OperationId::from(Uuid::new_v4()),
		2,
		"race-promoted-expired-gen3",
		"refresh-race-gen3",
	)
	.await;
	tokio::time::sleep(Duration::from_millis(1200)).await;

	let (s_a, s_b, t) = (store.clone(), store.clone(), owner.tenant);
	let (res_a, res_b) = tokio::join!(
		tokio::spawn(async move {
			test_root(async |outside| crate::acp::accounts::access(&s_a, outside, t).await).await
		}),
		tokio::spawn(async move {
			test_root(async |outside| crate::acp::accounts::access(&s_b, outside, t).await).await
		})
	);
	let (tok_a, gen_a) = res_a
		.unwrap()
		.expect("first concurrent access must succeed");
	let (tok_b, gen_b) = res_b
		.unwrap()
		.expect("second concurrent access must succeed");
	assert_eq!(
		(tok_a.expose_secret(), gen_a),
		("race-promoted-expired-gen3", 3)
	);
	assert_eq!(
		(tok_b.expose_secret(), gen_b),
		("race-promoted-expired-gen3", 3)
	);
	assert_eq!(owner.account().await, json!(["active", 3]));

	// Case B: Old token is NOT expired yet when both `access()` calls race on promotion.
	let _op2 = owner
		.sign_in_with(
			&runner,
			&[op1],
			"unexpired-race-gen4",
			"refresh-race-gen4",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	seed_unpromoted_upload(
		store.clone(),
		owner.tenant,
		OperationId::from(Uuid::new_v4()),
		4,
		"race-promoted-unexpired-gen5",
		"refresh-race-gen5",
	)
	.await;
	let (s_c, s_d, t2) = (store.clone(), store.clone(), owner.tenant);
	let (res_c, res_d) = tokio::join!(
		tokio::spawn(async move {
			test_root(async |outside| crate::acp::accounts::access(&s_c, outside, t2).await).await
		}),
		tokio::spawn(async move {
			test_root(async |outside| crate::acp::accounts::access(&s_d, outside, t2).await).await
		})
	);
	let (tok_c, gen_c) = res_c
		.unwrap()
		.expect("first unexpired concurrent access must succeed");
	let (tok_d, gen_d) = res_d
		.unwrap()
		.expect("second unexpired concurrent access must succeed");
	assert_eq!(
		(tok_c.expose_secret(), gen_c),
		("race-promoted-unexpired-gen5", 5)
	);
	assert_eq!(
		(tok_d.expose_secret(), gen_d),
		("race-promoted-unexpired-gen5", 5)
	);
	assert_eq!(owner.account().await, json!(["active", 5]));
}

/// H-R4-01 & M-R4-01:
/// 1) After `take_refresh` -> `signed_out(G)` (`needs_reconnection`), the renewal-owning Worker
///    dies and a real Worker parks the Task Run in `AccountSignIn` wait through the production
///    Registry path. When the renewal Pod then sends `PUT auth/credential` (with NO `/complete`
///    and NO direct `access()` / `ready()` call), `store_credential` atomically promotes to
///    `["active", G+1]` and settles the Tenant so a replacement Worker immediately opens a turn
///    and the Egress gateway injects the promoted token!
/// 2) Even if `signed_out(G)` arrives AFTER `lease_until` (180 s claim) expired — while still
///    inside the `upload_until` grace (`+300 s`, matching `SignInClaims::exp`) — `signed_out`
///    preserves the spent renewal and the subsequent `PUT auth/credential` still promotes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewal_upload_recovers_waiting_run_without_owner_worker_and_within_upload_grace() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"old-access-gen2",
			"refresh-gen2",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	assert_eq!(owner.account().await, json!(["active", 2]));

	// Create a real Claude Code subscription Task in `owner.ws`.
	owner.visited_harness(Harness::ClaudeCode).await;

	// Part 1 (H-R4-01): `take_refresh` -> `signed_out(2)` -> owning Worker dies -> real Worker
	// enters `AccountSignIn` wait (`WaitingForOperation`) via production Registry.
	let (s1, t1) = (store.clone(), owner.tenant);
	let owner_worker = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t1, Harness::ClaudeCode).await
		})
		.await
	});
	let renew1 = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew1.get("auth/refresh").await.0, StatusCode::OK);
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(2),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 2]));
	// Renewal-owning Worker dies BEFORE PUT auth/credential arrives!
	owner_worker.abort();
	let _ = owner_worker.await;

	// Real production Worker runs, sees `needs_reconnection` via Registry, parks Run in wait.
	let (_, parked_phase) = finished(work(&store, owner.ws)).await;
	assert_eq!(parked_phase, RunPhase::WaitingForOperation);

	// Renewal Pod uploads successor (`PUT auth/credential`) with NO `/complete` and NO direct
	// `access()` / `ready()` call -> MUST atomically promote AND wake the waiting Run!
	upload_credential(
		&renew1,
		"atomic-promoted-gen3",
		"refresh-gen3",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	assert_eq!(owner.account().await, json!(["active", 3]));

	// Replacement production Worker immediately picks up the woken Run, opens a turn, and the
	// Egress gateway admits and injects the promoted generation 3 token!
	let worker2 = work(&store, owner.ws);
	let turn = runner
		.next_turn(&store, &[first_op, renew1.operation])
		.await;
	let gateway_token = turn.gateway().headers[GATEWAY_HEADER].clone();
	let attempt = AttemptId::from(Uuid::new_v4());
	let admitted = gateway::local(store.clone())
		.admit_external_agent_gateway(
			turn.operation,
			ModelApi::Anthropic,
			&gateway_token,
			ModelCall::Inference(attempt),
		)
		.await
		.unwrap();
	assert!(admitted.is_subscription);
	assert_eq!(admitted.subscription_generation, Some(3));
	assert_eq!(
		admitted
			.credential
			.as_ref()
			.map(ExposeSecret::expose_secret),
		Some("atomic-promoted-gen3")
	);
	gateway::local(store.clone())
		.settle_external_agent_gateway(
			turn.operation,
			&admitted.authority,
			attempt,
			&UsageOutcome::Completed(ReportedUsage::default()),
		)
		.await
		.unwrap();
	turn.stop().await;
	runner.end(&turn);
	let (_, ended_phase) = finished(worker2).await;
	assert_eq!(ended_phase, RunPhase::Retired);

	// Part 2 (M-R4-01): `take_refresh` -> `lease_until` elapses (while `upload_until` is still
	// open!) -> `signed_out(4)` arrives -> late `PUT auth/credential` STILL succeeds & promotes!
	let op4 = owner
		.sign_in_with(
			&runner,
			&[first_op, renew1.operation, turn.operation],
			"expiring-grace-gen4",
			"refresh-gen4",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	let (s2, t2) = (store.clone(), owner.tenant);
	let owner_worker2 = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s2, outside, t2, Harness::ClaudeCode).await
		})
		.await
	});
	let renew2 = runner
		.next_auth(&store, &[first_op, renew1.operation, turn.operation, op4])
		.await;
	assert_eq!(renew2.get("auth/refresh").await.0, StatusCode::OK);
	owner_worker2.abort();
	let _ = owner_worker2.await;

	// Expire `lease_until` (past 180 s claim) while keeping `upload_until` valid (`+290 s`).
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				let mut hold = row.hold_state.clone();
				hold["renewal"]["lease_until"] = json!(Utc::now() - chrono::Duration::seconds(10));
				row.hold_state = hold;
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;

	// Old turn on gen 4 reports `api_key_rejected` AFTER claim expiry -> MUST keep `renewal`
	// alive through `upload_until`!
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(4),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(owner.account().await, json!(["needs_reconnection", 4]));

	// Legitimate late `PUT auth/credential` within token grace -> MUST promote to `["active", 5]`!
	upload_credential(
		&renew2,
		"late-grace-promoted-gen5",
		"refresh-gen5",
		Utc::now() + chrono::Duration::hours(4),
	)
	.await;
	assert_eq!(owner.account().await, json!(["active", 5]));
	let (tok, generation) = test_root(async |outside| {
		crate::acp::accounts::access(&store, outside, owner.tenant)
			.await
			.unwrap()
	})
	.await;
	assert_eq!(generation, 5);
	assert_eq!(tok.expose_secret(), "late-grace-promoted-gen5");
}

/// M-R5-04: Retrying `PUT auth/credential` after the promotion transaction already committed
/// (e.g. lost HTTP response or transient `settle_tenant` failure) MUST succeed idempotently
/// without bumping `credential_generation` twice, and BOTH a retried `PUT auth/credential`
/// and `/complete` (`finish_renewal`) MUST complete any pending `renewal_settle_pending`
/// wakeup so parked `WaitingForOperation` Runs transition to `Ready` and Worker demand sees
/// them immediately.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renewal_put_retry_is_idempotent_and_completes_pending_settle() {
	use aidash_application::ports::WorkerScan as _;

	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;
	let first_op = owner
		.sign_in_with(
			&runner,
			&[],
			"old-access-m5-04",
			"refresh-m5-04",
			Utc::now() + chrono::Duration::minutes(10),
		)
		.await;
	owner.visited_harness(Harness::ClaudeCode).await;

	let (s1, t1) = (store.clone(), owner.tenant);
	let ready_task = tokio::spawn(async move {
		test_root(async |outside| {
			crate::acp::accounts::ready(&s1, outside, t1, Harness::ClaudeCode).await
		})
		.await
	});
	let renew1 = runner.next_auth(&store, &[first_op]).await;
	assert_eq!(renew1.get("auth/refresh").await.0, StatusCode::OK);
	test_root(async |outside| {
		crate::acp::accounts::signed_out(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			Some(2),
			Utc::now() - chrono::Duration::seconds(30),
		)
		.await
		.unwrap();
	})
	.await;
	// Park the Run in `WaitingForOperation` before promotion.
	let (auth, parked_phase) = finished(work(&store, owner.ws)).await;
	let task_id = auth.task_id;
	assert_eq!(parked_phase, RunPhase::WaitingForOperation);

	let run_phase = |store: Store, ws: WorkspaceId, task: TaskId| async move {
		test_root(async |outside| {
			store
				.read_task(outside, ws, task, move |state, _| {
					Ok(state.task(task)?.runs.values().next().unwrap().phase)
				})
				.await
				.unwrap()
		})
		.await
	};
	let acquirable_demand = |store: Store| async move {
		test_root(async |outside| {
			store
				.demand(outside)
				.await
				.unwrap()
				.into_iter()
				.map(|u| u.ready_runs + u.released_waits)
				.sum::<u64>()
		})
		.await
	};
	let settle_pending = |store: Store, tenant: TenantId| async move {
		test_root(async |outside| {
			store
				.tenant_tx(outside, tenant, async |tx| {
					let row = ExternalAgentProfiles::rows(tx, tenant.get())
						.await?
						.into_iter()
						.next()
						.unwrap();
					Ok(row.hold_state["renewal_settle_pending"]
						.as_bool()
						.unwrap_or(false))
				})
				.await
				.unwrap()
		})
		.await
	};
	assert_eq!(acquirable_demand(store.clone()).await, 0);

	// First PUT promotes to gen 3 and `settle_tenant` wakes the Run to `Ready`!
	let exp = Utc::now() + chrono::Duration::hours(4);
	upload_credential(&renew1, "promoted-gen3", "refresh-gen3", exp).await;
	assert_eq!(ready_task.await.unwrap().unwrap(), 3);
	assert_eq!(owner.account().await, json!(["active", 3]));
	assert_eq!(
		run_phase(store.clone(), owner.ws, task_id).await,
		RunPhase::Ready
	);
	assert!(acquirable_demand(store.clone()).await >= 1);
	assert!(!settle_pending(store.clone(), owner.tenant).await);

	// Retrying the exact same PUT (simulating lost HTTP response) MUST succeed with 204
	// without bumping generation to 4.
	upload_credential(&renew1, "promoted-gen3", "refresh-gen3", exp).await;
	assert_eq!(owner.account().await, json!(["active", 3]));

	// Case 1: Simulate `settle_tenant` failing transiently right after the promotion tx
	// committed: re-park the Run in `WaitingForOperation`, then restore `active` +
	// `renewal_settle_pending = true` in DB WITHOUT calling `settle_tenant`.
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.state = "needs_reconnection".into();
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;
	let (_, reparked_1) = finished(work(&store, owner.ws)).await;
	assert_eq!(reparked_1, RunPhase::WaitingForOperation);
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.state = "active".into();
				row.hold_state["renewal_settle_pending"] = json!(true);
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;
	assert_eq!(
		run_phase(store.clone(), owner.ws, task_id).await,
		RunPhase::WaitingForOperation
	);

	// Retrying `PUT auth/credential` MUST retry `settle_tenant`, waking the Run to `Ready`,
	// clearing `renewal_settle_pending`, and keeping gen 3.
	upload_credential(&renew1, "promoted-gen3", "refresh-gen3", exp).await;
	assert_eq!(owner.account().await, json!(["active", 3]));
	assert_eq!(
		run_phase(store.clone(), owner.ws, task_id).await,
		RunPhase::Ready
	);
	assert!(!settle_pending(store.clone(), owner.tenant).await);

	// Case 2: `/complete` (`finish_renewal`) ALSO retries `settle_tenant` when
	// `renewal_settle_pending == true`.
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.state = "needs_reconnection".into();
				row.put(tx).await
			})
			.await
			.unwrap();
	})
	.await;
	let (_, reparked_2) = finished(work(&store, owner.ws)).await;
	assert_eq!(reparked_2, RunPhase::WaitingForOperation);
	test_root(async |outside| {
		store
			.in_tenant(outside, owner.tenant, async |tx| {
				let mut row = ExternalAgentProfiles::rows(tx, owner.tenant.get())
					.await?
					.into_iter()
					.next()
					.unwrap();
				row.state = "active".into();
				row.hold_state["renewal_settle_pending"] = json!(true);
				row.put(tx).await
			})
			.await
			.unwrap();
		crate::acp::accounts::finish_renewal(
			&store,
			outside,
			owner.tenant,
			Harness::ClaudeCode,
			renew1.operation,
			true,
		)
		.await
		.unwrap();
	})
	.await;
	assert_eq!(
		run_phase(store.clone(), owner.ws, task_id).await,
		RunPhase::Ready
	);
	assert!(!settle_pending(store.clone(), owner.tenant).await);
	runner.end(&renew1);
}

fn sample_agy_bundle_b64(
	access: &str,
	refresh: &str,
	expiry: DateTime<Utc>,
	email: &str,
) -> String {
	let raw = json!({
		"auth_method": "consumer",
		"id_token_email": email,
		"token": {
			"access_token": access,
			"refresh_token": refresh,
			"token_type": "Bearer",
			"expiry": expiry.to_rfc3339(),
		}
	})
	.to_string();
	STANDARD.encode(raw.as_bytes())
}

/// ADR 0298 end-to-end server test: Antigravity personal-subscription sign-in, out-of-band
/// `auth/bundle` renewal, 2-container `EnsurePod.delegated_auth` + `AcpStart.delegated_auth`,
/// manifest `delegated_sandbox` & `allow_search_web` gating by Workspace `AllowedHosts`,
/// turn `GET/PUT auth/bundle` monotonic CAS (`204` vs `409 Conflict`), and unified usage recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_delegated_sandbox_sign_in_cas_manifest_and_usage() {
	let (_db, mut store, _, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let owner = Owner::of(&store, person).await;

	// 1. Interactive Google OAuth sign-in via `/api/tenants/{tenant}/external-agent-profiles/antigravity/...`
	let begun = owner.ask("POST", &["antigravity", "sign-in"], json!({}));
	let auth_pod = runner.next_auth(&store, &[]).await;
	assert_eq!(auth_pod.harness, Harness::Antigravity);
	assert_eq!(
		auth_pod.manifest().await["request"]["operation"],
		"authenticate"
	);
	let listener = "http://localhost:38331/auth/callback";
	let auth_url = reqwest::Url::parse_with_params(
		"https://accounts.google.com/o/oauth2/auth",
		[
			("response_type", "code"),
			("redirect_uri", listener),
			("state", "agy-state"),
		],
	)
	.unwrap();
	let (status, body) = auth_pod
		.post(
			"auth/challenge",
			json!({
				"flow": "loopback_redirect",
				"harness": "antigravity",
				"authorization_url": auth_url.as_str(),
				"callback_host": "localhost",
				"callback_port": 38331,
				"callback_path": "/auth/callback",
			}),
		)
		.await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
	let (status, shown) = told(begun).await;
	assert_eq!(status, StatusCode::OK, "{shown}");
	assert_eq!(shown["authorization_url"], auth_url.as_str());

	let brought = owner.ask(
		"POST",
		&["antigravity", "callback"],
		json!({"callback_url": format!("{listener}?code=google-code&state=agy-state")}),
	);
	is_answered(&auth_pod).await;
	let exp_v1 = Utc::now() + chrono::Duration::minutes(10); // expiring soon -> triggers renewal
	let bundle_v1 = sample_agy_bundle_b64("ya29.v1", "1//refresh-v1", exp_v1, "agy@example.test");
	auth_pod
		.put(
			"auth/bundle",
			json!({
				"bundle_b64": bundle_v1,
				"expires_at_ms": exp_v1.timestamp_millis(),
				"account_label": "agy@example.test",
			})
			.to_string(),
		)
		.await;
	let (status, body) = auth_pod
		.post(
			"complete",
			json!({"reply": {"status": "authenticated"}, "write_back_failed": []}),
		)
		.await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
	runner.end(&auth_pod);
	let (status, profile) = told(brought).await;
	assert_eq!(status, StatusCode::OK, "{profile}");
	assert_eq!(profile["harness"], "antigravity");
	assert_eq!(profile["state"], "active");
	assert_eq!(profile["credential_generation"], 2);
	assert_eq!(profile["account_label"], "agy@example.test");

	// GET [] lists the active Antigravity profile.
	let (status, profiles_list) = told(owner.ask("GET", &[], Value::Null)).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(profiles_list.as_array().unwrap().len(), 1);
	assert_eq!(profiles_list[0]["harness"], "antigravity");

	// 2. Start an Antigravity subscription Task. Because `exp_v1` is within 45 min,
	// `take_turn` first runs an out-of-band `Call::Renew` auth job with `GET/PUT auth/bundle`.
	let task_id = owner.visited_harness(Harness::Antigravity).await;
	let worker = work(&store, owner.ws);
	let renew_pod = runner.next_auth(&store, &[auth_pod.operation]).await;
	assert_eq!(renew_pod.harness, Harness::Antigravity);
	assert_eq!(renew_pod.manifest().await["request"]["operation"], "renew");
	let (status, grant_bytes) = renew_pod.get("auth/bundle").await;
	assert_eq!(status, StatusCode::OK);
	let grant: aidash_runner_protocol::job::LocalAuthBundleGrant =
		serde_json::from_slice(&grant_bytes).unwrap();
	assert_eq!(grant.bundle_b64, bundle_v1);
	assert_eq!(grant.credential_generation, 2);
	// Single-lease renewal refuses a second `GET auth/bundle`.
	assert_eq!(renew_pod.get("auth/bundle").await.0, StatusCode::CONFLICT);

	let exp_v2 = Utc::now() + chrono::Duration::hours(4);
	let bundle_v2 = sample_agy_bundle_b64("ya29.v2", "1//refresh-v2", exp_v2, "agy@example.test");
	renew_pod
		.put(
			"auth/bundle",
			json!({
				"bundle_b64": bundle_v2,
				"expires_at_ms": exp_v2.timestamp_millis(),
				"account_label": "agy@example.test",
				"base_generation": 2,
			})
			.to_string(),
		)
		.await;
	let (status, _) = renew_pod
		.post(
			"complete",
			json!({"reply": {"status": "authenticated"}, "write_back_failed": []}),
		)
		.await;
	assert_eq!(status, StatusCode::NO_CONTENT);
	runner.end(&renew_pod);

	// 3. Turn launches on a 2-container delegated Execution Pod (`EnsurePod.delegated_auth == true`,
	// `AcpStart.delegated_auth == true`, `AcpStart.gateway == None`).
	let turn = runner.next_turn(&store, &[]).await;
	let ensured = runner.ensures.lock().unwrap().clone();
	assert!(
		ensured
			.iter()
			.any(|req| req["delegated_auth"] == json!(true)),
		"expected EnsurePod.delegated_auth == true, got {ensured:?}"
	);
	let start = turn.start_payload();
	assert!(start.delegated_auth);
	assert!(start.gateway.is_none());
	assert_eq!(start.harness, "antigravity");

	// 4. Manifest reflects `delegated_sandbox: true`, `gateway: null`, and `allow_search_web`
	// matching Workspace `AllowedHosts`.
	let manifest_open = turn.manifest().await;
	assert_eq!(manifest_open["delegated_sandbox"], json!(true));
	assert_eq!(manifest_open["allow_search_web"], json!(true));
	assert!(manifest_open["gateway"].is_null());

	// Restrict Workspace network hosts -> `allow_search_web` becomes `false`.
	state(&store, owner.ws, move |state, _| {
		state.workspace.network = aidash_domain::egress::AllowedHosts::package_sources();
		Ok(())
	})
	.await;
	let manifest_restricted = turn.manifest().await;
	assert_eq!(manifest_restricted["delegated_sandbox"], json!(true));
	assert_eq!(manifest_restricted["allow_search_web"], json!(false));

	// 5. Turn `GET /internal/acp/v1/jobs/{op}/auth/bundle` returns generation 3 bundle.
	let (status, turn_grant_bytes) = turn.get("auth/bundle").await;
	assert_eq!(status, StatusCode::OK);
	let turn_grant: aidash_runner_protocol::job::LocalAuthBundleGrant =
		serde_json::from_slice(&turn_grant_bytes).unwrap();
	assert_eq!(turn_grant.bundle_b64, bundle_v2);
	assert_eq!(turn_grant.credential_generation, 3);

	// 6. Monotonic CAS writeback (`PUT /internal/acp/v1/jobs/{op}/auth/bundle`):
	// Stale `base_generation` -> 409 Conflict.
	let exp_v3 = Utc::now() + chrono::Duration::hours(6);
	let bundle_v3 = sample_agy_bundle_b64("ya29.v3", "1//refresh-v3", exp_v3, "agy@example.test");
	let (status, _) = turn
		.send(
			"PUT",
			"auth/bundle",
			&turn.token,
			json!({
				"bundle_b64": bundle_v3,
				"expires_at_ms": exp_v3.timestamp_millis(),
				"base_generation": 2,
			})
			.to_string(),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT);

	// Older `expires_at_ms` with matching `base_generation` -> 409 Conflict.
	let older_exp = Utc::now() + chrono::Duration::hours(1);
	let bundle_older =
		sample_agy_bundle_b64("ya29.old", "1//refresh-old", older_exp, "agy@example.test");
	let (status, _) = turn
		.send(
			"PUT",
			"auth/bundle",
			&turn.token,
			json!({
				"bundle_b64": bundle_older,
				"expires_at_ms": older_exp.timestamp_millis(),
				"base_generation": 3,
			})
			.to_string(),
		)
		.await;
	assert_eq!(status, StatusCode::CONFLICT);

	// Matching `base_generation` (3) and newer expiry -> 204 No Content, bumps to generation 4.
	turn.put(
		"auth/bundle",
		json!({
			"bundle_b64": bundle_v3,
			"expires_at_ms": exp_v3.timestamp_millis(),
			"base_generation": 3,
		})
		.to_string(),
	)
	.await;
	let (status, after_cas_bytes) = turn.get("auth/bundle").await;
	assert_eq!(status, StatusCode::OK);
	let after_cas: aidash_runner_protocol::job::LocalAuthBundleGrant =
		serde_json::from_slice(&after_cas_bytes).unwrap();
	assert_eq!(after_cas.credential_generation, 4);
	assert_eq!(after_cas.bundle_b64, bundle_v3);

	// 7. Complete the turn with usage & prompt-cache metrics -> recorded as Payment::Included.
	let (status, body) = turn
		.post(
			"complete",
			json!({
				"reply": {
					"status": "stopped",
					"reason": "end_turn",
					"session": "agy-session-1",
					"model": "gemini-3.1-pro",
					"prompt_queued": true,
					"final_text": "Comparison complete.",
					"usage": {
						"input_tokens": 5000,
						"cache_read_tokens": 3500,
						"cache_write_tokens": 0,
						"output_tokens": 420,
						"thinking_tokens": 90
					}
				},
				"write_back_failed": []
			}),
		)
		.await;
	assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
	runner.end(&turn);
	let (_, phase) = finished(worker).await;
	assert_eq!(phase, RunPhase::Retired);

	let recorded = test_root(async |outside| {
		store
			.read_task(outside, owner.ws, task_id, move |state, _| {
				let id = AttemptId::from(turn.operation.get());
				let res = &state.reservations[&id];
				let usage = &state.inference_usage[&id];
				Ok((
					res.payment,
					res.charge(),
					usage.input_tokens,
					usage.cache_read_tokens,
					usage.output_tokens,
				))
			})
			.await
			.unwrap()
	})
	.await;
	assert_eq!(
		recorded,
		(
			Payment::Included,
			Charge::Included,
			Some(5000),
			Some(3500),
			Some(420)
		)
	);

	// 8. Disconnecting Antigravity revokes the profile cleanly.
	let (status, _) = told(owner.ask("DELETE", &["antigravity"], Value::Null)).await;
	assert_eq!(status, StatusCode::NO_CONTENT);
}
