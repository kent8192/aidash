//! Turns during which something else happens to the Run, its Agent or its account.
use super::*;
use aidash_application::{registry::Subscription, tenants::change_tenant};
use aidash_domain::{
	TenantKind, budgets::Charge, judgment::MAX_JUDGE_DISPATCHES, message::MAX_MESSAGE_CHARS,
};

/// What the job says at its end, with `act` as its last one.
fn completion(act: Act) -> Completion {
	let End(completion) = act else {
		unreachable!("not the end of a turn")
	};
	serde_json::from_value(completion).unwrap()
}

/// The harness ran out of tokens, so it takes another turn at once.
fn out_of_tokens() -> Act {
	reply(json!({"status":"stopped","reason":"max_tokens"}), "")
}

fn call(name: &str) -> Call {
	Call {
		call_id: Uuid::new_v4(),
		name: name.into(),
		arguments: json!({}),
	}
}

impl Fixture {
	/// A turn whose job has started, without the Worker that waits for it.
	async fn started(&self, outside: &mut OutsideTx) -> (RunAuthority, Turn) {
		let auth = self.leased(outside, "host").await;
		let turn = open(outside, &*self.repo, auth).await.unwrap().unwrap();
		(auth, turn)
	}

	async fn leased(&self, outside: &mut OutsideTx, worker: &'static str) -> RunAuthority {
		let space = self.space;
		self.repo
			.transact(outside, space.workspace_id, move |state, now| {
				state.acquire(space.task_id, space.run_id, worker, LEASE, now)
			})
			.await
			.unwrap()
	}

	async fn reports(
		&self,
		outside: &mut OutsideTx,
		(auth, turn): (RunAuthority, &Turn),
		end: Act,
	) {
		complete(outside, &*self.repo, auth, turn.operation, completion(end))
			.await
			.unwrap();
	}

	/// The Agent of the Run works on `engine` from now on.
	async fn changes_engine(&self, outside: &mut OutsideTx, engine: AgentEngine) {
		let state = self.repo.snapshot();
		let agent = state.tasks[&self.space.task_id].runs[&self.space.run_id].agent();
		change_tenant(outside, &*self.repo, state.tenant.id, move |state, _| {
			let agent = state.registry.agents.get_mut(&agent).unwrap();
			agent.definition.engine = engine;
			Ok(())
		})
		.await
		.unwrap();
	}

	/// Claude Code again, but with a model that the Agent names itself.
	fn named_model(&self) -> AgentEngine {
		AgentEngine::ExternalAcp {
			harness: Harness::ClaudeCode,
			model: Some("claude-opus-5-6".into()),
			connection_id: Some(self.connection),
		}
	}

	fn internal_model(&self) -> AgentEngine {
		let state = self.repo.snapshot();
		let model_id = *state.registry.models.keys().next().unwrap();
		AgentEngine::InternalModel { model_id }
	}

	fn phase(&self) -> RunPhase {
		self.task().runs[&self.space.run_id].phase
	}

	fn judge(&self) -> aidash_domain::RunId {
		let task = self.task();
		let judge = task
			.runs
			.values()
			.find(|run| run.role_kind == RunKind::GoalJudge);
		judge.unwrap().id
	}
}

/// Being done counts first, and a person's answer before the receipt of a tool.
#[rstest]
#[case::a_receipt_and_a_person("script_invoke", "human_request", RunPhase::WaitingForHuman)]
#[case::a_person_and_a_receipt("human_request", "script_invoke", RunPhase::WaitingForHuman)]
#[case::a_person_and_the_end("human_request", "retire", RunPhase::Retired)]
#[tokio::test]
async fn a_turn_that_asks_for_two_things_waits_for_the_one_that_counts_more(
	#[case] first: &'static str,
	#[case] second: &'static str,
	#[case] phase: RunPhase,
) {
	let ask = |tool: &'static str| match tool {
		"human_request" => Do(tool, json!({"question":"Which edition?"})),
		tool => Do(tool, json!({})),
	};
	let fx = Fixture::new(vec![Ok(vec![ask(first), ask(second), says("")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, phase);
		let has_key = fx.task().wait_keys.contains_key(&fx.space.run_id);
		assert_eq!(has_key, phase == RunPhase::WaitingForHuman);
		assert_ne!(
			fx.task().wait_keys.get(&fx.space.run_id),
			Some(&"receipt".to_owned())
		);
	})
	.await;
}

/// The Agent learns why its last words were not posted. It has five tries.
#[rstest]
#[case::once(1, 2, RunPhase::Retired, &["Done."])]
#[case::again_and_again(5, 5, RunPhase::Failed, &[])]
#[tokio::test]
async fn last_words_that_are_too_long_come_back_to_the_agent(
	#[case] too_long: usize,
	#[case] turns: usize,
	#[case] phase: RunPhase,
	#[case] posted: &[&str],
) {
	let words = "x".repeat(MAX_MESSAGE_CHARS + 1);
	let mut script: Vec<_> = (0..too_long).map(|_| Ok(vec![says(&words)])).collect();
	script.push(Ok(vec![says("Done.")]));
	let fx = Fixture::new(script);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, phase);
		let taken = fx.turns();
		assert_eq!(taken.len(), turns);
		assert!(!taken[0].prompt.contains("answer_refused"));
		for turn in &taken[1..] {
			assert!(turn.prompt.contains("answer_refused"));
			assert!(turn.prompt.contains("1 to 32000 characters"));
		}
		let task = fx.task();
		let bodies: Vec<_> = task.messages.iter().map(|m| m.body.as_str()).collect();
		assert_eq!(bodies, posted);
	})
	.await;
}

#[tokio::test]
async fn a_job_that_took_no_turn_is_recorded_as_a_failure_and_tried_again() {
	let fx = Fixture::new(vec![Ok(vec![reply(json!({"status":"signed_in"}), "")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForOperation);
		let rows = fx.rows(RunActivityKind::AcpTurnFinished);
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].status.as_deref(), Some("failed: no turn"));
	})
	.await;
}

#[tokio::test]
async fn an_agent_with_another_model_begins_a_new_session_in_the_same_files() {
	let question = json!({"question":"Which edition?"});
	let fx = Fixture::new(vec![
		Ok(vec![Do("human_request", question), says("")]),
		Ok(vec![says("Done.")]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::WaitingForHuman);
		fx.changes_engine(outside, fx.named_model()).await;
		let (task, run, owner) = (fx.space.task_id, fx.space.run_id, fx.owner);
		fx.change(outside, move |state, now| {
			state.answer_run(task, run, owner, json!("The second."), now)
		})
		.await;
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turns = fx.turns();
		assert_eq!(turns[1].agent.model.as_deref(), Some("claude-opus-5-6"));
		assert_eq!(turns[1].session, None);
		assert_eq!(turns[1].work, Some(turns[0].operation));
		let prompt = &turns[1].prompt;
		assert!(prompt.contains("differences"), "it is told its Task again");
		assert!(prompt.contains("The second."));
	})
	.await;
}

/// The key that a turn was given is not for the model that the Agent got meanwhile.
#[tokio::test]
async fn the_gateway_refuses_a_turn_whose_agent_works_on_something_else_by_now() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let (auth, turn) = fx.started(outside).await;
		let ask = async |outside: &mut OutsideTx| {
			let attempt = Some(Uuid::new_v4().into());
			admit_request(outside, &*fx.repo, auth, turn.operation, attempt).await
		};
		assert!(ask(outside).await.is_ok());
		fx.changes_engine(outside, fx.named_model()).await;
		assert!(ask(outside).await.unwrap_err().is_forbidden());
		assert_eq!(fx.rows(RunActivityKind::DispatchStarted).len(), 1);
	})
	.await;
}

#[tokio::test]
async fn a_run_whose_agent_got_a_model_of_aidash_gives_its_slot_back_before_a_turn() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth = fx.leased(outside, "host").await;
		fx.changes_engine(outside, fx.internal_model()).await;
		assert_eq!(open(outside, &*fx.repo, auth).await.unwrap(), None);
		assert_eq!(fx.phase(), RunPhase::Ready);
		assert!(fx.repo.snapshot().reservations.is_empty());
		assert!(fx.rows(RunActivityKind::AcpTurnStarted).is_empty());
	})
	.await;
}

