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

/// The person's own subscription covers whole turns, and no key of a Connection is involved.
#[tokio::test]
async fn a_subscription_pays_for_turns_and_opens_no_gateway() {
	let mut script = submits();
	script.insert(0, Ask(UsageOutcome::Unknown));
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
		let covered = fx.repo.snapshot().reservations[&attempt(turn.operation)].clone();
		assert_eq!(covered.charge(), Charge::Included);
		{
			let grants = fx.pod.grants.lock().unwrap();
			assert!(grants[0].as_ref().unwrap_err().is_forbidden());
		}

		fx.change(outside, move |state, _| uses_all_its_calls(state, task))
			.await;
		assert_eq!(fx.run(outside, fx.judge()).await, RunPhase::Failed);
		assert_eq!(fx.turns().len(), 1, "no turn began");
	})
	.await;
}