/// Its Worker is gone, and the next one found the Run on another engine.
#[tokio::test]
async fn a_report_that_comes_after_the_engine_was_replaced_is_only_paid() {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let (gone, turn) = fx.started(outside).await;
		fx.pass(LEASE);
		fx.changes_engine(outside, fx.internal_model()).await;
		let next = fx.leased(outside, "next").await;
		fx.reports(outside, (gone, &turn), says("Done.")).await;
		let state = fx.repo.snapshot();
		let paid = &state.reservations[&attempt(turn.operation)];
		assert_eq!(paid.state, ReservationState::Completed);
		assert!(fx.rows(RunActivityKind::AcpTurnFinished).is_empty());
		assert!(fx.task().messages.is_empty());
		let run = &fx.task().runs[&fx.space.run_id];
		assert_eq!(
			(run.phase, run.authority()),
			(RunPhase::Running, next),
			"the Run stays with its new Worker"
		);
	})
	.await;
}

#[tokio::test]
async fn a_second_turn_waits_for_the_end_of_the_first() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let (auth, first) = fx.started(outside).await;
		let refused = open(outside, &*fx.repo, auth).await;
		assert!(matches!(refused, Err(Error::Conflict(_))));
		assert_eq!(fx.repo.snapshot().reservations.len(), 1);

		let end = (auth, &first);
		fx.reports(outside, end, out_of_tokens()).await;
		assert!(settle(outside, &*fx.repo, auth).await.unwrap());
		let second = open(outside, &*fx.repo, auth).await.unwrap().unwrap();

		// The job of the first turn reports once more, while the second one runs.
		fx.reports(outside, end, says("Done.")).await;
		assert_eq!(fx.rows(RunActivityKind::AcpTurnFinished).len(), 1);
		assert!(fx.task().messages.is_empty());
		let seen = observe(outside, &*fx.repo, auth, first.operation, vec![]).await;
		assert_eq!(seen.unwrap(), Some(Cut::Stop));
		let state = fx.repo.snapshot();
		let running = super::turn(&state, auth, second.operation, fx.now);
		assert_eq!(running.unwrap(), second);
	})
	.await;
}

/// A wait of a minute would end by itself, without anybody who pays.
#[tokio::test]
async fn a_rejected_key_that_is_known_to_be_dead_is_waited_for_and_not_tried_again() {
	let mut fx = Fixture::new(vec![]);
	let (tenant, connection, owner) = (fx.repo.snapshot().tenant.id, fx.connection, fx.owner);
	OutsideTx::test_root(async |outside| {
		let (auth, turn) = fx.started(outside).await;
		change_tenant(outside, &*fx.repo, tenant, move |state, now| {
			state.connection_refused(connection, now, now)
		})
		.await
		.unwrap();
		fx.reports(outside, (auth, &turn), fails("api_key_rejected"))
			.await;
		assert!(!settle(outside, &*fx.repo, auth).await.unwrap());
		assert_eq!(fx.phase(), RunPhase::WaitingForOperation);
		fx.pass(Duration::hours(1));
		assert_eq!(fx.demand(outside).await, 0);
		change_tenant(outside, &*fx.repo, tenant, move |state, now| {
			state.connect(owner, connection, None, now)
		})
		.await
		.unwrap();
		assert_eq!(fx.demand(outside).await, 1);
	})
	.await;
}

/// The [`Pod`] of a turn whose tools do not go as usual.
struct Odd {
	pod: Arc<Pod>,
	/// The turn that ends while its tool runs. Without one, the tool is refused.
	ends: Option<OperationId>,
}

#[async_trait]
impl Runtime for Odd {
	fn free_slots(&self) -> u64 {
		self.pod.free_slots()
	}

	async fn bind(&self, outside: &mut OutsideTx, run: &TaskRun, id: AttemptId) -> Result<Binding> {
		self.pod.bind(outside, run, id).await
	}

	async fn invoke(&self, outside: &mut OutsideTx, invocation: Invocation) -> Result<ToolOutcome> {
		let Some(operation) = self.ends else {
			let refusal = aidash_domain::tool::AdmissionRefusal::NotBound;
			return Err(Error::ToolRefused(Box::new(refusal.into())));
		};
		let auth = invocation.authority;
		let end = completion(says("Done."));
		complete(outside, &*self.pod.repo, auth, operation, end).await?;
		Ok(ToolOutcome::Returned(AgentResult::Done {
			data: json!({"sent":true}),
		}))
	}

	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		invocation: Invocation,
	) -> Result<ToolOutcome> {
		self.pod.reconcile(outside, invocation).await
	}

	async fn take_turn(&self, outside: &mut OutsideTx, turn: Turn) -> Result<()> {
		self.pod.take_turn(outside, turn).await
	}
}

#[tokio::test]
async fn a_tool_that_the_runtime_refuses_is_answered_with_its_reason_once() {
	let fx = Fixture::new(vec![]);
	let runtime = Odd {
		pod: fx.pod.clone(),
		ends: None,
	};
	let call = call("connection_call");
	OutsideTx::test_root(async |outside| {
		let (auth, turn) = fx.started(outside).await;
		let ask = async |outside: &mut OutsideTx| {
			let call = call.clone();
			call_tool(outside, &*fx.repo, &runtime, auth, turn.operation, call)
				.await
				.unwrap()
		};
		let answer = ask(outside).await;
		assert_eq!(answer.result["status"], "rejected");
		assert_eq!(answer.result["error"]["code"], "tool_not_bound");
		assert_eq!(answer.interrupt, None);
		assert_eq!(ask(outside).await, answer);
		let rows = fx.rows(RunActivityKind::CoordinationCall);
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].status.as_deref(), Some("rejected"));
	})
	.await;
}

#[tokio::test]
async fn what_a_tool_did_is_recorded_though_its_turn_ended_first() {
	let fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let (auth, turn) = fx.started(outside).await;
		let runtime = Odd {
			pod: fx.pod.clone(),
			ends: Some(turn.operation),
		};
		let call = call("connection_call");
		let answer = call_tool(outside, &*fx.repo, &runtime, auth, turn.operation, call)
			.await
			.unwrap();
		assert_eq!(answer.result["data"]["sent"], true);
		assert_eq!(answer.interrupt, Some(Cut::Stop));
		assert!(!settle(outside, &*fx.repo, auth).await.unwrap());
		assert_eq!(fx.phase(), RunPhase::Retired);
		let rows = fx.rows(RunActivityKind::CoordinationCall);
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].label, "connection_call");
		assert_eq!(rows[0].status.as_deref(), Some("done"));
	})
	.await;
}

/// A harness can ask again for any call that changed something, so a turn forgets none of them.
#[tokio::test]
async fn a_turn_remembers_every_call_that_changed_something() {
	let mut script: Vec<_> = (0..33)
		.map(|page| {
			Do(
				"message_post",
				json!({"body":format!("Page {page} differs.")}),
			)
		})
		.collect();
	script.push(Again);
	script.push(meanwhile(|state, auth, _| {
		let exchange = Exchange::load(state, auth)?;
		assert_eq!(exchange.open.unwrap().receipts.len(), 33);
		Ok(())
	}));
	script.push(says(""));
	let fx = Fixture::new(vec![Ok(script)]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(fx.answer(33), fx.answer(32));
		assert_eq!(fx.task().messages.len(), 33);
	})
	.await;
}

#[tokio::test]
async fn a_question_of_the_harness_that_nobody_answered_counts_as_a_refusal() {
	let asked = json!({"actor":"external_agent","source":"live","sequence":1,
		"observed_at_unix_ms":Value::Null,"session_id":"s1","method":"session/request_permission",
		"payload":{"toolCall":{"toolCallId":"t1","title":"Read the account"},"options":[],
			"response":{"outcome":{"outcome":"cancelled"}}}});
	let fx = Fixture::new(vec![Ok(vec![See(vec![asked]), says("")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let rows = fx.rows(RunActivityKind::ToolUpdate);
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].label, "Read the account");
		assert_eq!(rows[0].status.as_deref(), Some("rejected"));
	})
	.await;
}

fn uses_all_its_calls(state: &mut WorkspaceState, task: aidash_domain::TaskId) -> Result<()> {
	state.task_mut(task)?.judgments[0].dispatches = MAX_JUDGE_DISPATCHES;
	Ok(())
}

fn submits() -> Vec<Act> {
	vec![
		Do(
			"candidate_submit",
			json!({"goal_revision":1,"answer_text":"Page 3 differs."}),
		),
		Do("retire", json!({})),
		says(""),
	]
}

/// With a Connection, each request of the judge's model is one of its calls.
#[tokio::test]
async fn a_judge_that_has_used_all_its_calls_gets_no_key_for_another_one() {
	let fx = Fixture::new(vec![
		Ok(submits()),
		Ok(vec![
			meanwhile(|state, auth, _| uses_all_its_calls(state, auth.task_id)),
			Ask(UsageOutcome::Unknown),
			says(""),
		]),
	]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		assert_eq!(fx.run(outside, fx.judge()).await, RunPhase::Failed);
		assert!(fx.pod.grants.lock().unwrap()[0].is_err());
		assert!(fx.rows(RunActivityKind::DispatchStarted).is_empty());
		assert_eq!(fx.turns().len(), 2);
	})
	.await;
}

/// The person's own subscription goes through the Egress gateway: the turn reserves `PerRequest`
/// and each gateway request reserves `Included` and settles once.
#[tokio::test]
async fn a_subscription_uses_the_gateway_with_included_reservations_and_settles_once() {
	let mut script = submits();
	script.insert(0, Ask(UsageOutcome::Completed(ReportedUsage::default())));
	let fx = Fixture::new(vec![Ok(script)]);
	let (tenant, task) = (fx.repo.snapshot().tenant.id, fx.space.task_id);
	let engine = AgentEngine::ExternalAcp {
		harness: Harness::ClaudeCode,
		model: None,
		connection_id: None,
	};
	OutsideTx::test_root(async |outside| {
		change_tenant(outside, &*fx.repo, tenant, |state, _| {
			state.tenant.kind = TenantKind::Personal;
			let account = Subscription::ExternalAgent(Harness::ClaudeCode);
			state.registry.subscriptions.insert(account);
			Ok(())
		})
		.await
		.unwrap();
		fx.changes_engine(outside, engine.clone()).await;
		fx.change(outside, move |state, _| {
			state.task_mut(task)?.available.engines = [engine].into();
			Ok(())
		})
		.await;

		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let turn = &fx.turns()[0];
		assert_eq!(turn.auth_mode, ExternalAgentAuthMode::SubscriptionOAuth);
		let state = fx.repo.snapshot();
		let turn_reservation = &state.reservations[&attempt(turn.operation)];
		assert_eq!(turn_reservation.payment, Payment::PerRequest);
		assert_eq!(turn_reservation.charge(), Charge::Known { nanocredits: 0 });
		{
			let grants = fx.pod.grants.lock().unwrap();
			let grant = grants[0].as_ref().unwrap();
			assert_eq!(
				grant.payer,
				GrantPayer::Subscription(Subscription::ExternalAgent(Harness::ClaudeCode))
			);
			assert_eq!(grant.destination, "api.anthropic.com");
		}
		// One gateway request settled as Included; the outer turn itself adds zero extra calls.
		assert_eq!(state.spending(fx.now).included_calls, 1);
		assert_eq!(fx.rows(RunActivityKind::DispatchStarted).len(), 1);
		assert_eq!(fx.rows(RunActivityKind::DispatchFinished).len(), 1);

		fx.change(outside, move |state, _| uses_all_its_calls(state, task))
			.await;
		assert_eq!(fx.run(outside, fx.judge()).await, RunPhase::Failed);
		assert_eq!(fx.turns().len(), 1, "no turn began");
	})
	.await;
}

/// Losing gateway isolation between turns refuses both the next gateway request and the next turn.
#[tokio::test]
async fn losing_gateway_isolation_between_turns_refuses_gateway_and_next_turn() {
	let fx = Fixture::new(vec![]);
	let tenant = fx.repo.snapshot().tenant.id;
	OutsideTx::test_root(async |outside| {
		let (auth, turn) = fx.started(outside).await;
		admit_request(outside, &*fx.repo, auth, turn.operation, None)
			.await
			.unwrap();

		// Deployment loses its Egress gateway mid-turn.
		change_tenant(outside, &*fx.repo, tenant, |state, _| {
			state.isolation.has_gateway = false;
			Ok(())
		})
		.await
		.unwrap();

		let gateway_err = admit_request(outside, &*fx.repo, auth, turn.operation, None)
			.await
			.unwrap_err();
		assert!(
			matches!(
				gateway_err,
				Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)
			),
			"expected CredentialsNotIsolated on gateway, got {gateway_err:?}"
		);

		// End the first turn cleanly; opening the next turn must fail with CredentialsNotIsolated.
		fx.reports(outside, (auth, &turn), out_of_tokens()).await;
		assert!(settle(outside, &*fx.repo, auth).await.unwrap());
		let next_err = open(outside, &*fx.repo, auth).await.unwrap_err();
		assert!(
			matches!(
				next_err,
				Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)
			),
			"expected CredentialsNotIsolated on next turn, got {next_err:?}"
		);
	})
	.await;
}

/// `harness_not_isolated` immediately fails the Run instead of retrying as a lost turn.
#[tokio::test]
async fn harness_not_isolated_fails_the_run_immediately() {
	let fx = Fixture::new(vec![Ok(vec![fails("harness_not_isolated")])]);
	OutsideTx::test_root(async |outside| {
		assert_eq!(fx.work(outside).await, RunPhase::Failed);
		assert_eq!(fx.turns().len(), 1);
		let rows = fx.rows(RunActivityKind::AcpTurnFinished);
		assert_eq!(rows.len(), 1);
		assert_eq!(
			rows[0].status.as_deref(),
			Some("failed: harness_not_isolated")
		);
	})
	.await;
}

/// Codex without a Connection grants the gateway for `ChatgptPlan` at `api.openai.com`.
#[tokio::test]
async fn codex_subscription_uses_chatgpt_plan_through_gateway() {
	let mut script = submits();
	script.insert(0, Ask(UsageOutcome::Completed(ReportedUsage::default())));
	let fx = Fixture::new(vec![Ok(script)]);
	let (tenant, task) = (fx.repo.snapshot().tenant.id, fx.space.task_id);
	let engine = AgentEngine::ExternalAcp {
		harness: Harness::Codex,
		model: None,
		connection_id: None,
	};
	OutsideTx::test_root(async |outside| {
		change_tenant(outside, &*fx.repo, tenant, |state, _| {
			state.tenant.kind = TenantKind::Personal;
			state
				.registry
				.subscriptions
				.insert(Subscription::ChatgptPlan);
			Ok(())
		})
		.await
		.unwrap();
		fx.changes_engine(outside, engine.clone()).await;
		fx.change(outside, move |state, _| {
			state.task_mut(task)?.available.engines = [engine].into();
			Ok(())
		})
		.await;

		assert_eq!(fx.work(outside).await, RunPhase::Retired);
		let grants = fx.pod.grants.lock().unwrap();
		let grant = grants[0].as_ref().unwrap();
		assert_eq!(
			grant.payer,
			GrantPayer::Subscription(Subscription::ChatgptPlan)
		);
		assert_eq!(grant.destination, "api.openai.com");
	})
	.await;
}

/// M8: A `harness_not_isolated` completion from an older execution generation MUST still fail
/// the Run terminally after lease handoff instead of retrying via `Next::Again`.
#[tokio::test]
async fn harness_not_isolated_from_previous_lease_still_fails_terminally() {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth1 = fx.leased(outside, "host-1").await;
		let turn = open(outside, &*fx.repo, auth1).await.unwrap().unwrap();
		// Generation 1 reports `harness_not_isolated` and then loses its lease before settling.
		let completion = serde_json::from_value(json!({
			"reply": {"status": "failed", "reason": "harness_not_isolated", "prompt_queued": true},
			"write_back_failed": [],
		}))
		.unwrap();
		complete(outside, &*fx.repo, auth1, turn.operation, completion)
			.await
			.unwrap();
		fx.pass(LEASE + Duration::seconds(5));
		let auth2 = fx.leased(outside, "host-2").await;
		assert_ne!(auth1.generation, auth2.generation);
		assert_eq!(
			settle_if_no_wait(outside, &*fx.repo, auth2).await.unwrap(),
			SettleOutcome::Ended
		);
		assert_eq!(fx.phase(), RunPhase::Failed);
	})
	.await;
}

/// H5: When a turn cannot open (account became unbound or engine changed), `open_if_ready`
/// signals `NeedsLeave` without mutating the lease so the Worker suspends and checkpoints
/// before `commit_open_leave` releases the lease.
#[tokio::test]
async fn open_if_ready_defers_unbound_and_engine_change_until_checkpoint_commits() {
	let fx = Fixture::new(vec![]);
	let tenant = fx.repo.snapshot().tenant.id;
	let conn = fx.connection;
	OutsideTx::test_root(async |outside| {
		let auth = fx.leased(outside, "host").await;
		// Revoke the Connection while the lease is held.
		change_tenant(outside, &*fx.repo, tenant, move |state, _| {
			state.registry.connections.remove(&conn);
			Ok(())
		})
		.await
		.unwrap();
		// `open_if_ready` must NOT release the lease yet.
		assert_eq!(
			open_if_ready(outside, &*fx.repo, auth).await.unwrap(),
			OpenOutcome::NeedsLeave
		);
		assert_eq!(fx.phase(), RunPhase::Running);

		let record = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Release,
			through_step: 1,
			generation: auth.generation,
			sha256: "a".repeat(64),
			bytes: 12,
			archive: aidash_domain::StoredArchive {
				sha256: "b".repeat(64),
				size: 10,
				generation: 2,
			},
			saved_at: fx.now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		let ended = commit_open_leave(
			outside,
			&*fx.repo,
			auth,
			Some(record.clone()),
			aidash_domain::PodLeave::Idle,
			aidash_domain::CheckpointPolicy::default().quota_bytes,
		)
		.await
		.unwrap();
		assert!(!ended);
		assert_eq!(fx.phase(), RunPhase::WaitingForOperation);
		let ledger = fx
			.repo
			.snapshot()
			.task(fx.space.task_id)
			.unwrap()
			.scratch_ledger(fx.space.run_id)
			.unwrap();
		assert_eq!(ledger.newest().map(|r| r.id), Some(record.id));

		// Also verify actual engine switch (`ExternalAcp -> InternalModel`) triggers `NeedsLeave`
		// without mutating the lease, and `commit_open_leave` commits checkpoint + Yield cleanly.
		let fx2 = Fixture::new(vec![]);
		let auth2 = fx2.leased(outside, "host-2").await;
		let internal = fx2.internal_model();
		fx2.changes_engine(outside, internal).await;
		assert_eq!(
			open_if_ready(outside, &*fx2.repo, auth2).await.unwrap(),
			OpenOutcome::NeedsLeave
		);
		assert_eq!(fx2.phase(), RunPhase::Running);
		let record2 = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			generation: auth2.generation,
			..record
		};
		let ended2 = commit_open_leave(
			outside,
			&*fx2.repo,
			auth2,
			Some(record2.clone()),
			aidash_domain::PodLeave::Idle,
			aidash_domain::CheckpointPolicy::default().quota_bytes,
		)
		.await
		.unwrap();
		assert!(!ended2);
		assert_eq!(fx2.phase(), RunPhase::Ready);
		let ledger2 = fx2
			.repo
			.snapshot()
			.task(fx2.space.task_id)
			.unwrap()
			.scratch_ledger(fx2.space.run_id)
			.unwrap();
		assert_eq!(ledger2.newest().map(|r| r.id), Some(record2.id));
	})
	.await;
}

/// M7: External Runs persist monotonic `completed_turns` across leases so `recovery::restore`
/// detects a missing checkpoint after a completed turn before Worker/Pod loss.
#[tokio::test]
async fn external_run_recovery_detects_step_gap_from_completed_turns() {
	let mut fx = Fixture::new(vec![]);
	OutsideTx::test_root(async |outside| {
		let auth1 = fx.leased(outside, "host-1").await;
		let turn1 = open(outside, &*fx.repo, auth1).await.unwrap().unwrap();
		fx.reports(outside, (auth1, &turn1), out_of_tokens()).await;
		assert!(settle(outside, &*fx.repo, auth1).await.unwrap());
		assert_eq!(completed_turns(&fx.repo.snapshot(), auth1).unwrap(), 1);
		// Simulate Worker + Pod dying before Step checkpoint commits (`is_gone = true`).
		fx.pass(LEASE + Duration::seconds(5));
		let auth2 = fx.leased(outside, "host-2").await;
		let storage = Storage::default();
		storage
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let is_complete = crate::recovery::restore(
			outside,
			&*fx.repo,
			&storage,
			&crate::NoopExecutionPods,
			auth2,
			aidash_domain::CheckpointPolicy::default().quota_bytes,
		)
		.await
		.unwrap();
		assert!(
			!is_complete,
			"completed_turns=1 with no checkpoint must be reported as a recovery gap"
		);
		let turn2 = open(outside, &*fx.repo, auth2).await.unwrap().unwrap();
		assert!(
			turn2.prompt.contains("scratch_recovered"),
			"next turn prompt must carry the Scratch recovery gap notice: {}",
			turn2.prompt
		);
	})
	.await;
}

/// H3: When urgent cancellation fails to confirm stop on the Execution Pod, the Worker closes
/// the turn as Lost (never Unsent), suspends/leaves the Pod, and yields instead of starting
/// another turn concurrently on the same lease.
#[tokio::test]
async fn unconfirmed_urgent_cancel_yields_via_suspend_instead_of_starting_next_turn() {
	use crate::{ExecutionPods, NoopExecutionPods};
	use std::sync::atomic::{AtomicUsize, Ordering};

	struct FailingCancelPod {
		started: AtomicUsize,
		gate: tokio::sync::Notify,
	}
	#[async_trait::async_trait]
	impl crate::Runtime for FailingCancelPod {
		fn free_slots(&self) -> u64 {
			1
		}
		async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
			unreachable!()
		}
		async fn invoke(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn reconcile(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		fn safe_to_cancel_turn(&self, _: RunAuthority, _: OperationId) -> bool {
			true
		}
		async fn cancel_turn(
			&self,
			_: &mut OutsideTx,
			_: RunAuthority,
			_: UrgentCancel,
		) -> Result<bool> {
			Err(Error::Unavailable("stop_failed".into()))
		}
		async fn take_turn(&self, _: &mut OutsideTx, _: Turn) -> Result<()> {
			self.started.fetch_add(1, Ordering::SeqCst);
			self.gate.notified().await;
			Ok(())
		}
	}
	struct CountingPods {
		suspends: AtomicUsize,
		leaves: AtomicUsize,
	}
	#[async_trait::async_trait]
	impl ExecutionPods for CountingPods {
		async fn renew(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<()> {
			Ok(())
		}
		async fn suspend(&self, _: &mut OutsideTx, _: RunAuthority) -> Result<bool> {
			self.suspends.fetch_add(1, Ordering::SeqCst);
			Ok(true)
		}
		async fn leave(
			&self,
			_: &mut OutsideTx,
			_: RunAuthority,
			_: aidash_domain::PodLeave,
		) -> Result<()> {
			self.leaves.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}
		async fn recovery_facts(
			&self,
			o: &mut OutsideTx,
			a: RunAuthority,
		) -> Result<crate::PodRecoveryFacts> {
			NoopExecutionPods.recovery_facts(o, a).await
		}
	}

	let now = Utc::now();
	let (state, space, _) = visited(now);
	let repo = Arc::new(MemoryRepository::new(state));
	let runtime = Arc::new(FailingCancelPod {
		started: AtomicUsize::new(0),
		gate: tokio::sync::Notify::new(),
	});
	let pods = Arc::new(CountingPods {
		suspends: AtomicUsize::new(0),
		leaves: AtomicUsize::new(0),
	});
	let worker = Worker::new(
		repo.clone(),
		runtime.clone(),
		Arc::new(Storage::default()),
		pods.clone(),
		Settings {
			worker_id: "host".into(),
			lease: LEASE.to_std().unwrap(),
			steps_per_slot: 4.try_into().unwrap(),
		},
		watch::channel(false).1,
	)
	.unwrap();

	OutsideTx::test_root(async |outside| {
		let (news_tx, news_rx) = watch::channel(0_u64);
		let repo_bg = repo.clone();
		let runtime_bg = runtime.clone();
		let task_id = space.task_id;
		let run_id = space.run_id;
		let poster = tokio::spawn(async move {
			while runtime_bg.started.load(Ordering::SeqCst) == 0 {
				tokio::task::yield_now().await;
			}
			// Inject an urgent notice from a peer to trigger urgent cancellation.
			OutsideTx::test_root(async |child| {
				repo_bg
					.transact_task(child, space.workspace_id, task_id, move |state, now| {
						let agent = AgentRef {
							agent_id: "visitor".into(),
							agent_version: "1.0.0".into(),
						};
						let run_auth = state.task(task_id)?.run(run_id)?;
						let target = RunAuthority {
							workspace_id: space.workspace_id,
							task_id,
							run_id,
							generation: run_auth.execution_generation,
						};
						let aidash_domain::task::help::Admission::Joined(peer_run) =
							state.request_help(target, agent, "peer", 1, now)?
						else {
							panic!("expected peer");
						};
						let peer = state.acquire(task_id, peer_run.id, "peer", LEASE, now)?;
						let msg = NewMessage {
							recipient_run_ids: vec![run_id],
							priority: aidash_domain::NoticePriority::Urgent,
							reason: Some("premise invalidated".into()),
							task_seq: 0,
							id: Uuid::new_v4().into(),
							reply_to: None,
							board_kind: Some(BoardEntryKind::Finding),
							body: "stop now".into(),
							artifact_refs: Vec::new(),
						};
						state.post_run(peer, msg, now)?;
						Ok(())
					})
					.await
					.unwrap();
			})
			.await;
			let _ = news_tx.send(1);
		});

		let (_stop, interrupts) = watch::channel(None);
		Arc::new(worker)
			.execute_with_news(outside, space, interrupts, news_rx)
			.await
			.unwrap();
		poster.await.unwrap();

		// Must NOT start a second turn when stop was unconfirmed; must suspend + leave + yield.
		assert_eq!(runtime.started.load(Ordering::SeqCst), 1);
		assert!(pods.suspends.load(Ordering::SeqCst) >= 1);
		assert!(pods.leaves.load(Ordering::SeqCst) >= 1);
		let phase = repo
			.snapshot()
			.task(task_id)
			.unwrap()
			.run(run_id)
			.unwrap()
			.phase;
		assert_eq!(phase, RunPhase::WaitingForOperation);
		let rows: Vec<_> = repo
			.snapshot()
			.task(task_id)
			.unwrap()
			.activities
			.iter()
			.filter(|a| a.activity_kind == RunActivityKind::AcpTurnFinished)
			.cloned()
			.collect();
		assert_eq!(rows.len(), 1);
		// Closed as `cancelled` (via End::Lost + urgent_cancel), NEVER `failed: not sent` (H4).
		assert_eq!(rows[0].status.as_deref(), Some("cancelled"));
	})
	.await;
}

/// H-R2-03: After Turn 1 saves checkpoint C1 (`through_step=1`), Turn 2 runs and is lost
/// (`End::Lost`, e.g., Pod OOM). `completed_turns` advances to 2 while `checkpoint_turns`
/// stays at 1. A subsequent Release checkpoint re-saving restored C1 MUST keep
/// `through_step=1` so the next lease's `recovery::restore` still detects `has_gap() == true`.
#[tokio::test]
async fn lost_turn_followed_by_release_checkpoint_preserves_recovery_gap() {
	let mut fx = Fixture::new(vec![]);
	let quota = aidash_domain::CheckpointPolicy::default().quota_bytes;
	OutsideTx::test_root(async |outside| {
		// Turn 1 finishes cleanly and commits checkpoint C1 with through_step = 1.
		let auth1 = fx.leased(outside, "host-1").await;
		let turn1 = open(outside, &*fx.repo, auth1).await.unwrap().unwrap();
		fx.reports(outside, (auth1, &turn1), out_of_tokens()).await;
		assert!(settle(outside, &*fx.repo, auth1).await.unwrap());
		assert_eq!(completed_turns(&fx.repo.snapshot(), auth1).unwrap(), 1);
		assert_eq!(checkpoint_turns(&fx.repo.snapshot(), auth1).unwrap(), 1);
		let c1 = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Step,
			through_step: checkpoint_turns(&fx.repo.snapshot(), auth1).unwrap(),
			generation: auth1.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "2".repeat(64),
				size: 14,
				generation: 1,
			},
			saved_at: fx.now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		fx.repo
			.transact_task(
				outside,
				auth1.workspace_id,
				auth1.task_id,
				move |state, now| {
					state.commit_checkpoint_with_quota(auth1, c1, quota, now)?;
					Ok(())
				},
			)
			.await
			.unwrap();

		// Turn 2 opens, Pod dies (`returned(..., true)` without `/complete` -> `End::Lost`).
		let turn2 = open(outside, &*fx.repo, auth1).await.unwrap().unwrap();
		returned(outside, &*fx.repo, auth1, turn2.operation, true)
			.await
			.unwrap();
		assert_eq!(completed_turns(&fx.repo.snapshot(), auth1).unwrap(), 2);
		assert_eq!(
			checkpoint_turns(&fx.repo.snapshot(), auth1).unwrap(),
			1,
			"lost turn must not advance synced checkpoint step"
		);

		// Settling enters wait via two-phase Release checkpoint using `checkpoint_turns` (1).
		assert_eq!(
			settle_if_no_wait(outside, &*fx.repo, auth1).await.unwrap(),
			SettleOutcome::NeedsSave
		);
		let release_copy = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Release,
			through_step: checkpoint_turns(&fx.repo.snapshot(), auth1).unwrap(),
			generation: auth1.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "3".repeat(64),
				size: 14,
				generation: 2,
			},
			saved_at: fx.now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		let ended = commit_wait_with_checkpoint(
			outside,
			&*fx.repo,
			auth1,
			Some(release_copy),
			aidash_domain::PodLeave::Idle,
			quota,
		)
		.await
		.unwrap();
		assert!(!ended);

		// Next lease runs `recovery::restore`: MUST detect `last_step (2) > through_step (1)`.
		fx.pass(LEASE + Duration::seconds(60));
		let auth2 = fx.leased(outside, "host-2").await;
		let storage = Storage::default();
		storage
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let is_complete = crate::recovery::restore(
			outside,
			&*fx.repo,
			&storage,
			&crate::NoopExecutionPods,
			auth2,
			quota,
		)
		.await
		.unwrap();
		assert!(
			!is_complete,
			"lost Turn 2 must still be reported as a recovery gap after Release re-save"
		);
		let ledger = fx
			.repo
			.snapshot()
			.task(fx.space.task_id)
			.unwrap()
			.scratch_ledger(fx.space.run_id)
			.unwrap();
		let report = ledger.recovery().expect("recovery report persisted");
		assert!(report.has_gap());
		assert_eq!(report.last_step, 2);
		assert_eq!(report.checkpoint.as_ref().unwrap().through_step, 1);
	})
	.await;
}

/// M-R2-08: When Run A and Run B concurrently prepare mutual `peer_wait`s and A commits first,
/// B's `commit_wait_with_checkpoint` handles `CircularWait` inside the transaction instead of
/// rolling back the post-suspend checkpoint, committing the checkpoint, refusal notice, Yield,
/// and Pod leave intent atomically.
#[tokio::test]
async fn concurrent_mutual_peer_wait_refusal_commits_checkpoint_and_yields_cleanly() {
	use aidash_domain::task::{GoalText, NewTask, TaskLimits};
	let now = Utc::now();
	let (mut state, others) = participants(1, now);
	state.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = state.tenant.owner_identity_id;
	let ws = state.workspace.id;
	state.stop_task(others[0].task_id, owner, now).unwrap();
	state.tasks.clear();
	let conn = connect(&mut state, "anthropic", &[HOST], &[INFERENCE], now);
	let agent_a = AgentRef {
		agent_id: "peer-a".into(),
		agent_version: "1.0.0".into(),
	};
	let agent_b = AgentRef {
		agent_id: "peer-b".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		for (agent, name) in [(&agent_a, "Peer A"), (&agent_b, "Peer B")] {
			tenant.register_agent(
				owner,
				NewSpecialist {
					agent: agent.clone(),
					name: name.into(),
					instructions: "Coordinate.".into(),
					engine: AgentEngine::ExternalAcp {
						harness: Harness::ClaudeCode,
						model: None,
						connection_id: Some(conn),
					},
					uses: Default::default(),
				},
				now,
			)?;
		}
		Ok(())
	})
	.unwrap();
	let task_id = state
		.start_task(
			NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: owner,
				title: "Mutual Wait".into(),
				goal: GoalText::parse("Coordinate without deadlock.").unwrap(),
				limits: TaskLimits {
					initial_participants: 2,
					..Default::default()
				},
				duty_event_id: None,
			},
			&[agent_a, agent_b],
			now,
		)
		.unwrap();
	let run_ids: Vec<_> = state
		.task(task_id)
		.unwrap()
		.runs
		.values()
		.filter(|r| r.role_kind == RunKind::Participant)
		.map(|r| r.id)
		.collect();
	assert_eq!(run_ids.len(), 2);
	let (run_a, run_b) = (run_ids[0], run_ids[1]);
	let repo = Arc::new(MemoryRepository::new(state));
	let quota = aidash_domain::CheckpointPolicy::default().quota_bytes;

	struct StubRuntime;
	#[async_trait::async_trait]
	impl crate::Runtime for StubRuntime {
		fn free_slots(&self) -> u64 {
			1
		}
		async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
			unreachable!()
		}
		async fn invoke(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn reconcile(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn take_turn(&self, _: &mut OutsideTx, _: Turn) -> Result<()> {
			unreachable!()
		}
	}

	OutsideTx::test_root(async |outside| {
		let (auth_a, auth_b) = repo
			.transact(outside, ws, move |state, now| {
				let a = state.acquire(task_id, run_a, "w-a", LEASE, now)?;
				let b = state.acquire(task_id, run_b, "w-b", LEASE, now)?;
				Ok((a, b))
			})
			.await
			.unwrap();
		let turn_a = open(outside, &*repo, auth_a).await.unwrap().unwrap();
		let turn_b = open(outside, &*repo, auth_b).await.unwrap().unwrap();

		// Both Runs concurrently prepare mutual peer waits (A waits on B, B waits on A).
		let call_a = Call {
			call_id: Uuid::new_v4(),
			name: "peer_wait".into(),
			arguments: json!({"any_of": [{"kind": "message_from", "run_id": run_b}]}),
		};
		let call_b = Call {
			call_id: Uuid::new_v4(),
			name: "peer_wait".into(),
			arguments: json!({"any_of": [{"kind": "message_from", "run_id": run_a}]}),
		};
		let ans_a = tools::call_tool(
			outside,
			&*repo,
			&StubRuntime,
			auth_a,
			turn_a.operation,
			call_a,
		)
		.await
		.unwrap();
		let ans_b = tools::call_tool(
			outside,
			&*repo,
			&StubRuntime,
			auth_b,
			turn_b.operation,
			call_b,
		)
		.await
		.unwrap();
		assert_eq!(ans_a.result["status"], "waiting");
		assert_eq!(ans_b.result["status"], "waiting");

		let cancel = completion(reply(json!({"status":"stopped","reason":"cancelled"}), ""));
		complete(outside, &*repo, auth_a, turn_a.operation, cancel.clone())
			.await
			.unwrap();
		complete(outside, &*repo, auth_b, turn_b.operation, cancel)
			.await
			.unwrap();
		assert_eq!(
			settle_if_no_wait(outside, &*repo, auth_a).await.unwrap(),
			SettleOutcome::NeedsSave
		);
		assert_eq!(
			settle_if_no_wait(outside, &*repo, auth_b).await.unwrap(),
			SettleOutcome::NeedsSave
		);

		// A commits first -> enters WaitingForOperation cleanly.
		let ended_a = commit_wait_with_checkpoint(
			outside,
			&*repo,
			auth_a,
			None,
			aidash_domain::PodLeave::Idle,
			quota,
		)
		.await
		.unwrap();
		assert!(!ended_a);
		assert_eq!(
			repo.snapshot()
				.task(task_id)
				.unwrap()
				.run(run_a)
				.unwrap()
				.phase,
			RunPhase::WaitingForOperation
		);

		// B now commits with a post-suspend Release checkpoint -> hits `CircularWait`.
		// MUST NOT fail or roll back: checkpoint commits, refusal is queued, Run B yields cleanly.
		let copy_b = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Release,
			through_step: 1,
			generation: auth_b.generation,
			sha256: "b".repeat(64),
			bytes: 32,
			archive: aidash_domain::StoredArchive {
				sha256: "c".repeat(64),
				size: 28,
				generation: 1,
			},
			saved_at: now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		let ended_b = commit_wait_with_checkpoint(
			outside,
			&*repo,
			auth_b,
			Some(copy_b.clone()),
			aidash_domain::PodLeave::Idle,
			quota,
		)
		.await
		.unwrap();
		assert!(!ended_b);

		let snap = repo.snapshot();
		let task = snap.task(task_id).unwrap();
		assert_eq!(task.run(run_b).unwrap().phase, RunPhase::Ready);
		assert_eq!(
			task.scratch_ledger(run_b).unwrap().newest().map(|r| r.id),
			Some(copy_b.id),
			"post-suspend checkpoint must remain committed despite CircularWait refusal"
		);
		let exchange_b = Exchange::load(&snap, auth_b).unwrap();
		assert!(exchange_b.ended.is_none());
		assert!(
			serde_json::to_string(&exchange_b.parts)
				.unwrap()
				.contains("peer_wait_cycle"),
			"CircularWait refusal must be queued for B's next turn: {:?}",
			exchange_b.parts
		);
	})
	.await;
}

/// H-R3-02: Turn 1 commits checkpoint C1 (`through_step=1`). Turn 2 executes, calls `peer_wait`,
/// and sends a clean `/complete` (advancing `completed_turns=2` and `synced_turns=2`), then
/// Worker 1 and its Pod die BEFORE Turn 2's `/work` is synced or checkpointed. Replacement
/// Worker 2 runs `recovery::restore()` (restoring C1 and resetting `synced_turns=1`),
/// immediately hits `settle_if_no_wait == NeedsSave` for the pending Peer Wait, and saves a
/// Release checkpoint using `checkpoint_turns` (1, NOT 2). Lease 3's `recovery::restore()`
/// MUST still report the gap (`last_step=2 > through_step=1`).
#[tokio::test]
async fn worker_takeover_after_complete_without_checkpoint_preserves_recovery_gap() {
	use aidash_domain::task::{GoalText, NewTask, TaskLimits};
	let mut now = Utc::now();
	let (mut state, others) = participants(1, now);
	state.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = state.tenant.owner_identity_id;
	let ws = state.workspace.id;
	state.stop_task(others[0].task_id, owner, now).unwrap();
	state.tasks.clear();
	let conn = connect(&mut state, "anthropic", &[HOST], &[INFERENCE], now);
	let agent_a = AgentRef {
		agent_id: "peer-a".into(),
		agent_version: "1.0.0".into(),
	};
	let agent_b = AgentRef {
		agent_id: "peer-b".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		for (agent, name) in [(&agent_a, "Peer A"), (&agent_b, "Peer B")] {
			tenant.register_agent(
				owner,
				NewSpecialist {
					agent: agent.clone(),
					name: name.into(),
					instructions: "Coordinate.".into(),
					engine: AgentEngine::ExternalAcp {
						harness: Harness::ClaudeCode,
						model: None,
						connection_id: Some(conn),
					},
					uses: Default::default(),
				},
				now,
			)?;
		}
		Ok(())
	})
	.unwrap();
	let task_id = state
		.start_task(
			NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: owner,
				title: "Worker Takeover After Complete".into(),
				goal: GoalText::parse("Keep recovery gap across takeover.").unwrap(),
				limits: TaskLimits {
					initial_participants: 2,
					..Default::default()
				},
				duty_event_id: None,
			},
			&[agent_a, agent_b],
			now,
		)
		.unwrap();
	let run_ids: Vec<_> = state
		.task(task_id)
		.unwrap()
		.runs
		.values()
		.filter(|r| r.role_kind == RunKind::Participant)
		.map(|r| r.id)
		.collect();
	let (run_a, run_b) = (run_ids[0], run_ids[1]);
	let repo = Arc::new(MemoryRepository::new(state));
	let quota = aidash_domain::CheckpointPolicy::default().quota_bytes;

	struct StubRuntime;
	#[async_trait::async_trait]
	impl crate::Runtime for StubRuntime {
		fn free_slots(&self) -> u64 {
			1
		}
		async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
			unreachable!()
		}
		async fn invoke(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn reconcile(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn take_turn(&self, _: &mut OutsideTx, _: Turn) -> Result<()> {
			unreachable!()
		}
	}

	OutsideTx::test_root(async |outside| {
		// Turn 1 completes cleanly and commits checkpoint C1 (`through_step = 1`).
		let auth1 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-1", LEASE, now)
			})
			.await
			.unwrap();
		let turn1 = open(outside, &*repo, auth1).await.unwrap().unwrap();
		complete(
			outside,
			&*repo,
			auth1,
			turn1.operation,
			completion(out_of_tokens()),
		)
		.await
		.unwrap();
		assert!(settle(outside, &*repo, auth1).await.unwrap());
		assert_eq!(completed_turns(&repo.snapshot(), auth1).unwrap(), 1);
		assert_eq!(checkpoint_turns(&repo.snapshot(), auth1).unwrap(), 1);
		let c1 = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Step,
			through_step: checkpoint_turns(&repo.snapshot(), auth1).unwrap(),
			generation: auth1.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "2".repeat(64),
				size: 14,
				generation: 1,
			},
			saved_at: now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		repo.transact_task(
			outside,
			auth1.workspace_id,
			auth1.task_id,
			move |state, now| {
				state.commit_checkpoint_with_quota(auth1, c1, quota, now)?;
				Ok(())
			},
		)
		.await
		.unwrap();

		// Turn 2 opens, calls `peer_wait` on Peer B, and sends a clean `/complete`
		// (advancing BOTH `completed_turns` and `synced_turns` to 2) — then Worker 1 and its
		// Pod vanish BEFORE settling or saving Turn 2's checkpoint!
		let turn2 = open(outside, &*repo, auth1).await.unwrap().unwrap();
		let wait_call = Call {
			call_id: Uuid::new_v4(),
			name: "peer_wait".into(),
			arguments: json!({"any_of": [{"kind": "message_from", "run_id": run_b}]}),
		};
		let ans = tools::call_tool(
			outside,
			&*repo,
			&StubRuntime,
			auth1,
			turn2.operation,
			wait_call,
		)
		.await
		.unwrap();
		assert_eq!(ans.result["status"], "waiting");
		let clean_complete = completion(reply(json!({"status":"completed"}), ""));
		complete(outside, &*repo, auth1, turn2.operation, clean_complete)
			.await
			.unwrap();
		assert_eq!(completed_turns(&repo.snapshot(), auth1).unwrap(), 2);
		assert_eq!(checkpoint_turns(&repo.snapshot(), auth1).unwrap(), 2);

		// Replacement Worker 2 acquires Lease 2 and runs `recovery::restore()` (restoring C1).
		now += LEASE + Duration::seconds(60);
		repo.set_time(now);
		let auth2 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-2", LEASE, now)
			})
			.await
			.unwrap();
		let storage2 = Storage::default();
		storage2
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let is_complete_2 = crate::recovery::restore(
			outside,
			&*repo,
			&storage2,
			&crate::NoopExecutionPods,
			auth2,
			quota,
		)
		.await
		.unwrap();
		assert!(
			!is_complete_2,
			"Lease 2 restore must detect Turn 2's unsaved Scratch gap"
		);
		assert_eq!(
			checkpoint_turns(&repo.snapshot(), auth2).unwrap(),
			1,
			"recovery::restore must reset synced_turns to the restored checkpoint's through_step"
		);

		// Worker 2 immediately settles Turn 2's pending Peer Wait without running a new turn,
		// saving a Release checkpoint stamped with `checkpoint_turns` (1).
		assert_eq!(
			settle_if_no_wait(outside, &*repo, auth2).await.unwrap(),
			SettleOutcome::NeedsSave
		);
		let release_copy = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Release,
			through_step: checkpoint_turns(&repo.snapshot(), auth2).unwrap(),
			generation: auth2.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "4".repeat(64),
				size: 14,
				generation: 2,
			},
			saved_at: now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		let ended = commit_wait_with_checkpoint(
			outside,
			&*repo,
			auth2,
			Some(release_copy),
			aidash_domain::PodLeave::Idle,
			quota,
		)
		.await
		.unwrap();
		assert!(!ended);

		// Peer B posts a message to wake Run A, and Lease 3 runs `recovery::restore()`:
		// MUST STILL detect `last_step (2) > through_step (1)`.
		now += Duration::seconds(5);
		repo.set_time(now);
		let auth_b = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_b, "host-b", LEASE, now)
			})
			.await
			.unwrap();
		repo.transact_task(outside, ws, task_id, move |state, now| {
			state.post_run(
				auth_b,
				NewMessage {
					id: Uuid::new_v4().into(),
					recipient_run_ids: vec![run_a],
					priority: aidash_domain::NoticePriority::Normal,
					reason: None,
					task_seq: 0,
					reply_to: None,
					board_kind: Some(BoardEntryKind::Finding),
					body: "wake up".into(),
					artifact_refs: Vec::new(),
				},
				now,
			)?;
			Ok(())
		})
		.await
		.unwrap();

		let auth3 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-3", LEASE, now)
			})
			.await
			.unwrap();
		let storage3 = Storage::default();
		storage3
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let is_complete_3 = crate::recovery::restore(
			outside,
			&*repo,
			&storage3,
			&crate::NoopExecutionPods,
			auth3,
			quota,
		)
		.await
		.unwrap();
		assert!(
			!is_complete_3,
			"Lease 3 must still see Turn 2's Scratch gap after Lease 2's immediate Release save"
		);
		let ledger = repo
			.snapshot()
			.task(task_id)
			.unwrap()
			.scratch_ledger(run_a)
			.unwrap();
		let report = ledger.recovery().expect("recovery report persisted");
		assert!(report.has_gap());
		assert_eq!(report.last_step, 2);
		assert_eq!(report.checkpoint.as_ref().unwrap().through_step, 1);
	})
	.await;
}

/// H-R4-02 & M-R4-04:
/// 1) Turn 1 commits C1 (`Step`, `through_step=1`). Turn 2 opens under Lease 1, calls `peer_wait`,
///    and Lease 1 + Pod vanish BEFORE `/complete` arrives. Replacement Worker 2 runs
///    `recovery::restore()` (restoring C1, `synced_turns=1`). THEN the old Turn 2's clean
///    `/complete` arrives late with `auth1`: `close()` MUST accept conversation/wait state
///    (`completed_turns=2`) WITHOUT advancing `synced_turns` past `1`. Worker 2's immediate
///    Release save therefore keeps `through_step=1` and Lease 3 still sees `has_gap() == true`.
/// 2) Calling `cap_synced_turns` with stale `auth1` after Lease 3 is active MUST fail with
///    `AuthorityChanged` and never rewind `synced_turns`.
#[tokio::test]
async fn late_complete_after_worker_restore_does_not_advance_synced_turns_and_stale_worker_cannot_cap()
 {
	use aidash_domain::task::{GoalText, NewTask, TaskLimits};
	let mut now = Utc::now();
	let (mut state, others) = participants(1, now);
	state.isolation = aidash_domain::external_agent::IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let owner = state.tenant.owner_identity_id;
	let ws = state.workspace.id;
	state.stop_task(others[0].task_id, owner, now).unwrap();
	state.tasks.clear();
	let conn = connect(&mut state, "anthropic", &[HOST], &[INFERENCE], now);
	let agent_a = AgentRef {
		agent_id: "peer-a".into(),
		agent_version: "1.0.0".into(),
	};
	let agent_b = AgentRef {
		agent_id: "peer-b".into(),
		agent_version: "1.0.0".into(),
	};
	in_tenant(&mut state, now, |tenant| {
		for (agent, name) in [(&agent_a, "Peer A"), (&agent_b, "Peer B")] {
			tenant.register_agent(
				owner,
				NewSpecialist {
					agent: agent.clone(),
					name: name.into(),
					instructions: "Coordinate.".into(),
					engine: AgentEngine::ExternalAcp {
						harness: Harness::ClaudeCode,
						model: None,
						connection_id: Some(conn),
					},
					uses: Default::default(),
				},
				now,
			)?;
		}
		Ok(())
	})
	.unwrap();
	let task_id = state
		.start_task(
			NewTask {
				id: Uuid::new_v4().into(),
				workspace_id: ws,
				requester: owner,
				title: "Late Complete After Restore".into(),
				goal: GoalText::parse("Keep recovery gap on late complete.").unwrap(),
				limits: TaskLimits {
					initial_participants: 2,
					..Default::default()
				},
				duty_event_id: None,
			},
			&[agent_a, agent_b],
			now,
		)
		.unwrap();
	let run_ids: Vec<_> = state
		.task(task_id)
		.unwrap()
		.runs
		.values()
		.filter(|r| r.role_kind == RunKind::Participant)
		.map(|r| r.id)
		.collect();
	let (run_a, run_b) = (run_ids[0], run_ids[1]);
	let repo = Arc::new(MemoryRepository::new(state));
	let quota = aidash_domain::CheckpointPolicy::default().quota_bytes;

	struct StubRuntime;
	#[async_trait::async_trait]
	impl crate::Runtime for StubRuntime {
		fn free_slots(&self) -> u64 {
			1
		}
		async fn bind(&self, _: &mut OutsideTx, _: &TaskRun, _: AttemptId) -> Result<Binding> {
			unreachable!()
		}
		async fn invoke(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn reconcile(&self, _: &mut OutsideTx, _: Invocation) -> Result<ToolOutcome> {
			unreachable!()
		}
		async fn take_turn(&self, _: &mut OutsideTx, _: Turn) -> Result<()> {
			unreachable!()
		}
	}

	OutsideTx::test_root(async |outside| {
		// Turn 1 completes cleanly and commits Step checkpoint C1 (`through_step = 1`).
		let auth1 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-1", LEASE, now)
			})
			.await
			.unwrap();
		let turn1 = open(outside, &*repo, auth1).await.unwrap().unwrap();
		complete(
			outside,
			&*repo,
			auth1,
			turn1.operation,
			completion(out_of_tokens()),
		)
		.await
		.unwrap();
		assert!(settle(outside, &*repo, auth1).await.unwrap());
		let c1 = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Step,
			through_step: checkpoint_turns(&repo.snapshot(), auth1).unwrap(),
			generation: auth1.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "2".repeat(64),
				size: 14,
				generation: 1,
			},
			saved_at: now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		repo.transact_task(
			outside,
			auth1.workspace_id,
			auth1.task_id,
			move |state, now| {
				state.commit_checkpoint_with_quota(auth1, c1, quota, now)?;
				Ok(())
			},
		)
		.await
		.unwrap();

		// Turn 2 opens under Lease 1 and calls `peer_wait`, then Lease 1 expires BEFORE `/complete`.
		let turn2 = open(outside, &*repo, auth1).await.unwrap().unwrap();
		let wait_call = Call {
			call_id: Uuid::new_v4(),
			name: "peer_wait".into(),
			arguments: json!({"any_of": [{"kind": "message_from", "run_id": run_b}]}),
		};
		let ans = tools::call_tool(
			outside,
			&*repo,
			&StubRuntime,
			auth1,
			turn2.operation,
			wait_call,
		)
		.await
		.unwrap();
		assert_eq!(ans.result["status"], "waiting");

		// Replacement Worker 2 acquires Lease 2 and runs `recovery::restore()` (restoring C1)
		// BEFORE the old Turn 2's `/complete` arrives!
		now += LEASE + Duration::seconds(60);
		repo.set_time(now);
		let auth2 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-2", LEASE, now)
			})
			.await
			.unwrap();
		let storage2 = Storage::default();
		storage2
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let _ = crate::recovery::restore(
			outside,
			&*repo,
			&storage2,
			&crate::NoopExecutionPods,
			auth2,
			quota,
		)
		.await
		.unwrap();
		assert_eq!(checkpoint_turns(&repo.snapshot(), auth2).unwrap(), 1);

		// NOW old Turn 2's clean `/complete` arrives late with `auth1` (generation 1 != 2)!
		let clean_complete = completion(reply(json!({"status":"completed"}), ""));
		complete(outside, &*repo, auth1, turn2.operation, clean_complete)
			.await
			.unwrap();
		assert_eq!(completed_turns(&repo.snapshot(), auth2).unwrap(), 2);
		assert_eq!(
			checkpoint_turns(&repo.snapshot(), auth2).unwrap(),
			1,
			"late /complete from an earlier generation must NEVER advance synced_turns"
		);

		// Worker 2 settles the pending Peer Wait with an immediate Release checkpoint (`through_step = 1`).
		assert_eq!(
			settle_if_no_wait(outside, &*repo, auth2).await.unwrap(),
			SettleOutcome::NeedsSave
		);
		let release_copy = aidash_domain::CheckpointRecord {
			id: Uuid::new_v4(),
			purpose: aidash_domain::CheckpointPurpose::Release,
			through_step: checkpoint_turns(&repo.snapshot(), auth2).unwrap(),
			generation: auth2.generation,
			sha256: "1".repeat(64),
			bytes: 16,
			archive: aidash_domain::StoredArchive {
				sha256: "5".repeat(64),
				size: 14,
				generation: 2,
			},
			saved_at: now,
			excluded: Vec::new(),
			excluded_more: 0,
			image_digest: None,
		};
		assert!(
			!commit_wait_with_checkpoint(
				outside,
				&*repo,
				auth2,
				Some(release_copy),
				aidash_domain::PodLeave::Idle,
				quota,
			)
			.await
			.unwrap()
		);

		// Peer B wakes Run A -> Lease 3 `recovery::restore()` MUST still report `has_gap() == true`.
		now += Duration::seconds(5);
		repo.set_time(now);
		let auth_b = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_b, "host-b", LEASE, now)
			})
			.await
			.unwrap();
		repo.transact_task(outside, ws, task_id, move |state, now| {
			state.post_run(
				auth_b,
				NewMessage {
					id: Uuid::new_v4().into(),
					recipient_run_ids: vec![run_a],
					priority: aidash_domain::NoticePriority::Normal,
					reason: None,
					task_seq: 0,
					reply_to: None,
					board_kind: Some(BoardEntryKind::Finding),
					body: "wake up".into(),
					artifact_refs: Vec::new(),
				},
				now,
			)?;
			Ok(())
		})
		.await
		.unwrap();

		let auth3 = repo
			.transact(outside, ws, move |state, now| {
				state.acquire(task_id, run_a, "host-3", LEASE, now)
			})
			.await
			.unwrap();
		let storage3 = Storage::default();
		storage3
			.is_gone
			.store(true, std::sync::atomic::Ordering::SeqCst);
		let is_complete_3 = crate::recovery::restore(
			outside,
			&*repo,
			&storage3,
			&crate::NoopExecutionPods,
			auth3,
			quota,
		)
		.await
		.unwrap();
		assert!(!is_complete_3);
		let ledger = repo
			.snapshot()
			.task(task_id)
			.unwrap()
			.scratch_ledger(run_a)
			.unwrap();
		let report = ledger.recovery().expect("recovery report persisted");
		assert!(report.has_gap());
		assert_eq!(report.last_step, 2);
		assert_eq!(report.checkpoint.as_ref().unwrap().through_step, 1);

		// M-R4-04: Stale Worker (`auth1`) calling `cap_synced_turns` after Lease 3 took over
		// MUST be refused by `state.admit` (`Superseded`) and leave `synced_turns` intact.
		let err = repo
			.transact_task(outside, ws, task_id, move |state, now| {
				cap_synced_turns(state, auth1, 0, now)
			})
			.await
			.unwrap_err();
		assert!(
			matches!(err, Error::ToolRefused(_)) && format!("{err:?}").contains("Superseded"),
			"expected RunRefusal::Superseded, got {err:?}"
		);
		assert_eq!(checkpoint_turns(&repo.snapshot(), auth3).unwrap(), 1);
	})
	.await;
}
